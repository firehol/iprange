# SOW-0042 - Remove redundant SDK membership merge work

## Status

Status: completed

## Requirements

### Purpose

Reduce CPU time for complete feed creation and replacement in populated v4 databases.

### User Request

Optimize the SDK on local data, targeting at least fivefold improvement. Use internal reviewers only. Keep all data private.

### Assistant Understanding

Complete snapshots still require exact ordered comparison. Sparse deltas in the consumer have a separate path. The SDK cannot promise a fivefold improvement in filesystem barriers owned by callers.

### Acceptance Criteria

Compare optimized binaries on identical isolated snapshots. Report measured ratios, unchanged and changed outcomes, address families, committed validation and limitations. No public or durability contract changes.

## Analysis

In firehol/iprange @ 8fedaef6, v4/rust/iprange-livedb/src/draft_store/feed_merge.rs caches only the last transformation. Of 49 sampled stacks on a mature database, 41 contained combine_memberships and four contained membership_delta. range_merge.rs separately charges old and new records even when identical.

## Pre-Implementation Gate

Status: ready

Problem / root-cause model: alternating memberships force repeated dictionary decoding and interning. Refcounts spill even where a record is retained. Eliminate redundant work within the existing walk.

Evidence reviewed: binary-format-v4.md section 16.3, design-iprange-engine.md, draft_store/feed_merge.rs and range_merge.rs, membership_delta.rs, feed_workflow_tests.rs and private release profiles.

Affected contracts and surfaces: both IP families, Rust and C callers of exact feed workflows. No format, CLI, schema, storage, signature or synchronization changes.

Existing patterns to reuse: exact transaction-local membership IDs, selected_membership_bits, ordered output coalescing, RefcountRun and test-only work counters.

Risk and blast radius: check cache keys on collisions, bound storage, avoid retaining mapped references. Cancel only matching old and new run starts. Count splits and coalescing correctly. Preserve zero-count cleanup for new dictionary entries. Keep cancellation, empty-map path, abort and no-change semantics.

Sensitive data handling plan: isolated private reflinks and synthetic tests. Publish only aggregate timings and counters. No configuration or identifiers.

Implementation plan: milestone one, step one optimize feed transformations and unchanged reference accounting within the existing owners. Step two verify varying overlap and fragmented repeated values and compare release samples. No new public contracts.

Validation plan: use focused necessary-work and workflow tests, both families, integrity checks, architecture and mmap gates, and internal adversarial review. Private release benchmark series and final workspace gates may each take 5–15 minutes. Keep fresh targets and fixture clones isolated, with low-priority bounded concurrency.

Artifact impact plan: record benchmark limits here. Existing specs, instructions, skills and user documentation remain valid if internal work alone changes. Keep pre-existing formatting debt under SOW-0041 separate.

Open decisions: user authorized SDK optimization and internal reviewers only. No external review, push, installation, deployment, or durability change.

## Implications And Decisions

Recheck any proposed public design change with the user. Signing remains paused.

## Plan

Follow the two steps in the gate. Measure the same release profile before and after.

## Execution Log

### 2026-12-21
Internal plan review approved the existing merge optimization. Charge old starts only when consuming an old segment. Test incoming prefixes, coalescing, splits and collisions. Retain the existing public lifecycle.

Private baseline varied from 16.87 seconds with sampling to 55.33 seconds in an earlier run. Use paired measurements.

## Validation

Release measurements, verification and internal review outcomes are recorded below.

## Outcome

Completed. The private importer and live update paths passed their respective checks.

## Lessons Extracted

Compare multiple distinct membership values, including unchanged replacements.

## Followup

Review additional bottlenecks against measured cost.

## Regression Log

None recorded.

### 2026-12-21 implementation and measurements

The exact merge now checks the existing feed bit and reuses bounded, exact membership translations. New feeds skip uncovered memberships. Old and new canonical run starts with the same ID cancel before reference accounting. The merge still constructs output pages. There are no durability, mapping or public API changes.

Six focused tests and 28 integration cases passed. Live validation after each tested split and rejoin covers IPv4 and IPv6, including both IPv6 endpoints. The architecture, static mmap and runtime mmap gates passed. The first targeted filter selected zero tests. Corrected the filter and built the matching debug worker after a stale-worker rejection. Internal review of the step passed all seven roles after adding per-state validation, populated IPv6 coverage and corrected evidence identity.

Optimized native private benchmark used three interleaved pairs on fresh clones of one 272 MiB snapshot and a 66-range feed. The same driver used the SDK release build before and after the product changes. Test-only additions followed. Times in seconds, median of three, with system load varying.

| Operation | Baseline | Updated | Factor |
| --- | ---: | ---: | ---: |
| Identical replacement finish | 22.3208 | 1.4004 | 15.94 |
| Identical replacement through close | 23.6348 | 2.4576 | 9.62 |
| One address removed by replacement, finish | 17.5382 | 1.7257 | 10.16 |
| One address removed by replacement through close | 18.5590 | 3.2968 | 5.63 |
| Same removal including separate projection readback | 19.75 | 4.56 | 4.33 |

All three changed optimized clones passed separate structural validation. This is a local workload result. Sparse ingestion uses a separate targeted operation. No blanket pipeline speedup, cross-platform performance claim or release gate is implied.

## Milestone 2 — writer lifecycle and storage reuse

User decisions 60, 61 and 62B supersede the separate maintenance and monotonic length rules. The SDK is unreleased. Change both readers together. One explicit publication per successful batch, two ordered durability barriers, abort unfinished drafts on close. Sample registered readers under the gate at draft start. Integrate safe whole retirement groups before allocation, prefer low holes, release free suffixes after durable publication. Protect current and pinned pages. A longer predecessor must pass all checks except physical length and be immediately superseded by a fitting same-file header with correct slot parity. Preserve failure classification and retry excess tail cleanup safely on reopen.

Gate before coding — independent internal review of this plan. Verify positive and negative header pairs in Rust and Go, live readers across writes, no-op behavior, abort, durability failure ordering, repeated updates and truncation with structural validation, worker compatibility and private release workload. No deployments.
Internal plan review returned GOOD TO IMPLEMENT. Revalidate predecessor structure, preserve no-op behavior and sync before recovery trim.

Review correction — require draft ownership when a bitmap page claims the pending transaction. A corrupted birth field alone must never authorize in-place mutation. Cache a bounded last proof per bitmap level and verify the dirty chain on misses. Check failed truncation residue and remapping on retry. Both readers and recovery paths must accept a fitting proven successor.
Review correction — check retirement page integrity and protected roots, reserve slots and duplicate free bits before direct scratch reuse. Exercise recycling and bitmap height changes with mapped fixtures.
Final review correction — exclude base roots and original bitmap path pages from free-bit selection. Preserve sequential dirty-chain traversal during checksum sealing.
Reopen review correction — normalize the mapped length after writer claim to match the generation selected under the gate. Test growth and shrink between mapping and selection.
Use the existing unmap operation before resizing to expose a failed resize to close recovery.
Apply the same handoff fix to the Go writer. Refresh both cached physical and mapped lengths on claim. The independent Go write allocator stays outside this Rust milestone.

### Verification of milestone 2

- The final release benchmark alternated three baseline and three optimized runs per case on independent copies of one 272 MiB database. The baseline uses the original explicit maintenance call. The optimized path includes normal recycling. The comparison includes setup through writer close, excluding subsequent verification.
- One changed address took 17.1383, 17.2108 and 17.1213 seconds before the change and 2.2164, 2.2767 and 2.2672 seconds after it. The median fell from 17.14 to 2.27 seconds (7.56×). Unchanged input took 16.8439, 16.7238 and 18.0253 seconds before and 1.4076, 1.3456 and 1.3604 after. Its median fell from 16.84 to 1.36 seconds (12.38×). All six optimized outputs passed structural validation. These are SDK replacement times on IPv4. IPv6 has correctness coverage, no equivalent speed claim.
- The Rust SDK suite passed 631 tests with eight ignored. Architecture, static and runtime mapped I/O checks and the four-target source graph passed. Clippy completed with existing warnings. Go bootstrap, mapping, writer and live tests passed, including tagged open checks and the named writer claim regression. A Go reader opened a shortened Rust generation and returned the expected value.
- Internal re-review confirmed the mapping handoff and failed resize corrections. The writer gate, registered reader pinning and two publication barriers remain required. Recovery can perform additional syncs at open. The standalone Go allocator still requires explicit recycling. The ingester uses the Rust implementation.

### Central build follow-up

The user approved further central construction and sync optimization. Keep the existing ordered algebra, exact sequence comparisons, budgets and publication contract. The full copy has 186083 distinct memberships. Avoid secondary decode caches for sources with at most one membership. Reuse their unused shares for bounded output caching when many sources participate. Replace the event heap minimum directly with the same source's successor where available, keeping boundary order, cancellation and small-source behavior. Compare identical release builds with sorted inputs, test both families and source exhaustion, validate all central projections and check the full import on a new private root. No format or public API change.
Internal plan review passed. Limit expanded output to skipped single-membership shares and the existing heap. Preserve exact equality and bound optional probes. Exercise both key widths and tight budgets.

### Central construction verification

On the same 412 sorted private inputs the isolated release union took 29.69 seconds before changes, 13.77 seconds after reallocating spare cache shares and 10.66 seconds with direct heap advancement. These are individual samples. Every byte beyond the two metadata pages agreed across all three outputs. The integrated thin-LTO run spent about 11 seconds with all inputs mapped, compared with about 17 previously. Internal review passed runtime behavior and identified a test-only target-size assumption, corrected with size_of. All 633 enabled Rust SDK tests passed, eight ignored. The corrected budget test passed independently. The four-target source graph, architecture and both mapped storage checks passed. Clippy completed with existing warnings.

### Decision 63A — private import construction

Approved before implementation on 2026-12-21. Internal plan review found no blocker. Use exclusive file creation under a fresh inaccessible root guarded by import.incomplete. Build sorted current membership and dated maps directly, reuse algebra for central membership and initialize reader tables ready once. Existing live operations and normal publication retain their recovery protocols. On any failure leave the private tree unusable. Sync each finished file on its original handle, group directory syncs bottom up and publish completion once after readback and source checks. Verify existing destinations, interruption, empty output, subsequent ordinary writes, full data equivalence and syscall counts against the same sample.

### 63A construction verification

Implemented exclusive private feed, direct and union construction. Internal review found that a duplicate publication handle could exceed the two-file union budget and that immutable output needed a canonical sidecar absence check. Dropped the duplicate before reserving the reader table, retained the mapped main handle and added conflict and overlap tests. Shared sidecar initialization preserves the normal creating state and crash hook.

The importer measured 149 file syncs and 38 mapping flushes versus 328 and 101 on the same 12 feeds. Four paired release samples reduced median wall time from 5.293 to 2.062 seconds. The final 412-feed run took 92.91 seconds with concurrent tests versus an earlier 150.58 seconds. All 47555476 ranges and central data after the metadata pages matched. No change to ordinary live publication or the binary format.

### 63A final checks

The full suites passed with 634 enabled SDK tests and 171 enabled ingester tests. Borrowing the feed name removed a new enum size warning. The affected SDK and import tests passed again, as did the four platform source graph, architecture and mapped storage checks. Ingester Clippy passed with warnings denied. The SDK retains unrelated warnings and pre-existing formatting differences in the reader policy helper.

The last full run took 67.75 seconds with 690780 KiB peak RSS. The same range, ledger, source copy, audit and central checks passed. The three release runs took 67.75 to 92.91 seconds with varying concurrent work. After module ordering, the rebuilt matching release worker and ingester passed the sample comparison again.

### Private union resident memory

The user requested reducing central build memory after 63A. On Linux release resident translations of shared file mappings periodically during the private union sweep and in chunks during checksum sealing. Advisory only. Retain all files, mappings, locks and the existing final flush and sync. No change to formats, live updates, ordinary algebra or other platforms. Recheck identical data, sync counts, elapsed time, memory and ordinary operations. A file-backed page may stay cached in the kernel or be accessed again.

### Private union memory verification

Internal review identified a page-number overflow and repeated release of growing checksum prefixes. Use wide endpoint arithmetic and release each completed 16 MiB chunk once per pass. The private scan releases input residency after each 1048576 boundaries and once at the end. Advice failures leave normal mapped access intact. Reusing the pinned inputs and reading back dirty mapped bytes after release are covered by tests.

In alternating isolated release runs the previous union used 574576 and 584264 KiB in 7.68 and 5.98 seconds. The updated union used 251164 and 246036 KiB in 7.21 and 7.04 seconds. Each had two major faults. Minor faults varied from 70754 to 217662 before and about 158000 after. No speed improvement is inferred. All data pages matched.

The full thin-LTO run took 52.45 seconds and peaked at 357704 KiB versus the previous 690780 KiB with the same allocator settings. Feed preparation alone reached 352968 KiB. Input order, concurrent work and cache state affect timing. The audit, 398 raw copies, 1234 ledger hashes, 47555476 ranges across 846 files, 412 totals, central pages after the headers, structural validation and three projections matched. The trace remained at 149 file syncs and 38 mapping flushes. All 634 enabled SDK tests, 11 import-related tests, four platform source graph, architecture and mapped storage gates passed. Strict ingester Clippy passed. SDK Clippy retained unrelated warnings.

### Follow-up memory and throughput work

User approved all four opportunities. Internal analysis supports deferring private union reference counts within the existing heap budget until checksums are sealed, with the original path for excess IDs. Retain the same file format, ordinary SDK behavior and durability. For the importer serialize finished audits per feed, stream the final sorted JSON before central construction, retain compact offsets and digests, and recheck all source files with bounded parallelism after central completion. Use balanced merges for large sorted cohorts with bounded carry levels. Keep the four feed workers, exact membership and audit semantics. Compare release measurements to the existing full private fixture and verify correctness before accepting each change. Targets of under 200 MiB and 40 seconds are experimental.

Implemented the bounded dense reference table for Linux private unions.
Overflow IDs retain the existing batch path. Counts are applied at leaf
sealing, with checked addition and rejection of any unconsumed references.
Internal review reported no defects. The mixed table and fallback test
passed, along with all 635 enabled SDK tests, architecture, mmap storage,
mmap runtime and the source graph for four targets. Clippy completed with
existing warnings. The isolated 412-input release build reached 172064 KiB
in 6.64 seconds versus 246036 to 251164 KiB before the change. All central
data after the two file headers matched. Evidence is under sdk0042 at
revision m6 with logs t94, l94 and .94 gates.

### Central build working set

The user approved reducing private union memory. Internal review and
mapping samples indicate dictionary lookups bring earlier pages back.
Keep the existing Linux-only release of completed chunks and revisit a
bounded rotating portion of older output on chunk transitions. Limit
additional advice to four 16 MiB chunks per transition, keeping total
advised bytes linear. Do not change data, mapping lifetime, budgets,
checksum sealing, flushes or ordinary publication. Measure isolated RSS,
runtime and full private import before retaining this change.

The first 16 MiB interval test saved only 1156 KiB. Try revisiting older
pages every 65536 emitted ranges, the existing progress checkpoint. Cap
each revisit at 64 MiB independent of output size to preserve linear work.

At 64 MiB per checkpoint RSS fell to 146640 KiB and elapsed rose to
7.37 seconds. Compare a 32 MiB cap before accepting the interval.

The Linux private union now rotates through up to 32 MiB of previously
released output every 65536 emitted ranges. Normal online updates and the
file format are unchanged. Independent internal review found no defects.
Isolated release comparison reduced peak from 179220 to 143532 KiB and
raised elapsed time from 6.25 to 7.34 seconds. Minor faults rose from
145179 to 254746. The rolling cursor test covers growth and wraparound.

Two complete thin-LTO runs on the 412-feed copy reached 194852 and
194340 KiB in 43.09 and 46.84 seconds. Both met the experimental 200 MiB
target under the documented allocator settings. Neither met 40 seconds.
The report and central data after headers matched in both. Verification
matched 47555476 ranges in 846 files, metadata, 398 raw copies, 1234 ledger
hashes, central structure, 412 totals and three projections. The sample
retained 149 file syncs and 38 mapping flushes. All 636 enabled SDK tests
and 17 enabled import tests passed.

Architecture, mapped storage, runtime and four-target source graph checks
passed. Clippy completed with existing warnings. Evidence is under sdk0042
at m7 with t100, l100 and the .100 gate logs.

The binary format and engine specs and Rust README cover the SDK changes.
Existing project instructions and skills still apply to this work. No
separate operator workflow is introduced. Review covered both readers,
reclamation, publication and the private output paths. Private fixtures
and measurement logs stay outside version control.
