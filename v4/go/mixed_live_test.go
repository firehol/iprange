//go:build linux && amd64

package iprangedb

// Cross-language live cooperation (SOW-0027 milestone 3 slice 3b): the
// Go parent spawns the Rust test binary as a child that opens the same
// live database with the Rust SDK (read, writer exclusion, pinned-read
// reclamation), and TestMixedLiveGoChild is the child entry the Rust
// parent spawns for the mirrored direction. Both parents are env-gated
// (IPRANGE_V4_MIXED_LIVE=1, documented in the conformance README) so
// plain suites stay fast; the battery is linux/amd64-only (recorded in
// SOW-0027).

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const (
	mixedLiveEnv       = "IPRANGE_V4_MIXED_LIVE"
	mixedGoChildMarker = "IPRANGE_V4_GO_MIXED_CHILD"
	mixedLiveDBEnv     = "IPRANGE_V4_MIXED_LIVE_DB"
	mixedLiveModeEnv   = "IPRANGE_V4_MIXED_LIVE_MODE"
	mixedChildTimeout  = 90 * time.Second
	mixedRustChildTest = "mixed_live_rust_child"
)

// rustMixedLiveBinary builds the Rust mixed_live test binary with cargo
// (incremental; the build cache keeps repeat runs cheap) and returns its
// executable path, or ok=false when the toolchain is unavailable.
func rustMixedLiveBinary(t *testing.T) (string, bool) {
	t.Helper()
	if _, err := exec.LookPath("cargo"); err != nil {
		t.Log("mixed_live: cargo toolchain not found; skipping the Rust-child direction")
		return "", false
	}
	ctx, cancel := context.WithTimeout(context.Background(), mixedChildTimeout*2)
	defer cancel()
	cmd := exec.CommandContext(ctx, "nice", "cargo", "test",
		"--manifest-path", filepath.Join("..", "rust", "Cargo.toml"),
		"--test", "mixed_live", "--no-run", "--message-format=json")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("cargo test --no-run mixed_live failed: %v\n%s", err, out)
	}
	var binary string
	for _, line := range strings.Split(string(out), "\n") {
		if line == "" {
			continue
		}
		var msg struct {
			Reason string `json:"reason"`
			Target struct {
				Name string `json:"name"`
			} `json:"target"`
			Executable string `json:"executable"`
		}
		if err := json.Unmarshal([]byte(line), &msg); err != nil {
			continue
		}
		if msg.Reason == "compiler-artifact" && msg.Target.Name == "mixed_live" && msg.Executable != "" {
			binary = msg.Executable
		}
	}
	if binary == "" {
		t.Fatal("cargo did not report the mixed_live test executable")
	}
	return binary, true
}

// runRustChild spawns one Rust child entry with the mode environment and
// returns the command (the caller waits or streams READY).
func runRustChild(binary, dbPath, mode string) *exec.Cmd {
	cmd := exec.Command(binary, "--ignored", "--exact", mixedRustChildTest, "--test-threads=1", "--nocapture", "--quiet")
	cmd.Env = append(os.Environ(), mixedLiveDBEnv+"="+dbPath, mixedLiveModeEnv+"="+mode)
	return cmd
}

// finishChild closes the child stdin (releasing a pinned child), waits
// for a clean exit, and fails the parent otherwise.
func finishChild(t *testing.T, cmd *exec.Cmd, stdin io.WriteCloser, label string) {
	t.Helper()
	if stdin != nil {
		if err := stdin.Close(); err != nil {
			t.Fatalf("%s: close child stdin: %v", label, err)
		}
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("%s: rust child failed: %v", label, err)
		}
	case <-time.After(mixedChildTimeout):
		_ = cmd.Process.Kill()
		t.Fatalf("%s: rust child timed out", label)
	}
}

// goFabricationBinary builds one internal-package v4work test binary
// (the crash-fabrication child for the reservation and transition
// modes; the Rust side runs its counterparts from the lib's own
// unit-test binary). fault.Crash is v4work-only, so the fabricator
// child must be a v4work build; go test -c keeps the build cached.
func goFabricationBinary(t *testing.T, pkg, name string) string {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), mixedChildTimeout*2)
	defer cancel()
	bin := filepath.Join(t.TempDir(), name)
	cmd := exec.CommandContext(ctx, "nice", "go", "test", "-c", "-tags", "v4work", "-o", bin, pkg)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("go test -c -tags v4work %s failed: %v\n%s", pkg, err, out)
	}
	return bin
}

// runGoFabricationChild runs one v4work crash-fabrication child with
// the named crash point (Rust fault.rs code 86) and the given extra
// environment, requiring a clean crash exit. The IPRANGE_V4_TEST_* and
// IPRANGE_V4_PUBLICATION_CRASH_* variables are scrubbed first so no
// parent fault state leaks into the child (mirrors the same-language
// reservation/lifecycle crash helpers).
func runGoFabricationChild(t *testing.T, binary, test, point string, env ...string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), mixedChildTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, binary, "-test.run="+test)
	clean := make([]string, 0, len(os.Environ()))
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "IPRANGE_V4_TEST_") || strings.HasPrefix(kv, "IPRANGE_V4_PUBLICATION_CRASH_") {
			continue
		}
		clean = append(clean, kv)
	}
	childEnv := append([]string{"IPRANGE_V4_TEST_CRASH_AT=" + point}, env...)
	cmd.Env = append(clean, childEnv...)
	err := cmd.Run()
	var exit *exec.ExitError
	if !errors.As(err, &exit) || exit.ExitCode() != 86 {
		t.Fatalf("go fabrication child at %s: err=%v, want exit 86", point, err)
	}
}

// TestMixedLiveRustChild is the Go parent of the Rust child battery:
// generation read-back, writer exclusion with a held Go writer, and
// pinned-read reclamation across languages.
func TestMixedLiveRustChild(t *testing.T) {
	if os.Getenv(mixedLiveEnv) != "1" {
		t.Skip("mixed_live is explicit: set IPRANGE_V4_MIXED_LIVE=1")
	}
	binary, ok := rustMixedLiveBinary(t)
	if !ok {
		t.Skip("rust toolchain missing")
	}
	t.Run("reader", func(t *testing.T) {
		main := liveGenPath(t, "go-parent-reader")
		createDirectLive(t, main)
		w := openWriter(t, main)
		commitDirect(t, w, 10, 30, 1) // generation 2
		w = openWriter(t, main)
		commitDirect(t, w, 12, 18, 2) // generation 3
		closeWriter(t, w)
		cmd := runRustChild(binary, main, "reader")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust reader child failed: %v", err)
		}
	})
	t.Run("exclusion", func(t *testing.T) {
		main := liveGenPath(t, "go-parent-exclusion")
		createDirectLive(t, main)
		w := openWriter(t, main)
		commitDirect(t, w, 10, 30, 1)
		w = openWriter(t, main)
		// The Go writer stays open: the Rust child must be excluded.
		cmd := runRustChild(binary, main, "exclusion")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust exclusion child failed: %v", err)
		}
		closeWriter(t, w)
	})
	t.Run("pinned", func(t *testing.T) {
		main := liveGenPath(t, "go-parent-pinned")
		createDirectLive(t, main)
		w := openWriter(t, main)
		commitDirect(t, w, 10, 30, 1) // generation 2, pinned by the child
		w = openWriter(t, main)
		cmd := runRustChild(binary, main, "pinned")
		stdin, err := cmd.StdinPipe()
		if err != nil {
			t.Fatal(err)
		}
		stdout, err := cmd.StdoutPipe()
		if err != nil {
			t.Fatal(err)
		}
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		ready := make(chan error, 1)
		go func() {
			scanner := bufio.NewScanner(stdout)
			for scanner.Scan() {
				if scanner.Text() == "READY" {
					ready <- nil
					return
				}
			}
			ready <- fmt.Errorf("rust child exited before READY: %v", scanner.Err())
		}()
		select {
		case err := <-ready:
			if err != nil {
				t.Fatal(err)
			}
		case <-time.After(mixedChildTimeout):
			_ = cmd.Process.Kill()
			t.Fatal("rust pinned child never became ready")
		}
		commitDirect(t, w, 12, 18, 2) // generation 3 retires generation 2
		w = openWriter(t, main)
		result, err := w.Reclaim(10, 10_000, nil)
		if err != nil {
			t.Fatal(err)
		}
		if result.Outcome != ReclaimOutcomeNoChange {
			t.Fatalf("reclaim while rust reader pinned = %v, want NoChange", result.Outcome)
		}
		// A second replacement (generation 4) keeps the stale slot
		// pinned: the stale-slot reservation must survive repeated
		// sidecar replacements in the foreign language.
		commitDirect(t, w, 20, 40, 3)
		w = openWriter(t, main)
		result, err = w.Reclaim(10, 10_000, nil)
		if err != nil {
			t.Fatal(err)
		}
		if result.Outcome != ReclaimOutcomeNoChange {
			t.Fatalf("reclaim while rust reader pinned after second replacement = %v, want NoChange", result.Outcome)
		}
		finishChild(t, cmd, stdin, "pinned")
		result, err = w.Reclaim(10, 10_000, nil)
		if err != nil {
			t.Fatal(err)
		}
		if result.Outcome == ReclaimOutcomeNoChange {
			t.Fatal("reclaim after rust reader release stayed blocked")
		}
		closeWriter(t, w)
	})
	t.Run("sidecar", func(t *testing.T) {
		main := liveGenPath(t, "go-parent-sidecar")
		createDirectLive(t, main)
		w := openWriter(t, main)
		commitDirect(t, w, 10, 30, 1) // generation 2
		w = openWriter(t, main)
		sidecar := func() []byte {
			bytes, err := os.ReadFile(main + ".readers")
			if err != nil {
				t.Fatal(err)
			}
			if len(bytes) != 4192 {
				t.Fatalf("sidecar length = %d, want 4192 (capacity 4 slots)", len(bytes))
			}
			return bytes[4096:4160]
		}
		first := sidecar()
		// A new completion record must not mask missing reader registration.
		r, err := OpenLiveReader(main, nil)
		if err != nil {
			t.Fatal(err)
		}
		commitDirect(t, w, 12, 18, 2) // generation 3
		second := sidecar()
		if bytes.Equal(first, second) {
			t.Fatal("missing pinned reader slot")
		}
		if _, err := r.Close(); err != nil {
			t.Fatal(err)
		}
		closeWriter(t, w)
		cmd := runRustChild(binary, main, "reader")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust reader child after sidecar replacement failed: %v", err)
		}
	})
	t.Run("resolve", func(t *testing.T) {
		main := liveGenPath(t, "go-parent-resolve")
		createDirectLive(t, main)
		w := openWriter(t, main)
		commitOneLive(t, w, 7) // generation 2
		w = openWriter(t, main)
		committed := commitOneLive(t, w, 8) // generation 3
		closeWriter(t, w)
		// Classify the canonical attempt set with this SDK first; the
		// Rust child commits its own generation on the same database and
		// must classify the identical set.
		resolved, err := ResolveCommit(main, committed, CommitResolutionModeLive, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Resolution != CommitResolutionCommitted || resolved.LocalFileRelation != LocalFileRelationSameLocalFile {
			t.Fatalf("correct resolution = %+v, want Committed/SameLocalFile", resolved)
		}
		wrongNonce := alteredCommitAttempt(committed, committed.AttemptedTransactionID, [16]byte{0x55})
		resolved, err = ResolveCommit(main, wrongNonce, CommitResolutionModeLive, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Resolution != CommitResolutionNotCommitted {
			t.Fatalf("wrong-nonce resolution = %v, want NotCommitted", resolved.Resolution)
		}
		oldUnknown := alteredCommitAttempt(committed, 1, [16]byte{0x66})
		resolved, err = ResolveCommit(main, oldUnknown, CommitResolutionModeLive, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Resolution != CommitResolutionSupersededUnknown {
			t.Fatalf("old-unknown resolution = %v, want SupersededUnknown", resolved.Resolution)
		}
		cmd := runRustChild(binary, main, "resolve")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust resolve child failed: %v", err)
		}
	})
	t.Run("snapshot", func(t *testing.T) {
		main := liveGenPath(t, "go-parent-snap")
		createDirectLive(t, main)
		w := openWriter(t, main)
		commitDirect(t, w, 10, 20, 7) // generation 2
		closeWriter(t, w)
		dest := filepath.Join(t.TempDir(), "cross-snapshot.iprdb")
		result, err := SnapshotTo(main, SnapshotSourceLive, dest, PolicyFailIfExists, &SnapshotBudget{
			MaxHeapBytes:   32 << 20,
			MaxOutputPages: 200_000,
			MaxOpenFiles:   3,
		}, nil)
		if err != nil {
			t.Fatal(err)
		}
		if result.Publication.Publication != PublicationPublished {
			t.Fatalf("snapshot status = %v, want published", result.Publication.Publication)
		}
		cmd := exec.Command(binary, "--ignored", "--exact", mixedRustChildTest, "--test-threads=1", "--nocapture", "--quiet")
		cmd.Env = append(os.Environ(), mixedLiveDBEnv+"="+main, mixedLiveModeEnv+"=snapshot", "IPRANGE_V4_MIXED_LIVE_SNAPSHOT="+dest)
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust snapshot child failed: %v", err)
		}
	})
	t.Run("reservation", func(t *testing.T) {
		// Go prepares one SHA-512-bound canonical publication
		// reservation (crash child at publication.after_reservation_
		// directory_sync); the Rust child must inspect and resolve it.
		main := liveGenPath(t, "go-parent-reservation")
		pubBin := goFabricationBinary(t, "./internal/publication", "publication.test")
		runGoFabricationChild(t, pubBin, "^TestReservationCrashChild$",
			"publication.after_reservation_directory_sync",
			"IPRANGE_V4_PUBLICATION_CRASH_ACTION=reserve",
			"IPRANGE_V4_PUBLICATION_CRASH_PATH="+main)
		cmd := runRustChild(binary, main, "reservation")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust reservation child failed: %v", err)
		}
	})
	t.Run("transition", func(t *testing.T) {
		// Go prepares one live creating intermediate (crash child at
		// create.after_sidecar_sync: main absent, sidecar creating);
		// the Rust child must roll back to a clean absent state.
		main := liveGenPath(t, "go-parent-transition")
		liveBin := goFabricationBinary(t, "./internal/live", "live.test")
		runGoFabricationChild(t, liveBin, "^TestLiveCrashChild$", "create.after_sidecar_sync",
			"IPRANGE_V4_TEST_ACTION=create",
			"IPRANGE_V4_TEST_PATH="+main)
		cmd := runRustChild(binary, main, "transition")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust transition child failed: %v", err)
		}
	})
	t.Run("transition-ready", func(t *testing.T) {
		// Go prepares one live ready intermediate (crash child at
		// create.after_ready_sync: main complete, sidecar ready); the
		// Rust child must complete and open the created database.
		main := liveGenPath(t, "go-parent-transition-ready")
		liveBin := goFabricationBinary(t, "./internal/live", "live.test")
		runGoFabricationChild(t, liveBin, "^TestLiveCrashChild$", "create.after_ready_sync",
			"IPRANGE_V4_TEST_ACTION=create",
			"IPRANGE_V4_TEST_PATH="+main)
		cmd := runRustChild(binary, main, "transition-ready")
		cmd.Stdout = os.Stderr
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("rust transition-ready child failed: %v", err)
		}
	})
}

// TestMixedLiveGoChild is the child entry the Rust parent spawns
// (mode via IPRANGE_V4_MIXED_LIVE_MODE); a normal suite run skips it.
func TestMixedLiveGoChild(t *testing.T) {
	if os.Getenv(mixedGoChildMarker) != "1" {
		t.Skip("mixed_live child entry: spawned by the Rust parent")
	}
	dbPath := os.Getenv(mixedLiveDBEnv)
	if dbPath == "" {
		t.Fatal("mixed_live child: missing DB env")
	}
	switch os.Getenv(mixedLiveModeEnv) {
	case "owner-counts":
		installWorkerForTest(t)
		result, failure := Validate(dbPath, ValidationModeLiveCurrent, HeapOnly(1<<20, 2), nil, SinkFunc(func(f *ValidationFinding) (ValidationSinkControl, error) {
			t.Errorf("unexpected finding %v", f)
			return SinkContinue, nil
		}))
		if failure != nil || result == nil || !result.Valid {
			t.Fatalf("validate %v %v", result, failure)
		}
		w := openTestGeneration(t, dbPath)
		tx, err := w.BeginMembershipTransaction(NewCancellationToken())
		if err != nil {
			t.Fatal(err)
		}
		feed, err := tx.EnsureFeed(feedName(t, "alpha"))
		if err != nil {
			t.Fatal(err)
		}
		if changed, err := tx.ApplyFeedV4(30, 30, feed, MembershipUnion); err != nil || !changed {
			t.Fatal(changed, err)
		}
		if result, err := tx.Commit(); err != nil || result.Status != CommitCommitted {
			t.Fatal(result, err)
		}
	case "reader":
		r, err := OpenLiveReader(dbPath, nil)
		if err != nil {
			t.Fatal(err)
		}
		info, err := r.Info()
		if err != nil {
			t.Fatal(err)
		}
		if info.TransactionID != 3 {
			t.Fatalf("reader transaction id = %d, want 3", info.TransactionID)
		}
		for probe, want := range map[IPv4]uint32{15: 2, 19: 1, 22: 1} {
			got, ok, err := r.LookupDirectV4(probe)
			if err != nil || !ok || got != want {
				t.Fatalf("lookup %d = %d ok %v err %v, want %d", probe, got, ok, err, want)
			}
		}
		if _, err := r.Close(); err != nil {
			t.Fatal(err)
		}
	case "exclusion":
		r, err := OpenLiveReader(dbPath, nil)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := r.Info(); err != nil {
			t.Fatal(err)
		}
		_, err = OpenLiveWriter(dbPath, DefaultBudget(), nil)
		if !isPubCode(err, ErrorWriterBusy) {
			t.Fatalf("second writer open = %v, want ErrorWriterBusy", err)
		}
		if _, err := r.Close(); err != nil {
			t.Fatal(err)
		}
	case "pinned":
		r, err := OpenLiveReader(dbPath, nil)
		if err != nil {
			t.Fatal(err)
		}
		info, err := r.Info()
		if err != nil {
			t.Fatal(err)
		}
		if info.TransactionID != 2 {
			t.Fatalf("pinned reader transaction id = %d, want 2", info.TransactionID)
		}
		for probe, want := range map[IPv4]uint32{15: 1, 19: 1} {
			got, ok, err := r.LookupDirectV4(probe)
			if err != nil || !ok || got != want {
				t.Fatalf("pinned lookup %d = %d ok %v err %v, want %d", probe, got, ok, err, want)
			}
		}
		fmt.Println("READY")
		os.Stdout.Sync()
		if _, err := io.Copy(io.Discard, os.Stdin); err != nil {
			t.Fatalf("pinned hold: %v", err)
		}
		// The pinned generation must survive the Rust parent's
		// generation 3 and its first reclamation.
		for probe, want := range map[IPv4]uint32{15: 1, 19: 1} {
			got, ok, err := r.LookupDirectV4(probe)
			if err != nil || !ok || got != want {
				t.Fatalf("pinned post-hold lookup %d = %d ok %v err %v, want %d", probe, got, ok, err, want)
			}
		}
		if _, err := r.Close(); err != nil {
			t.Fatal(err)
		}
	case "resolve":
		// The parent committed generation 2 on this live database and
		// resolved the canonical attempt set with its SDK. Commit our
		// own generation 3 on the same database and classify the
		// identical set: the two SDKs must agree.
		w := openWriter(t, dbPath)
		commitOneLive(t, w, 5)
		w = openWriter(t, dbPath)
		committed := commitOneLive(t, w, 6)
		closeWriter(t, w)
		resolved, err := ResolveCommit(dbPath, committed, CommitResolutionModeLive, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Resolution != CommitResolutionCommitted || resolved.LocalFileRelation != LocalFileRelationSameLocalFile {
			t.Fatalf("correct resolution = %+v, want Committed/SameLocalFile", resolved)
		}
		wrongNonce := alteredCommitAttempt(committed, committed.AttemptedTransactionID, [16]byte{0x55})
		resolved, err = ResolveCommit(dbPath, wrongNonce, CommitResolutionModeLive, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Resolution != CommitResolutionNotCommitted {
			t.Fatalf("wrong-nonce resolution = %v, want NotCommitted", resolved.Resolution)
		}
		oldUnknown := alteredCommitAttempt(committed, 1, [16]byte{0x66})
		resolved, err = ResolveCommit(dbPath, oldUnknown, CommitResolutionModeLive, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Resolution != CommitResolutionSupersededUnknown {
			t.Fatalf("old-unknown resolution = %v, want SupersededUnknown", resolved.Resolution)
		}
	case "snapshot":
		// The parent snapshotted a live database through its public
		// snapshot path; open the compact output with our reader.
		snapshotPath := os.Getenv("IPRANGE_V4_MIXED_LIVE_SNAPSHOT")
		if snapshotPath == "" {
			t.Fatal("mixed_live snapshot child: missing snapshot env")
		}
		r, err := OpenImmutable(snapshotPath)
		if err != nil {
			t.Fatal(err)
		}
		info, err := r.Info()
		if err != nil {
			t.Fatal(err)
		}
		if info.TransactionID != 2 {
			t.Fatalf("snapshot transaction id = %d, want 2", info.TransactionID)
		}
		got, ok, err := r.LookupDirectV4(IPv4(15))
		if err != nil || !ok || got != 7 {
			t.Fatalf("snapshot lookup 15 = %d ok %v err %v, want 7", got, ok, err)
		}
		if err := r.Close(); err != nil {
			t.Fatal(err)
		}
	case "reservation":
		// The parent (Rust) prepared one canonical SHA-512-bound
		// publication reservation; inspect and resolve it here.
		inspected, err := InspectPublicationResidue(dbPath, nil)
		if err != nil {
			t.Fatal(err)
		}
		if inspected.Coordination != PublicationResidueCoordinationPublicationReservation {
			t.Fatalf("residue coordination = %v, want publication reservation", inspected.Coordination)
		}
		if inspected.Publication == nil {
			t.Fatal("residue publication facts missing")
		}
		resolved, err := ResolvePublication(dbPath, nil, PublicationResolutionComplete, nil)
		if err != nil {
			t.Fatal(err)
		}
		if resolved.Publication != PublicationPublished {
			t.Fatalf("resolve status = %v, want published", resolved.Publication)
		}
		if resolved.DestinationContent != DestinationContentDesired {
			t.Fatalf("destination content = %v, want desired", resolved.DestinationContent)
		}
		r, err := OpenImmutable(dbPath)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := r.Info(); err != nil {
			t.Fatal(err)
		}
		if err := r.Close(); err != nil {
			t.Fatal(err)
		}
	case "transition":
		// The parent (Rust) prepared one live creating intermediate;
		// rolling it back must leave a clean absent state.
		recovered, err := ResolveInterruptedLiveTransition(dbPath, LiveTransitionResolutionRollback, nil)
		if err != nil {
			t.Fatal(err)
		}
		if recovered.Status != LiveResidueStatusRemoved {
			t.Fatalf("recovery status = %v, want removed", recovered.Status)
		}
		if _, err := os.Lstat(dbPath); !os.IsNotExist(err) {
			t.Fatalf("main present after rollback: %v", err)
		}
		if _, err := os.Lstat(dbPath + ".readers"); !os.IsNotExist(err) {
			t.Fatalf("sidecar present after rollback: %v", err)
		}
	case "transition-ready":
		// The parent (Rust) prepared one live ready intermediate;
		// completing it must produce an openable generation-1 database.
		recovered, err := ResolveInterruptedLiveTransition(dbPath, LiveTransitionResolutionComplete, nil)
		if err != nil {
			t.Fatal(err)
		}
		if recovered.Status != LiveResidueStatusReady && recovered.Status != LiveResidueStatusCompleted {
			t.Fatalf("recovery status = %v, want ready or completed", recovered.Status)
		}
		r, err := OpenLiveReader(dbPath, nil)
		if err != nil {
			t.Fatal(err)
		}
		info, err := r.Info()
		if err != nil {
			t.Fatal(err)
		}
		if info.TransactionID != 1 {
			t.Fatalf("ready database transaction id = %d, want 1", info.TransactionID)
		}
		if _, err := r.Close(); err != nil {
			t.Fatal(err)
		}
	default:
		t.Fatalf("unknown mixed_live mode %q", os.Getenv(mixedLiveModeEnv))
	}
}

// ---- shared live helpers (mixed battery only) ----

func liveGenPath(t *testing.T, label string) string {
	t.Helper()
	return filepath.Join(t.TempDir(), "mixed-"+label+".iprdb")
}

func createDirectLive(t *testing.T, path string) {
	t.Helper()
	tag, err := NewValueTag([]byte("asn"))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := CreateLive(path, AddressFamilyIPv4, ValueKindDirect, StructureKindNone, tag, 4, nil, true); err != nil {
		t.Fatal(err)
	}
}

func openWriter(t *testing.T, path string) *LiveWriter {
	t.Helper()
	w, err := OpenLiveWriter(path, DefaultBudget(), nil)
	if err != nil {
		t.Fatal(err)
	}
	return w
}

func commitDirect(t *testing.T, w *LiveWriter, from, to, value uint32) {
	t.Helper()
	tx, err := w.BeginDirect(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.AssignV4(IPv4(from), IPv4(to), value); err != nil {
		t.Fatal(err)
	}
	res, err := tx.Commit()
	if err != nil || res.Status != CommitCommitted {
		t.Fatalf("commit = %+v err %v", res, err)
	}
}

func closeWriter(t *testing.T, w *LiveWriter) {
	t.Helper()
	if _, err := w.Close(); err != nil {
		t.Fatal(err)
	}
}
