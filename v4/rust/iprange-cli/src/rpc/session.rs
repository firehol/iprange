//! Connection session: reader thread, main event loop, bounded request
//! queue, cancellation, EOF shutdown, and fatal transport failures.
//!
//! Model: a reader thread forwards one physical input frame at a time
//! to the main loop as `SessionEvent::Line`; the main loop applies
//! cancellation and queue admission; one worker thread executes one
//! decoded frame (a single request or a batch) at a time. Both
//! channels are bounded: the event channel (capacity 64) feeds the
//! main loop and applies pipe backpressure to the reader whenever
//! the loop is saturated, and the work channel (capacity 16, the
//! admission bound) carries admitted units only so a send never
//! blocks. A batch whose every element was rejected (busy or
//! unanswerable) is answered immediately as one array by the main
//! loop and never occupies the work channel; batches with at least
//! one admitted element are queued. Per-request semantics
//! (iprange-jsonrpc-v1.md):
//! - one active request set plus at most 16 queued requests; the
//!   admission counter counts queued members only and the one active
//!   member is not counted, so a member frees its slot when it starts
//!   executing; a request exceeding the bound fails with -32002
//!   server_busy;
//! - the reader stays active while work executes so cancellation
//!   and EOF are observed;
//! - the control plane (cancelled/pending ids, active keys, the
//!   cancellation token, shutting-down, fatal-error) is locked
//!   separately from connection resources, so a cancel notification,
//!   EOF, or termination signal can always cancel the active unit's
//!   token while its handler is running;
//! - cancel notifications apply during the frame scan: only ids
//!   admitted and not yet terminal (`pending`) are valid targets, so
//!   cancelling an id never poisons a later request that reuses it;
//!   a same-batch cancel may target an earlier sibling (already
//!   admitted and marked pending) but not a later sibling (not yet
//!   admitted); queued matches are skipped without a response; the
//!   active request set holds only the currently executing member
//!   and is signalled only when it contains the cancelled id;
//! - a whole frame decodes strictly before anything in it executes;
//!   envelope failures produce one id-null error and the service
//!   keeps serving;
//! - every COMPLETE response object (envelope plus id plus result or
//!   error) is capped at 65,000 bytes; an unencodable inline success
//!   is replaced by the `output_limit` product error, never an
//!   oversized frame; a busy-rejected batch element stays inside its
//!   batch response array at its original position;
//! - stdin EOF stops acceptance, cancels queued requests and the
//!   active work token, lets every admitted unit reach a factual
//!   terminal outcome (quick work answers normally; SDK long work
//!   aborts through the cancelled token), closes all cursors and
//!   registered live readers, and exits 0 unless transport shutdown
//!   itself failed;
//! - a frame over the input ceiling produces -32001 with id null and
//!   the process closes without parsing any later bytes;
//! - a request whose id alone cannot be echoed within the
//!   65,000-byte response-object limit also produces -32001 with
//!   id null, but the service keeps serving; in a batch the
//!   unanswerable element answers -32001 with id null in its
//!   position in the response array and every sibling executes
//!   normally;
//! - broken stdout, termination signals, and stdin read errors are
//!   fatal transport failures: the main loop runs the same
//!   cancellation/handle-cleanup path as EOF and the process exits
//!   non-zero;
//! - the EOF/fatal final drain is bounded: a worker blocked in
//!   `write(2)` on a full undrained stdout pipe (the client closed
//!   stdin and stopped reading) can never finish by itself, so
//!   shutdown abandons the wedged worker after [`FINAL_DRAIN_GRACE`]
//!   and still terminates: zero on EOF (the response data is
//!   undeliverable but the transport is intact), non-zero on the
//!   fatal path.

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use iprange_livedb::CancellationToken;
use serde_json::Value;

use super::dispatch::{resolve, HandlerError};
use super::framing::{FrameWriter, LineReader, QUEUED_LIMIT};
use super::schema::{self, Request, RequestId, SchemaError};
use super::state::ConnectionState;

/// Cancellation and shutdown control plane, locked separately from
/// [`SessionState`].
///
/// A handler may run for a long time while the session-state mutex is
/// held (the worker locks it around every handler call), so a cancel
/// notification, EOF, or termination signal must not need that mutex
/// to reach the active unit's token. None of the fields here are ever
/// touched by a handler; the session loop and the worker update them
/// under this lock only, in short critical sections.
struct SessionControl {
    /// Request ids cancelled by the transport. Always a subset of
    /// `pending`: ids are removed when their unit reaches its terminal
    /// state so a reused id starts with a clean slate.
    cancelled: HashSet<String>,
    /// Request ids admitted but not yet terminal; only these ids are
    /// valid cancellation targets.
    pending: HashSet<String>,
    /// Set by EOF/fatal shutdown; the worker skips every unit drained
    /// after this flag is set (queued requests are cancelled).
    shutting_down: bool,
    /// First worker write failure (kind + message; io::Error is not
    /// Clone); makes the shutdown path exit non-zero when stdout broke
    /// while draining queued units.
    fatal_error: Option<(io::ErrorKind, String)>,
    /// Set when the termination-signal watcher consumes SIGINT/SIGTERM;
    /// the EOF exit path reports non-zero when a signal raced EOF.
    termination_signal: Option<i32>,
    /// Cancellation signal for the active work unit; the worker
    /// replaces it once per unit.
    token: Arc<CancellationToken>,
    /// Ids of the request set currently executing.
    active_keys: HashSet<String>,
}

impl SessionControl {
    fn new() -> Self {
        SessionControl {
            cancelled: HashSet::default(),
            pending: HashSet::default(),
            shutting_down: false,
            fatal_error: None,
            termination_signal: None,
            token: Arc::new(CancellationToken::new()),
            active_keys: HashSet::default(),
        }
    }
}

/// Connection-owned state shared by handlers.
pub struct SessionState {
    /// Shared reader/cursor resources and their connection limits.
    pub resources: ConnectionState,
    /// Id of the request currently executing; cursor handlers size pages
    /// against the complete response-object ceiling using this id.
    pub active_request_id: Option<RequestId>,
    /// Cancellation/shutdown control plane; never held by handlers.
    control: Arc<Mutex<SessionControl>>,
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState {
            resources: ConnectionState::default(),
            active_request_id: None,
            control: Arc::new(Mutex::new(SessionControl::new())),
        }
    }
}

impl SessionState {
    /// Clone of the active unit's cancellation token. Handlers poll
    /// this token during long SDK work; the session loop can cancel it
    /// at any time through the control plane.
    pub fn token(&self) -> Arc<CancellationToken> {
        self.control.lock().unwrap().token.clone()
    }

    /// Replace the active unit's token (test support: the worker
    /// installs tokens through its direct control-lock scope).
    #[cfg(test)]
    pub(crate) fn install_token(&self, token: Arc<CancellationToken>) {
        self.control.lock().unwrap().token = token;
    }
}
/// One element of a decoded frame in frame order.
///
/// `Busy` marks an element the read loop rejected with `server_busy`;
/// `Unanswerable` marks an element whose id alone cannot be echoed
/// within the response-object ceiling (-32001, id null). Keeping
/// rejected and unanswerable elements in position lets the worker emit
/// exactly one batch response array whose members follow the request
/// order.
enum WorkEntry {
    Execute(Request),
    Busy(Request),
    Unanswerable(Request),
}

impl WorkEntry {
    fn request(&self) -> &Request {
        match self {
            Self::Execute(request) | Self::Busy(request) | Self::Unanswerable(request) => request,
        }
    }
}

/// One decoded frame queued as a unit: array-order execution and one
/// response frame per input frame.
struct WorkUnit {
    entries: Vec<WorkEntry>,
    batch: bool,
}

/// Events the transport threads report to the main session loop.
#[derive(Debug)]
enum SessionEvent {
    /// One physical input frame (`Ok(Some)`), EOF (`Ok(None)`), or a
    /// line-read failure: the frame-over-input-ceiling case
    /// (`Err(LineReadError::FrameTooLarge)`) or a real stdin io error
    /// (`Err(LineReadError::Io)`), which is fatal like broken stdout.
    Line(Result<Option<Vec<u8>>, super::framing::LineReadError>),
    /// Unrecoverable transport failure: broken stdout, a termination
    /// signal (Unix), or a signal-watcher spawn failure.
    Fatal(io::Error),
}

/// Bounded final drain for EOF and fatal shutdown.
///
/// After shutdown begins, the worker gets this long to drain admitted
/// units and write their responses before the session abandons it. A
/// worker blocked in `write(2)` on a full undrained stdout pipe never
/// wakes by itself (a pipe write wakes only on space, a closed read
/// end, or a signal), so an unbounded join would hang shutdown
/// forever; the grace period is the EOF-termination bound (spec
/// iprange-jsonrpc-v1.md: stdin EOF terminates the process by
/// itself). The termination-signal path keeps its own 1 s
/// process-lifetime force-exit. The same grace bounds the -32001
/// framing reply written on the frame-over-limit path: the reply runs
/// on a detached thread and the session loop waits at most this long
/// before entering the bounded shutdown, so a wedged writer cannot
/// stall the framing exit (session P2, wave-19.18 integration
/// review).
const FINAL_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// One session-loop reply handed to the dedicated reply-writer
/// thread: the encoded frame plus a one-shot ack channel carrying
/// the write result back to the session loop within the bounded
/// grace.
type ReplyWrite = (String, SyncSender<io::Result<()>>);

/// Outcome of the bounded final drain.
enum FinalDrain {
    /// The worker finished within the grace window and was joined.
    Joined,
    /// The grace window expired while the worker was still running
    /// (wedged writing to an undrained stdout pipe). The worker is
    /// abandoned, never joined: the process terminates when
    /// `rpc::run` returns and the OS reclaims everything.
    Deadline,
}

/// Join the worker with a bounded grace; never blocks past `grace`.
/// Once a thread has finished, `is_finished` stays true and `join`
/// returns immediately, so the finished case cannot race.
fn join_worker_bounded(
    worker: std::thread::JoinHandle<()>,
    grace: std::time::Duration,
) -> FinalDrain {
    let deadline = std::time::Instant::now() + grace;
    loop {
        if worker.is_finished() {
            let _ = worker.join();
            return FinalDrain::Joined;
        }
        if std::time::Instant::now() >= deadline {
            return FinalDrain::Deadline;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

pub struct Session {
    /// Resources and active-request identity; the worker holds this
    /// lock for the whole duration of a handler call.
    state: Arc<Mutex<SessionState>>,
    /// Cancellation/shutdown control plane; never held by handlers,
    /// so cancel/EOF always reach an active unit's token.
    control: Arc<Mutex<SessionControl>>,
    /// Requests admitted but not yet executing; a member frees its
    /// slot when it starts running, so this counts queued members
    /// only while a member is active.
    in_flight: Arc<AtomicUsize>,
    work_tx: Option<SyncSender<WorkUnit>>,
    work_rx: Option<Receiver<WorkUnit>>,
    worker: Option<JoinHandle<()>>,
}

fn key(id: &RequestId) -> String {
    id.key()
}

fn request_key(request: &Request) -> Option<String> {
    request.id.as_ref().map(key)
}

impl Session {
    pub fn new() -> Self {
        let (work_tx, work_rx) = std::sync::mpsc::sync_channel::<WorkUnit>(QUEUED_LIMIT);
        let control = Arc::new(Mutex::new(SessionControl::new()));
        let state = Arc::new(Mutex::new(SessionState {
            resources: ConnectionState::default(),
            active_request_id: None,
            control: Arc::clone(&control),
        }));
        Session {
            state,
            control,
            in_flight: Arc::new(AtomicUsize::new(0)),
            work_tx: Some(work_tx),
            work_rx: Some(work_rx),
            worker: None,
        }
    }

    /// Run the service until EOF or a fatal transport failure.
    ///
    /// One reader thread forwards input frames and one worker thread
    /// executes them; this thread runs the event loop. Termination
    /// signals (Unix) are installed before the threads spawn.
    pub fn run<R: BufRead + Send + 'static, W: Write + Send + 'static>(
        mut self,
        reader: R,
        writer: W,
    ) -> io::Result<()> {
        let (events_tx, events_rx) = std::sync::mpsc::sync_channel::<SessionEvent>(64);

        // Block SIGINT/SIGTERM in this (main) thread before the
        // transport threads spawn so every thread inherits the mask;
        // the watcher reports their delivery as a fatal failure.
        let signal_control = Arc::clone(&self.control);
        signals::watch(events_tx.clone(), signal_control);

        let writer = Arc::new(Mutex::new(FrameWriter::new(writer)));
        let worker_state = Arc::clone(&self.state);
        let worker_control = Arc::clone(&self.control);
        let worker_writer = Arc::clone(&writer);
        let worker_in_flight = Arc::clone(&self.in_flight);
        let worker_events = events_tx.clone();
        let work_rx = self.work_rx.take().expect("run once");
        let worker = std::thread::Builder::new()
            .name("iprange-jsonrpc".into())
            .spawn(move || {
                worker_loop(
                    worker_state,
                    worker_control,
                    worker_writer,
                    worker_in_flight,
                    work_rx,
                    worker_events,
                )
            })
            .expect("spawn jsonrpc worker");
        self.worker = Some(worker);

        // Dedicated reply writer, spawned once like the reader and
        // worker and never joined: it dies with the process when
        // `run()` returns. Every session-loop reply (transport
        // errors, busy/unanswerable rejections, all-rejected
        // batches, the frame-over-limit reply) is written by this
        // thread, never by the session loop, so a wedged author
        // (worker blocked in write(2) on a full undrained stdout)
        // stalls only this thread, never the loop ahead of
        // shutdown(). One thread per session also keeps the
        // busy-reject hot path free of per-reply thread spawns
        // (wave-19.19 performance review: ~2x throughput regression
        // from spawning an OS thread per session-loop reply).
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<ReplyWrite>(1);
        let reply_writer = Arc::clone(&writer);
        std::thread::Builder::new()
            .name("iprange-loop-reply".into())
            .spawn(move || {
                while let Ok((text, ack_tx)) = reply_rx.recv() {
                    let result = {
                        let mut w = reply_writer.lock().unwrap();
                        w.write_line(&text)
                    };
                    let _ = ack_tx.send(result);
                }
            })
            .expect("spawn reply writer");

        // Never joined: it ends by itself at EOF / frame-too-large and
        // is killed with the process on a fatal transport failure.
        let reader_events = events_tx.clone();
        std::thread::Builder::new()
            .name("iprange-stdin".into())
            .spawn(move || reader_loop(LineReader::new(reader), reader_events))
            .expect("spawn stdin reader");

        loop {
            match events_rx.recv() {
                Err(_) => {
                    // Unreachable while the signal watcher (Unix) or
                    // worker holds a sender; defensive fatal.
                    return self.fatal(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "stdin reader terminated",
                    ));
                }
                Ok(SessionEvent::Fatal(err)) => return self.fatal(err),
                Ok(SessionEvent::Line(Err(super::framing::LineReadError::FrameTooLarge))) => {
                    let payload = SchemaError::response(
                        None,
                        SchemaError {
                            code: schema::TRANSPORT_FRAME_TOO_LARGE,
                            message: "frame over input limit".into(),
                        },
                    );
                    let text = schema::encode_response_frame(&payload)
                        .expect("constant transport error within limits");
                    // The -32001 reply must not wedge the session loop
                    // on a full undrained stdout (the client closed
                    // stdin and stopped reading): a wedged worker owns
                    // the writer mutex mid-write, and a synchronous
                    // reply write would sit ahead of shutdown(), so
                    // neither the bounded drain nor the grace could
                    // ever arm. The dedicated reply-writer thread
                    // writes the reply and write_response_bounded
                    // waits only the bounded grace; when the bound
                    // expires the reply is undeliverable, and the
                    // bounded shutdown below abandons a wedged worker
                    // and still returns the framing failure (non-zero
                    // exit). The writer guard never spans the worker
                    // join: an admitted unit still executing must be
                    // able to flush its factual response.
                    match write_response_bounded(&reply_tx, &text) {
                        Ok(()) => {}
                        // Undeliverable within the bounded grace:
                        // the framing failure itself is the reported
                        // error, and the bounded shutdown below
                        // abandons the wedged worker and still exits
                        // non-zero. A real write failure (e.g. EPIPE
                        // on a closed stdout) is a fatal transport
                        // failure.
                        Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
                        Err(err) => return self.fatal(err),
                    }
                    // A frame over the input ceiling is a framing
                    // failure: drain and clean up like EOF, but exit
                    // non-zero (spec iprange-jsonrpc-v1.md).
                    if let Err(err) = self.shutdown() {
                        return Err(err);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "frame over input limit: framing failure",
                    ));
                }
                Ok(SessionEvent::Line(Err(super::framing::LineReadError::Io(error)))) => {
                    // A real stdin read error is not EOF: the input
                    // transport failed, so the session runs the fatal
                    // cancellation/cleanup path and exits non-zero.
                    return self.fatal(io::Error::new(
                        error.kind(),
                        format!("stdin read failed: {error}"),
                    ));
                }
                Ok(SessionEvent::Line(Ok(None))) => {
                    let shutdown_result = self.shutdown();
                    if shutdown_result.is_err() {
                        return shutdown_result;
                    }
                    // A termination signal consumed before or during
                    // EOF always wins over the exit-zero EOF path
                    // (D1 wave-10): the watcher records it in control
                    // before attempting delivery, so the EOF branch
                    // never silently drops it.  The flag is polled for
                    // a grace window after the shutdown drain: a
                    // supervisor that closes stdin and signals
                    // back-to-back can deliver the signal after the
                    // drain completed but before the process exits,
                    // and a one-shot check would silently return
                    // exit-zero (third role-round parity finding;
                    // mirrors the Go 25 ms sigRecorded grace).
                    let grace = std::time::Instant::now() + std::time::Duration::from_millis(25);
                    loop {
                        let termination = self.control.lock().unwrap().termination_signal;
                        if let Some(signal) = termination {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                format!("terminated by signal {signal}"),
                            ));
                        }
                        if std::time::Instant::now() >= grace {
                            return shutdown_result;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                Ok(SessionEvent::Line(Ok(Some(line)))) => {
                    if let Err(err) = handle_frame(&mut self, line, &reply_tx) {
                        return self.fatal(err);
                    }
                }
            }
        }
    }

    /// Cancel one request id during the frame scan.
    ///
    /// The notification params must match the strict CANCEL schema
    /// (exactly one member `request_id`, string or integral number)
    /// before anything is cancelled; an invalid notification is
    /// ignored and produces no response. Only ids that were admitted
    /// before this element (pending ids from earlier frames, plus
    /// earlier siblings of the same frame, which the scan marked
    /// pending as it admitted them) and have not reached their
    /// terminal state can be cancelled: unknown, already terminal, and
    /// not-yet-admitted ids are ignored, so cancelling an id never
    /// poisons a later request that reuses it. An id in the
    /// currently executing request set also cancels the unit's
    /// cancellation token. The control plane is locked independently
    /// of session resources, so this applies even while a handler is
    /// running.
    fn apply_cancel(&mut self, request: &Request) {
        if !schema::valid_cancel_params(&request.params) {
            return;
        }
        let cancel_id = match request.params.get("request_id") {
            Some(Value::String(s)) => Some(format!("s:{s}")),
            Some(n @ Value::Number(_)) => schema::number_cancel_key(n),
            _ => None,
        };
        let Some(cancel_id) = cancel_id else { return };
        let mut control = self.control.lock().unwrap();
        if !control.pending.contains(&cancel_id) {
            return;
        }
        control.cancelled.insert(cancel_id.clone());
        if control.active_keys.contains(&cancel_id) {
            control.token.cancel();
        }
    }

    /// Shared EOF/fatal cleanup: mark the session shutting down,
    /// cancel the current token (the active unit's token once the
    /// worker installed it), and close the work channel so the worker
    /// exits after draining queued units.
    fn begin_shutdown(&mut self) {
        {
            let mut control = self.control.lock().unwrap();
            control.shutting_down = true;
            control.token.cancel();
        }
        self.work_tx.take();
    }

    /// Close all connection resources held at shutdown: drop cursor
    /// checkpoints and close every registered live reader in
    /// deterministic handle order (see `ConnectionState::close_all`).
    ///
    /// Must run only after the worker joined, so no thread is left
    /// holding the state mutex while readers are closed. Returns the
    /// first close failure; an incomplete live-reader close is a
    /// transport-shutdown failure, never silently converted to Ok.
    fn close_registered_resources(&mut self) -> Option<io::Error> {
        let failures = {
            let mut state = self.state.lock().unwrap();
            state.resources.close_all()
        };
        if failures.is_empty() {
            return None;
        }
        let mut message = String::from("transport shutdown failed to close a live reader");
        for (handle, error) in failures {
            message.push_str(&format!("; {handle}: {error}"));
        }
        Some(io::Error::new(io::ErrorKind::Other, message))
    }

    /// EOF shutdown: stop acceptance, cancel queued units, request
    /// cancellation of the active unit, wait for its factual terminal
    /// outcome within the bounded final drain, and close every
    /// connection resource.
    ///
    /// Exits zero unless the transport itself failed: a worker write
    /// failure observed while draining queued units (broken stdout)
    /// or an incomplete live-reader close is a fatal transport
    /// failure (non-zero exit).
    fn shutdown(&mut self) -> io::Result<()> {
        self.begin_shutdown();
        let mut worker_failed = None;
        if let Some(worker) = self.worker.take() {
            match join_worker_bounded(worker, FINAL_DRAIN_GRACE) {
                FinalDrain::Joined => {
                    worker_failed = self
                        .control
                        .lock()
                        .unwrap()
                        .fatal_error
                        .take()
                        .map(|(kind, message)| io::Error::new(kind, message));
                }
                FinalDrain::Deadline => {
                    // The worker is wedged leaving the final drain
                    // (for example writing to an undrained full stdout
                    // pipe, or blocked on a full stderr diagnostic
                    // after a broken stdout): abandon it - the process
                    // exits when rpc::run returns. A wedged write to
                    // an intact full pipe is not a transport failure,
                    // so EOF still exits zero in that case; but when
                    // the worker recorded a real transport failure
                    // (broken stdout) before wedging, that error must
                    // be reported - it was previously dropped here,
                    // making the graceful-fatal exit flaky when the
                    // drain deadline expired first (wave-19.19 tester
                    // finding).
                    worker_failed = self
                        .control
                        .lock()
                        .unwrap()
                        .fatal_error
                        .take()
                        .map(|(kind, message)| io::Error::new(kind, message));
                }
            }
        }
        let close_failed = self.close_registered_resources();
        match (worker_failed, close_failed) {
            (Some(first), Some(second)) => {
                Err(io::Error::new(first.kind(), format!("{first}; {second}")))
            }
            (Some(err), None) | (None, Some(err)) => Err(err),
            (None, None) => Ok(()),
        }
    }

    /// Fatal transport failure: same cancellation and handle cleanup
    /// as EOF (including closing connection resources), then report
    /// the failure (non-zero exit). The final drain is bounded like
    /// EOF: a worker wedged on an undrained stdout pipe is abandoned
    /// and the failure is reported anyway.
    fn fatal(&mut self, err: io::Error) -> io::Result<()> {
        self.begin_shutdown();
        if let Some(worker) = self.worker.take() {
            if let FinalDrain::Deadline = join_worker_bounded(worker, FINAL_DRAIN_GRACE) {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "{err}; worker did not finish the final drain within the \
                         bounded grace (stdout is not being read)"
                    ),
                ));
            }
        }
        let close_failed = self.close_registered_resources();
        match close_failed {
            Some(close) => Err(io::Error::new(err.kind(), format!("{err}; {close}"))),
            None => Err(err),
        }
    }
}

/// Forward every physical input frame from the reader to the main loop.
///
/// Returns after EOF or the frame-over-ceiling failure. On a fatal
/// transport failure it stays blocked on the input; the main loop
/// deliberately never joins this thread and the process exits when
/// the main function returns.
fn reader_loop<R: BufRead>(mut reader: LineReader<R>, events: SyncSender<SessionEvent>) {
    loop {
        match reader.read_line() {
            Ok(Some(line)) => {
                if events.send(SessionEvent::Line(Ok(Some(line)))).is_err() {
                    return;
                }
            }
            Ok(None) => {
                let _ = events.send(SessionEvent::Line(Ok(None)));
                return;
            }
            Err(err) => {
                let _ = events.send(SessionEvent::Line(Err(err)));
                return;
            }
        }
    }
}

fn worker_loop<W: Write + Send + 'static>(
    state: Arc<Mutex<SessionState>>,
    control: Arc<Mutex<SessionControl>>,
    writer: Arc<Mutex<FrameWriter<W>>>,
    in_flight: Arc<AtomicUsize>,
    rx: Receiver<WorkUnit>,
    events: SyncSender<SessionEvent>,
) {
    while let Ok(unit) = rx.recv() {
        let keys: HashSet<String> = unit
            .entries
            .iter()
            .filter(|entry| matches!(entry, WorkEntry::Execute(_)))
            .filter_map(|entry| request_key(entry.request()))
            .collect();
        let mut responses: Vec<Value> = Vec::with_capacity(unit.entries.len());
        for entry in &unit.entries {
            // A member frees its queue slot when it starts executing;
            // earlier members of the same unit stay counted until
            // then. Cancelled executes were admitted and still free
            // their slot; busy and unanswerable entries never
            // occupied one.
            if matches!(entry, WorkEntry::Execute(_)) {
                in_flight.fetch_sub(1, Ordering::Relaxed);
            }
            // Per-member cancellation state (spec: per-request
            // cancellation): only the member about to run installs a
            // fresh token and owns the active-keys set, so cancelling
            // a queued sibling never cancels unrelated active work.
            // Busy/unanswerable members run no handler and expose no
            // active key. Token/flag update happens in one control
            // lock scope: if shutdown lands between a check and a
            // fresh token install, the fresh token would escape
            // cancellation. A member admitted before EOF installs its
            // own token (shutdown then cancels it: active, factual).
            // A member still queued when EOF lands keeps the
            // already-cancelled token installed by begin_shutdown:
            // quick work answers normally, SDK long work aborts
            // factually, and no admitted unit is skipped. The channel
            // close (work_tx dropped by shutdown) ends the loop.
            {
                let mut c = control.lock().unwrap();
                if matches!(entry, WorkEntry::Execute(_)) && !c.shutting_down {
                    c.token = Arc::new(CancellationToken::new());
                }
                c.active_keys = match entry {
                    WorkEntry::Execute(request) => request_key(request).into_iter().collect(),
                    WorkEntry::Busy(_) | WorkEntry::Unanswerable(_) => HashSet::default(),
                };
            }
            if let Some(response) = entry_response(&state, &control, entry) {
                responses.push(response);
            }
            {
                let mut c = control.lock().unwrap();
                c.active_keys.clear();
            }
        }
        {
            // Terminal state: the unit's request ids are no longer
            // cancellation targets, so a later request reusing an id
            // starts with a clean slate.
            let mut c = control.lock().unwrap();
            for key in &keys {
                c.cancelled.remove(key);
                c.pending.remove(key);
            }
            c.active_keys.clear();
        }
        if responses.is_empty() {
            continue;
        }
        let payload = if unit.batch {
            Value::Array(responses)
        } else {
            responses.pop().unwrap()
        };
        // Every member is bounded by the response-object ceiling and a
        // batch has at most 16 members, so the array cannot exceed the
        // frame ceiling (iprange-jsonrpc-v1.md, Framing).
        let text = schema::encode_response_frame(&payload).expect("response frame within ceiling");
        let write_result = {
            let mut w = writer.lock().unwrap();
            w.write_line(&text)
        };
        if let Err(err) = write_result {
            // Broken stdout is a fatal transport failure: record it
            // (the writer lock was already released above), report it
            // to the main loop, and stop executing.  The report must
            // never block past shutdown: the main loop stops draining
            // the bounded event channel when it begins shutdown and
            // then joins this worker, so a send blocked on a full
            // channel would deadlock the join (the worker waits for a
            // drained slot, the main loop waits for the worker).
            // try_send retries with the shutdown flag checked each
            // round: lossless before shutdown, abortable after it,
            // while the recorded fatal_error still drives the
            // non-zero exit.
            control.lock().unwrap().fatal_error = Some((err.kind(), err.to_string()));
            let mut fatal_err = io::Error::new(err.kind(), err.to_string());
            // Bounded retry with yield: lossless before shutdown,
            // abortable after it, and never a no-yield busy-spin.  If
            // shutdown cannot begin because the events channel stays
            // full (transport wedged), the deadline force-exits so a
            // fatal transport failure is never silently ignored.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            loop {
                if control.lock().unwrap().shutting_down {
                    break;
                }
                match events.try_send(SessionEvent::Fatal(fatal_err)) {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TrySendError::Full(returned)) => match returned {
                        SessionEvent::Fatal(returned_err) => fatal_err = returned_err,
                        _ => break, // only Fatal is ever sent here; defensive
                    },
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                }
                std::thread::yield_now();
                if std::time::Instant::now() >= deadline {
                    // Best-effort diagnostic: a full stderr pipe must
                    // never block the forced exit (external review
                    // finding); the detached write gets a bounded
                    // grace before process::exit runs regardless.
                    // The diagnostic is best-effort: a failed
                    // thread creation must not defeat the forced exit
                    // (reviewer finding), so the spawn result is
                    // ignored and process::exit runs regardless.
                    let _ = std::thread::Builder::new()
                        .name("iprange-wedge-diag".into())
                        .spawn(|| {
                            eprintln!("iprange: fatal transport failure: events channel wedged, forcing exit");
                        });
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    std::process::exit(1);
                }
            }
            return;
        }
    }
}

/// Bounded response write for replies the session loop emits itself:
/// transport errors, busy/unanswerable rejections, all-rejected
/// batches, and the frame-over-limit reply.
///
/// A wedged author owns the writer mutex while blocked in write(2)
/// on a full undrained stdout pipe (the client closed stdin and
/// stopped reading). A synchronous reply write by the session loop
/// would then sit ahead of shutdown(), so neither the bounded final
/// drain nor the shutdown grace could ever arm and the process would
/// leak until a signal killed it (session P2, wave-19.18 integration
/// review). Every such reply is therefore written by the one
/// dedicated reply-writer thread spawned by [`Session::run`] (never
/// by the session loop), and this helper hands the frame to that
/// thread and waits at most [`FINAL_DRAIN_GRACE`] for its result.
///
/// A free writer lock does not make an inline write safe: the client
/// can stop reading right after a worker response completed, leaving
/// the pipe full with the lock released, and a synchronous write
/// would then block the session loop forever ahead of shutdown
/// (wave-19.19 integration review). Only error-path replies use this
/// helper, never normal worker responses.
fn write_response_bounded(reply_tx: &SyncSender<ReplyWrite>, text: &str) -> io::Result<()> {
    // Hand the reply to the dedicated writer, bounded by the grace:
    // a wedged writer stalls on the current or the single buffered
    // reply, so a full channel means the reply is undeliverable
    // within the bound and the wait must not grow without limit.
    let text = text.to_string();
    let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel::<io::Result<()>>(1);
    let deadline = std::time::Instant::now() + FINAL_DRAIN_GRACE;
    loop {
        match reply_tx.try_send((text.clone(), ack_tx.clone())) {
            Ok(()) => break,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                if std::time::Instant::now() >= deadline {
                    return Err(response_undeliverable());
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                // The reply writer is gone; the reply is
                // undeliverable and the session loop must not block.
                return Err(response_undeliverable());
            }
        }
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    match ack_rx.recv_timeout(remaining) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(response_undeliverable()),
    }
}

/// The session-loop reply could not be delivered within the bounded
/// grace: the client closed stdin and is not reading, so the writer
/// is wedged on a full undrained stdout pipe. `TimedOut` doubles as
/// the undeliverable marker: the frame-over-limit caller reports the
/// framing failure itself, every other caller treats it as a fatal
/// transport failure.
fn response_undeliverable() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "response undeliverable within bounded grace: stdout not read",
    )
}

/// Decode one input frame, apply cancellation, admit requests, and
/// queue or directly answer the resulting work unit. Immediate
/// dispatcher replies go through [`write_response_bounded`] on the
/// dedicated reply-writer channel.
fn handle_frame(
    session: &mut Session,
    line: Vec<u8>,
    reply_tx: &SyncSender<ReplyWrite>,
) -> io::Result<()> {
    let requests = match schema::decode_frame(&line) {
        Ok(requests) => requests,
        Err(err) => {
            // The same bounded serialization as handler responses:
            // the complete object must fit the 65,000-byte ceiling
            // before the frame encoder runs, and request-derived
            // diagnostic text (member names, parse spans) is
            // truncated with an explicit marker instead of being
            // echoed at full size (milestone finding: a 70,000-byte
            // unknown member name used to produce a 70,091-byte
            // error object).
            let payload = bounded_schema_response(None, err);
            let text = schema::encode_response_frame(&payload)
                .expect("bounded schema error within frame limit");
            write_response_bounded(reply_tx, &text)?;
            return Ok(());
        }
    };
    // The scan admits one element at a time in array order: a cancel
    // element is applied immediately against ids admitted so far (an
    // active/queued request from an earlier frame or an earlier
    // sibling of this frame), and every ordinary element is marked
    // pending the moment it is admitted, so a later cancel element in
    // the same array can target it. Elements later in the array are
    // not yet admitted when a cancel is scanned, so they are not
    // cancellation targets (spec: only elements already queued).
    let mut entries = Vec::with_capacity(requests.len());
    let mut batch = false;
    for request in requests {
        if request.method == schema::CANCEL_METHOD {
            session.apply_cancel(&request);
            continue;
        }
        batch |= request.batch_index.is_some();
        let entry = admit_one(request, &session.in_flight);
        if matches!(entry, WorkEntry::Execute(_)) {
            mark_pending(&session.control, &entry);
        }
        entries.push(entry);
    }
    if entries.is_empty() {
        return Ok(());
    }
    if batch {
        // Every element answers inside one array in the frame's
        // order, including busy rejections. A batch with no admitted
        // Execute element (every element busy or unanswerable)
        // answers immediately as one array and never occupies queue
        // capacity; only batches with at least one admitted element
        // are queued.
        if !entries
            .iter()
            .any(|entry| matches!(entry, WorkEntry::Execute(_)))
        {
            let responses: Vec<Value> = entries
                .iter()
                .filter_map(|entry| entry_response(&session.state, &session.control, entry))
                .collect();
            let payload = Value::Array(responses);
            let text = schema::encode_response_frame(&payload)
                .expect("bounded batch response within ceiling");
            write_response_bounded(reply_tx, &text)?;
            return Ok(());
        }
        session
            .work_tx
            .as_ref()
            .unwrap()
            .send(WorkUnit { entries, batch })
            .map_err(worker_gone)?;
    } else {
        // A single request keeps the standalone frame; a busy
        // rejection or an unanswerable id is answered immediately
        // and never occupies queue capacity.
        match entries.first() {
            Some(WorkEntry::Busy(request)) => {
                let payload = bounded_response(busy_response(request), request);
                let text = schema::encode_response_frame(&payload)
                    .expect("bounded response within frame limit");
                write_response_bounded(reply_tx, &text)?;
            }
            Some(WorkEntry::Unanswerable(_)) => {
                let text = schema::encode_response_frame(&unanswerable_response())
                    .expect("constant transport error within limits");
                write_response_bounded(reply_tx, &text)?;
            }
            _ => {
                session
                    .work_tx
                    .as_ref()
                    .unwrap()
                    .send(WorkUnit { entries, batch })
                    .map_err(worker_gone)?;
            }
        }
    }
    Ok(())
}

/// Record one admitted Execute key as a valid cancellation target.
///
/// Called during the frame scan, immediately after admission, so a
/// cancel element later in the same array can target the element.
fn mark_pending(control: &Arc<Mutex<SessionControl>>, entry: &WorkEntry) {
    if !matches!(entry, WorkEntry::Execute(_)) {
        return;
    }
    let mut c = control.lock().unwrap();
    if let Some(key) = request_key(entry.request()) {
        c.pending.insert(key);
    }
}

/// The worker thread ended (fatal write failure already reported);
/// the transport cannot continue.
fn worker_gone(_: std::sync::mpsc::SendError<WorkUnit>) -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "jsonrpc worker terminated")
}

/// Admit ordinary frame elements against the queue bound.
///
/// An element whose id alone cannot be echoed within the
/// response-object ceiling becomes `Unanswerable` and never occupies
/// queue capacity. Rejected elements stay in position as `Busy`
/// entries and also never occupy queue capacity.
fn admit_one(request: Request, in_flight: &AtomicUsize) -> WorkEntry {
    if preflight_unanswerable_id(&request) {
        WorkEntry::Unanswerable(request)
    } else if in_flight.load(Ordering::Relaxed) >= QUEUED_LIMIT {
        WorkEntry::Busy(request)
    } else {
        in_flight.fetch_add(1, Ordering::Relaxed);
        WorkEntry::Execute(request)
    }
}

#[cfg(test)]
fn admit_frame(requests: Vec<Request>, in_flight: &AtomicUsize) -> Vec<WorkEntry> {
    requests
        .into_iter()
        .map(|request| admit_one(request, in_flight))
        .collect()
}

/// Build a reply-writer channel whose consumer writes through the
/// given FrameWriter, mirroring the dedicated reply-writer thread of
/// `Session::run`. Test-only: lets every `handle_frame` driver
/// deliver dispatcher replies synchronously into the captured
/// writer.
#[cfg(test)]
fn test_reply_sink<W: Write + Send + 'static>(
    writer: &Arc<Mutex<FrameWriter<W>>>,
) -> SyncSender<ReplyWrite> {
    let writer_handle = Arc::clone(writer);
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<ReplyWrite>(1);
    std::thread::Builder::new()
        .name("test-reply-writer".into())
        .spawn(move || {
            while let Ok((text, ack_tx)) = reply_rx.recv() {
                let result = {
                    let mut w = writer_handle.lock().unwrap();
                    w.write_line(&text)
                };
                let _ = ack_tx.send(result);
            }
        })
        .expect("spawn test reply writer");
    reply_tx
}

fn busy_response(request: &Request) -> Value {
    schema::error_response(
        request.id.as_ref().expect("ordinary requests carry ids"),
        schema::TRANSPORT_SERVER_BUSY,
        "server_busy",
        None,
    )
}

/// The -32001 id:null transport response for an element whose id
/// alone cannot be echoed within the response-object ceiling. Constant
/// payload shared by the immediate single-request path and in-position
/// batch elements.
fn unanswerable_response() -> Value {
    bounded_schema_response(
        None,
        SchemaError {
            code: schema::TRANSPORT_FRAME_TOO_LARGE,
            message: "request id cannot be echoed within the response object limit".into(),
        },
    )
}

/// Build one frame-ordered response object, or `None` for a request
/// cancelled before execution (it is omitted from a batch array).
fn entry_response(
    state: &Arc<Mutex<SessionState>>,
    control: &Arc<Mutex<SessionControl>>,
    entry: &WorkEntry,
) -> Option<Value> {
    match entry {
        WorkEntry::Execute(request) => {
            let cancelled = {
                let c = control.lock().unwrap();
                request_key(request)
                    .map(|k| c.cancelled.contains(&k))
                    .unwrap_or(false)
            };
            if cancelled {
                return None;
            }
            Some(bounded_response(execute(state, request), request))
        }
        WorkEntry::Busy(request) => Some(bounded_response(busy_response(request), request)),
        WorkEntry::Unanswerable(_) => Some(unanswerable_response()),
    }
}

/// Enforce the 65,000-byte ceiling on the COMPLETE response object
/// (envelope, id, and payload) before any frame is written.
///
/// A success that cannot fit is replaced by the documented
/// `output_limit` product error. An oversized product error keeps its
/// stable `data.code` and `data.outcome` and drops only its free-form
/// details. When the request id alone makes every faithful response
/// oversized, the id cannot be echoed; JSON-RPC 2.0's convention for
/// an unusable id is one `id: null` invalid-request error, which is
/// the only remaining response that always satisfies the ceiling.
/// Preflight: a request id that alone makes even the smallest faithful
/// response (an error of the documented shape) exceed RESPONSE_OBJECT_LIMIT
/// can never be answered. Admission answers it -32001 with id null:
/// as the standalone response for a single request, or in position
/// inside a batch response array. An unanswerable id is an ordinary
/// (if unusable) request, not an oversized input frame, so the
/// service keeps serving after it.
fn preflight_unanswerable_id(request: &Request) -> bool {
    let id = request.id.as_ref().expect("ordinary requests carry ids");
    let probe = schema::error_response(
        id,
        schema::PRODUCT_ERROR,
        "response object exceeds the 65000-byte limit",
        Some(serde_json::json!({
            "code": "output_limit",
            "outcome": "read_only_failure",
        })),
    );
    schema::encode_response_object(&probe).is_err()
}

/// Enforce the 65,000-byte object ceiling on parse/schema/admission
/// error responses, with the same guarantee `bounded_response` gives
/// handler responses, before the frame encoder runs.
///
/// A faithful response is kept when it fits. An oversized response is
/// shrunk by capping request-derived diagnostic text (the message)
/// with an explicit marker, so the transport error keeps its identity
/// (-32600/-32700/...) instead of being dropped or masked as a
/// product error. Only when the id alone cannot be echoed does the
/// response fall back to the constant -32001 id:null shape, the only
/// response that always satisfies the ceiling (giant-id preflight
/// contract, iprange-jsonrpc-v1.md).
fn bounded_schema_response(id: Option<RequestId>, err: SchemaError) -> Value {
    let faithful = SchemaError::response(
        id.clone(),
        SchemaError {
            code: err.code,
            message: err.message.clone(),
        },
    );
    if schema::encode_response_object(&faithful).is_ok() {
        return faithful;
    }
    // The message embeds request-derived text. Cap it so the
    // serialized object provably fits: worst-case JSON escaping
    // inflates a raw byte 6x (a control character serializes as
    // `\u001f`) and the explicit marker is ASCII, so it serializes
    // 1:1. The envelope overhead is measured on the empty message,
    // which always fits when the id itself fits.
    const MARKER: &str = " [message truncated]";
    let envelope = SchemaError::response(
        id.clone(),
        SchemaError {
            code: err.code,
            message: String::new(),
        },
    );
    if let Ok(envelope_text) = schema::encode_response_object(&envelope) {
        let raw_budget = (super::framing::RESPONSE_OBJECT_LIMIT
            .saturating_sub(envelope_text.len())
            .saturating_sub(MARKER.len()))
            / 6;
        if raw_budget > 0 {
            // Largest char-boundary prefix within the raw budget.
            let mut cut = 0usize;
            let mut used = 0usize;
            for (index, character) in err.message.char_indices() {
                let char_bytes = character.len_utf8();
                if used + char_bytes > raw_budget {
                    break;
                }
                used += char_bytes;
                cut = index + char_bytes;
            }
            let mut message = String::with_capacity(cut + MARKER.len());
            message.push_str(&err.message[..cut]);
            message.push_str(MARKER);
            let trimmed = SchemaError::response(
                id,
                SchemaError {
                    code: err.code,
                    message,
                },
            );
            debug_assert!(
                schema::encode_response_object(&trimmed).is_ok(),
                "truncated message must fit the object ceiling"
            );
            return trimmed;
        }
    }
    // The id alone cannot be echoed: the only response that always
    // satisfies the ceiling.
    SchemaError::response(
        None,
        SchemaError {
            code: schema::TRANSPORT_FRAME_TOO_LARGE,
            message: "response object exceeds the 65000-byte limit; request id cannot be echoed"
                .into(),
        },
    )
}

/// Cap a request-embedded diagnostic message so a product error
/// keeps its code/outcome identity even when the text is huge: the
/// decode-level bound (``bounded_schema_response``) uses its own
/// budget-capped marker, and the admission-level bound here shares
/// the same 4 KiB diagnostic cap the Go engine uses, so an oversized
/// "unknown member" text answers -32602 with the marker instead of
/// being masked as an output_limit product error.
const MAX_PRODUCT_DIAGNOSTIC_BYTES: usize = 4096;

fn capped_product_message(message: &str) -> String {
    const MARKER: &str = " [message truncated]";
    if message.len() <= MAX_PRODUCT_DIAGNOSTIC_BYTES {
        return message.to_owned();
    }
    let mut cut = 0usize;
    let mut used = 0usize;
    for (index, character) in message.char_indices() {
        let char_bytes = character.len_utf8();
        if used + char_bytes > MAX_PRODUCT_DIAGNOSTIC_BYTES {
            break;
        }
        used += char_bytes;
        cut = index + char_bytes;
    }
    let mut bounded = String::with_capacity(cut + MARKER.len());
    bounded.push_str(&message[..cut]);
    bounded.push_str(MARKER);
    bounded
}

fn bounded_response(response: Value, request: &Request) -> Value {
    if schema::encode_response_object(&response).is_ok() {
        return response;
    }
    if response.get("error").is_some() {
        let mut trimmed = response.clone();
        if let Some(data) = response["error"].get("data").cloned() {
            let mut reduced = serde_json::Map::new();
            if let Some(code) = data.get("code") {
                reduced.insert("code".into(), code.clone());
            }
            if let Some(outcome) = data.get("outcome") {
                reduced.insert("outcome".into(), outcome.clone());
            }
            trimmed["error"]["data"] = Value::Object(reduced);
        }
        // Cap a request-derived diagnostic message so the error keeps
        // its identity (data.code/data.outcome when present, or the
        // standard validation code with no data) instead of being
        // masked as an output_limit replacement.
        if let Some(message) = trimmed["error"].get_mut("message") {
            if let Some(text) = message.as_str() {
                *message = Value::String(capped_product_message(text));
            }
        }
        if schema::encode_response_object(&trimmed).is_ok() {
            return trimmed;
        }
    }
    let replacement = schema::error_response(
        request.id.as_ref().expect("ordinary requests carry ids"),
        schema::PRODUCT_ERROR,
        "response object exceeds the 65000-byte limit",
        Some(serde_json::json!({
            "code": "output_limit",
            "outcome": "read_only_failure",
        })),
    );
    if schema::encode_response_object(&replacement).is_ok() {
        return replacement;
    }
    SchemaError::response(
        None,
        SchemaError {
            code: super::schema::TRANSPORT_FRAME_TOO_LARGE,
            message: "response object exceeds the 65000-byte limit; request id cannot be echoed"
                .into(),
        },
    )
}

fn execute(state: &Arc<Mutex<SessionState>>, request: &Request) -> Value {
    let Some((validator, handler)) = resolve(&request.method) else {
        return schema::error_response(
            request.id.as_ref().unwrap(),
            schema::STD_METHOD_NOT_FOUND,
            &format!("unknown method {}", request.method),
            None,
        );
    };
    if let Err(message) = validator(&request.params) {
        return schema::error_response(
            request.id.as_ref().unwrap(),
            schema::STD_INVALID_PARAMS,
            &message,
            None,
        );
    }
    let mut st = state.lock().unwrap();
    st.active_request_id = request.id.clone();
    let handled = handler(&mut st, request.params.clone());
    st.active_request_id = None;
    match handled {
        Ok(result) => schema::success_response(request.id.as_ref().unwrap(), result),
        Err(HandlerError {
            code,
            outcome,
            message,
            details,
        }) => {
            let data = match details {
                Some(details) => {
                    serde_json::json!({"code": code, "outcome": outcome, "details": details})
                }
                None => serde_json::json!({"code": code, "outcome": outcome}),
            };
            schema::error_response(
                request.id.as_ref().unwrap(),
                schema::PRODUCT_ERROR,
                &message,
                Some(data),
            )
        }
    }
}

/// Termination-signal handling (Unix): SIGINT/SIGTERM are blocked in
/// this thread before the transport threads spawn (threads inherit
/// the mask); a watcher thread reports their delivery as a fatal
/// transport failure so the process exits non-zero after the same
/// cancellation/cleanup path as broken stdout.
///
/// The watcher records the consumed signal in the session control
/// plane before attempting delivery, so a signal that raced EOF still
/// produces a non-zero exit (the EOF path checks the flag), and never
/// ignores a signal: a process-lifetime bound force-exits non-zero
/// 1 s after the signal is consumed, whether or not the fatal event
/// delivery succeeded (a delivered event can sit unprocessed in a
/// partially-filled channel while the main loop is wedged).
#[cfg(unix)]
mod signals {
    use super::{SessionControl, SessionEvent};
    use std::io::{self, ErrorKind};
    use std::sync::mpsc::SyncSender;
    use std::sync::{Arc, Mutex};

    /// Block SIGINT/SIGTERM and spawn the watcher. The watcher never
    /// exits; the process terminates when the main function returns.
    pub fn watch(events: SyncSender<SessionEvent>, control: Arc<Mutex<SessionControl>>) {
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::sigaddset(&mut set, libc::SIGTERM);
            // Blocking in the main thread before the transport threads
            // spawn makes every thread inherit the mask.
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
        let watcher_events = events.clone();
        let watcher = std::thread::Builder::new()
            .name("iprange-signals".into())
            .spawn(move || loop {
                let mut signal: libc::c_int = 0;
                // sigwait atomically consumes the pending signal; the
                // mask keeps it undeliverable to other threads.
                if unsafe { libc::sigwait(&set, &mut signal) } == 0 {
                    let err = io::Error::new(
                        ErrorKind::Interrupted,
                        format!("terminated by signal {signal}"),
                    );
                    {
                        let mut control = control.lock().unwrap();
                        control.termination_signal = Some(signal);
                        if control.fatal_error.is_none() {
                            control.fatal_error = Some((err.kind(), err.to_string()));
                        }
                    }
                    // Graceful delivery first (bounded retry with
                    // explicit yields); then a process-LIFETIME bound:
                    // exit non-zero whether or not delivery succeeded.
                    // A delivered Fatal event can sit unprocessed in a
                    // partially-filled events channel while the main
                    // loop is wedged (blocked on the full work queue
                    // or joining a worker blocked on a full stdout
                    // pipe), so the force-exit must not depend on the
                    // delivery blocking (second role-round finding).
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(1000);
                    let mut pending = err;
                    loop {
                        match watcher_events.try_send(SessionEvent::Fatal(pending)) {
                            Ok(()) => break,
                            Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                                if let SessionEvent::Fatal(returned_err) = returned {
                                    pending = returned_err;
                                } else {
                                    break; // only Fatal is ever sent here; defensive
                                }
                            }
                            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                        }
                        std::thread::yield_now();
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                    }
                    // Cooperative shutdown normally exits the process
                    // long before this; the sleep is the hard bound for
                    // uncooperative states and cannot be disarmed by a
                    // successful delivery.
                    std::thread::sleep(
                        deadline.saturating_duration_since(std::time::Instant::now()),
                    );
                    // The diagnostic write is best-effort: a full
                    // stderr pipe must never block the forced exit
                    // (external review finding).  A detached thread
                    // emits it and process::exit runs after a bounded
                    // grace even if the write is still blocked; the
                    // message may be cut off when stderr is writable
                    // but slower, which is accepted.
                    // Best-effort diagnostic: a failed thread
                    // creation must not defeat the forced exit
                    // (reviewer finding), so the spawn result is
                    // ignored and process::exit runs regardless.
                    let _ = std::thread::Builder::new()
                        .name("iprange-signal-diag".into())
                        .spawn(move || {
                            eprintln!("iprange: terminated by signal {signal}: forcing exit");
                        });
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    std::process::exit(1);
                } else {
                    // sigwait cannot fail for a valid blocked set on
                    // the process's own signal mask; avoid a spin on
                    // the impossible error path.
                    std::thread::yield_now();
                }
            });
        // A failed spawn must not silently disable signal handling.
        if let Err(error) = watcher {
            let _ = events.send(SessionEvent::Fatal(io::Error::new(
                ErrorKind::Other,
                format!("signal watcher spawn failed: {error}"),
            )));
        }
    }
}

/// No termination-signal watcher on non-Unix platforms.
#[cfg(not(unix))]
mod signals {
    use super::SessionEvent;
    use std::sync::{mpsc::SyncSender, Arc, Mutex};

    /// No-op: termination handling is Unix-only.
    pub fn watch(_events: SyncSender<SessionEvent>, _control: Arc<Mutex<super::SessionControl>>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(id: &str, index: Option<usize>) -> Request {
        Request {
            id: Some(RequestId::String(id.to_owned())),
            method: "iprange.v1.system.describe".to_owned(),
            params: json!({}),
            batch_index: index,
        }
    }

    fn cancel_request(id: &str) -> Request {
        Request {
            id: None,
            method: schema::CANCEL_METHOD.into(),
            params: json!({"request_id": id}),
            batch_index: None,
        }
    }

    fn unit(entries: Vec<WorkEntry>, batch: bool) -> WorkUnit {
        WorkUnit { entries, batch }
    }

    fn ids(payload: &Value) -> Vec<String> {
        payload
            .as_array()
            .unwrap()
            .iter()
            .map(|response| response["id"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// Writer that appends to a shared buffer (thread-safe capture).
    #[derive(Clone)]
    struct SharedVec(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedVec {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Writer whose every write fails like stdout on a broken pipe.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Reader that yields one frame and then blocks forever,
    /// simulating a client that keeps stdin open without sending more.
    struct StdinOpenReader {
        remaining: &'static [u8],
    }

    impl std::io::Read for StdinOpenReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.remaining.is_empty() {
                std::thread::park();
                return Ok(0);
            }
            let n = self.remaining.len().min(buf.len());
            buf[..n].copy_from_slice(&self.remaining[..n]);
            Ok(n)
        }
    }

    impl std::io::BufRead for StdinOpenReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.remaining.is_empty() {
                std::thread::park();
            }
            Ok(self.remaining)
        }
        fn consume(&mut self, amt: usize) {
            self.remaining = &self.remaining[amt..];
        }
    }

    /// Reader that delivers its input and then reports EOF on the next
    /// fill_buf, without waiting for worker output: the plain
    /// request-then-close transport pattern.
    struct PlainEofReader {
        remaining: &'static [u8],
    }

    impl std::io::Read for PlainEofReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for PlainEofReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.remaining.is_empty() {
                return Ok(&[]);
            }
            Ok(self.remaining)
        }
        fn consume(&mut self, amt: usize) {
            self.remaining = &self.remaining[amt..];
        }
    }

    /// Reader that delivers its input and then fails like stdin on a
    /// broken pipe instead of reporting EOF: a real io error must
    /// never masquerade as a clean end of input.
    struct ErrorAfterFrameReader {
        remaining: &'static [u8],
    }

    impl std::io::Read for ErrorAfterFrameReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for ErrorAfterFrameReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.remaining.is_empty() {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin broken"));
            }
            Ok(self.remaining)
        }
        fn consume(&mut self, amt: usize) {
            self.remaining = &self.remaining[amt..];
        }
    }

    /// Reader that delivers its bytes, then waits until the worker's
    /// response appears on the shared output before reporting EOF.
    /// Makes the EOF shutdown deterministic: the unit is complete
    /// before shutdown starts, so the worker is between units when
    /// EOF lands and the response is always written.
    struct ResponseAwareReader {
        input: Vec<u8>,
        delivered: bool,
        output: Arc<Mutex<Vec<u8>>>,
        marker: &'static [u8],
    }

    impl std::io::Read for ResponseAwareReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            // LineReader only uses fill_buf/consume; implement Read for
            // the BufRead supertrait as a passthrough.
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for ResponseAwareReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if !self.delivered {
                self.delivered = true;
                return Ok(&self.input);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let seen = {
                    let output = self.output.lock().unwrap();
                    output
                        .windows(self.marker.len())
                        .any(|window| window == self.marker)
                };
                if seen {
                    return Ok(&[]);
                }
                if std::time::Instant::now() > deadline {
                    panic!("test reader: worker response never appeared");
                }
                std::thread::yield_now();
            }
        }
        fn consume(&mut self, amt: usize) {
            self.input.drain(..amt);
        }
    }

    /// Reader that delivers one input line per fill_buf call (a batch
    /// frame, then a follow-up frame), then waits until `marker`
    /// appears in the worker output before reporting EOF. Delivering
    /// one line at a time lets the next read_line observe the
    /// following frame (ResponseAwareReader returns the whole buffer
    /// exactly once, so it cannot carry a second frame).
    struct FrameSequenceReader {
        input: Vec<u8>,
        offset: usize,
        waiting: bool,
        output: Arc<Mutex<Vec<u8>>>,
        marker: &'static [u8],
    }

    impl std::io::Read for FrameSequenceReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for FrameSequenceReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if !self.waiting {
                if self.offset == 0 {
                    // Deliver only the first line; the next read_line
                    // observes the following frame on a later fill_buf.
                    let nl = self.input.iter().position(|&b| b == b'\n').unwrap();
                    return Ok(&self.input[..nl + 1]);
                }
                if self.offset < self.input.len() {
                    return Ok(&self.input[self.offset..]);
                }
                self.waiting = true;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let seen = {
                    let output = self.output.lock().unwrap();
                    output
                        .windows(self.marker.len())
                        .any(|window| window == self.marker)
                };
                if seen {
                    return Ok(&[]);
                }
                if std::time::Instant::now() > deadline {
                    panic!("test reader: worker response never appeared");
                }
                std::thread::yield_now();
            }
        }
        fn consume(&mut self, amt: usize) {
            self.offset = (self.offset + amt).min(self.input.len());
        }
    }

    #[test]
    fn arbitrary_precision_numeric_ids_cancel_like_any_other_id() {
        // request_id may be any integral JSON number; the cancel key must
        // match the request key for out-of-range (arbitrary precision)
        // numbers too (spec cancel contract).
        // 2**100 as a JSON number literal: serde_json arbitrary_precision
        // preserves the exact text.
        let big = json!(1267650600228229401496703205376u128);
        let key = format!("n:{big}");
        let mut session = Session::new();
        // A cancel is only valid for an admitted (pending) id.
        session.control.lock().unwrap().pending.insert(key.clone());
        let cancel = Request {
            id: Some(RequestId::String("c".into())),
            method: schema::CANCEL_METHOD.into(),
            params: json!({"request_id": big}),
            batch_index: None,
        };
        session.apply_cancel(&cancel);
        let control = session.control.lock().unwrap();
        assert!(
            control.cancelled.contains(&key),
            "missing cancel key {key:?}"
        );
    }

    #[test]
    fn unknown_cancel_id_does_not_poison_a_later_request() {
        // A cancel for an id that was never admitted is ignored; a
        // later request reusing the id still executes and responds.
        let mut session = Session::new();
        session.apply_cancel(&cancel_request("a"));
        assert!(session.control.lock().unwrap().cancelled.is_empty());

        let state = session.state.clone();
        let control = session.control.clone();
        let response = entry_response(&state, &control, &WorkEntry::Execute(request("a", None)));
        assert!(
            response.is_some(),
            "later request with the same id was poisoned by an ignored cancel"
        );
    }

    #[test]
    fn admitted_cancel_id_omits_the_queued_response() {
        // Read loop admitted the request (pending) and a cancel arrived
        // before the worker picked it up: the response is omitted.
        let mut session = Session::new();
        session
            .control
            .lock()
            .unwrap()
            .pending
            .insert("s:a".to_owned());
        session.apply_cancel(&cancel_request("a"));
        let response = entry_response(
            &session.state,
            &session.control,
            &WorkEntry::Execute(request("a", None)),
        );
        assert!(response.is_none());
    }

    #[test]
    fn cancel_after_terminal_state_is_ignored() {
        // The worker prunes both sets when a unit reaches its terminal
        // state; a cancel for the same id afterwards is ignored, so a
        // freshly admitted reuse of the id cannot be dropped.
        let mut session = Session::new();
        session
            .control
            .lock()
            .unwrap()
            .pending
            .insert("s:a".to_owned());
        session.apply_cancel(&cancel_request("a"));
        {
            let mut c = session.control.lock().unwrap();
            c.pending.remove("s:a");
            c.cancelled.remove("s:a");
        }
        session.apply_cancel(&cancel_request("a"));
        assert!(session.control.lock().unwrap().cancelled.is_empty());
    }

    #[test]
    fn malformed_cancel_params_are_ignored() {
        // The strict CANCEL schema is enforced before any cancellation:
        // extra members, non-string/non-integral request_id values,
        // missing members, and non-object params never cancel (and a
        // notification produces no response).
        let mut session = Session::new();
        session
            .control
            .lock()
            .unwrap()
            .pending
            .insert("s:a".to_owned());
        for bad in [
            json!({"request_id": "a", "extra": 1}),
            json!({"request_id": 1.5}),
            json!({"request_id": null}),
            json!({"request_id": true}),
            json!({"request_id": {}}),
            json!({"request_id": ["a"]}),
            json!({}),
            json!({"other": "a"}),
            json!([]),
        ] {
            let cancel = Request {
                id: None,
                method: schema::CANCEL_METHOD.into(),
                params: bad.clone(),
                batch_index: None,
            };
            session.apply_cancel(&cancel);
            assert!(
                session.control.lock().unwrap().cancelled.is_empty(),
                "malformed cancel cancelled a request: {bad}"
            );
        }
        // A well-formed cancel still applies after invalid ones, so the
        // strict gate never poisons valid notifications.
        session.apply_cancel(&cancel_request("a"));
        assert!(session.control.lock().unwrap().cancelled.contains("s:a"));
    }

    #[test]
    fn unanswerable_request_id_answers_32001_with_id_null() {
        // An id that alone makes every faithful response exceed the
        // response-object ceiling can never be answered: the frame
        // answers -32001 with id null and the service keeps serving
        // (the id is unusable, not an oversized input frame).
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT + 100);
        let huge_request = request(&huge, None);
        assert!(preflight_unanswerable_id(&huge_request));
        let normal = request("a", None);
        assert!(!preflight_unanswerable_id(&normal));
        // The bounded fallback still returns the transport shape for
        // direct callers; production admission never reaches it.
        let response = schema::success_response(
            &RequestId::String(huge),
            json!({"method": "iprange.v1.system.describe"}),
        );
        let bounded = bounded_response(response, &huge_request);
        assert_eq!(bounded["id"], Value::Null);
        assert_eq!(
            bounded["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
    }

    #[test]
    fn schema_error_with_giant_request_text_is_truncated_to_the_object_bound() {
        // A request-derived diagnostic (the unknown top-level member
        // name, up to the 1,048,576-byte input frame) must never
        // escape the 65,000-byte object ceiling (P2 finding: the
        // pre-fix frame was 70,091 bytes). The shared bounded schema
        // path caps the message with an explicit marker while keeping
        // the standard -32600 identity and id null.
        let member = "x".repeat(70_000);
        let mut frame = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "iprange.v1.system.describe",
            "params": {},
        });
        frame
            .as_object_mut()
            .unwrap()
            .insert(member.clone(), json!(1));
        let mut session = Session::new();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let reply_tx = test_reply_sink(&writer);
        handle_frame(&mut session, serde_json::to_vec(&frame).unwrap(), &reply_tx).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let line = text.lines().next().expect("one response line");
        assert!(
            line.len() <= super::super::framing::RESPONSE_OBJECT_LIMIT,
            "schema error object must fit the 65000-byte ceiling: {} bytes",
            line.len()
        );
        let payload: Value = serde_json::from_str(line).unwrap();
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(payload["error"]["code"], json!(schema::STD_INVALID_REQUEST));
        let message = payload["error"]["message"].as_str().unwrap();
        assert!(message.contains("unknown request member"));
        assert!(
            message.contains(" [message truncated]"),
            "explicit truncation marker missing: {message}"
        );
        assert!(message.len() < member.len(), "request text must be capped");
    }

    #[test]
    fn bounded_response_preserves_product_error_identity_for_giant_messages() {
        // Wave-19.4 P2 repair: an admission-level product error whose
        // message embeds huge request text must keep its data.code /
        // data.outcome identity with the truncation marker instead of
        // being masked as an output_limit replacement.
        let giant_message = format!("unknown member \"{}\"", "x".repeat(70_000));
        let request = Request {
            id: Some(RequestId::String("1".into())),
            method: "iprange.v1.system.describe".into(),
            params: serde_json::json!({}),
            batch_index: None,
        };
        let response = json!({
            "error": {
                "code": schema::PRODUCT_ERROR,
                "message": giant_message,
                "data": {
                    "code": "invalid_argument",
                    "outcome": "not_started",
                    "details": {"member": "x".repeat(70_000)},
                }
            }
        });
        let bounded = bounded_response(response, &request);
        assert_eq!(bounded["error"]["data"]["code"], "invalid_argument");
        assert_eq!(bounded["error"]["data"]["outcome"], "not_started");
        let message = bounded["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(" [message truncated]"),
            "marker missing: {message}"
        );
        assert!(schema::encode_response_object(&bounded).is_ok());
    }

    #[test]
    fn bounded_schema_response_keeps_small_errors_and_caps_giant_messages() {
        // Faithful small errors pass through unchanged; only oversized
        // request-derived diagnostics are capped with the marker.
        let small = bounded_schema_response(None, SchemaError::invalid("boom"));
        assert_eq!(small["error"]["message"], json!("boom"));
        assert!(schema::encode_response_object(&small).is_ok());

        let giant = bounded_schema_response(
            None,
            SchemaError::invalid(format!("unknown request member {:?}", "y".repeat(200_000))),
        );
        let text = schema::encode_response_object(&giant).unwrap();
        assert!(
            text.len() <= super::super::framing::RESPONSE_OBJECT_LIMIT,
            "truncated message must fit the object ceiling: {} bytes",
            text.len()
        );
        assert_eq!(giant["error"]["code"], json!(schema::STD_INVALID_REQUEST));
        assert!(giant["error"]["message"]
            .as_str()
            .unwrap()
            .contains(" [message truncated]"));
    }

    #[test]
    fn unanswerable_giant_id_refusal_stays_within_object_and_frame_bounds() {
        // A giant id that cannot be echoed answers the constant -32001
        // id:null refusal; verification that the refusal fits both the
        // 65,000-byte object bound and the 1,048,576-byte frame bound
        // over the real transport path (P2 finding).
        let id = "I".repeat(200_000);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "iprange.v1.system.describe",
            "params": {},
        });
        let mut session = Session::new();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let reply_tx = test_reply_sink(&writer);
        handle_frame(&mut session, serde_json::to_vec(&frame).unwrap(), &reply_tx).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let line = text.lines().next().expect("one response line");
        assert!(
            line.len() <= super::super::framing::RESPONSE_OBJECT_LIMIT,
            "object bound: {} bytes",
            line.len()
        );
        assert!(
            line.len() <= super::super::framing::OUTPUT_FRAME_LIMIT,
            "frame bound: {} bytes",
            line.len()
        );
        let payload: Value = serde_json::from_str(line).unwrap();
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(
            payload["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
    }

    #[test]
    fn admission_preserves_batch_order_under_queue_pressure() {
        let in_flight = AtomicUsize::new(QUEUED_LIMIT);
        let entries = admit_frame(
            vec![
                request("a", Some(0)),
                request("b", Some(1)),
                request("c", Some(2)),
            ],
            &in_flight,
        );
        assert!(entries
            .iter()
            .all(|entry| matches!(entry, WorkEntry::Busy(_))));
        assert_eq!(in_flight.load(Ordering::Relaxed), QUEUED_LIMIT);

        let in_flight = AtomicUsize::new(QUEUED_LIMIT - 1);
        let entries = admit_frame(
            vec![
                request("a", Some(0)),
                request("b", Some(1)),
                request("c", Some(2)),
            ],
            &in_flight,
        );
        assert!(matches!(entries[0], WorkEntry::Execute(_)));
        assert!(matches!(entries[1], WorkEntry::Busy(_)));
        assert!(matches!(entries[2], WorkEntry::Busy(_)));
        assert_eq!(in_flight.load(Ordering::Relaxed), QUEUED_LIMIT);
    }

    #[test]
    fn active_batch_member_frees_one_slot_at_a_time() {
        // A 16-member batch whose first member is slow occupies one
        // active slot plus 15 queued slots. While member 1 is blocked,
        // the 15 unexecuted batch members must still count against the
        // admission bound, so of 10 pipelined single requests exactly
        // 9 answer -32002 and 1 is admitted. Pre-fix the worker
        // subtracted the whole batch from the admission counter when
        // it picked the unit up, leaving the 15 pending members
        // uncounted and admitting all 10.
        let mut session = Session::new();
        // Simulate the slow first batch member: a helper thread holds
        // the session-state mutex (the worker locks it around every
        // handler call) until the test releases it.
        let state = session.state.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = std::thread::spawn(move || {
            let _guard = state.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let (events_tx, _events_rx) = std::sync::mpsc::sync_channel::<SessionEvent>(64);
        let work_rx = session.work_rx.take().unwrap();
        let worker_state = session.state.clone();
        let worker_control = session.control.clone();
        let worker_writer = Arc::clone(&writer);
        let worker_in_flight = Arc::clone(&session.in_flight);
        let worker = std::thread::spawn(move || {
            worker_loop(
                worker_state,
                worker_control,
                worker_writer,
                worker_in_flight,
                work_rx,
                events_tx,
            )
        });

        // One 16-member batch through the real admission path: all 16
        // members are admitted (the queue starts empty) and the worker
        // blocks on member 1 behind the held state lock.
        let batch: Vec<Value> = (1..=16)
            .map(|i| {
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("b{i}"),
                    "method": "iprange.v1.system.describe",
                    "params": {},
                })
            })
            .collect();
        let reply_tx = test_reply_sink(&writer);
        handle_frame(
            &mut session,
            serde_json::to_vec(&Value::Array(batch)).unwrap(),
            &reply_tx,
        )
        .unwrap();

        // Wait until the worker consumed the batch and freed member
        // 1's slot (15 counted, 1 blocked on the state lock) before
        // admitting the singles, so the admission decisions are
        // deterministic.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while session.in_flight.load(Ordering::Relaxed) != 15 {
            assert!(
                std::time::Instant::now() < deadline,
                "worker never picked up the batch"
            );
            std::thread::yield_now();
        }

        // 10 pipelined singles while member 1 is still blocked: 1 is
        // admitted, the other 9 answer -32002 from the dispatcher.
        for i in 1..=10 {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": format!("s{i}"),
                "method": "iprange.v1.system.describe",
                "params": {},
            });
            let reply_tx = test_reply_sink(&writer);
            handle_frame(&mut session, serde_json::to_vec(&frame).unwrap(), &reply_tx).unwrap();
        }
        assert_eq!(
            session.in_flight.load(Ordering::Relaxed),
            16,
            "one single must be admitted while the 15 batch members stay queued"
        );
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let busy_lines: Vec<&str> = text.lines().collect();
        assert_eq!(busy_lines.len(), 9, "exactly 9 busy responses: {text}");
        for (i, line) in busy_lines.iter().enumerate() {
            let payload: Value = serde_json::from_str(line).unwrap();
            assert_eq!(payload["id"], json!(format!("s{}", i + 2)));
            assert_eq!(
                payload["error"]["code"],
                json!(schema::TRANSPORT_SERVER_BUSY)
            );
        }

        // Let the slow member finish: the batch answers as one array
        // in frame order, then the admitted single executes.
        let _ = release_tx.send(());
        blocker.join().unwrap();
        let _ = session.work_tx.take();
        worker.join().unwrap();
        assert_eq!(
            session.in_flight.load(Ordering::Relaxed),
            0,
            "every execute must free its slot when it starts"
        );

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        // Skip the 9 busy responses already asserted pre-release; the
        // worker wrote everything after them.
        for _ in 0..9 {
            lines.next().expect("busy response line");
        }
        let payload: Value = serde_json::from_str(lines.next().expect("batch response")).unwrap();
        let members = payload.as_array().expect("batch answers one array");
        assert_eq!(members.len(), 16, "all batch members must answer: {text}");
        for (i, member) in members.iter().enumerate() {
            assert_eq!(member["id"], json!(format!("b{}", i + 1)));
            assert!(member.get("result").is_some());
        }
        let payload: Value =
            serde_json::from_str(lines.next().expect("admitted single response")).unwrap();
        assert_eq!(payload["id"], json!("s1"));
        assert!(payload.get("result").is_some());
        assert!(lines.next().is_none(), "no extra output: {text}");
    }

    #[test]
    fn batch_unit_answers_busy_members_inside_one_array_in_order() {
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        let work = unit(
            vec![
                WorkEntry::Execute(request("a", Some(0))),
                WorkEntry::Busy(request("b", Some(1))),
                WorkEntry::Execute(request("c", Some(2))),
            ],
            true,
        );
        let responses: Vec<Value> = work
            .entries
            .iter()
            .filter_map(|entry| entry_response(&state, &control, entry))
            .collect();
        let payload = Value::Array(responses);
        assert_eq!(ids(&payload), ["a", "b", "c"]);
        let members = payload.as_array().unwrap();
        assert!(members[0].get("result").is_some());
        assert_eq!(
            members[1]["error"]["code"],
            json!(schema::TRANSPORT_SERVER_BUSY)
        );
        assert_eq!(members[1]["error"]["message"], json!("server_busy"));
        assert!(members[2].get("result").is_some());
        assert!(schema::encode_response_frame(&payload).is_ok());
    }

    #[test]
    fn batch_unit_answers_unanswerable_members_in_position() {
        // Worker-level ordering: the -32001 id:null element keeps its
        // frame position and the sibling executes normally.
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT + 100);
        let work = unit(
            vec![
                WorkEntry::Unanswerable(request(&huge, Some(0))),
                WorkEntry::Execute(request("a", Some(1))),
            ],
            true,
        );
        let responses: Vec<Value> = work
            .entries
            .iter()
            .filter_map(|entry| entry_response(&state, &control, entry))
            .collect();
        let payload = Value::Array(responses);
        let members = payload.as_array().unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["id"], Value::Null);
        assert_eq!(
            members[0]["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
        assert_eq!(members[1]["id"], json!("a"));
        assert!(members[1].get("result").is_some());
        assert!(schema::encode_response_frame(&payload).is_ok());
    }

    #[test]
    fn unanswerable_entries_never_occupy_queue_capacity() {
        // An unanswerable id is answered without admission, so it
        // never consumes queue capacity even when the queue is full;
        // siblings still get normal busy/execute admission.
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT + 100);
        let in_flight = AtomicUsize::new(QUEUED_LIMIT);
        let entries = admit_frame(
            vec![request(&huge, Some(0)), request("b", Some(1))],
            &in_flight,
        );
        assert!(matches!(entries[0], WorkEntry::Unanswerable(_)));
        assert!(matches!(entries[1], WorkEntry::Busy(_)));
        assert_eq!(in_flight.load(Ordering::Relaxed), QUEUED_LIMIT);

        let in_flight = AtomicUsize::new(QUEUED_LIMIT - 1);
        let entries = admit_frame(
            vec![request(&huge, Some(0)), request("a", Some(1))],
            &in_flight,
        );
        assert!(matches!(entries[0], WorkEntry::Unanswerable(_)));
        assert!(matches!(entries[1], WorkEntry::Execute(_)));
        assert_eq!(in_flight.load(Ordering::Relaxed), QUEUED_LIMIT);
    }

    #[test]
    fn unanswerable_entries_are_not_cancellation_targets() {
        // Only admitted Execute ids become pending cancellation
        // targets; an unanswerable element answers unconditionally.
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT + 100);
        let huge_key = format!("s:{huge}");
        let entries = vec![
            WorkEntry::Unanswerable(request(&huge, Some(0))),
            WorkEntry::Execute(request("a", Some(1))),
        ];
        for entry in &entries {
            mark_pending(&control, entry);
        }
        let c = control.lock().unwrap();
        assert!(
            !c.pending.contains(&huge_key),
            "unanswerable id must not be cancellable"
        );
        assert!(c.pending.contains("s:a"));
    }

    #[test]
    fn non_batch_unit_answers_one_standalone_object() {
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        let work = unit(vec![WorkEntry::Execute(request("a", None))], false);
        let responses: Vec<Value> = work
            .entries
            .iter()
            .filter_map(|entry| entry_response(&state, &control, entry))
            .collect();
        assert_eq!(responses.len(), 1);
        assert!(responses[0].get("result").is_some());
    }

    #[test]
    fn cancelled_batch_member_is_omitted_from_the_array() {
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        {
            let mut c = control.lock().unwrap();
            c.pending.insert("s:a".to_owned());
            c.cancelled.insert("s:a".to_owned());
        }
        let work = unit(
            vec![
                WorkEntry::Execute(request("a", Some(0))),
                WorkEntry::Busy(request("b", Some(1))),
            ],
            true,
        );
        let responses: Vec<Value> = work
            .entries
            .iter()
            .filter_map(|entry| entry_response(&state, &control, entry))
            .collect();
        assert_eq!(ids(&Value::Array(responses.clone())), ["b"]);
        assert_eq!(
            responses[0]["error"]["code"],
            json!(schema::TRANSPORT_SERVER_BUSY)
        );
    }

    #[test]
    fn oversized_complete_success_becomes_the_output_limit_product_error() {
        let long_id = "R".repeat(1_000);
        let request = request(&long_id, None);
        let big = json!({
            "method": "iprange.v1.reader.lookup",
            "matches": vec!["x".repeat(200); 400],
        });
        let oversized = schema::success_response(&RequestId::String(long_id.clone()), big.clone());
        assert!(schema::encode_response_object(&oversized).is_err());
        let bounded = bounded_response(oversized, &request);
        assert_eq!(bounded["id"], json!(long_id));
        assert_eq!(bounded["error"]["code"], json!(schema::PRODUCT_ERROR));
        assert_eq!(
            bounded["error"]["data"],
            json!({
                "code": "output_limit",
                "outcome": "read_only_failure",
            })
        );
        // The replacement must satisfy both ceilings: the complete
        // object stays under 65,000 bytes and the frame is valid.
        assert!(schema::encode_response_object(&bounded).is_ok());
        assert!(schema::encode_response_frame(&bounded).is_ok());
        let _ = big;
    }

    #[test]
    fn unencodable_request_id_answers_with_one_id_null_transport_error() {
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT);
        let huge_request = request(&huge, None);
        let response = schema::success_response(
            &RequestId::String(huge),
            json!({"method": "iprange.v1.system.describe"}),
        );
        let bounded = bounded_response(response, &huge_request);
        assert_eq!(bounded["id"], Value::Null);
        assert_eq!(
            bounded["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
        assert_eq!(
            bounded["error"]["message"],
            json!("response object exceeds the 65000-byte limit; request id cannot be echoed")
        );
        assert!(schema::encode_response_object(&bounded).is_ok());
        assert!(schema::encode_response_frame(&bounded).is_ok());
    }

    #[test]
    fn oversized_product_error_keeps_code_and_outcome_and_drops_details() {
        let request = request("a", None);
        let response = schema::error_response(
            &RequestId::String("a".to_owned()),
            schema::PRODUCT_ERROR,
            "snapshot preparation failed",
            Some(json!({
                "code": "name_exists",
                "outcome": "not_started",
                "details": {"residue": vec!["y".repeat(200); 400]},
            })),
        );
        assert!(schema::encode_response_object(&response).is_err());
        let bounded = bounded_response(response, &request);
        assert_eq!(bounded["error"]["code"], json!(schema::PRODUCT_ERROR));
        assert_eq!(bounded["error"]["data"]["code"], json!("name_exists"));
        assert_eq!(bounded["error"]["data"]["outcome"], json!("not_started"));
        assert!(bounded["error"]["data"].get("details").is_none());
        assert!(schema::encode_response_object(&bounded).is_ok());
    }

    #[test]
    fn eof_shutdown_executes_queued_units_under_the_cancelled_token() {
        // Units admitted before EOF are executed, never skipped: the
        // worker keeps the already-cancelled token installed by
        // shutdown, so quick work (system.describe) answers normally
        // and SDK long work aborts factually.
        let (work_tx, work_rx) = std::sync::mpsc::channel::<WorkUnit>();
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        {
            let mut c = control.lock().unwrap();
            c.shutting_down = true;
            c.token.cancel();
        }
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let in_flight = Arc::new(AtomicUsize::new(3));
        let (events_tx, _events_rx) = std::sync::mpsc::sync_channel::<SessionEvent>(64);

        for id in ["a", "b", "c"] {
            work_tx
                .send(unit(vec![WorkEntry::Execute(request(id, None))], false))
                .unwrap();
        }
        drop(work_tx);

        worker_loop(
            state,
            control,
            writer,
            in_flight.clone(),
            work_rx,
            events_tx,
        );

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        for id in ["a", "b", "c"] {
            assert!(
                text.contains(&format!("\"id\":\"{id}\"")),
                "queued unit {id} must answer after EOF: {text}"
            );
        }
        assert_eq!(
            in_flight.load(Ordering::Relaxed),
            0,
            "queue capacity must be released for drained units"
        );
    }

    #[test]
    fn queued_live_open_at_eof_reports_factual_cancellation() {
        // A unit still queued when EOF lands executes under the
        // cancelled token: SDK long work (a live reader open) aborts
        // with the factual cancellation outcome instead of being
        // skipped or running uncancelled.
        let fixture =
            crate::rpc::handlers::reader::test_support::create_direct_v6("eof-queued-cancel");
        let (work_tx, work_rx) = std::sync::mpsc::channel::<WorkUnit>();
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        {
            let mut c = control.lock().unwrap();
            c.shutting_down = true;
            c.token.cancel();
        }
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let in_flight = Arc::new(AtomicUsize::new(1));
        let (events_tx, _events_rx) = std::sync::mpsc::sync_channel::<SessionEvent>(64);

        let open = Request {
            id: Some(RequestId::String("slow".into())),
            method: "iprange.v1.reader.open".into(),
            params: crate::rpc::handlers::reader::test_support::live_source(&fixture.path),
            batch_index: None,
        };
        work_tx
            .send(unit(vec![WorkEntry::Execute(open)], false))
            .unwrap();
        drop(work_tx);

        worker_loop(
            state,
            control,
            writer,
            in_flight.clone(),
            work_rx,
            events_tx,
        );

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let payload: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(payload["id"], json!("slow"));
        assert_eq!(
            payload["error"]["data"]["code"],
            json!("cancelled"),
            "queued SDK work must end in a factual outcome: {text}"
        );
        assert_eq!(in_flight.load(Ordering::Relaxed), 0);
        fixture.remove();
    }

    #[test]
    fn worker_write_failure_sends_fatal_and_stops() {
        let (work_tx, work_rx) = std::sync::mpsc::channel::<WorkUnit>();
        let state = Arc::new(Mutex::new(SessionState::default()));
        let control = state.lock().unwrap().control.clone();
        let writer = Arc::new(Mutex::new(FrameWriter::new(FailingWriter)));
        let in_flight = Arc::new(AtomicUsize::new(2));
        let (events_tx, events_rx) = std::sync::mpsc::sync_channel::<SessionEvent>(64);

        work_tx
            .send(unit(vec![WorkEntry::Execute(request("a", None))], false))
            .unwrap();
        work_tx
            .send(unit(vec![WorkEntry::Execute(request("b", None))], false))
            .unwrap();
        drop(work_tx);

        worker_loop(
            state,
            control,
            writer,
            in_flight.clone(),
            work_rx,
            events_tx,
        );

        match events_rx.recv().unwrap() {
            SessionEvent::Fatal(err) => assert_eq!(err.kind(), io::ErrorKind::BrokenPipe),
            other => panic!("expected Fatal, got {other:?}"),
        }
        assert_eq!(
            in_flight.load(Ordering::Relaxed),
            1,
            "the unit after the write failure must not be drained"
        );
    }

    #[test]
    fn broken_stdout_exits_nonzero_through_the_fatal_path() {
        // The client keeps stdin open; the worker's first write fails
        // and the main loop turns it into a fatal exit.
        let reader = StdinOpenReader {
            remaining:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n",
        };
        let session = Session::new();
        let err = session.run(reader, FailingWriter).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn eof_after_one_request_answers_it_and_exits_zero() {
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = ResponseAwareReader {
            input:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n"
                    .to_vec(),
            delivered: false,
            output: output.clone(),
            marker: b"\"id\":\"1\"",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(text.contains("\"id\":\"1\""), "unexpected output: {text}");
    }

    #[test]
    fn batch_with_unanswerable_id_answers_elements_in_order_and_keeps_serving() {
        // A batch element whose id alone cannot be echoed answers
        // -32001 with id null in its position; siblings execute
        // normally and the connection keeps serving (spec batch
        // contract: one response array, elements in frame order).
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT + 100);
        let batch = json!([
            {"jsonrpc": "2.0", "id": huge, "method": "iprange.v1.system.describe", "params": {}},
            {"jsonrpc": "2.0", "id": "ok", "method": "iprange.v1.system.describe", "params": {}},
        ]);
        let follow_up = json!({
            "jsonrpc": "2.0",
            "id": "after",
            "method": "iprange.v1.system.describe",
            "params": {},
        });
        let input = format!("{batch}\n{follow_up}\n").into_bytes();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = FrameSequenceReader {
            input,
            offset: 0,
            waiting: false,
            output: output.clone(),
            marker: b"\"id\":\"after\"",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let payload: Value = serde_json::from_str(lines.next().expect("batch response")).unwrap();
        let members = payload.as_array().expect("batch answers exactly one array");
        assert_eq!(members.len(), 2, "both elements must answer: {text}");
        assert_eq!(members[0]["id"], Value::Null);
        assert_eq!(
            members[0]["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
        assert_eq!(
            members[0]["error"]["message"],
            json!("request id cannot be echoed within the response object limit")
        );
        // The sibling executed the real method, not a busy error.
        assert_eq!(members[1]["id"], json!("ok"));
        assert!(members[1].get("error").is_none());
        assert_eq!(
            members[1]["result"]["method"],
            json!("iprange.v1.system.describe")
        );
        // The connection kept serving after the batch.
        let follow_up_payload: Value =
            serde_json::from_str(lines.next().expect("follow-up response")).unwrap();
        assert_eq!(follow_up_payload["id"], json!("after"));
        assert!(follow_up_payload.get("result").is_some());
        assert!(lines.next().is_none(), "no extra output: {text}");
    }

    #[test]
    fn single_unanswerable_request_answers_standalone_32001() {
        // The existing standalone shape for a single request whose id
        // cannot be echoed: one object with id null and -32001, never
        // an array.
        let huge = "I".repeat(super::super::framing::RESPONSE_OBJECT_LIMIT + 100);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": huge,
            "method": "iprange.v1.system.describe",
            "params": {},
        });
        let input = format!("{frame}\n").into_bytes();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = ResponseAwareReader {
            input,
            delivered: false,
            output: output.clone(),
            marker: b"\"id\":null",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let payload: Value = serde_json::from_str(text.trim()).unwrap();
        assert!(
            payload.as_array().is_none(),
            "single request answers one object: {text}"
        );
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(
            payload["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
    }

    #[test]
    fn eof_immediately_after_one_request_answers_it_and_exits_zero() {
        // The plain request-then-close transport pattern (the T1
        // reproducer): the unit is admitted before EOF, shutdown must
        // execute it under the cancelled token and flush the response
        // frame instead of skipping it.
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = PlainEofReader {
            remaining:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(text.contains("\"id\":\"1\""), "unexpected output: {text}");
    }

    #[test]
    fn stdin_io_error_is_fatal_not_eof() {
        // A real stdin read error must surface as a fatal
        // input-transport event (non-zero exit) instead of the clean
        // zero-exit EOF path.
        let reader = ErrorAfterFrameReader {
            remaining:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n",
        };
        let session = Session::new();
        let err = session
            .run(reader, SharedVec(Arc::new(Mutex::new(Vec::new()))))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn eof_shutdown_closes_registered_live_readers() {
        // Opening a live reader and then closing stdin must release the
        // sidecar reader slot: shutdown closes every registered live
        // reader (spec Shutdown). The strongest evidence is the sidecar
        // slot itself: slot 0 lives at page 0 + slot 0 (offset 0x1000,
        // 16 bytes) and a cleared slot is all zero.
        let fixture =
            crate::rpc::handlers::reader::test_support::create_direct_v6("eof-closes-readers");
        let frame = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.reader.open\",\"params\":{}}}\n",
            crate::rpc::handlers::reader::test_support::live_source(&fixture.path)
        );
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        // Deliver the frame, wait for the open response, then EOF, so
        // the reader is registered before shutdown starts.
        let reader = ResponseAwareReader {
            input: frame.into_bytes(),
            delivered: false,
            output: output.clone(),
            marker: b"\"reader\":\"",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();

        let sidecar = std::fs::read(fixture.sidecar()).unwrap();
        assert!(
            sidecar.len() >= 0x1010,
            "sidecar too small: {} bytes",
            sidecar.len()
        );
        assert!(
            sidecar[0x1000..0x1010].iter().all(|&byte| byte == 0),
            "live reader slot must be cleared at EOF shutdown"
        );
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("\"method\":\"iprange.v1.reader.open\""),
            "open must have succeeded before EOF: {text}"
        );
        fixture.remove();
    }

    #[test]
    fn cancel_and_eof_reach_an_active_handler_holding_the_state_lock() {
        // P1 regression: a cancel notification or EOF arriving while a
        // handler runs must reach the active unit's token even though
        // the worker holds the session-state mutex for the whole
        // handler call. Previously the control fields (pending,
        // cancelled, active keys, token) lived behind that same mutex,
        // so cancellation blocked until the handler finished: a
        // Ctrl+C left the process alive until the work ended.
        let mut session = Session::new();
        session
            .control
            .lock()
            .unwrap()
            .pending
            .insert("s:slow".to_owned());
        session
            .control
            .lock()
            .unwrap()
            .active_keys
            .insert("s:slow".to_owned());

        // Simulate the in-flight handler: a helper thread holds the
        // session-state (resources) mutex until signalled.
        let big = session.state.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handler = std::thread::spawn(move || {
            let _guard = big.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        // Cancel + EOF must apply while the handler runs: both complete
        // promptly (a timed handoff proves the pre-fix code would block
        // behind the state lock) and the active unit token is
        // cancelled.
        let cancel = cancel_request("slow");
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                session.apply_cancel(&cancel);
                session.begin_shutdown();
                let _ = done_tx.send(());
            });
            match done_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(()) => {}
                Err(_) => panic!("cancel/shutdown blocked behind the active handler's state lock"),
            }
        });
        assert!(
            session.control.lock().unwrap().token.is_cancelled(),
            "cancel must reach the active unit token"
        );

        // Release the simulated handler.
        let _ = release_tx.send(());
        handler.join().unwrap();

        // Worker-side factual outcome: a unit that was admitted before
        // EOF executes under the already-cancelled token and reports
        // the factual cancellation instead of running uncancelled.
        let fixture =
            crate::rpc::handlers::reader::test_support::create_direct_v6("active-cancel-eof");
        let (work_tx, work_rx) = std::sync::mpsc::channel::<WorkUnit>();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let in_flight = Arc::new(AtomicUsize::new(1));
        let (events_tx, _events_rx) = std::sync::mpsc::sync_channel::<SessionEvent>(64);
        let open = Request {
            id: Some(RequestId::String("queued".into())),
            method: "iprange.v1.reader.open".into(),
            params: crate::rpc::handlers::reader::test_support::live_source(&fixture.path),
            batch_index: None,
        };
        work_tx
            .send(unit(vec![WorkEntry::Execute(open)], false))
            .unwrap();
        drop(work_tx);

        worker_loop(
            session.state.clone(),
            session.control.clone(),
            writer,
            in_flight.clone(),
            work_rx,
            events_tx,
        );

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let payload: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(payload["id"], json!("queued"));
        assert_eq!(
            payload["error"]["data"]["code"],
            json!("cancelled"),
            "admitted SDK work must end in a factual outcome: {text}"
        );
        assert_eq!(in_flight.load(Ordering::Relaxed), 0);
        fixture.remove();
    }

    #[test]
    fn same_batch_cancel_marks_an_earlier_sibling_before_later_elements_scan() {
        // P2: a cancel element may target an ordinary element already
        // queued from the same batch (spec, the sole exception to
        // array-order execution). Admission marks each element pending
        // during the scan, so a later cancel sees the earlier sibling
        // and the worker omits its response.
        let mut session = Session::new();
        let batch = json!([
            {"jsonrpc": "2.0", "id": "a", "method": "iprange.v1.system.describe", "params": {}},
            {"jsonrpc": "2.0", "method": "iprange.v1.cancel", "params": {"request_id": "a"}},
            {"jsonrpc": "2.0", "id": "b", "method": "iprange.v1.system.describe", "params": {}},
        ]);
        let line = serde_json::to_vec(&batch).unwrap();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let reply_tx = test_reply_sink(&writer);
        handle_frame(&mut session, line, &reply_tx).unwrap();
        {
            let c = session.control.lock().unwrap();
            assert!(c.pending.contains("s:a"), "earlier sibling must be pending");
            assert!(c.cancelled.contains("s:a"), "sibling cancel must apply");
            assert!(c.pending.contains("s:b"), "later sibling must stay pending");
            assert!(
                !c.cancelled.contains("s:b"),
                "later sibling must not be cancelled"
            );
        }
        let work = session.work_rx.take().unwrap().recv().unwrap();
        assert_eq!(
            session.in_flight.load(Ordering::Relaxed),
            2,
            "both executes occupy queue capacity"
        );
        let responses: Vec<Value> = work
            .entries
            .iter()
            .filter_map(|entry| entry_response(&session.state, &session.control, entry))
            .collect();
        assert_eq!(ids(&Value::Array(responses.clone())), ["b"]);
    }

    #[test]
    fn same_batch_cancel_before_an_element_is_not_its_target() {
        // A cancel can only target an element already admitted from
        // the same batch; an element scanned after the cancel is not
        // yet pending and must still execute.
        let mut session = Session::new();
        let batch = json!([
            {"jsonrpc": "2.0", "method": "iprange.v1.cancel", "params": {"request_id": "a"}},
            {"jsonrpc": "2.0", "id": "a", "method": "iprange.v1.system.describe", "params": {}},
        ]);
        let line = serde_json::to_vec(&batch).unwrap();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(FrameWriter::new(SharedVec(output.clone()))));
        let reply_tx = test_reply_sink(&writer);
        handle_frame(&mut session, line, &reply_tx).unwrap();
        assert!(
            !session.control.lock().unwrap().cancelled.contains("s:a"),
            "a not-yet-admitted element must not be a cancellation target"
        );
        let work = session.work_rx.take().unwrap().recv().unwrap();
        assert_eq!(session.in_flight.load(Ordering::Relaxed), 1);
        let responses: Vec<Value> = work
            .entries
            .iter()
            .filter_map(|entry| entry_response(&session.state, &session.control, entry))
            .collect();
        assert_eq!(ids(&Value::Array(responses.clone())), ["a"]);
    }

    #[test]
    fn same_batch_cancel_omits_the_sibling_on_the_wire() {
        // Full-loop evidence for the same-batch cancel exception: one
        // batch frame then EOF; the cancelled sibling produces no
        // member in the response array and the later sibling answers.
        let batch = json!([
            {"jsonrpc": "2.0", "id": "a", "method": "iprange.v1.system.describe", "params": {}},
            {"jsonrpc": "2.0", "method": "iprange.v1.cancel", "params": {"request_id": "a"}},
            {"jsonrpc": "2.0", "id": "b", "method": "iprange.v1.system.describe", "params": {}},
        ]);
        let input = format!("{batch}\n").into_bytes();
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = PlainEofReader {
            remaining: Box::leak(input.into_boxed_slice()),
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let payload: Value = serde_json::from_str(lines.next().expect("batch response")).unwrap();
        let members = payload.as_array().expect("batch answers one array");
        assert_eq!(
            members.len(),
            1,
            "cancelled sibling must be omitted: {text}"
        );
        assert_eq!(members[0]["id"], json!("b"));
        assert!(members[0].get("result").is_some());
        assert!(lines.next().is_none(), "no extra output: {text}");
    }
    /// Hold the session-state mutex until released, standing in for an
    /// in-flight slow handler (the worker locks session state around
    /// every handler call). Reports when the lock is held so the test
    /// can arm the barrier before the session starts; the worker then
    /// deterministically blocks inside the first batch member.
    fn hold_state_lock(
        state: Arc<Mutex<SessionState>>,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _guard = state.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();
        (release_tx, handle)
    }

    /// Poll a condition with a bounded deadline.
    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::yield_now();
        }
    }

    /// Reader driver for the per-member cancellation stream tests.
    ///
    /// Delivers one frame per read. The final frame (the cancel
    /// notification) is gated: it is delivered only after the worker
    /// installed the active member's key (the worker is blocked on the
    /// test's state-lock barrier inside that member). The barrier can
    /// be pre-armed (`release`/`holder` given) or armed by the reader
    /// itself before the batch frame when earlier frames must first
    /// complete (their response marker is awaited, then the barrier is
    /// created). After all frames are delivered, `wait_cancelled`
    /// (when given) is awaited so the main loop has recorded the
    /// cancel, the barrier is released, the batch response marker is
    /// awaited on the shared output, and only then EOF is reported so
    /// shutdown never races the batch.
    struct GatedCancelReader {
        frames: Vec<Vec<u8>>,
        next: usize,
        control: Arc<Mutex<SessionControl>>,
        active_key: String,
        wait_cancelled: Option<String>,
        release: Option<std::sync::mpsc::Sender<()>>,
        holder: Option<std::thread::JoinHandle<()>>,
        state: Option<Arc<Mutex<SessionState>>>,
        arm_marker: Option<Vec<u8>>,
        output: Arc<Mutex<Vec<u8>>>,
        marker: Vec<u8>,
        eof: bool,
    }

    impl std::io::Read for GatedCancelReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for GatedCancelReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.eof {
                return Ok(&[]);
            }
            if self.next < self.frames.len() {
                if self.release.is_none() && self.next == 1 {
                    // Frames before the batch ran while the state lock
                    // was free. Arm the in-flight-handler barrier now:
                    // first wait for their response marker (when the
                    // test requires them terminal), then hold the
                    // state lock so the worker blocks inside the
                    // batch's active member.
                    if let Some(marker) = &self.arm_marker {
                        wait_until("earlier frames answered", || {
                            self.output
                                .lock()
                                .unwrap()
                                .windows(marker.len())
                                .any(|window| window == marker)
                        });
                    }
                    let (release_tx, holder) =
                        hold_state_lock(self.state.as_ref().unwrap().clone());
                    self.release = Some(release_tx);
                    self.holder = Some(holder);
                }
                if self.next == self.frames.len() - 1 {
                    // The follow-up frame must land while the worker is
                    // inside the active batch member.
                    wait_until("active member key installed", || {
                        self.control
                            .lock()
                            .unwrap()
                            .active_keys
                            .contains(&self.active_key)
                    });
                }
                return Ok(&self.frames[self.next]);
            }
            if let Some(key) = &self.wait_cancelled {
                wait_until("cancel applied by the main loop", || {
                    self.control.lock().unwrap().cancelled.contains(key)
                });
            }
            if let Some(release) = &self.release {
                let _ = release.send(());
            }
            if let Some(holder) = self.holder.take() {
                let _ = holder.join();
            }
            wait_until("batch response written", || {
                self.output
                    .lock()
                    .unwrap()
                    .windows(self.marker.len())
                    .any(|window| window == self.marker)
            });
            self.eof = true;
            Ok(&[])
        }
        fn consume(&mut self, _amt: usize) {
            self.next += 1;
        }
    }

    #[test]
    fn cancel_queued_batch_member_does_not_cancel_active_sibling() {
        // P1 regression: batch [slow export id=active, describe
        // id=queued]; cancelling the queued sibling must not cancel
        // the running member. With per-member tokens, cancel(queued)
        // marks the queued key cancelled (its member is omitted) and
        // leaves the active member's fresh token untouched, so the
        // active member answers its normal success.
        let fixture =
            crate::rpc::handlers::reader::test_support::create_direct_v6("cancel-queued-sibling");
        let session = Session::new();
        let (release_tx, holder) = hold_state_lock(session.state.clone());

        let batch = json!([
            {"jsonrpc": "2.0", "id": "active", "method": "iprange.v1.reader.open",
             "params": crate::rpc::handlers::reader::test_support::live_source(&fixture.path)},
            {"jsonrpc": "2.0", "id": "queued", "method": "iprange.v1.system.describe",
             "params": {}},
        ]);
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "iprange.v1.cancel",
            "params": {"request_id": "queued"},
        });
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = GatedCancelReader {
            frames: vec![
                format!("{batch}\n").into_bytes(),
                format!("{cancel}\n").into_bytes(),
            ],
            next: 0,
            control: session.control.clone(),
            active_key: "s:active".to_owned(),
            wait_cancelled: Some("s:queued".to_owned()),
            release: Some(release_tx),
            holder: None,
            state: None,
            arm_marker: None,
            output: output.clone(),
            marker: b"\"id\":\"active\"".to_vec(),
            eof: false,
        };
        session.run(reader, SharedVec(output.clone())).unwrap();
        holder.join().unwrap();
        fixture.remove();

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let payload: Value = serde_json::from_str(lines.next().expect("batch response")).unwrap();
        let members = payload.as_array().expect("batch answers one array");
        assert_eq!(
            members.len(),
            1,
            "cancelled queued member must be omitted: {text}"
        );
        assert_eq!(members[0]["id"], json!("active"));
        assert!(
            members[0].get("error").is_none(),
            "active member must not be cancelled: {text}"
        );
        assert!(
            members[0].get("result").is_some(),
            "active member must answer its normal success: {text}"
        );
        assert!(lines.next().is_none(), "no extra output: {text}");
    }

    #[test]
    fn cancel_active_member_does_not_poison_later_sibling() {
        // Per-member tokens: batch [slow id=a, slow id=b]; cancelling
        // the running member a cancels only a's fresh token, so a
        // answers the factual cancelled outcome and b still completes
        // with success in the same array.
        let fixture =
            crate::rpc::handlers::reader::test_support::create_direct_v6("cancel-active-sibling");
        let session = Session::new();
        let (release_tx, holder) = hold_state_lock(session.state.clone());

        let batch = json!([
            {"jsonrpc": "2.0", "id": "a", "method": "iprange.v1.reader.open",
             "params": crate::rpc::handlers::reader::test_support::live_source(&fixture.path)},
            {"jsonrpc": "2.0", "id": "b", "method": "iprange.v1.reader.open",
             "params": crate::rpc::handlers::reader::test_support::live_source(&fixture.path)},
        ]);
        let cancel = json!({
            "jsonrpc": "2.0",
            "method": "iprange.v1.cancel",
            "params": {"request_id": "a"},
        });
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = GatedCancelReader {
            frames: vec![
                format!("{batch}\n").into_bytes(),
                format!("{cancel}\n").into_bytes(),
            ],
            next: 0,
            control: session.control.clone(),
            active_key: "s:a".to_owned(),
            wait_cancelled: Some("s:a".to_owned()),
            release: Some(release_tx),
            holder: None,
            state: None,
            arm_marker: None,
            output: output.clone(),
            marker: b"\"id\":\"b\"".to_vec(),
            eof: false,
        };
        session.run(reader, SharedVec(output.clone())).unwrap();
        holder.join().unwrap();
        fixture.remove();

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let payload: Value = serde_json::from_str(lines.next().expect("batch response")).unwrap();
        let members = payload.as_array().expect("batch answers one array");
        assert_eq!(members.len(), 2, "both members must answer: {text}");
        assert_eq!(members[0]["id"], json!("a"));
        assert_eq!(
            members[0]["error"]["data"]["code"],
            json!("cancelled"),
            "active member must abort with the factual outcome: {text}"
        );
        assert_eq!(members[1]["id"], json!("b"));
        assert!(
            members[1].get("result").is_some(),
            "later sibling must complete normally: {text}"
        );
        assert!(lines.next().is_none(), "no extra output: {text}");
    }

    #[test]
    fn cancel_unknown_or_completed_id_while_other_members_run() {
        // Cancels for an unknown id and an already-terminal id are
        // ignored while a batch member runs: the running member keeps
        // its fresh token, every member answers completely, and the
        // stream keeps serving.
        let fixture =
            crate::rpc::handlers::reader::test_support::create_direct_v6("cancel-unknown-terminal");
        let session = Session::new();

        let done = json!({
            "jsonrpc": "2.0", "id": "done",
            "method": "iprange.v1.system.describe", "params": {},
        });
        let batch = json!([
            {"jsonrpc": "2.0", "id": "run", "method": "iprange.v1.reader.open",
             "params": crate::rpc::handlers::reader::test_support::live_source(&fixture.path)},
            {"jsonrpc": "2.0", "id": "tail", "method": "iprange.v1.system.describe",
             "params": {}},
        ]);
        let cancels = json!([
            {"jsonrpc": "2.0", "method": "iprange.v1.cancel",
             "params": {"request_id": "zzz"}},
            {"jsonrpc": "2.0", "method": "iprange.v1.cancel",
             "params": {"request_id": "done"}},
        ]);
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = GatedCancelReader {
            frames: vec![
                format!("{done}\n").into_bytes(),
                format!("{batch}\n").into_bytes(),
                format!("{cancels}\n").into_bytes(),
            ],
            next: 0,
            control: session.control.clone(),
            // The cancels land only once the worker is inside the run
            // member; the reader arms the barrier after the done
            // response, so "done" completed (and was pruned from
            // pending) before the batch unit starts.
            active_key: "s:run".to_owned(),
            wait_cancelled: None,
            release: None,
            holder: None,
            state: Some(session.state.clone()),
            arm_marker: Some(b"\"id\":\"done\"".to_vec()),
            output: output.clone(),
            marker: b"\"id\":\"tail\"".to_vec(),
            eof: false,
        };
        session.run(reader, SharedVec(output.clone())).unwrap();
        fixture.remove();

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let done_payload: Value =
            serde_json::from_str(lines.next().expect("describe response")).unwrap();
        assert_eq!(done_payload["id"], json!("done"));
        assert!(done_payload.get("result").is_some());
        let payload: Value = serde_json::from_str(lines.next().expect("batch response")).unwrap();
        let members = payload.as_array().expect("batch answers one array");
        assert_eq!(members.len(), 2, "every member must answer: {text}");
        assert_eq!(members[0]["id"], json!("run"));
        assert!(
            members[0].get("result").is_some(),
            "running member must complete normally: {text}"
        );
        assert_eq!(members[1]["id"], json!("tail"));
        assert!(members[1].get("result").is_some());
        assert!(lines.next().is_none(), "no extra output: {text}");
    }

    #[test]
    fn frame_over_limit_exits_nonzero() {
        // A frame over the input ceiling is a framing failure: one
        // -32001 response with id null, later bytes (the sentinel)
        // are never parsed, and the session exits non-zero (spec
        // iprange-jsonrpc-v1.md).
        let mut input = vec![b'x'; super::super::framing::INPUT_FRAME_LIMIT + 100];
        input.push(b'\n');
        input.extend_from_slice(
            b"{\"jsonrpc\":\"2.0\",\"id\":\"sentinel\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n",
        );
        let reader = StdinOpenReader {
            remaining: Box::leak(input.into_boxed_slice()),
        };
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let session = Session::new();
        let err = session.run(reader, SharedVec(output.clone())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let payload: Value =
            serde_json::from_str(lines.next().expect("one -32001 response")).unwrap();
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(
            payload["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
        assert_eq!(payload["error"]["message"], json!("frame over input limit"));
        assert!(
            lines.next().is_none(),
            "sentinel must be unanswered: {text}"
        );
        assert!(
            !text.contains("sentinel"),
            "bytes after the oversized frame must never be parsed: {text}"
        );
    }

    /// Reader driver for the frame-over-limit-with-in-flight-work
    /// test.
    ///
    /// Delivers the admitted unit's frame, then the oversized frame
    /// only after the worker installed the active member's key (the
    /// worker is blocked on the test's state-lock barrier inside that
    /// member), then EOF (unreachable in the error path: the reader
    /// loop stops at the frame-too-large event).
    struct FrameOverLimitGatedReader {
        frames: Vec<Vec<u8>>,
        next: usize,
        control: Arc<Mutex<SessionControl>>,
        active_key: String,
        eof: bool,
    }

    impl std::io::Read for FrameOverLimitGatedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for FrameOverLimitGatedReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.eof {
                return Ok(&[]);
            }
            if self.next < self.frames.len() {
                if self.next == self.frames.len() - 1 {
                    // The oversized frame must land while the worker
                    // is inside the admitted unit (blocked on the
                    // test's state-lock barrier), so the unit is
                    // guaranteed to still need the writer lock when
                    // shutdown joins the worker.
                    wait_until("active member key installed", || {
                        self.control
                            .lock()
                            .unwrap()
                            .active_keys
                            .contains(&self.active_key)
                    });
                }
                return Ok(&self.frames[self.next]);
            }
            self.eof = true;
            Ok(&[])
        }
        fn consume(&mut self, _amt: usize) {
            self.next += 1;
        }
    }

    #[test]
    fn frame_over_limit_with_admitted_work_drains_and_exits_nonzero() {
        // P1 regression: an oversized frame arriving while an admitted
        // unit executes must not hang the session. The -32001 write
        // must release the writer lock before shutdown() joins the
        // worker, so the worker flushes the admitted unit's factual
        // response (drain before close) and run() returns the framing
        // error (non-zero exit). Pre-fix run() held the writer guard
        // across the join and deadlocked: the worker could not flush
        // its response, so the session hung forever.
        let session = Session::new();
        let (release_tx, holder) = hold_state_lock(session.state.clone());

        let work = json!({
            "jsonrpc": "2.0", "id": "admitted",
            "method": "iprange.v1.system.describe", "params": {},
        });
        let mut oversized = vec![b'x'; super::super::framing::INPUT_FRAME_LIMIT + 1];
        oversized.push(b'\n');
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = FrameOverLimitGatedReader {
            frames: vec![format!("{work}\n").into_bytes(), oversized],
            next: 0,
            control: session.control.clone(),
            active_key: "s:admitted".to_owned(),
            eof: false,
        };

        // Pre-fix run() never returns (the worker needs the writer
        // lock the main loop holds while joining it), so run it on a
        // helper thread and fail on a timeout instead of hanging the
        // test binary.
        let output_for_run = output.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<io::Result<()>>();
        std::thread::spawn(move || {
            let _ = done_tx.send(session.run(reader, SharedVec(output_for_run)));
        });

        // Release the in-flight-handler barrier only after the -32001
        // response is on the wire: the admitted unit is then sure to
        // need the writer lock while shutdown() joins the worker.
        // Pre-fix the main loop still holds that lock, so the worker
        // cannot flush and the join never returns (the hang this test
        // reproduces); post-fix the guard is already dropped.
        wait_until("frame-too-large response written", || {
            output
                .lock()
                .unwrap()
                .windows(b"\"id\":null".len())
                .any(|window| window == b"\"id\":null")
        });
        let _ = release_tx.send(());
        holder.join().unwrap();

        let err = match done_rx.recv_timeout(std::time::Duration::from_secs(15)) {
            Ok(Ok(())) => panic!("frame-over-limit must fail run(), not succeed"),
            Ok(Err(err)) => err,
            Err(_) => panic!(
                "run() hung: oversized frame with admitted work in flight: deadlocked shutdown (writer lock held across worker join)"
            ),
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let mut lines = text.lines();
        let payload: Value =
            serde_json::from_str(lines.next().expect("-32001 response first")).unwrap();
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(
            payload["error"]["code"],
            json!(schema::TRANSPORT_FRAME_TOO_LARGE)
        );
        assert_eq!(payload["error"]["message"], json!("frame over input limit"));
        let drained: Value = serde_json::from_str(
            lines
                .next()
                .expect("admitted unit must answer before close"),
        )
        .unwrap();
        assert_eq!(drained["id"], json!("admitted"));
        assert!(
            drained.get("result").is_some(),
            "admitted unit must flush its factual response: {text}"
        );
        assert!(lines.next().is_none(), "no extra output: {text}");
    }

    #[test]
    fn broken_stdout_with_pipelined_input_terminates() {
        // P1 regression: a failing stdout plus pipelined input fills
        // the bounded events channel; the worker's terminal Fatal
        // report must never block the shutdown join.  Pre-fix run()
        // hung forever: the main loop stopped draining events and
        // joined the worker while the worker blocked sending Fatal
        // into the full channel.  A fresh session per iteration makes
        // the hang deterministic in at least one iteration pre-fix
        // and proves prompt, fatal termination post-fix.
        for iteration in 0..10 {
            let mut input = Vec::new();
            for id in 0..512 {
                input.extend_from_slice(
                    format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":\"{id}\",\"method\":\"iprange.v1.system.describe\",\"params\":{{}}}}\n"
                    )
                    .as_bytes(),
                );
            }
            let reader = std::io::BufReader::new(std::io::Cursor::new(input));
            let session = Session::new();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<io::Result<()>>();
            std::thread::spawn(move || {
                let _ = done_tx.send(session.run(reader, FailingWriter));
            });
            match done_rx.recv_timeout(std::time::Duration::from_secs(3)) {
                Ok(Ok(())) => {
                    panic!("iteration {iteration}: broken stdout must fail run(), not succeed")
                }
                Ok(Err(_)) => {}
                Err(_) => panic!(
                    "iteration {iteration}: run() hung after stdout failed with pipelined input"
                ),
            }
        }
    }

    #[test]
    fn idless_non_cancel_is_an_invalid_notification() {
        // Spec (D3 wave-10): an id-less non-cancel request is an
        // invalid notification: not executed, answered with one
        // -32600 whose id is null; the connection keeps serving.
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = ResponseAwareReader {
            input:
                b"{\"jsonrpc\":\"2.0\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n"
                    .to_vec(),
            delivered: false,
            output: output.clone(),
            marker: b"\"code\":-32600",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 1, "unexpected output: {text}");
        let value: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["error"]["code"], json!(schema::STD_INVALID_REQUEST));
        assert_eq!(value["id"], Value::Null);
    }

    #[test]
    fn batch_with_idless_member_is_rejected_as_a_whole() {
        // Spec (D3 wave-10): inside a batch, an id-less non-cancel
        // member rejects the WHOLE batch with one -32600 id:null and
        // healthy siblings are not executed.
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = ResponseAwareReader {
            input:
                b"[{\"jsonrpc\":\"2.0\",\"id\":\"ok1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}},{\"jsonrpc\":\"2.0\",\"method\":\"iprange.v1.system.describe\",\"params\":{}},{\"jsonrpc\":\"2.0\",\"id\":\"ok2\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}]\n"
                    .to_vec(),
            delivered: false,
            output: output.clone(),
            marker: b"\"code\":-32600",
        };
        let session = Session::new();
        session.run(reader, SharedVec(output.clone())).unwrap();
        let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 1, "unexpected output: {text}");
        let value: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["error"]["code"], json!(schema::STD_INVALID_REQUEST));
        assert_eq!(value["id"], Value::Null);
    }

    /// Reader that delivers one input line, then EOF after a fixed
    /// delay (used to hold the session open past the first response
    /// so a test can observe the mid-drain window).
    struct DelayedEofReader {
        input: Vec<u8>,
        delivered: bool,
        delay: std::time::Duration,
    }

    impl std::io::Read for DelayedEofReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.fill_buf()?.to_vec();
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for DelayedEofReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if !self.delivered {
                self.delivered = true;
                return Ok(&self.input);
            }
            std::thread::sleep(self.delay);
            Ok(&[])
        }
        fn consume(&mut self, amt: usize) {
            self.input.drain(..amt);
        }
    }

    #[test]
    fn signal_recorded_during_eof_drain_wins_over_exit_zero() {
        // A termination signal consumed while the worker is still
        // draining after EOF must make run() return Err even though
        // the EOF shutdown itself completes cleanly (the EOF branch
        // checks control.termination_signal after shutdown; D1
        // wave-10; the Go mid-drain helper test mirrors this).
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let reader = DelayedEofReader {
            input:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"d1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n"
                    .to_vec(),
            delivered: false,
            delay: std::time::Duration::from_millis(500),
        };
        let session = Session::new();
        let control = std::sync::Arc::clone(&session.control);
        let signal_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            control.lock().unwrap().termination_signal = Some(15);
        });
        let result = session.run(reader, SharedVec(output.clone()));
        signal_thread.join().unwrap();
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(err.to_string().contains("terminated by signal 15"));
    }

    /// Writer that blocks in `write` until released, standing in for
    /// a full undrained stdout pipe: the session worker wedges in
    /// `write` exactly like the production 64 KiB pipe with a reader
    /// that stopped reading. Releasing simulates the client draining
    /// again; the pending write then completes into the capture, so a
    /// test can also prove the abandoned worker finishes cleanly.
    #[derive(Clone)]
    struct WedgeWriter {
        output: Arc<Mutex<Vec<u8>>>,
        wedge: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl WedgeWriter {
        fn release(&self) {
            let (lock, cv) = &*self.wedge;
            *lock.lock().unwrap() = false;
            cv.notify_all();
        }
    }

    impl Write for WedgeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let (lock, cv) = &*self.wedge;
            let mut wedged = lock.lock().unwrap();
            while *wedged {
                wedged = cv.wait(wedged).unwrap();
            }
            self.output.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn eof_shutdown_is_bounded_while_the_writer_is_wedged() {
        // P2 (EOF-shutdown liveness): a client that closes stdin
        // while the worker is blocked writing to an undrained stdout
        // pipe must still get a prompt exit-zero session. Pre-fix
        // shutdown() joined the worker unboundedly and hung forever;
        // post-fix the final drain is bounded and EOF exits zero (the
        // response data is undeliverable, the transport is intact).
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let wedge = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let reader = PlainEofReader {
            remaining:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n",
        };
        let session = Session::new();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<io::Result<()>>();
        let run_output = output.clone();
        let run_wedge = wedge.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(session.run(
                reader,
                WedgeWriter {
                    output: run_output,
                    wedge: run_wedge,
                },
            ));
        });
        done_rx
            .recv_timeout(FINAL_DRAIN_GRACE + std::time::Duration::from_secs(3))
            .expect("EOF shutdown must return within the final-drain bound")
            .expect("EOF with undeliverable responses must exit zero");

        // The wedged worker unblocks once the writer drains (the
        // release simulates the client reading again) and finishes by
        // itself; the session already returned, so nothing may hang.
        WedgeWriter {
            output: output.clone(),
            wedge: wedge.clone(),
        }
        .release();
        wait_until("wedged response delivered after release", || {
            output
                .lock()
                .unwrap()
                .windows(b"\"id\":\"1\"".len())
                .any(|window| window == b"\"id\":\"1\"")
        });
    }

    #[test]
    fn fatal_shutdown_is_bounded_while_the_writer_is_wedged() {
        // The same P2 bound applies on the fatal path: a fatal
        // transport failure (here: a stdin read error) while the
        // worker is wedged on an undrained stdout pipe must still end
        // the session promptly and report the failure (the CLI exits
        // non-zero).
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let wedge = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let reader = ErrorAfterFrameReader {
            remaining:
                b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n",
        };
        let session = Session::new();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<io::Result<()>>();
        let run_output = output.clone();
        let run_wedge = wedge.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(session.run(
                reader,
                WedgeWriter {
                    output: run_output,
                    wedge: run_wedge,
                },
            ));
        });
        let err = done_rx
            .recv_timeout(FINAL_DRAIN_GRACE + std::time::Duration::from_secs(3))
            .expect("fatal shutdown must return within the final-drain bound")
            .expect_err("wedged fatal shutdown must report the transport failure");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            err.to_string().contains("final drain"),
            "fatal error must record the abandoned drain: {err}"
        );

        WedgeWriter {
            output: output.clone(),
            wedge: wedge.clone(),
        }
        .release();
        wait_until("wedged response delivered after release", || {
            output
                .lock()
                .unwrap()
                .windows(b"\"id\":\"1\"".len())
                .any(|window| window == b"\"id\":\"1\"")
        });
    }

    #[test]
    fn frame_over_limit_shutdown_is_bounded_while_the_writer_is_wedged() {
        // Session P2 (wave-19.18 integration review): an oversized
        // input frame arriving while the session writer is wedged on
        // an undrained stdout pipe must not hang the session. The
        // -32001 reply attempt is bounded, then the bounded final
        // drain abandons the wedged worker and run() returns the
        // framing failure (non-zero exit). Pre-fix the session loop
        // wrote -32001 synchronously before shutdown, so the
        // final-drain bound could never arm and the process leaked
        // until a signal killed it.
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let wedge = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let mut frames =
            b"{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"iprange.v1.system.describe\",\"params\":{}}\n"
                .to_vec();
        frames.extend_from_slice(&{
            let mut oversized = vec![b'x'; super::super::framing::INPUT_FRAME_LIMIT + 1];
            oversized.push(b'\n');
            oversized
        });
        let reader = PlainEofReader {
            remaining: Box::leak(frames.into_boxed_slice()),
        };
        let session = Session::new();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<io::Result<()>>();
        let run_output = output.clone();
        let run_wedge = wedge.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(session.run(
                reader,
                WedgeWriter {
                    output: run_output,
                    wedge: run_wedge,
                },
            ));
        });
        let err = done_rx
            .recv_timeout(FINAL_DRAIN_GRACE + FINAL_DRAIN_GRACE + std::time::Duration::from_secs(3))
            .expect("frame-over-limit shutdown must return within the bounded reply + drain window")
            .expect_err("wedged frame-over-limit must report the framing failure");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("frame over input limit"),
            "framing failure must be reported: {err}"
        );

        // The detached -32001 writer (and the abandoned worker when
        // it held the writer lock) unblocks once the writer drains;
        // the session already returned, so nothing may hang. When the
        // reply was the wedged write, releasing must let it land.
        WedgeWriter {
            output: output.clone(),
            wedge: wedge.clone(),
        }
        .release();
        wait_until("framing reply delivered after release", || {
            output
                .lock()
                .unwrap()
                .windows(b"frame over input limit".len())
                .any(|window| window == b"frame over input limit")
        });
    }

    #[test]
    fn handle_frame_reply_is_bounded_while_the_writer_lock_is_wedged() {
        // Session P2 (wave-19.18 integration review): every
        // session-loop reply write must be bounded, not only the
        // -32001 framing reply. A client that closed stdin without
        // reading can wedge the writer lock in write(2) while the
        // worker holds it, so a synchronous envelope-error reply
        // would sit ahead of shutdown and the process would leak.
        // This test wedges the lock deterministically (a holder
        // thread blocks in write(2)) and proves the envelope-error
        // reply returns the undeliverable transport failure within
        // the bounded grace instead of blocking forever.
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let wedge = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let writer: Arc<Mutex<FrameWriter<WedgeWriter>>> =
            Arc::new(Mutex::new(FrameWriter::new(WedgeWriter {
                output: output.clone(),
                wedge: wedge.clone(),
            })));
        // The holder thread locks the writer and blocks in write(2),
        // exactly like a worker wedged on a full undrained stdout.
        let holder_writer = Arc::clone(&writer);
        let holder = std::thread::spawn(move || {
            let mut w = holder_writer.lock().unwrap();
            let _ = w.write_line("wedged holder write");
        });
        // Make sure the holder owns the lock before the reply
        // attempt, so try_lock deterministically falls through to
        // the detached bounded delivery.
        wait_until("holder owns the wedged writer lock", || {
            writer.try_lock().is_err()
        });

        let mut session = Session::new();
        let reply_tx = test_reply_sink(&writer);
        let started = std::time::Instant::now();
        let err = handle_frame(&mut session, b"this is not json\n".to_vec(), &reply_tx)
            .expect_err("undeliverable envelope reply must be a transport failure");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("response undeliverable"),
            "reply must report the undeliverable grace: {err}"
        );
        assert!(
            started.elapsed() <= FINAL_DRAIN_GRACE + std::time::Duration::from_secs(2),
            "envelope reply must return within the bounded grace"
        );

        // The detached reply writer unblocks once the holder's write
        // finishes; the session already returned, so nothing may
        // hang.
        WedgeWriter {
            output: output.clone(),
            wedge: wedge.clone(),
        }
        .release();
        holder.join().expect("holder write completes");
        wait_until("envelope error delivered after release", || {
            output
                .lock()
                .unwrap()
                .windows(b"parse error:".len())
                .any(|window| window == b"parse error:")
        });
    }

    #[test]
    fn handle_frame_reply_is_bounded_when_the_pipe_is_full_and_the_lock_is_free() {
        // Wave-19.19 integration review: a client that stops reading
        // right after a completed worker response leaves the stdout
        // pipe full with the writer lock free. A reply written
        // synchronously on the free lock would then block the session
        // loop forever ahead of shutdown, leaking the process. Every
        // session-loop reply must stay bounded even when the lock is
        // free: the detached delivery must time out within
        // FINAL_DRAIN_GRACE and handle_frame must report the
        // undeliverable reply as a transport failure.
        let output: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let wedge = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let writer: Arc<Mutex<FrameWriter<WedgeWriter>>> =
            Arc::new(Mutex::new(FrameWriter::new(WedgeWriter {
                output: output.clone(),
                wedge: wedge.clone(),
            })));
        // The lock is free: nobody else holds the writer, exactly the
        // state after a completed worker response with the pipe full.
        assert!(
            writer.try_lock().is_ok(),
            "this test requires the free-lock state"
        );

        let mut session = Session::new();
        let reply_tx = test_reply_sink(&writer);
        let started = std::time::Instant::now();
        let err = handle_frame(&mut session, b"this is not json\n".to_vec(), &reply_tx)
            .expect_err("undeliverable reply on a full pipe must be a transport failure");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("response undeliverable"),
            "reply must report the undeliverable grace: {err}"
        );
        assert!(
            started.elapsed() <= FINAL_DRAIN_GRACE + std::time::Duration::from_secs(2),
            "reply must return within the bounded grace even with a free lock"
        );

        // Drain the pipe; the detached reply writer then lands the
        // envelope and the abandoned thread finishes.
        WedgeWriter {
            output: output.clone(),
            wedge: wedge.clone(),
        }
        .release();
        wait_until("envelope delivered after release", || {
            output
                .lock()
                .unwrap()
                .windows(b"parse error:".len())
                .any(|window| window == b"parse error:")
        });
    }
}
