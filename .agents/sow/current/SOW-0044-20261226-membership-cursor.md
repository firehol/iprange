# SOW-0044 - Ordered Rust membership cursors

## Status

Status: in-progress

## Requirements

Decision 76A requires public ordered IPv4 and IPv6 membership ranges on pinned immutable and live readers for exact single-pass comparison in update-ipsets SOW-0137.

## Analysis

Direct cursors already traverse the canonical range tree. Projecting one named feed per pass repeats that traversal. Membership IDs are private and structured tables also have a feed catalog.

## Pre-Implementation Gate

Status: ready

Problem / root-cause model: no native whole-membership cursor.
Evidence reviewed: generation reader, range cursor, membership views, C adapter and v4 cursor rules.
Affected contracts and surfaces: additive Rust API only.
Existing patterns to reuse: direct cursor movement and membership lookup validation.
Risk and blast radius: preserve pinning, owner checks, error kinds and allocation-free steps.
Sensitive data handling plan:
synthetic fixtures only.
Implementation plan: return inclusive bounds and lazy views, never IDs.
Validation plan: seek, empty, both families, live snapshots, wrong kind, workspace gates and consumer.
Artifact impact plan: document public interface in engine spec and SDK docs.
Open decisions: none.

## Implications And Decisions

No file format, C ABI, Go, dependency or writer changes.

## Plan

Expose, test and verify the cursor before consumer integration.

## Execution Log

### 2026-12-26

User approved 76A.

## Validation

Sensitive data gate:
Inspect fixtures and reports for provider URLs, private values and host-specific paths before sharing.

The all-feature locked workspace run passed 1129 tests, eight ignored. Architecture, mmap storage and runtime, four-target source graph and the 71-row optimized update_ipsets smoke run passed. The ingester release build used the native cursor to reconcile 13419025 central ranges with 412 sets. The first restricted test run missed the v4-fixture example. The full workspace command built it and passed.

The locked no-default-features workspace also passed. Both debug runs used
the standard cargo test selection and the benchmark ran separately in release.
The SDK SOW audit is clean. Workspace formatting differences remain in legacy
sources including C API tests. Strict Clippy stops at the unchanged build.rs
line 35 and strict docs at legacy/options.rs lines 100 and 101, as in SOW-0043.

## Outcome

Native cursors and consumer integration verified privately. Awaiting checkpoint.

## Lessons Extracted

Build the matching worker with the SDK before integration measurements.

## Followup

No change to the paused signing work.

## Regression Log

No cursor regressions observed.

### Consumer integration follow-up — 94B

The user approved read-only API access to pinned live membership and
first-seen cursors independent of the writer. Isolate writable registration
in a dedicated directory. Preserve the mandatory canonical sidecar guard
against immutable opens and old readers. Test default and separate layout,
creator and identity checks, ambiguity and missing registrations, reader and
writer overlap, and restart without the writer. Only internal reviewers.

94B implementation: Linux offline exchange under exclusive lifetime lock, with a guarded adjacent directory encoding ancestor depth and registration identity. Resolve exactly one file under .iprange-readers, validate both identities and refuse fallback. Other layouts unchanged.

Linux guarded registration implemented in live_lifecycle/registry.rs.
The ordinary adjacent layout stays valid. A directory marker resolves one
sidecar by bounded ancestor depth and identity. Exclusive offline exchange
preserves the guard and one coordination inode. Snapshot permission discovery
uses the same resolution. A 0400 main file works with the shared policy used
by the ingester. Protected files still require mode 0600. Twelve round-trip
and six transition tests pass. Offline reset expects adjacent files.

### 116 — single-pass comparison consumer

The user approved optimizing the all-feed comparison. Extend the pinned
Rust membership scope with a target aggregation returning the scoped
exclusive count alongside existing sink batches. Reuse scope decoding and
cardinality checks. Combine repeated membership tokens in bounded private
scratch, flushing collisions exactly and streaming when the budget is small.
Preserve existing APIs, heap limits, cancellation, on-disk format and ABI.
Validate both families, singleton and triple intersections, sparse repeats,
budget fallback and equality against prior real-data responses.

116 implementation. Target aggregation charges a direct-mapped table to
the scope budget and accumulates only actual peers. Whole-catalog decoding
now checks even inactive words, including sparse catalogs. The one-pass
test counts two decodes for 1024 alternating ranges. Tests cover exclusive
counts, triple overlap, empty feeds, low budgets and full IPv6 space.
An initial workspace test run overlapped a source formatting edit and
reported an SDK worker mismatch. Rebuilt the worker and v4-fixture against
the final sources before repeating the matrices. All-features passed 1130
with eight ignored. Architecture, mmap storage and runtime, four-target
source graph and 71 optimized smoke cases passed. Debug workspace tests
run separately from release smoke. Existing strict workspace formatting,
Clippy and docs failures include iprange-capi/src/tests.rs, build.rs:35
and legacy/options.rs:100–101. Ordinary all-target SDK Clippy reported
no warnings on the changed paths.

The no-default-features matrix also passed 1130 with eight ignored.

### 117 — reuse all-feed comparisons

Extend the same Rust aggregation with caller-supplied exclusive counts
in catalog order. Use bounded membership grouping for this path only,
maintain the existing sink order, validate output length before scanning,
and retain existing aggregation contracts. Check scoped totals, triples,
full IPv6 and equivalence to target results. No persistent format change.

117 verified in both workspace feature matrices (1130 tests each, eight
ignored), four-target source graph, architecture, mmap storage and runtime,
71 optimized smoke cases and strict SDK documentation. SDK all-target Clippy
has prior warnings outside these changes. The consumer verified every pair
bidirectionally on 413 feeds and compared 30 complete prior responses.

### 150A — observe first-seen additions during comparison

The user approved removing the extra scan of all survivors for each
small addition. Extend the existing Rust first-seen sink with an optional
synchronous addition callback on inclusive ranges, both address families.
The timestamp policy already distinguishes new coverage. Default no-op
preserves closure consumers, C and RPC. No disk or wire changes. Propagate
errors before commit. The ingester bounds captured additions and falls back
to the existing validated scan on overflow or replay. Test survivors,
both endpoints, error atomicity, direct workflows, SDK and source graph.
Validate consumer delta counts and recovery. Update Rust guidance and engine
spec. Use internal read-only review only per user instruction.

150A validation. Twelve direct workflow tests passed including explicit
abort cause and surviving reader data. SDK all features passed 641 tests,
eight ignored. Four-target graph passed with 539 sources. Internal review
requested scan-count and abort evidence. The revised tests show the +1
central path scans zero rows, replay scans 4098, and an overflowing cache
falls back cleanly. The callback has no additional allocation.

### 156A — single-sync close and recovery design

The user approved designing and validating one sync on close, including
reader changes. Investigate existing APIs, recovery and page reuse before
choosing the new protocol. Use a private synthetic failure fixture to
check whether the current header can select incomplete data on a reordered
write. No installed database or running service changes until the revised
protocol and required compatibility policy are resolved and validated.

156A evidence, 2026-12-30. Private synthetic direct IPv4 pair. Two copies
of the same initialized database wrote [10,20] with values 111 and 222
respectively. Both allocated page 2 with born_txn 2. Substitute the intact
first page at that position in the second image without changing either
header. Rust returned Ok(Some(111)), Go returned 111,true,nil for 15,
both at transaction 2. Control returned 222. This models storage reordering
under the proposed single barrier, not a crash of the existing writer.
A page CRC and transaction number alone cannot reject that page.

Independent reviews confirmed Rust and Go commit APIs can publish multiple
times on one handle. Tests deliberately pin a new reader between commits.
The current O(1) two-header open has no proof for changed pages. Preserving
durability requires both a new proof and an explicit publication boundary.

Design questions surfaced before production implementation. Section 4
reserves all spare header bytes. Section 14.2 makes close abort and the
public Go regression tests allow multiple durable commits before close.
Proposed direction for user review: explicit publish-and-close consuming a
single draft, explicit abort on error, in-place changed-page evidence
including allocator state and a completion hint written after sync. Never
trust missing or mismatched evidence. If completion cannot be proved,
verify under exclusive coordination before exposing or recycling any
page. A failed verification alone cannot authorize rollback of previously
acknowledged data. Alternative: independently stage each full file and
publish by durable rename, at the cost of directory sync and copy support.
Unchanged existing publication contract remains in service pending choice.

### 157A — in-place single-sync protocol

User chose changed-page evidence and coordinated readers over replacing
the main file. First validate a versioned recovery record independently
of production opens. Bind database, generation, attempt nonce, file length,
physical page numbers and sealed contents. Model a forward chain through
final dirty pages using the three redundant header bytes and high level
byte. No extra mapped pages or whole-page buffers. Recovery must bound
work by the declared count and physical extent and reject wrong attempts,
omissions, stale data and torn pages before reader admission or page reuse.
Keep the prototype outside release paths until recovery, abrupt writer
death, cross-language tests and lifecycle migration are settled.

157A prototype evidence. Four focused Rust tests passed with the Go
child enabled (0.24 s excluding compilation). Go checked the chain, changed
the commit nonce, resealed the record and returned it to Rust. Rejection
covered stale same-transaction pages, sampled damage at 512-byte intervals,
truncation, a cycle with valid page CRC and mismatched metadata with valid
header CRC. The fixture enumerates newly created pages as an independent
oracle. This is neither a production dirty-chain implementation nor a test
of durability under power failure. No runtime or service changed.

Pending 158. The public writer can commit twice with a reader between
commits (v4/go/live_writer_public_test.go lines 577–603). Existing Rust
close aborts unpublished work. Resolve whether to retire reusable durable
commits or preserve them as an explicit exception before changing APIs.

Independent parity review corrections passed. Five Rust tests (0.21 s),
including the Go child, plus the standalone Go link-order test. Both
decoders check reserved extension bytes and all four link bytes. The
cyclic fixture now has a matching digest and both valid checksums.
Reproduce by building ./internal/format with go test -c in v4/go and
passing its absolute path as IPRANGE_CLOSE_PROOF_GO_TEST to cargo test
-p iprange-livedb --lib close_proof in v4/rust. Run TestCloseLinkOrder
in the Go binary separately.

### 158A — one publication per writer

User approved retiring multiple publications on an open writer. Successful
commit publishes and closes while still holding the admission gate. Explicit
abort and cleanup close discard unfinished work. A retry of close must be
safe after publication, including failures releasing locks. Reopen for a
second generation. Apply to Rust, Go, wrappers, callers and regression
tests. Preserve durability outcomes independently from cleanup failures.
Validate lifecycle before switching to the revised single-sync protocol.

158A lifecycle implementation and validation. Rust and Go use the existing
retryable close sequence under the publication gate. Updated public,
cross-language and native C fixtures, including lease exclusion, metadata,
pinned readers, failure injection and reclaim. Rust SDK tests passed across
the suite and focused reruns of the final three affected targets (454 unit
tests, 12 direct workflows and two metadata tests). Both mixed-live
directions passed with the opt-in flag and all 34 C boundary tests passed.
Go full run had only TestParityRustSourceExportsAreInventoried failing,
listing earlier unrelated exports absent from the ledger. The ingester
32-refresh test passed with and without explicit reclaim. Existing data
and header flush order remains active until 157A recovery is integrated.

Review correction. Guard the C dispatch gate against operations on a
published or closing writer before executing callbacks. Test callback
non-invocation, then close and destroy. Preserve confirmed publication
in ingester diagnostics if lease cleanup fails.

157A next verification. Replace the prototype's input enumeration with
the actual dirty chain before page checksums replace the temporary links.
Use the final trimmed extent, omit private scratch and retain the full
enumeration solely as an independent test oracle. Keep normal seals unchanged.

Final focused runs after review. C suite passed with matching worker.
Rust passed 454 unit, 7 commit lifecycle and 12 live roundtrip checks.
Ingester storage passed 42 tests with 11 ignored. Rust proof construction
now uses the real dirty list and one pending page, independently checked
against full enumeration on synthetic data. All five proof tests passed
with the Go child. No new on-disk format enabled.

159 pending. Format section 15.1 fixes exact reader table length and
checksums all unused header bytes. A separately writable completion hint
cannot fit without revising this contract. Recommended extension after
the reader slots, isolated from the header and bound to the exact file,
attempt and proof. Absent or mismatched hint requires verification and
stabilization before reuse. No automatic rollback on failed verification.
Alternative is a process-local hint with cold recovery for each process.

### 159A — shared completion evidence

User chose a record following existing reader slots. Use 32 bytes containing
the SHA-256 digest of a fixed protocol label, local main and sidecar
identities, sidecar ID and selected metadata page. Identity binds the
generation, database, nonce and changed-page proof through the complete
header. Write through the coordination mapping only after successful
main sync under the exclusive gate. No sidecar sync. Treat missing,
stale or torn records as a cache miss. Never modify reserved header
bytes or slot offsets. Accept exact old and new sizes only and keep
legacy coordination readable. Verify the fast path separately from
the revised main-file protocol before removing the data barrier.

159A first trace. New 32-byte trailer matched in both directions on
alternating Rust and Go writes to a private, direct IPv4 pair. Warm
generations had two fsync and two msync on publication, zero open sync.
Clearing just the trailer restored the extra open fsync. Both focused
suites rejected a damaged record and accepted exact legacy tables. Review
moved main header hashing outside the Rust coordination probe.

159A offline compatibility experiment. On a private capacity-four pair,
open with an exact legacy table preserved its length. Offline zero extension
by 32 bytes kept the entire prefix, inode, ownership, permissions and main
hash unchanged. Go then made three fsync calls and the next Rust and Go
writers made two each. The final Rust reader returned the latest value.
Installed legacy tables remain untouched. Normal open never resizes.

159A regression run. Full locked offline Rust livedb and C API suites
passed, including 455 SDK unit tests and 34 C checks. Rust formatting
and whitespace checks passed after wrapping three lifecycle test lines.
Go full run failed only TestParityRustSourceExportsAreInventoried
(19 pre-existing missing exports). No deployment. Decision 160 pending
for upgrading old registration tables during the coordinated rollout.

### 160A — offline extension
User approved extending all legacy reader tables at coordinated rollout.
Back up before mutation and verify rollback. Keep the main files, marker
directories, slots, inode and ownership intact. No automatic resizing on open.
160A inventory correction. 436 total includes 414 relocated and 22 adjacent. Validate each unique table once.
Implementation detail. Use the existing offline main lifetime lock, validated
sidecar resolution and file-backed mappings. Expose a Linux recovery guard
to keep pairs locked across inventory, backup and checked length changes.
Bind rollback to main generation, both identities, mode, owner and prefix.

160A private validation. SDK 455 unit and 12 live roundtrip checks passed.
Independent review added re-resolution of markers and a durable backup
completion boundary. All four ingester maintenance tests passed including
436 synthetic pairs, interrupted backup, mixed lengths, stale slot bytes,
active reader, changed generation, altered marker and truncated backup.
Format and whitespace checks passed. SDK Clippy has unrelated warnings.
Installed files unchanged. Keep both main barriers pending 157A integration.

157A integration after 160A. Use IP4L magic on linked pages, keeping legacy
IP4P checks strict. Seal the final dirty chain in order. Encode the extension
before the metadata checksum, never emit a transient valid legacy header.
Verify only selected pages after admission lock and complete mapping,
including immutable opens, validation, recovery and uncertain resolution.
Keep barriers until the cross-language and failure tests pass.

157A pre-barrier gate. Rust and C full tests passed with linked headers.
Both mixed-live directions and five proof tests with the Go child passed.
Rust and Go refused a changed page with a recomputed valid CRC before
reader or writer admission and preserved excess physical bytes. Go
publication allocation regression corrected using value-based bootstrap.
Proceed with one retained-descriptor fsync on Linux shared mappings.
Keep other platforms' existing flush semantics pending native evidence.

157A–160A Linux close validation, Dec 30. A linked alternate header
covers the final changed chain and committed geometry. Defer selection
until locked remap, validate cold evidence before slot claim or tail
cleanup, and validate recovery candidates independently. Normal changed
publication uses one main fsync with no msync. Missing completion may
require recovery synchronization before reuse. Non-Linux retains its
barriers. Six consecutive alternating Rust/Go updates traced one fsync
each and zero msync. Rust and C suites reported 682 passes. Both mixed
directions, five proof tests and tagged writer/live work tests passed.
Go full suite still reports TestParityRustSourceExportsAreInventoried
for 19 earlier exports. This is separate from the private proof module.

Dec 30 user approved contiguous reusable groups near the beginning
of the file after the fragmented 4499-point replay. Keep the lowest
nonempty leaf, prefer continuation and adjacent pages there, then
isolated holes before reserves or growth. No preallocation. Validate
each selection under existing reader, path and bounds constraints.
Mirror in Rust and Go. Test cross-word selection, fallback, protected
bits, reader retention, file growth and mixed clients. Benchmark on
private reflinks against 157A before any test-host replacement.

Contiguous preference implemented with a draft-local u32 next-page
hint and word-level pair masks across word boundaries. No new disk
fields or allocations. Lowest nonempty leaf, full selection guards
including skipped lowest bit and original bitmap path. Rechecked on
every allocation. Tested fallback, stale and protected hints, lowest
leaf, crossed word and exhausted tree. On identical central reflinks,
30 measured alternating cycles of ten edits per build after warmup
won 252/300 pairs. Median full update 50.1 to 36.7 ms. Total including
1.86 s outlier 28.45 to 23.38 s. CPU 22.48 to 18.02 s. Reported
output blocks 2995544 to 2888968. Final file 336 KiB smaller. One
additional ten-update probe per side after cycle ten is excluded from
the timings. File groups in that probe dropped 2526 to 1042 on 4499
additions, 3805 to 3348 on removal. File groups are logical offsets.

Allocator validation. 684 Rust/C passes, both mixed live directions
passed, tagged Go bitmap/writer/live passed. Go suite still has the
existing public export inventory failure. Strict Clippy stops at the
existing build.rs character comparison. Normal Clippy completed and
reported no free bitmap warnings. Matched release deployed locally.

Dec 30 user approved reducing write amplification. Preserve the format,
ID order, ownership, budgets and recovery. Apply the existing two pending
deltas in key order without building a temporary tree if no spill occurred.
When a delta nets to zero, check the record before copying. Keep deletion
of new unowned entries and fail on missing IDs. Compare private mapped
edits before and after. Separate changes to operand semantics from these
internal optimizations.

Dec 30 measured private central edits using the same initial reflink
per variant. Single-IP additions and removals at 60 addresses per feed
produced identical totals before and after (2181 synthetic, 1449 existing
feed). Forty edits undoing themselves within a transaction fell from
483 to 340 linked data pages. Moving a feed's membership from one IP
to another 30 times within the same background range fell from 343 to
213 pages, excluding initial setup. These counts exclude header and
ingester metadata. 685 Rust/C passes, tagged named feed and internal
writer tests passed. Reopened writers after successful commits in two
Go work tests and pinned zero spill and zero extra source passes.
Existing public-export inventory test still fails. Decision 161 about
temporary single-feed operands is separate and pending.

161A approved. Add apply_feed_v4 and apply_feed_v6 to Rust and Go
membership transactions. Apply the same inclusive operations using a
validated feed as a one-bit operand. Only intern actual results. Keep
the existing membership and structured APIs unchanged. Preserve current
family, range, transaction and catalog checks, sparse high-index bits,
cancellation and canonical empty results. No disk format change.

161A initial paired 200 edits exposed repeated catalog lookups per range.
Reuse the last validated feed in the current transaction only, after
checking transaction identity. Clear on rename/delete. Go shares this
through the bound edit so copied transaction handles cannot retain
stale entries. Recheck both families and catalog changes.

161A measured after reusing the checked feed reference. Private
central replay, 120 single-IP edits per feed. Synthetic feed 2181 to
1949 linked data pages, existing feed 1449 unchanged. All observed
range counts, membership counts and ID limits matched. Two hundred
paired edits, warm alternating runs, same release library, compared
builder to direct: 27.437 to 27.293 s elapsed, 11.93 to 12.02 s CPU,
1778120 to 1803400 process output blocks. Median 43.9 to 45.7 ms.
No general throughput or device I/O benefit demonstrated. Direct
operation avoids unnecessary intermediate ID allocation. Both SDKs
verified against stored operands for all operations on IPv4 and IPv6
and tested stale references after rename/delete.
161A final validation passed 687 enabled Rust/C tests. Go retained the pre-existing TestParityRustSourceExportsAreInventoried failure for 19 earlier exports. Both new methods are inventoried. Local test deployment passed verification over 303489 pages and recorded four applied events.

Dec 30 user requested fixing amplification. The private 161A existing-feed
replay grew 380 pages between the first and last edit despite free holes.
Apply the existing v4 reserve rule at close in both writers. After private
leftovers, move up to four eligible holes into vacant reserve slots using
only an already private lowest path, avoiding copies, pruning, growth and
writes to the holes. Keep one bit in the leaf. Preserve checks, ordering,
readers, dirty-chain accounting, budgets and recovery. No format change.
Go must stop appending zero-filled reserve pages. Validate on private
replays before any test-host update.
Reserve trial 1. Independent file copies over 210 mixed edits still
grew 158 pages vs 777 before. More than four bitmap copies can be
required when returning scattered pages. Refill an exhausted reserve
from the same private path between safe extents before falling back to
growth. Never recurse into an in-progress bitmap mutation. Also avoid
copying an unchanged used-ID leaf when dropping a higher subtree. Test
old leaf identity in both SDKs.
Dec 30 supporting Go path. Honor the existing lowest reserve fallback
when the bitmap empties. Validate using the draft limit after growth and
keep the base roots protected. Require a zero-growth test for fallback.
Dec 30 private validation. 689 enabled Rust/C passed with rebuilt worker,
tagged Go bitmap/writer/live and both mixed-live suites passed. Go full
suite failed the same public inventory test. With independent copies,
210 alternating mixed edits reduced growth from +777 pages to -379,
linked pages 212363 to 212219 but output blocks 1864864 to 1892104.
A further 600 one-IP edits on each warmed copy used 7098 to 6504
linked pages and 5868 to 6457 separate file ranges. Output blocks rose
204432 to 243368. Do not deploy this version. The low leaf contains
only isolated holes. Test the existing contiguous allocation preference
for reserve refill on already private leaves with adjacent holes.
Dec 30 adjacency check. On the existing-feed 600-edit result the
only private nonempty free leaf (1) had 265 isolated holes, zero pairs.
The next leaf (2) was committed with 2561 disjoint pairs, so a private
path only cannot select adjacent holes. On mixed result leaf 0 had one
hole and leaf 2 had 2068 pairs. Current v4 spec requires exhausting the
lowest nonempty leaf first. Pending user decision on crossing leaf
boundaries before any further changes. Test host remains at 161A.

162A approved. In Rust and Go select contiguous holes across bitmap
regions before isolated pages. Keep the earliest suitable region, honor
continuation, preserve protected-page checks, avoid copying skipped
paths, and fall back to isolated holes before growth. No new disk fields.
Compare private single and mixed replays with 161A before deployment.
162A initial paired 600 edits reduced file runs 5868 to 4039 but
mixed edits repeatedly searched earlier leaves. Track the first
unsearched location only within a draft while bits are being removed.
Any newly freed bit invalidates that search position. Reserve-only
searches cannot advance the ordinary cursor. Recheck selected pages.
162A review. Remember when all pairs have been exhausted until a free.
Keep the refill continuation local. Reuse the checked selected path on
copy and enforce private bitmap ownership in Go as in Rust. Exercise
skipped invalid bits, cross-subtree selection and isolated fallback.
Dec 30 162A implemented and reviewed. Reset the run cursor when freeing,
remember an isolated-only bitmap within the draft, keep reserve selection
separate and ensure the height after growth. Go verifies in-place bitmap
ownership as Rust does. Regression coverage includes skipped protected
holes, non-copied subtrees, isolated fallback and earlier holes appearing
mid-draft. 691 enabled Rust/C passed, mixed live passed both directions,
tagged Go bitmap/writer/live passed. Full Go had the same inventory failure
with the same 19 older exports. A test initially assumed an emptied leaf
would go straight to the bitmap. Corrected it to verify scratch reuse first.

Private independent file copies, paired alternating release binaries.
210 mixed edits, 161A vs 162A including reserve fixes. File change +777
to -379 pages, linked pages 212363 to 211991, file runs 121657 to 55846,
output blocks 1905856 to 1839176, CPU 13.75 to 9.10 s, elapsed 17.94 to
15.90 s, median 42.9 to 29.0 ms. 4499-point median 273.6 to 172.5 ms.
Separate 1800 existing-feed one-point edits after 120 warm-ups on each
side, output blocks 508232 to 605856, median per 120 edits 33896 to
37320 blocks. Linked pages 21328 to 21299 and runs 17608 to 11900.
Median 12.420 to 11.926 ms, CPU 8.02 to 5.36 s, elapsed 25.86 to
24.32 s. End size 1055338496 vs 1031528448 bytes. All replay checks
matched range counts, dictionary sizes and ID limits. Output accounting
is workload dependent and includes filesystem work. No claim that small
edits reduce device writes. Test installation only.

Dec 30 user requested isolating the remaining one-point amplification.
Measure process write accounting around the single Linux sync on private
copies. Compare identical edits under ordinary Btrfs and a private
no-CoW diagnostic control. No change to live filesystem, durability,
database format or production code for this investigation.

Dec 30 isolated process accounting on independent copies of the same
post-162A database. A private interposer sampled /proc/self/io before and
after forwarding fsync to the kernel. Discarded first 120 edits including
a one-time new-inode recovery barrier. All 1800 measured edits per arm
had one sync and matching range counts, dictionary sizes and ID limits.
In 4096-byte units, the first normal Btrfs 162A pass charged 71047 total
including 47888 inside fsync. Of the 23159 outside, 23100 correspond to
21300 published pages (5400 ranges, 8100 membership, 6000 bitmap, 1800
retirement) and 1800 headers. Private Btrfs +C diagnostic copy had the
same 21300 pages and 43627 total including 20456 inside sync. Changing
file attributes on deployed data is outside scope. Baseline 161A ran
separately and charged 105103 including 81460 in sync.
Fresh ext4 copies charged 417513 units for 162A and 316091 for 161A
with zero in sync. Evicting only the private 162A copy from file cache
after sync reduced the next 600 edits to 7710 units vs 7700 pages
including headers. Whole-device counters varied with unrelated activity.
Neither this process accounting nor page counts measure device traffic.
Follow-up alternating 15 batches of 120 per build on their now aged
Btrfs copies. 161A vs 162A had 84015 vs 68201 units, 60268 vs 45076
inside sync. Worst single sync 7004 vs 44 units. Median batch 5923 vs
4789 units. Both published 21300 pages and 1800 headers with matching
per-edit counters. Median 9827 vs 7572 us, elapsed 21.535 vs 14.603 s.
The earlier 19% regression is not repeatable. Keep 162A. Do not remove
the sole durable barrier or change filesystem policy based on these data.

Dec 30 user approved investigating linked pages per edit. Compare each
new ID leaf and bitmap leaf with the preceding generation on private
copies. Separate ownership changes from inserts, deletions and pure
pointer updates. Preserve current v4 and live services during analysis.

Dec 30 private release probe paused after every edit. Compared ID records
by ID against the prior generation and checked membership-used changes,
final full ID traversal and both bitmap kinds against previous children.
Two 120-edit passes each copied 117 of 240 free leaves with identical
final bits. A further 600 distinct point additions paired with removals
gave 1710 identical out of 3257 copied free leaves. All 232 membership
bitmap leaf changes flipped one bit. 968 of 1200 edits changed only
positive counts in the dictionary (490 three-page, 470 five-page,
8 four-page ID paths). Across all 1200 edits 82 existing IDs saw count
changes. These are potential page savings, not device measurements.
Pending design choice before changing allocator, header or SDK semantics.

163A and 164A approved, in that order. For 163A stage a bounded set
of reader-safe free bits, consult them together with mapped bits under
the same continuation, pair and isolated ordering, cancel on reuse and
drain remaining bits through the existing bitmap owner before sealing.
Use the normal path for larger reclamations. Retain all guards and
resource bounds. Test both languages and measure before 164A.
164A will bound positive membership owner-count overrides in the
unreleased v4 header, fold as needed, and cover proof, validation,
snapshots and cross-language replay. No production change.
163A implementation scope. Stage up to 32 page numbers for small
reader-safe selections with existing leaves. Missing leaves use the
existing insertion path. Consult the ordered union during search.
A mapped removal already requires a copy, so first fold additions
for that leaf to prevent incorrect pruning. Finish leftovers before
private-page drain. Reserve searches remain private-only and must
leave a mapped bit. Test cancellation, word boundaries and overflow.
163A implemented and reviewed. Initial tail guard incorrectly rejected
a bitmap page at EOF and was restricted to retirement staging. Rebuilt
the worker after source changes. Independent review identified a masked
mapped low bit. Added both-language checks and tests. First paired
release replay before the latter guard hardening, 1200 point edits,
14200 to 12990 linked pages, median 8076.5 to 7972 us, elapsed 10.995
to 9.772 s. Mixed 100 edits 98394 to 98409 linked pages, median 25368
to 24541 us, elapsed 4.906 to 5.211 s. Matched per-edit counters.
163A validation passed 693 enabled Rust/C tests, mixed live both directions and Go tagged bitmap, writer and live tests. Begin 164A separately.

164A implementation details. Use 128 sorted (u32 ID, u64 absolute count)
entries starting after a u32 length at 304 in proof-bearing headers.
That covers the observed 82 IDs with bounded draft and validation state.
Empty means legacy proof input. Bind nonempty bytes to the proof and
check zero tail, kind, ID limit, ownership bounds and strict order.
Keep positive counts in leaves. Buffer small deltas, remove overrides
on return to base or deletion and fold touched overrides on bulk updates.
When full use the existing leaf path for additional IDs. Pin validation
state under the registration gate. Keep normal query metadata small.
164A review. Compare actual header fingerprints in offline recovery
ordering, including stale digest with repaired CRC. Require positive
underlying owners on all overridden delta paths. The old runtime mmap
probe reused a closed writer. Reopen on each generation. Keep main
identity inspection behind the writer core per architecture gate.
164A release comparison with 163A before final validation hardening.
Over 1200 edits linked pages fell from 12990 to 9010. Median 12492.5
to 12341 us. Over 100 mixed edits linked pages went from 98409 to
98202 and median 23223 to 24689.5 us. One sync per update. No device
or live latency claim. Identical reported range and dictionary totals.
Final 164A checks passed 697 enabled Rust/C tests including mixed live,
the Go parent interoperability test and tagged format, bootstrap, writer,
validation, recovery, live and bitmap packages. Architecture, mmap source,
mmap runtime and four-target source graph passed. Normal Clippy completed
with warnings. Strict Clippy stops at the unchanged build.rs line 35.
The full Go run still fails TestParityRustSourceExportsAreInventoried
with the same 19 missing earlier exports as 162A. No new public API.
Final alternating release replay from 162A to 163A plus 164A, excluding
warmups. Point edits 1200, linked 14200 to 9010, including headers
15400 to 10210, process writes 53712 to 41094 in 4 KiB units, median
11947 to 11543.5 us, elapsed 15.265 to 14.967 s. Mixed edits 100,
linked 98394 to 98202, process writes 107612 to 108094 units, median
31148.5 to 32811.5 us, elapsed 5.633 to 6.160 s. One sync per edit
and matching range, dictionary and ID limit counters throughout.
No demonstrated mixed or device-level speedup. Investigate mixed
write costs separately. Evidence in private 157a logs and final164 replay.
Mixed investigation after 164A. Repeat the paired private release
replay, stratifying by edit size and direction. Compare range path
coverage to actual published pages and separate sync costs. No live edits.
Dec 30 mixed review. Repeated 200 synthetic commits per version, 162A
to 164A median 24455 to 24786 us. Range descent independently matched
all 131 + 169 and 230 + 3290 branch and leaf writes for 184 and 4499
scattered edits. Synthetic data is a poor proxy for dictionary churn.
47 applied names yielded 42 nonempty net changes from the stopped
pre-164A baseline to subsequent immutable selections. Replay those
8294 intervals as differences then unions using the release SDK on
private central copies. Excludes metadata and outer store work.
Of 28884 changed data pages, 8812 range, 10009 membership ID, 9415
reverse index and 648 bitmap/retirement. Comparing generations found
4292 added and 3960 removed IDs and 2613 stored count changes. Estimated
2644 pages on count-only paths assuming unlimited overrides, ignoring
branch changes caused by restructuring. No basis to expect large wins
from expanding the 128-entry table alone. Grouping by 1/4/8 in feed
name order required 42/11/6 commits and 28884/22331/19063 data pages.
One extra sync per copied database on first open, consistent with the
changed file identity. Reflink process writes 67121/74253/26054 in
4 KiB units and elapsed 7.26/9.22/3.39 seconds are noisy. Do not infer
device savings or feed latency. No change to scheduling or format.
Full logical stream of 13565042 IPv4 ranges and resolved feed bitmaps had identical SHA-256 across all three groups.
Dec 30 user approved investigating dictionary and reverse index
layout. Measure private generation changes, occupancy and page paths
on the same real feed sample. Evaluate options without changing the
format, SDK, scheduling, services or production data.
Dec 30 layout findings. Compared both trees before and after each of
42 private SDK commits, starting with 201457 entries. Exact ID leaves
8767 and branches 1242, reverse leaves 7727 and branches 1688.
2340 ID leaves and 304 branches belonged only to count changes.
4053/4292 new records had one stored range owner. That does not imply
a one-bit membership. Most changes add or remove a combination and
require updates to both indexes. Keep lowest-first ID allocation
per binary format line 1223 and used_bitmap.rs lines 35–46.

Modeled fixed sorted leaf boundaries using the initial key population
and distinct paths touched per commit. No split or physical I/O model.
Using observed typical fanout, baseline dictionary 19528 vs measured
19424 pages, modeled peak 2395 vs 2385. One in-file change table
rewritten each commit and folded every 8 commits including final fold
estimates 12968 pages and a peak of 4401, with extra reader work.
A 5-level sorted run model with a full rebuild on overflow estimates
8702 pages but peak 8007. Six levels never folded during this sample,
so its apparent savings are misleading. Avoid deferred work here.
At 50/75/90 percent fill, model 42-byte reverse keys including slot
10139/8795/8363 pages vs 18-byte keys 7887/7089/6774. Retain the full
digest in the ID record and full bitmap equality for every candidate.
Projected total savings about 5–8 percent. No measured latency claim.
Decision 165 pending for any implementation. No service changes.
Dec 30 user selected 165B investigation after the signed two-repo
checkpoint. Target at least 50 percent fewer dictionary page writes.
Compare alternatives including range storage costs and immediate
publication, without changing SDK behavior or the running installation.
165B private modeling after checkpoint 73313267. Direct 56-slot ID
pages with 1016 children per directory page model 7311 writes plus
the reverse tree. Sparse hash-derived IDs complicate exhaustion, used
bitmap density and lowest-first allocation. Neither is the first choice.

Initial one-range combinations account for 141126 of 201457 IDs but
only 1.04 percent of ranges. Model a private IPv4 trial with the initial
multi-range dictionary retained and new small combinations stored in
the range leaf. Fixed record model adds bitmap length to a 14-byte
slotted record for inline membership. At the final state 7180984 extra
payload bytes produce 4119 extra leaves by splitting overflowing leaves
without repacking. Traversing the 42 interval sets on these final
boundaries touched 6158 vs 6072 original leaves. Static dictionary path
model predicts 2769 vs 19424 measured dictionary pages. These are models
with different scopes, not a measured total. Growing membership, splits,
branch copies, equality across representations and coalescing, repeated
inline combinations, oversized values, migration, validation and SDK
parity need explicit treatment before adoption. No live or SDK changes.
Decision 166 pending for an isolated trial.
166 investigation approved after the generalization review. Test
isolated models against few and many feeds, low and high overlap,
contiguous and scattered changes, stable and changing distributions
and both address families. Include combinations that become common
after bootstrap. Do not select or adopt an SDK format from page
estimates alone. No deployment or implementation in either SDK.
166 model results. Private evaluation166 in the mixed replay workspace.
The fixed-row stress test exposed both transaction-only and history
promotion failures. Repeating 10000 new 56-byte values across commits
defeated transaction frequency. Cycling 129 combinations evicted the
oldest entry from a 128-entry history before reuse. Both produced 147
extra IPv4 splits. Checking local duplicates and available leaf space
avoided these splits on fixed keys.

Interval model with initial eight-address runs, 16384 addresses at
the top of IPv4 or IPv6, 32 edits per case, 10 or 413 possible feeds,
low or high overlap, blocks of 1024 or 128 scattered addresses, stable
pool replacements or toggling a feed. Seeds 165–167. Recoalesce by
logical content and check shared counts and range keys after each edit.
Model variable-width slotted leaves, approximate parent paths and small
count overrides. Share initially repeated values, existing shared values,
repeats within changed rows or the leaf, and values without free space.
Over 96 pairs, median combined range plus dictionary page savings were
zero for stable pools, 8.31 and 21.22 percent for 10 and 413 with churn.
Dictionary-only medians 30.51 and 40.76 percent respectively. No pair
met 50 percent. 23 of 24 high-feed churn cases split more range pages.
A separate single-seed fragmented start met 50 percent in one of 32
pairs. These are layout models, not SDK measurements. No sustained
I/O, timing, recovery, migration or lookup conclusions. Do not adopt
this design based on the original 86 percent static projection.
User approved investigating removal of the persistent reverse index.
Measure bounded in-memory construction and reuse costs on a private
copy. Check normal open, update, snapshot and recovery constraints.
No SDK change, deployment or new format decision.
167 investigation. Private reverse167 mapped probe on the final real
sample traversed 12970 ID pages, about 50.7 MiB. A 262144-slot table
of 32-bit tags and IDs used 2 MiB for 201789 entries. Complete inline
bitmap equality via ID descent verified every hit. First pass 1071.73
ms with uncontrolled cache state. Median of next 31 builds 11.10 ms.
This excludes SDK validation, transaction overhead and growth. A warm
batched lookup scan with 1, 128 and 1024 known keys took medians 9.35,
13.81 and 15.00 ms. Scanning per streamed miss is impractical.
An independent table replay verified 17136855 lookups across initial,
42 forward and 42 reverse states per run, including a second run with
16-bit tags. The harness initially counted the shared midpoint twice
in its expected number of checks. Corrected to 85. Separate fixture
memory supplied canonical bytes. No integrated SDK latency results.

Removing 9415 reverse pages from 19424 dictionary or 28884 combined
pages gives an upper bound of 48.47 or 32.60 percent in this replay
assuming all other writes unchanged. Keep open scan-free. A prototype
would need caller-owned, budgeted state across closed writers checked
against file identity and exact generation after locking. Store IDs only,
verify complete bytes, see draft mutations, discard uncertain state,
and support an exact bounded fallback. SDK validation and recovery also
depend on the persisted reverse tree. Decision 167 pending. No adoption.
167 user requested the comparative test. Isolated single-thread Rust
release trial on copied data only. Reuse 2 MiB tag table across writer
lifetimes, rebuild on first use, retain exact bitmap comparison and
the usual ID tree. Suppress reverse tree writes in private copies.
These deliberately stale reverse trees cannot be used as SDK output.
Compare per-generation forward membership, CPU, RSS, elapsed, syncs,
and pages against unmodified writer with identical feed boundaries.
167 private writer experiment on 42 net feed changes, alternating
forward and reverse, independent byte copies, optimized Rust SDK.
Single thread, single database, one process per 42 edits. Only the
benchmark uses thread-local state. Real adoption needs explicit ownership,
budget and generation checks across writers. A missing input symlink
stopped the initial harness before any transaction. Corrected the path.
Unbounded first scan in eight pairs raised median peak RSS from 134.75
to 353.20 MiB despite the 2 MiB table. Releasing mapped translations
every 24576 records during table construction fixed this on Linux.

Seven fresh paired runs of 42 commits with periodic release. Median
per run CPU 1857.26 to 1410.49 ms, elapsed 2241.22 to 1760.20 ms,
linked pages 28392 to 18919, dictionary pages 19118 to 9703,
process write accounting 133.01 to 90.58 MiB, peak RSS 136.16 to
88.44 MiB. Includes one index build per run, median 116.83 ms.
First edit median 74.70 to 170.83 ms. Remaining 287 edits per variant
summed CPU 12742 to 8870 ms and elapsed 15338 to 11765 ms. Six of seven
pairs faster overall. First pair 2241 to 2354 ms. One normal sync per
edit plus one first-open confirmation per fresh database copy.
No device-level or full pipeline performance claim.

Independent end-state check recomputed all owner counts and matched
logical digest for 13565042 ranges and 201789 memberships. Separate
lockstep reverse and forward pass compared range and membership ID
leaf contents and count overrides at all 84 generation boundaries.
The intentionally stale reverse index prevents full v4 validation.
No production format, fallback, rollback, migration or Go changes.
Unchanged reader smoke check over 200000 IPv4 keys per run matched 112284 hits and aggregate first-word sum across seven pairs. Median elapsed 371.982 vs 339.186 ms. Timing was variable.
167A approved after the private comparative run. Reuse an application-
owned bounded RAM reverse index across central writer closes. Build on
first use, match the exact locked generation, update incrementally and
discard on uncertainty. Require complete equality, no cached pointers,
no global cache and no extra normal sync. Resolve general fallback and
format compatibility before activating the new path.
167A scope review. Current populated files require a reverse root
in Rust bootstrap.rs:566 and Go internal/format/meta.go:408.
A missing root must not silently opt a damaged database into a new
mode. Existing immutable output is append-only. Proposed 168A is a
marked opt-in live membership format for the central file, preserving
ordinary and immutable behavior and converting through a verified
private rebuild. Proposed 169A is to fall back atomically to the
persistent index when a matching cache cannot be provided within
budget, maintaining the persistent mode until explicit opt-in again.
Preserve existing data on failure. Decisions pending.
168A and 169A approved. Opt in only live membership files. Keep
persistent indexes for existing and immutable files. Convert on a
private verified copy. When no usable cache fits, build the persistent
tree once and publish it atomically, retaining that mode. Abort leaves
the previous generation intact. Both SDKs must understand the mode.
Implementation invariant. Reverse root 1 is a reserved non-page marker
only on linked membership headers. Physical root inventories omit it.
Zero still cannot describe a populated dictionary. Convert by retiring
the old reverse tree in a private draft, then verifying a private copy
before rollout. Validate duplicates using existing membership slots.

169A validation and replay, 2026-12-30. Rust/C suites passed 700
tests including mixed Go writes and capacity fallback. Go tagged
format, bootstrap, writer, validation, recovery, live, bitmap and
mixed Rust child passed. Architecture, mmap source/runtime and
four-target source graph passed. Parity inventory still fails for
the same 19 older exports. The new Rust-only cache API is recorded.
Go readers accept the marker and Go mutation restores persistent mode.

Four paired release runs of 42 central edits, alternating order and
direction. Median CPU 1633 to 1197 ms, elapsed 3327 to 1731 ms,
changed pages 28347.5 to 18840 and process write accounting 125.85 to
86.06 MiB per pass. Elapsed varied with host contention. First cold
forward edit about 66 to 165 ms. Peak observed RSS 173 to 129 MiB.
Every pass matched range and ID leaf payloads. An independent final
scan matched 13,564,643 ranges and 201,457 IDs including effective
counts and canonical bitmap digest. New mode had one sync per edit.
Forced persistent fallback with 231 changes took 1.19 s and about
351 MiB peak RSS. Validation and explicit reconversion passed.
Offline conversion including verification peaked at 642 MiB RSS.
170A approved. Default writer table sizes itself from live ID count,
grows before exceeding 80% load and shrinks after substantial removal.
Retain the explicit byte-budget constructor for existing SDK callers.
Rehash in memory, preserve exact identity checks and independent
validation. Required growth failure restores persistent indexing
atomically. Optional shrink failure retains the usable table.
170A implementation. Default table reserves 1.5 slots per ID rounded
up, minimum eight slots. Resize in memory, checking cancellation every
1024 slots, and shrink below roughly one-third occupancy after deltas.
The cold table does no dictionary scan for metadata-only changes.
Use wide multiplication for hash scaling when slots exceed 32 bits.
Allocation failure during required growth follows the existing fallback.
Verified 220000 entries, cancelled resize, impossible reservation,
growth and shrink to empty with reopen and reuse. Matching worker
reruns passed 701 SDK/C tests plus the new live resize integration
test. Earlier runs overlapped a worker replacement and were invalid.
Release replay. Four paired 42-edit passes against persistent indexing.
Median elapsed 2062 to 1700 ms, CPU 1607 to 1207 ms, changed pages
28347.5 to 18840 and process write volume 134.70 to 90.74 MiB.
One sync per cached edit. First cold edit 84 to 159 ms. Table had
302186 slots after first edit. Independent scan verified 13564643
ranges and 201457 IDs with matching canonical digest and owners.
Architecture, mmap storage and runtime, and source graph gates passed.
171A approved. Repair CI failures surfaced by the signed checkpoint.
Keep performance limits and worker lookup policy intact. Run the exact
Cargo benchmark artifact beside its matching release worker. Repair
coverage reference setup, Go export inventory and big-endian test
execution without relaxing validation or changing release behavior.

171A local validation, 2026-12-31

- The application architecture regression is tracked in SOW-0137.
- The package and coverage jobs build an independent C reference at
  02f98e6d9a196caf2678f32aee7799e8316988c2. The package runner uses
  Ubuntu 24.04 for the existing non-UTF-8 argument tests. The local
  instrumented build passed 121 fixtures and six C unit programs with
  the installed oracle. All nine affected fixtures passed separately
  against the pinned build. LCOV upload and hosted packaging remain
  unverified. Workflow syntax and whitespace checks passed.
- The Linux descriptor counter now reads native record lengths.
  The legacy C binary test data follows each process's byte order.
  The v4 file format is unchanged. The parity ledger tracks Rust-only
  operations as missing in Go. Recovery success cases run on native
  Linux, with unavailable-worker behavior checked on s390x.
- Go passed 25 native packages and 23 emulated s390x packages.
  Review identified a timing gap in the new signal helper. Wait for
  EOF shutdown or queue backlog before signalling. Serialize only the
  EOF-first test to avoid parallel startup during its 25 ms window.
  The final RPC suite passed twice natively and once under emulation.
  All three targeted native recovery tests executed and passed.
- The performance job now stages Cargo's exact bench-profile artifacts
  together. All 26 scenarios execute. Four runs on the shared EPYC
  host failed timing checks in different combinations. Direct replacement
  ranged from 506 to 849 ms, last-seen refresh from 697 to 1253 ms,
  combined workflow from 2545 to 3202 ms. Each passed individually.
  The affinity run passed 25 of 26 with last-seen at 851 ms against
  786 ms. No baseline, sample count or threshold changes.
- A diagnostic thin LTO run passed 24 of 26. Direct replacement took
  804 ms and last-seen refresh 936 ms. This did not resolve the failures.
  Keep the original bench profile. Hosted CI and consistent performance
  remain open. Local logs are under .local/shared/evidence/157a/171*.

172 approved. Optimize fixed-tree lower-bound probe reuse, local gap
neighbor decoding and page magic checks separately. Keep the public
API, disk format, corruption checks, benchmark inputs and gates intact.
Compare adjacent optimized builds on identical inputs and run the full
performance matrix and SDK regression tests before reporting results.

172 evidence, 2026-12-31

Retain the upper key until lower-bound convergence. A variant tracking
equality on every upper update performed worse in alternating trials.
The regression case probes indexes 4, 2, 3 exactly once. Pass decoded
leaves through LocalGap, retaining the existing validation count and
range checks. Read linked and ordinary magic as a little-endian word,
preserving size, flags and level semantics.

Callgrind instructions in millions, 30,000 records, whole case including
setup, separate bench builds with matching workers. Rows are cumulative.

| Build | Direct replace | Last seen | Random direct lookup |
|---|---:|---:|---:|
| Unchanged | 92.139 | 260.578 | 992.142 |
| Upper key | 92.382 | 258.822 | 988.022 |
| Decoded neighbors | 91.692 | 258.680 | 987.453 |
| Header words | 91.462 | 258.166 | 974.982 |

One instrumented intermediate refresh lost the worker terminal record.
The table uses the validated repeat. All three final cases validated.
Six alternating million-record runs on the same core showed replacement
median 874 to 774 ms and refresh 998 to 1228 ms. Baseline replacement
alone ranged 541 to 1179 ms. No consistent elapsed time improvement
established. Logs are under .local/shared/evidence/157a/172*.

SDK cargo test passed including cross-language checks. Formatting and
normal Clippy passed. Strict warnings-as-errors stopped on the existing
manual character comparison in build.rs line 35.

Final standard matrix passed 24/26. The combined workflow passed at
2613 ms against 2934 ms. Refresh was 894 ms against 786 ms and first
ascending feed 195 ms against 174 ms. Eight alternating trials after
the matrix measured median refresh 888 to 870 ms and first ascending
feed 150 to 146 ms. Refresh remains over budget even on the original
build. The gate remains open with unchanged thresholds.

173 refresh profile, diagnostic only

Seven optimized million-range traces measured median input 709.1 ms,
merge 132.3 ms, commit 92.1 ms and open plus close below 1 ms.
Callgrind isolated the second apply_last_seen call. Of 5.076 billion
instructions, 61.3% went to input, including 49% of total for local
gap insertion. One syscall trace recorded one fsync (69.7 ms).
The benchmark shifts permuted ranges by 10%. The ingester instead
uses first-seen with an ordered source and separate removal updates.

Six alternating trials per variant with the same seed and SDK library
in private harnesses. Changing only second input order yielded 878 to
234 ms. Including generation and sorting of one million IPv4 pairs
inside the timer yielded 862 to 257 ms with an 8 MB vector. All cases
passed benchmark validation. This is diagnostic evidence, not a new
baseline. No shipping implementation or benchmark changes. Any SDK
change must preserve streaming, heap budgets, cancellation, error
semantics and the ordered path. Evidence in ci171 scratch profile173.

174A approved. Optimize unordered IPv4 and IPv6 first-seen and last-seen
input with caller-budgeted sorting. Use a small inline prefix across
batches to select streaming or buffering before starting the private
tree. Preserve ordered allocation behavior. On late disorder or an
exhausted sort budget use the existing general path. Count and validate
original input once. Bound cancellation intervals during sort and replay.
Keep direct replacement, feed semantics, on-disk format and CI unchanged.

174A implementation and validation

- Rust and Go use 32 inline records. An early inversion selects buffered
  normalization. Later disorder follows the normal private tree path.
  Buffer growth includes old and new storage in the budget. The IPv4
  locator has a separate allowance within that same limit. Cancellation
  checks cover copying, sorting each 4,096-record run and merging.
- Go binds direct workflow handles to their original draft and releases
  the sorting buffer on abort. A stale copied handle cannot write into
  a newer draft. Rust and Go tests exercise low heap, multiple batches,
  cancellation, IPv6 ordering and duplicate or overlapping IPv4 ranges.
- Rust SDK and C ABI tests, formatting, Clippy with existing warnings,
  native Go suite and targeted s390x emulation passed. Six paired Rust
  runs measured 732 to 284 ms median refresh, with file length reduced
  from 37,187,584 to 28,360,704 bytes. The buffer peaked at 1,048,576
  IPv4 pairs (8 MiB) with 4 MiB of old capacity during the last growth.
  Allocation counters are cumulative, about 16 MiB. Ascending feed
  medians were 137 and 136 ms.
- The initial 26-case matrix passed 25, missing ascending feed insertion
  at 184 ms against 174 ms. The combined workload passed at 2517 ms.
- Three paired Go million-range benchmark runs versus archived HEAD
  measured 1105 to 555 ms. Median process peak RSS rose from 46,216 to
  50,268 KiB. The logical file lengths matched the Rust runs. No service
  changes. These are SDK cases, not end-to-end ingester measurements.
- Repeat matrix passed 25/26. Refresh 274 ms and feed insertion 130 ms passed. Direct replacement 663 ms exceeded 624 ms. Limits unchanged.

176 approved CI follow-up. The full-stderr test used a fixed 300 ms
delay. A private overlay delaying child startup by 500 ms reproduced the
s390x failure. Reuse the blocked writer readiness handshake and retain the
three-second shutdown assertion. No runtime changes.

176 validation passed twice with the delayed startup overlay. The full
RPC package passed both natively and under qemu-s390x without the overlay.

179A integration regression. A central update shrinking 65,537 disjoint
ranges to one failed TreeLevelInvalid. Preserve the existing v4 root rule
in both deletion implementations by promoting through singleton branches,
retiring shared pages and discarding only private ones. Test multilevel
deletion and validate the ingester fixture. No format or public API change.

The 5000-record three-level shrink test failed against both prior engines
with a level-one root containing one item. Both now finish with one leaf.
Rust SDK library 469 passed, four ignored. Go tree, writer and validation
packages passed. Four-target source graph and both mmap checks passed.
The architecture script reports timestamp_input.rs lines 94 and 124
on both the preceding revision and the change. The matched field is
the timestamp input buffer limit. No architecture scanner change.

Release preparation after 180A. The adapter scan flags the private
TimestampInput.budget field because its name matches the WriterCore
budget accessor. Rename the local byte cap to buffer_limit_bytes, keeping
the calculation, full architecture check and storage contract unchanged.
Validate the SDK and rebuild the worker with matching sources.

Release verification. Unmodified architecture check passed after the
buffer limit rename. Matching worker rebuilt. All 469 enabled SDK library
tests passed with four ignored. Private integrity verification completed
over 302730 pages including the shared central table.

182 native CoW validation requested. Test live edits on persistent private
data without cloning during updates. Verify old and newly admitted readers,
metadata, fresh reopen, sync counts, shrink and crash selection. Fix any
reproduced contract violation. Review publication ordering separately from
the SDK transaction boundary. No live service changes.

182 correction under existing 62B, 157A and 158A. Go ordinary drafts
omit safe retirement reuse and suffix removal required by binary-format-v4
lines 1342–1352. Match Rust at draft start under the reader gate, exclude
maintenance-only changes, preserve dirty-chain traversal through trimming,
retain the old extent through sync and report post-commit trim failures.
Exercise pinned reader, release, shrink, reopen, crash and reuse.

182 Linux validation. Go TestNativeReuseAfterPinnedShrink grew from
81920 to 339968 bytes before correction. Reuse alone held 81920.
With trim it settled at 45056 after release. Tracing showed 36 main-file
fsync calls including creation for 35 updates. Ordinary Go tests passed
in 25 packages, go vet passed, and v4work live, writer, bitmap and
native tests passed including injected truncate and remap failure and
process exit on either side of truncation. TestShrinkAcrossLeafBoundary
checks that the earlier bitmap root remains usable.

Rust private IPv4 trial used one live copy and 64 alternating single-key
membership edits with revision metadata. A reader remained pinned for 16
edits and another opened during each draft. Old and new lookups matched,
all 2679133 final ranges matched, and strace counted 64 main-file fsyncs.
Committed pages went from 9272 to 9352 while pinned and settled at 9283
after release. The first 16 file extensions temporarily requested the
growth budget as sparse length. This is separate from allocated space.
38 integration tests and 10 crash tests passed. The subprocess helper
was excluded from direct invocation. No evidence of a Rust correctness
failure in these cases. No power-loss simulation or non-Linux runtime test.

182A integration uses live membership and separate first-seen databases.
Updated the integration spec to identify the original immutable workflow
as historical. No engine format change. Targeted Go race tests for pinned
shrink and bitmap height reduction passed.

185A approved integration. Add caller-owned in-place IPv4 and IPv6 range
normalization to the Rust SDK using shared inclusive adjacency handling.
No file format, worker protocol or persistent operation changes.

185A validation. IPv4 disk cursor parity covers disjoint and overlapping
input, standalone tests cover empty, reversed, containment, adjacency,
IPv6 carry and maximum endpoints. Unit test and ten immutable feed tests
passed. SDK Clippy completed with baseline warnings. Treating every
warning as an error stops on the existing build.rs separator comparison.
Rebuilt debug and release workers and reran the ingester suite successfully.

187A approved. Add opt-in best-effort random access advice on Rust live
reader and writer mappings, retained across writer remaps. Linux only,
no protocol, format, sync or default behavior changes. Central publication
uses both hints when total added plus removed addresses across the batch
is at most 1024. Overflow or unknown sizes retain normal access. Test
boundary, remap, recovery, release I/O and local test deployment.
187A timing correction. Post-open hints reached both mappings but a cold one-address replay still read 118 MiB. Use opt-in open_random_access to advise the full mapping before reader proof verification and writer open_locked. Keep the two-page bootstrap unchanged.

187A completed. Native LiveReader and LiveWriter open_random_access
applies Linux advice to the full database mapping before proof checks.
Ordinary open remains unchanged. Ten mapping tests, twelve live roundtrip
tests, formatting and all-target checks passed. SDK Clippy completed with
existing warnings. Consumer release traces saw both expected MADV_RANDOM
calls through 1024 addresses and neither above. Paired replay outputs
matched and the private 866-file integrity report agreed with baseline.

Checkpoint follow-up, 2026-12-31. The Go source inventory check on s390x
identified both Rust normalization exports missing after 185A. Review of
the same delta found the two 187A random-access constructors absent too.
Record all four in the existing inventory and required-missing ledger,
following the earlier Rust-only extension convention. No Go surface or
runtime behavior changes. Verify native and emulated parity checks.

Native and qemu-s390x TestParity checks passed. The separate hosted coverage
upload reported missing project write permission. No credentials changed.
