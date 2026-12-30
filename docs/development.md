# Development Notes

This document is for contributors/maintainers (and LLMs) working on Raven’s Rust codebase. User-facing behavior is documented in `README.md` and `docs/`.

## Where to look first

User-facing docs:
- `README.md`
- `docs/cross-file.md`
- `docs/r-package-dev.md`
- `docs/directives.md`
- `docs/diagnostics.md`
- `docs/diagnostic-corpora.md`
- `docs/indentation.md`
- `docs/r-console.md`
- `docs/debugger.md`
- `docs/plot-viewer.md`
- `docs/data-viewer.md`
- `docs/help-viewer.md`
- `docs/document-outline.md`
- `docs/coexistence.md`
- `docs/configuration.md`

Key code entry points:
- Cross-file metadata extraction: `crates/raven/src/cross_file/mod.rs` (`extract_metadata()`)
- Dependency graph: `crates/raven/src/cross_file/dependency.rs`
- Scope artifacts + interface hash: `crates/raven/src/cross_file/scope.rs`
- Path resolution: `crates/raven/src/cross_file/path_resolve.rs`
- Real-time updates / diagnostics gating: `crates/raven/src/cross_file/revalidation.rs`
- On-demand indexing (synchronous, in `did_open`): `crates/raven/src/backend.rs` (`index_file_on_demand`, `index_forward_chain`, `index_backward_chain`)
- Package loading: `crates/raven/src/package_library.rs`
- Namespace member authority: `crates/raven/src/package_library.rs` (`namespace_member_status_sync`) — the single source of truth for the `namespace-member-not-found` diagnostic. **Not** `get_exports_sync` (which powers `pkg::` completion). It is synchronous and never spawns R or mutates the cache, so a not-yet-warmed package returns `Unknown` and the diagnostic surfaces only after background warming republishes. Exports-completeness is stamped at every load path and never downgraded by `insert_package` (see `docs/package-database.md`). Because warming `pkg` can change `pkg::member` diagnostics in *other* open docs, a `did_change` whose background prefetch loads something force-republishes siblings found via `open_docs_referencing_packages` (`backend.rs`, issue #503).
- Package state: `crates/raven/src/package_state/` (`PackageState`, `derive_package_state()`)
- Package namespace: `crates/raven/src/package_namespace.rs` (workspace detection, namespace model)
- Help rendering: `crates/raven/src/help/` (Rd2txt, Rd2HTML)
- Libpath watching: `crates/raven/src/libpath_watcher.rs`
- Qualified member resolution: `crates/raven/src/qualified_resolve.rs`
- Parameter resolution: `crates/raven/src/parameter_resolver.rs`, with package functions in `crates/raven/src/signature_cache.rs`
- Roxygen parsing: `crates/raven/src/roxygen.rs`
- Content provider: `crates/raven/src/content_provider.rs`
- `raven parse` (per-file statements, comments and tree as JSON Lines): `crates/raven/src/cli/parse/` — `document.rs` (envelope, error document, the UTF-16 position unit), `statements.rs` (statements and the rule that gives every comment exactly one owner), `tree.rs` (expression nodes), `resolve.rs` (name resolution: it walks the `DiagnosticsSnapshot` streaming scope `raven check`'s undefined-variable collector walks, via `DiagnosticsSnapshot::with_scope_stream`, and adds R's search order on top, from each file's package-load events). It reuses `raven graph`'s `display_path` so `path` values join the graph's `files[].path`; `crates/raven/tests/cli_parse.rs` checks that, the framing, and the exit codes against the real binary

## Build from source

Prerequisites:
- Rust toolchain (MSRV: 1.96; the workspace is on the 2024 edition)

Clone and build:
```bash
git clone https://github.com/jbearak/raven.git
cd raven
cargo build --release -p raven
# Binary will be at target/release/raven
```

## Build, test, run

- Debug build: `cargo build -p raven`
- Release build: `cargo build --release -p raven`
- Run (stdio): `RAVEN_PERF=1 cargo run -p raven -- --stdio`
- Unit tests: `cargo test -p raven`
- Integration tests: `cargo test -p raven --features test-support -- --test`
- Bun tests (TypeScript): `bun test` (from repo root; `bunfig.toml` sets root to `./tests/bun`). Needs Bun 1.5.0 or later: jsdom 31 fails on older versions. The release-tag tests run `scripts/check-release-tag.sh`, which needs `python3` 3.11 or later on PATH.
- Full local workspace suite (Rust, Bun, and VS Code): `RAVEN_RUN_WORKSPACE_SUITE=1 bun test tests/bun/workspace-suite.test.ts`
- VS Code extension tests: `cd editors/vscode && bun run test`
- Setup (build + install + package): `./scripts/setup.sh`

The VS Code extension tests include a real-layout webview harness for the
data-viewer toolbar's responsive chip-wrap behavior
(`editors/vscode/src/test/toolbar-wrap-layout.test.ts` +
`toolbar-wrap-harness-panel.ts`). The harness mounts the production
toolbar JSX in a webview, pins its width via `postMessage`, and posts the
measured geometry back to the host for assertions. The harness bundle
lives at `editors/vscode/dist-test/toolbar-wrap-harness/` — separate from
the shipped `dist/`, built by `bun run bundle:webview-test` (already
wired into `pretest`), excluded from the VSIX. Set
`RAVEN_SKIP_LAYOUT_TESTS=1` to skip the suite in sandboxes that can't
render a webview.

The live-R suites need more than the editor. The debugger suites
(`debugger.test.ts`, `debugger_prelaunch.test.ts`) need a `raven` binary
(`target/debug/raven` if present, else the bundled `bin/raven`) and R with a
shared libR. The data viewer suite (`data-viewer.test.ts`) and the real-R Bun
tests (`data-viewer-bootstrap-r-integration`, `data-viewer-writer-r`, and the
R path of `data-viewer-arrow-projected-spike`) need the `arrow` R package.
Locally each skips without them. The `VS Code Mocha Suite` CI job sets
`RAVEN_TEST_REQUIRE_LIVE_SUITES=1`, which turns a missing prerequisite into a
failing test that names it. It installs `arrow` as a Posit Package Manager
binary into R's user library, with the snapshot date set by the job's
`P3M_SNAPSHOT` (part of the cache key; bump it on purpose). With the switch on,
the main config reports in TAP, and the job requires results from each of
the three Electron suites and rejects any of them that is pending or a
`skipped:` placeholder. CI forbids `.only`
(`forbidOnly` in `.vscode-test.mjs`). `.vscode-test.mjs` lists
`debugger.test.js` first, because its first test must run before any debug
session and the test CLI keeps glob order, which is not alphabetical.

### Benchmarks

Run these benchmarks with `--features test-support`. The `startup` benchmark
supports allocation reports with `RAVEN_BENCH_ALLOC=1`; it initializes tracking
outside allocator callbacks before measuring.

- `cargo bench --bench startup --features test-support`
- `cargo bench --bench lsp_operations --features test-support`
- `cargo bench --bench cross_file --features test-support`
- `cargo bench --bench libpath_capture --features test-support`
- `cargo bench --bench edit_to_publish --features test-support`
- `cargo bench --bench indentation --features test-support`

The `Performance` workflow builds the exact PR base and tested candidate before
running either. Push-to-main jobs compare against the event's preceding commit.
Both builds use the candidate's pinned Rust toolchain and the same runner. Each
benchmark suite runs in three serial pairs, reversing order in the middle pair.
Only compiler/download caches are reused; measurements are never restored from
another job. Each revision gets a new target directory. Separate source
directories alone are insufficient: matching Cargo package identities and older
candidate timestamps can cause Cargo to reuse the base executable. The script
rejects reused benchmark artifacts and executable paths outside that revision's
target directory, then copies the verified executables for measurement.

CI covers all `startup` and `indentation` benchmarks, plus `cross_file`'s
standalone cache, helper/package contributions, R6 method scopes and extraction, nested scopes through single-file
and production graph/streaming queries, deep graph scopes, and streaming sweeps
at depths 1 and 5. Each invocation requests a 1-second warmup, 2-second measurement, and
20 samples; benchmark groups can override the sample count.

The gate flags a regression only if both conditions hold in all three pairs.
The candidate's mean runtime must exceed the base's by more than 10%, and the
candidate's lower 95% confidence bound for the mean must exceed the base's upper
bound. Each revision reuses one binary per suite, so code layout changes can
repeatedly slow down unchanged code. The threshold reduces these false alarms,
but it misses a real slowdown whenever any one pair measures 10% or less, even
when the median exceeds 10%. Reports show each paired change and the median. The paired runs
do not establish a combined confidence level.

Missing/invalid measurements and benchmark-set drift between repeats fail the
job. Added or removed benchmarks are listed explicitly and do not suppress
comparisons of common benchmarks. The `performance-comparison` artifact retains
raw Criterion data, logs, revision and compiler identities, executable hashes,
tracked working-tree diff digests, and CPU information even when comparison fails.
Fork PRs receive the same gate and artifact without a PR comment.

To reproduce with two checkouts and a new output directory:

```bash
python3 scripts/compare-performance.py --base /path/to/base \
  --candidate /path/to/candidate --output /tmp/raven-perf-comparison
```

Use Python 3.11 or later and install the candidate's pinned Rust toolchain first.
`--threshold` changes the local slowdown limit. CI fixes it at 10%. Inspect the
paired results and controls before attributing changes to code. A green job
alone is insufficient when the report identifies noisy measurements.

## Profiling startup

Python scripts under `scripts/` measure LSP startup latency:
- `scripts/profile_startup.py`: spawns the LSP, opens files, measures time to first diagnostic
- `scripts/profile_simple.py`: simpler initialization timing

Typical flow:
- `cargo build --release -p raven`
- `python3 scripts/profile_startup.py`

## Heap profiling

For investigating memory usage, allocation patterns, and leaks, Raven supports two heap profiling approaches.

### Quick RSS profiling with `analysis-stats`

The built-in `analysis-stats` command reports peak RSS after each analysis phase — useful for a quick check without any extra tooling:

```bash
cargo build --release -p raven
./target/release/raven analysis-stats /path/to/workspace
```

This reports timing and peak RSS per phase (parse, metadata, scope, packages). Use `--csv` for machine-readable output or `--only <phase>` to isolate a single phase.


## Releasing

### Stable and pre-release channels

The VS Code Marketplace and Open VSX accept only plain `X.Y.Z` versions, so the channel is encoded in the minor version: **even minor = stable, odd minor = pre-release** (Microsoft's recommended scheme). Users opt in with **Switch to Pre-Release Version** on the extension page, and they get the highest version across both channels. Number a pre-release above the current stable release, or pre-release users stay on stable. Odd minors through 0.21 shipped as stable before this scheme; the first pre-release under it is 0.23.0. `scripts/release-channel.sh` is the single classifier, shared by the bump script and both release workflows, and it rejects suffixed versions like `1.0.0-beta.1`.

For a pre-release, the workflows package each `.vsix` with `vsce package --pre-release`, mark the GitHub Release as a prerelease so `releases/latest` (and therefore `setup-raven`) keeps resolving to stable, and skip the Homebrew and apt bumps.

### Version bump and tag

Use the bump script to update versions, commit, tag, and push:

```bash
./scripts/bump-version.sh           # patch bump (default), same channel: 0.24.0 -> 0.24.1
./scripts/bump-version.sh patch     # same as above; 0.23.0 -> 0.23.1 stays pre-release
./scripts/bump-version.sh minor     # next stable (even) minor: 0.23.2 -> 0.24.0
./scripts/bump-version.sh preview   # next pre-release: 0.24.1 -> 0.25.0, 0.25.0 -> 0.25.1
./scripts/bump-version.sh major     # 0.24.0 -> 1.0.0
./scripts/bump-version.sh 2.0.0     # explicit version
./scripts/bump-version.sh --dry-run preview   # print the version and channel, change nothing
```

This updates `Cargo.toml` (workspace version) and `editors/vscode/package.json`, commits the change, creates a git tag, and pushes both. Run from a terminal, it first asks you to confirm the version and channel.

Create release tags only with the bump script. The extension, archive, and Debian package take their version from the tag, and `raven --version` takes it from `Cargo.toml`. Both release workflows run `scripts/check-release-tag.sh` before any build or publish step. It fails unless the tag is `v` plus the `[workspace.package]` version in the tagged commit's `Cargo.toml`, so a tag pushed without the version bump builds and publishes nothing. To check a tag yourself, with `python3` 3.11 or later on PATH:

```bash
git show "refs/tags/v0.24.0^{commit}:Cargo.toml" | ./scripts/check-release-tag.sh v0.24.0
```

### CI build

Pushing the tag triggers `release-build.yml`, which:
1. Cross-compiles the `raven` binary for 6 platforms (linux-x64, linux-arm64, macos-arm64, macos-x64, windows-x64, windows-arm64)
2. Packages a platform-specific `.vsix` for each target (the binary is embedded in `bin/`)
3. Generates a Sigstore-backed build-provenance attestation (`actions/attest-build-provenance`) for each `raven-<platform>.zip` and `.vsix`, so a published artifact can be verified with `gh attestation verify <file> --repo jbearak/raven`

The release and `names.db` workflows build Raven with `--locked` so the build fails if Cargo needs to change the checked-in `Cargo.lock`.

### Publishing

After the build succeeds, manually run `release-publish.yml` from GitHub Actions:
1. Enter the tag (e.g., `v0.2.0`)
2. Optionally check "Publish to VS Code Marketplace and Open VSX"

This creates a GitHub Release with all binaries and `.vsix` files. If marketplace publishing is enabled, it uploads each platform `.vsix` to both VS Code Marketplace and Open VSX.

**Required `marketplace` environment secrets** (for marketplace publishing): `VSCE_PAT`, `OVSX_PAT`.

Optional post-release packaging jobs are gated by repository variables:

- `ENABLE_HOMEBREW_BUMP=true` opens a PR against `jbearak/homebrew-raven`. This requires `release` environment secret `HOMEBREW_TAP_TOKEN`.
- `ENABLE_APT_BUMP=true` builds Debian packages from the Linux release artifacts and opens a PR against `jbearak/apt-raven`, a GitHub Pages-backed apt repository. This requires `release` environment secrets `APT_REPO_TOKEN` and `APT_REPO_GPG_PRIVATE_KEY`, plus optional `APT_REPO_GPG_PASSPHRASE`. The apt repository stores signed `dists/stable` metadata plus `pool/main/r/raven/*.deb`; `names.db` is still not bundled and remains user-provisioned with `raven packages update`, `fetch`, or a committed `.raven/packages.json`.

## Cross-file internals (high-level)

Cross-file awareness is implemented under `crates/raven/src/cross_file/`.

Rough pipeline:
1. Extract per-file metadata (directives + AST-detected `source()` / source-batch requests + library calls)
2. Enrich inherited working directories and resolve `system.file()` sources
3. Discover Shiny application roles and expand filesystem-backed source batches off-lock
4. Compute per-file artifacts (exported interface, ordered timeline, interface hash)
5. Update dependency graph edges (forward + backward)
6. Resolve scope at a position by traversing edges and applying call-site filtering
7. Revalidate dependents on relevant changes (interface hash / edges / working directory changes)

Inherited working directories (step 2) come from a file's backward directives and, for a file without either a `cd` or a backward directive, from the parents that `source()` it (`forward_wd_proposals` in `state.rs`). A file whose proposing parents disagree gets none, and a `# raven: self-contained` file never takes one. The editor's workspace scan and `raven check` both derive them with `derive_workspace_dependency_graph`, which also re-resolves `{import}` script paths when it changes a file's directory. `raven check` and the editor's workspace scan set `reuse_unchanged_artifacts`, so the derivation recomputes scope artifacts only for files whose metadata it changed (see [Scope artifacts in a workspace scan](#scope-artifacts-in-a-workspace-scan)). Open documents run the same rule over their ancestors' graph edges (`enrich_open_metadata_with_inherited_wd`): the document and every ancestor within `max_chain_depth` hops, over `source()` edges and `# raven: sourced-by` edges, are re-derived from the graph rather than read from a closed file's stored directory, which keeps whatever the last workspace derivation gave it. Both derivations recompute every file from the previous round's values, resolve each parent's `source()` calls under its directory for that round (`parent_wd_proposals`, which skips a call that cannot propose before resolving its path), and share the oscillation rule for cycles between disagreeing roots (`settle_inherited_wd_rounds`), so an open file's directory does not depend on the order its ancestors are visited in and matches `raven check`. The exception is a cycle whose `source()` targets themselves depend on a directory that only a transient round passes through: the open-buffer walk collects ancestors from the settled graph and does not see such an edge. In the workspace derivation, a parent that can propose also proposes through its `list.files()` and `tar_source()` batch members as expanded under its directory for the round (`RoundSourceBatches`), since the files a batch lists depend on where its caller runs; the final stage installs the same expansion, so proposals and graph edges come from one listing of each directory. The open-buffer walk keeps each ancestor's stored members, because it runs under the write lock. When a commit changes a parent's effective directory or its edges, `apply_open_commit_plan` queues the affected open documents in `WorldState::open_wd_refresh_queue` (`forward_child_proposals` compares what the parent proposes before and after, reading its directory in path-resolution order: explicit `cd`, Shiny application directory, inherited directory): open children directly, and the open descendants reached through closed children, including children that name a closed file in `# raven: sourced-by` (`queue_open_wd_refresh_through_closed`), since a closed file has no commit of its own to pass the change on. A watched-file change or deletion of a closed parent queues its open forward children the same way (`try_commit_closed_batch`), and `did_change_watched_files` drains the queue once the batch finishes. A detached batch whose commit lands later, from a delayed retry (invalid bytes, exhausted inline attempts), carries the backend on `WatchedResyncCompletion::Detached` and drains the queue itself when the retry's batch returns; an invocation-owned batch needs no such drain, because its handler waits on the receipt through every retry before draining. The next revalidation hand-off re-derives each queued document's metadata through the open metadata refresh, whose commit force-marks it so its unchanged-version diagnostics republish. The same commit retires diagnostics computed against the replaced metadata, which keep a fresh trigger because the text is unchanged: it cancels the debounced workers and advances the gate's per-lifecycle refresh generation (`CrossFileDiagnosticsGate::metadata_refresh_generation`), which the direct publisher (`didSave`) captures with its snapshot and re-checks under the publish lock. A closed file's metadata read from disk holds only the directory its own backward directives give it, so the comparison can see no proposal on either side while the file in fact passes its parent's directory on (the over-budget watched fallback commits such metadata). A watched change or deletion of a closed file that something sources, or that names a parent, therefore also queues the open children it started or stopped sourcing (`has_wd_ancestor`), and their refresh re-derives the directory through its ancestors. A closed intermediate file's own index entry and graph edges keep the old directory until it is re-indexed, so a `source()` path that would resolve to a different file under the directory its parent really runs it in is not followed.

Source-batch expansion is caller-owned and filesystem-backed; it has no
process-global cache. A finalized record stores its ordered ordinal sources and
every existing or potential watch root. `WorldState` derives a bidirectional
parent/root registry only after successful analysis commits. Ordinary commits
do not rebuild that registry eagerly: after the commit CAS succeeds, a bounded
gate re-reads only the parents whose open/closed authority changed and compares
their normalized roots with the installed parent map. The common `OpenEdit`
checks one parent and is therefore O(1) in workspace size. Only an actual
topology mismatch falls back to the full registry sweep, which remains the
single writer of both map directions, net owner-set generation bumps, and
removed-root tombstones. Artifact-cache installs and Pending admission include
any implicit LRU eviction victim in that bounded parent set; a claim-time
eviction is reconciled immediately because enrichment may later abort. Full
workspace replacements rebuild directly. Rejected commits never reach either
path. Watcher delivery
first advances a global monotonic event generation, closing the new-request /
pre-registry race, then advances the monotonic identities of overlapping roots
and looks up their parents. An affected open parent receives a per-URI
latest-arrival refresh owner on the backend's tracked routing-task lifecycle:
newer events update one desired-generation register while one coordinator
serializes physical filesystem walks for that parent. Exact-basis conflicts
retry with bounded backoff until commit, close/reopen, or shutdown. Coordinator
retirement releases single-flight admission before re-reading desired work, so
an event published during the exit window is either reclaimed or owned by a
successor. This prevents both consumed-event loss during unrelated graph/config
churn and bursts of uncancellable same-tree walks. `AnalysisBasis` validates
both the global fence and
the subject parent's captured root identities at the same write-lock commit
that installs metadata, artifacts, graph edges, and the rebuilt registry.
Removed roots remain generation tombstones; workspace replacement never resets
or reuses an identity. Ordered execution is represented by one `SourceBatch`
timeline event, while dependency edges retain individual ordinals so a member's
backward prefix contains exactly its earlier siblings. Batch members bypass
URI-only forward/standalone caches because their rolling symbol, removal,
package, and working-directory inputs are execution-specific. Descendant
ordinary sources carry a two-valued "prefer supplied `PathContext`" resolution
mode, never a call-site/ordinal occurrence identity; the forward-child memo
keys that mode alongside the context fingerprint. This preserves scope for
repeated members without multiplying graph or prefix-cache identities. The
graph remains URI-global, so navigation, missing-file checks, and revalidation
for nested context-dependent targets deliberately use its single winning edge.
For `raven check`, a pure bounded collector walks `(provider URI,
PathContext, lexical-first mode)` states from finalized tar members. The CLI
materializes any external providers through the normal
parse/enrich/`system.file()`/tar-finalize/artifact pipeline into its sole
`WorkspaceIndex`, then passes only providers outside the graph neighborhood to
the diagnostic snapshot's content-precollection seam. Context divergence or
budget truncation disables the standalone-scope cache for that snapshot, but
the collector never mutates graph edges or revisions.

Package-state seeds follow the same snapshot/off-lock/install discipline as
cross-file diagnostics. Callers snapshot the exact raw/derived/config/root
basis and open-record tokens under the `WorldState` lock, then capture a sorted
filesystem projection for DESCRIPTION/NAMESPACE, tracked package directories,
and the complete `.Rprofile`/testthat source closure. Each observed path is
Missing, Invalid, or Valid with the exact bytes/text consumed by detached
derivation; recursive membership catches additions, removals, and renames.
Open-authoritative inputs bind their record token and are omitted from the
shadow-disk projection. Missing/invalid/unknown closure targets never fall back
to a later disk read. The projection is checked after derivation and immediately
before the shared package-projection CAS. Contention gets three complete
attempts; obsolete root/config work is typed Superseded, stable exhaustion is
typed Deferred and coalesces into one exact-owner follow-up. Disabled modeling
choices are represented by empty scans before construction, and no filesystem
work occurs under the `WorldState` lock. After installation, callers refresh
open preamble documents to close the snapshot-to-install race.
Those silent refreshes return exact open-record candidates captured by the
write-lock apply itself; orchestration carries the tokens to finalization rather
than recapturing URIs later, so a close/reopen between refresh and publication
cannot transfer diagnostics ownership to the new lifecycle.

Background workspace scans use a process-wide latest-arrival intent and a
complete immutable candidate rather than merging a raw disk scan at commit
time. Each attempt captures its pre-I/O inputs, performs the disk scan, then
captures the exact post-I/O authority used to derive retained non-scan entries,
open-buffer overlays, package/system-file routing, metadata, and the complete
dependency graph off-lock. The central `PreparedAnalysisCommit::WorkspaceScan`
write-lock boundary preflights both bases and every exact open-record token,
then installs the index, graph, refreshed open metadata/artifacts, completion
state, and authority generations as one transaction. The index replacement is
an exact-version CAS and is the only fallible operation after preflight, so a
stale candidate mutates no central tier. Contention permits exactly one second
full scan-and-derive attempt under the same intent; a newer arrival supersedes
the old intent immediately, and exhaustion never falls back to a partial or
no-scan commit.

Diagnostics are deliberately not marked inside analysis transactions. Workspace
scan and system-file commits return exact one-shot transfer handles containing
post-commit open-record tokens. Startup, configuration, package, libpath, and
manifest orchestration finalize all handles at one shared boundary after their
collect-only convergence work. Finalization prevalidates every handle before
consuming any, unions and deduplicates candidates, applies the trigger cap, and
atomically creates reservations plus force-republish markers exactly once.
Overlapping handles therefore cannot double-mark a URI. A successful newer
commit inherits an unclaimed predecessor before recording a typed successor;
the predecessor is rejected with proof naming that successor, while failed or
pending attempts leave the predecessor claimable. Fallback uses the same
finalization identity and is idempotent, but is permitted only for a genuinely
missing/wrong owner. A handle already consumed by another finalization is a
terminal no-op for that handle: it is removed from a mixed handoff while every
remaining handle is still prevalidated all-or-none. Treating the consumed
handle as fallback authority would double-mark candidates that the first
finalization already owns. The consumed-owner ledger retains only triggers that
survived exact-record filtering and the cap; a later mixed handoff excludes
those still-current triggers only from remaining transfer handles, while
independent direct candidates may represent later semantic work on the same
lifecycle and still reserve. Cap-dropped and reopened-lifecycle candidates also
reserve normally. Watched batches likewise
exclude a pre-reserved candidate from a transfer only when the ticket trigger
still names the current open lifecycle; URI equality alone must not suppress a
close/reopen.

Workspace-scan finalization additionally validates the latest committed scan
intent. Each candidate validates its current diagnostic lifecycle and exact
open-record token, dropping closed, reopened, or otherwise replaced records.
Ordinary closed/open mutations may advance scan-input authority while a
transfer waits; only a successful newer transfer supersedes it.
Keep new scan inputs in the shared two-phase basis so startup, exclusion
reloads, and package-mode rebuilds cannot drift or introduce blocking
filesystem work under the state lock.

Discovery uses an immutable `.gitignore` snapshot (`discovery.rs`, backed by the
Rust `ignore` crate), carried alongside—but evaluated separately from—the
stronger project exclusions. Snapshots load directory rules and absent-file
contexts off-lock; matching never reads disk. Nested rule chains share `Arc`s,
and symlink aliases reuse physical-directory matchers with lexical rule bases.
The workspace walk retains its hidden/vendor pruning and symlink-cycle policy.
Package scanners retain their own traversal domains and prune ignored trees
before capturing file contents.

The file walk and the `.gitignore` pass take a regular file's type from the
directory listing (`workspace_walk::is_listed_file`) and call `stat` only on
links, directories, files the walk collects, names without an extension, and
the first entry of each folder. Data files can outnumber scripts by a thousand
to one, and on a network drive each `stat` is a round trip: with 60,000 CSV
files beside 200 scripts, `raven check .` made 181,233 `stat` calls before this
rule and 1,152 after. The first entry shows that the folder can be searched, not
only listed. Names without an extension are examined because Linux's SMB client,
with the `mfsymlinks` mount option, lists a link to a directory as a regular
file. A link there whose name has an extension (`data.v2`) isn't followed.
`budget_workspace_scan_stats_do_not_grow_with_data_files` in
`tests/performance_budgets.rs` counts the calls.

`begin_discovery_refresh` and `install_discovery_refresh` fence workspace scans,
analysis/close/watch candidates, and package seeds. Package seed targets compare
the exact snapshot revision too, so retrying with an old policy cannot acquire
fresh generation stamps and resurrect ignored inputs. Discovery ownership is
rooted: eligible files and open buffers retain explicit forward targets and
backward-directive parents; unrooted ignored cycles are removed. Watch batches
compute ownership once. Close-time ownership probes cap both scheduled nodes and
inspected edges at the smaller of the configured visited limit and 4,096, using
borrowed adjacency iterators. Budget exhaustion retains the file until exact
batched orphan cleanup after the authoritative close. `.gitignore` watches cover
every workspace recursively and exact ancestor locations, including absent files. Changes inside pruned
trees do not trigger a rebuild.

The scan driver (`run_workspace_scan_transaction_using` in `backend.rs`) makes
up to `WORKSPACE_SCAN_ATTEMPT_LIMIT` full attempts per intent. The derivation
basis is invalidated by any open-document commit, so on a large workspace a
multi-second scan routinely loses its commit CAS to a `did_change`; the first
`WORKSPACE_SCAN_EAGER_ATTEMPTS` retry immediately, and later attempts first
wait for `WorldState::workspace_scan_authority_stamp` to hold still for
`WORKSPACE_SCAN_QUIET_WINDOW` (bounded by `WORKSPACE_SCAN_QUIET_WAIT_LIMIT`).
A retry reuses the previous attempt's disk-scan result when the scan inputs
(folders, depth, exclusions and their generations) are still current, so a
lost race costs one re-derivation, not a second walk. Scans awaited inline in
a notification handler (`run_workspace_scan_transaction_inline`, used by the
configuration and exclusion-reload paths) never sleep: with
handlers running one at a time, no `did_change` can be handled while this one
holds the queue, so the quiet window could only freeze the editor.
Exhaustion is logged at `warn` and leaves the workspace unindexed until the
next config or watched-file trigger, so the ceiling must stay comfortably above
the number of edits a user can land during one scan-plus-derivation. The
workspace walk itself prunes every hidden directory plus the fixed vendored
list (`should_skip_directory` in `state.rs`); embedded worktrees under
`.claude/worktrees/` were multiplying scan time and Find References results
before that rule existed. The watched-file resync applies the same rule to
URIs the index has never seen (`WorldState::is_bulk_discovery_pruned_uri`),
because VS Code's recursive watcher reports every create under the workspace
and a dynamic entry admitted that way survives every later scan. The prune
(`watched_change_admission` in `backend.rs`) indexes anything already
tracked — an index entry or a graph dependent — and carries a path that only
feeds package inputs (by the reseed's own predicate; the seed harvests
`data-raw/**` and prelude-sourced helpers without indexing them) to the
package reseed as a `package_input_only` item that is never read or indexed.

Document analysis has one authority per lifecycle state. Open buffers live in
`OpenDocumentStore`; all closed records live in `WorkspaceIndex`. The closed
authority has two residency tiers under one lock: metadata/scope artifacts
(default capacity 50,000) and full Rope/tree payloads (default capacity 1000).
Full residency always implies artifact residency; full eviction leaves a
Complete artifact record, while artifact eviction also removes any matching
full payload. One shared pin set protects both tiers.

Artifact eviction changes results, not only speed: the dependency graph is built
from artifact records, so an evicted file loses its `source()` links and files
that rely on them get false undefined-variable warnings. That is why the artifact
capacity matches `maxTransitiveDependentsVisited`. A record averages about 48 KB
(measured on 14,565 CRAN source files: 838 MB of live heap with all of them
resident, 378 MB with 5,000), and a scan holds them all at its peak either way.
`raven check` and `raven graph` report the files that didn't fit.

Each URI is explicitly Pending or Complete. On-demand workers atomically claim
a never-reused Pending generation before disk I/O and only that generation may
commit or abort. A full-record commit derives the artifact projection from the
same `IndexEntry`, preserving shared `Arc` identity. Workspace-scan ownership is
stored as record provenance (`WorkspaceScan { generation }` versus `Dynamic`);
there is no parallel URI side set. Scan replacement installs both tiers, pins,
and one version increment under the authority lock, retaining Dynamic
artifact-only entries. CLI per-file overlays project an indexed payload without
rereading or reparsing the file.

Detached closed-file analysis commits through
`WorldState::try_commit_analysis`. Its `AnalysisBasis` captures the exact
subject record plus every authority consumed while preparing the result:
watched generation, graph/config/package routing inputs, open-document context,
and bounded exact closed/raw context identities. The write-lock commit validates
the whole basis before mutating the index, raw cache, graph, metadata cache, or
fanout state. Rejection is otherwise a no-op; the sole exception is releasing
an exact still-current Pending lease so on-demand work remains retryable.
Watched-file groups use `ClosedBatch`, which rejects duplicate or stale members
before the first mutation, then applies the group with one pin recomputation and
one deduplicated, activity-capped fanout reservation. Before commit, peer
upserts/removals are overlaid on every Complete artifact resident (using the
full payload when resident and an empty-content projection after full-payload
eviction) and passed through the same bounded deterministic metadata fixpoint
as workspace scans (`settle_workspace_metadata`, the first half of
`derive_workspace_dependency_graph`). Thus a changed child never commits
metadata derived from the pre-batch version of a parent changed or removed in
the same watcher group. The batch reads back only its own files, so this pass
builds no graph and recomputes no other file's artifacts. In a 1,000-script
project those two steps were 98% of the cost of one outside save. Each prepared
file carries the text of only the parents its backward directives name. Giving
every file every other changed file's text took 6.8 GB for 1,000 changed files.
Authority rejection permits one fresh reread/rederive retry.

Open-buffer edits, metadata refreshes, and `didOpen` installation use the same
`WorldState::try_commit_analysis` boundary. Their basis includes the exact
open-record generation and provenance, editor/lifecycle eligibility,
closed-index and raw-cache generations, and bounded alias/context identities.
Every family also captures the typed `AnalysisConfigGeneration` advanced by
the sole parsed-config writer after a complete recompute. This closes the
interval before later asynchronous reconciliation: depth/budget, on-demand,
package-enable, debounce, exclusion, and other parsed-analysis changes reject
old work immediately. Workspace folders and per-file chunk classification
retain their separate exact stamps.
Parsing and inherited-context derivation may run off-lock, but document,
metadata, graph, cache, pin, package, and fanout effects become visible only
after one write-lock validation. If an edit's context set exceeds the internal
hard ceiling, Raven keeps the exact prepared buffer and commits a fail-closed
local projection; one context-only retry is allowed when unrelated authority
changes, but a changed target token or a second invalidation discards the work.
Every dependent ticket returned by the commit owns a force-republish marker and
must be scheduled exactly once.

Package projections follow the same authority boundary. `PackageInputs` and
the derived `PackageState` are installed through one `WorldState` seam that
advances both record generations, refreshes the local-dev overlay, and mints a
new `system.file()` routing owner only when the effective package name/root
changes. Full seed/reseed installation deliberately mints a fresh routing owner
even for value-equal routing so detached convergence cannot attach to a prior
seed lifecycle. `OpenInstall` and `OpenClose` derive their complete package
projection off-lock and install it only after the surrounding open-analysis
basis passes preflight. `OpenEdit` does the same for live `.Rprofile`, an
already-known Rprofile sourced helper, and testthat preamble/source-closure
edits: it overlays the exact prepared Rope, scans both source-following inputs
off-lock, batches those deltas with any ordinary package-file event, derives
once, and installs the complete projection with the document and graph CAS.
Every source-following projection used by open, edit, close, or post-seed work
is captured without scan-time disk fallback: Raven records a byte-hashed
Valid, Missing, or Invalid observation for each disk-backed root/helper reached
by the iterative literal-source closure, then rechecks every observation
immediately before the state CAS. A rewrite, delete, recreate, or encoding
repair therefore rebases the whole projection rather than combining helper
bytes observed at different filesystem moments.
Package state therefore cannot become visible without the matching document,
graph, lifecycle, and fanout transaction. When any of those projections
changes routing, the open commit returns its exact routing owner plus unmarked
record/diagnostic candidates.
`didOpen`/`didChange`/`didClose` converge `system.file()` for that owner before
one shared cap-and-reservation step unions the routing transfer with the outer
fanout. Candidates retain their outer reservation policy through that union:
the open/edit subject wins the cap, keeps its captured debounce, and is not
force-marked, while dependent/system candidates keep dependent priority,
debounce, and force ownership. Retry exhaustion transfers those same exact
identities and policies to delayed work, so closing and reopening a URI cannot
redirect an old transaction's marker into the new lifecycle.

After a detached package seed installs, Rprofile and testthat preamble replay
also form one projection rather than two tails. One package/open-context basis
owns both scans and the single CAS, so observers see old/old before it and
new/new afterward. Three rejected whole-pair attempts return inert deferred
work keyed by the exact seed identity; no worker starts at that point.
Orchestration first registers the post-seed owner, its complete outer
handle/candidate bundle, and any exact pending `system.file()` dependency under
one write lock, then starts the workers. Registration distinguishes a new
owner, the same owner, and a different owner without replacing either ledger;
same-owner callers deposit their complete bundle, while different-owner
callers retain theirs and retry after the predecessor completes. An unrelated
authoritative live package edit does not silently cancel the tail: the
coordinator recaptures the whole pair against the current package basis while
retaining the outer seed/system handles and exact diagnostic candidates. A
different never-reused seed owner or root is a terminal handoff boundary: the
predecessor still consumes its retained ledger exactly once, while the
successor caller owns current-basis convergence. Package configuration and
library generations are broader: they invalidate the exact projection, but
rebase against the current basis because not every such change creates a
successor seed caller. The package-projection basis carries an explicit
foreground or
exact-coordinator ownership expectation, so registration or routing ownership
that changes after a tail capture rejects the whole projection at the central
CAS. A coordinator whose registration requires routing convergence cannot
commit until that exact transfer is deposited in its retained ledger. A
root/config successor is terminal for that pair but still
consumes the retained outer ledger exactly once; a later seed fails its install
CAS as a strict no-op and transfers to the coalesced retry lifecycle while the
predecessor coordinator is pending, so it cannot overwrite and orphan that
ledger. The coordinator waits for every registered routing dependency, unions
the stable tail candidates with every retained handle, and applies the cap,
reservations, and force markers in one finalization. Deferred `system.file()`
convergence transfers its routing handle to this coordinator rather than
independently finalizing or fresh-capturing open URIs.

`didOpen` additionally owns a never-reused per-URI intent generation, whose
arrival-time target record cannot rebase across an edit, close/reopen, metadata
replacement, or newer duplicate open. It resolves alias topology off-lock,
validates the intent/target/topology under the diagnostics-publish/write-lock
commit order, and only then mints the diagnostics epoch and installs the
record, aliases, lifecycle, raw-cache invalidations, graph, pins, package
projection, and final capped reservation. Direct/forward/backward
prerequisites converge before that commit: dynamic Pending enrichment reports
unmarked affected candidates, any already-owned tickets are drained, and a
fresh final capture reserves the complete union once. A prerequisite that a
convergence round tried and failed to index (a `source()` of a file that does
not exist) stops blocking the commit until a commit retry, so it
cannot exhaust the bounded retry ceiling and degrade the open to a local-only
candidate. `.Rprofile` and testthat
scans overlay all authoritative buffers plus only package routes the candidate
will authoritatively own, and reduce with its package `DidOpen` event into one
package state. Package-library initialization precedes every derivation that
can resolve `system.file()`. Each library build owns an exact construction
key (R path, additional paths, and workspace root — deliberately *not* the
package-input or open-record generations, which change while R is running
without changing what the build would produce) plus the package-config
generation and not-ready state it observed. Its final swap is a CAS on that
basis; a build whose *construction* inputs changed is discarded and `didOpen`
performs one bounded fresh-key retry, while a build whose *routing* basis
merely drifted (a package seed or open/close landed during the ~10–15 s R
spawn) re-captures the routing basis and installs the same library
(`install_built_package_library`) instead of throwing it away. A stable
degraded/unavailable build is remembered by its winning key so opening
continues fail-closed with unresolved package sources instead of looping.

A `didOpen` commit that is refused is handled by cause (`did_open_transactional`
in `backend.rs`, issue #897). A stale in-memory basis means another writer
committed while the attempt derived off-lock. Startup does this at least twice
(the package-library install and the workspace-scan commit, each followed by a
second write), and a file whose derivation is slow enough overlaps both. The
open derives again from a fresh snapshot, and after three such refusals it logs
a warning and switches to locked attempts, which hold the diagnostics publish
lock and the state write lock from capture to commit so that no writer can
overtake them. A locked attempt blocks every state reader and writer for one
derivation. It can repeat: one that finds an unindexed prerequisite releases
both locks to index it and derives again under them, up to the prerequisite
ceiling, and a disk change under one spends the disk budget below. Locking is a
deliberate exception to keeping analysis out of the state lock: the handler
already occupies the only dispatch slot, so retrying without limit would stall
the server under continuous background writes, and giving up would leave a tab
the server never answers for (a later `didChange` finds no record to edit). A
filesystem change under the attempt (alias topology, or a file the package
scans read) cannot be excluded by a lock. It keeps a separate budget of one
retry, after which the open is abandoned with a warning. An open whose
arrival-time target record was replaced is superseded and ends quietly.

`didClose` (`did_close_transactional`) uses the same budgets and the same
locked attempts. Its target differs in one respect. A newer open or close, or
an edit of the record, supersedes a pending close. A background replacement of
the record does not: a metadata refresh after a workspace scan or a dependency
change replaces the record without changing its document, and the editor has
closed the document either way. The close follows the record
(`WorldState::follow_open_close_target`) and derives again. Treating that
replacement as superseding the close dropped it silently and left the closed
tab open in the server, with its diagnostics still published.

Startup does not build the library inline. `initialized` returns immediately
after scheduling the workspace scan and `run_startup_package_library_build`,
which goes through the same `package_init_coordinator` mutex as `didOpen`'s
on-demand path, `raven.refreshPackages`, and the package-settings rebuild, so
at most one R child runs for any library build. While the startup task is in
flight (`Backend::startup_package_build_active`) neither `didOpen` nor the
request-path prefetch callers (`did_change`, on-demand prerequisite indexing,
via `ensure_package_library_initialized`) wait on it: they proceed with the
not-ready library and the build's commit republishes every open document.
Undefined-variable findings that need the library are withheld until then (see
"Package data at startup" below). Because handlers run one at a time,
anything awaited inside a notification handler stalls every queued request;
awaiting the build in `initialized` (or in the first `didOpen`) cost ~20 s
before the first references/definition response on a renv project and used to
spawn R twice. The startup task's non-committing path keeps a libpath watcher
that a racing `didOpen` commit already attached instead of re-swapping it,
which would force a second full libpath rescan.

#### Package data at startup

Three loads decide which names a package file can use, and they finish in any
order: the package inputs (the seed installed after the workspace scan), the
package library (R), and the names in `R/sysdata.rda` (another R call, which
needs the other two). Each commit republishes the open documents, so before
`startup_package_data.rs` a check could run between two of them and report every
name of an `import()`ed package, then withdraw them all seconds later. A slow R
made that happen on almost every start, and a fast one on some.

`WorldState::startup_package_data` records what is still missing. Building a
diagnostics snapshot asks it whether this document's undefined-variable check
has to wait. If so, the collector returns early and the document is remembered.
The rest of the document's diagnostics publish as usual.

- A load is finished inside the commit that installs it
  (`WorldState::finish_startup_load`), never by a task ending. The first library
  build often loses its commit race to the scan or the seed, and the retry or the
  reconcile coordinator installs the library later.
- Finishing a load advances the diagnostics coherence generation. A check that
  was computed while withheld and has not published yet is refused and runs
  again. Otherwise its empty result could use up the document's republish marker.
- `backend::recheck_documents_as_startup_loads` rechecks every withheld document
  after each load. The commit's own tickets do not suffice, because
  `maxRevalidationsPerTrigger` caps them.
- A document that names no package, in itself or in its source neighborhood, does
  not wait for the library. Until a library is ready, base names come from the
  embedded table (`package_db::embedded_base`), which `raven check` never uses
  this way.
- A document with `# raven: sourced-by`, or any document when backward
  dependencies are explicit, waits for the package inputs only if the workspace
  has some (`DESCRIPTION`, `.Rprofile`, or `tests/`).

The wait always ends. With no usable R the library is built without it, at once.
An R that hangs ends the library wait after the 30-second routing deadline. Any
load that is still missing 60 seconds after the scan task ended
(`STARTUP_LOAD_WAIT_LIMIT`) is given up, and the withheld documents are checked
without it. `raven check` loads everything before it checks and is not affected.

When you add a load that supplies names after startup begins, add it to
`StartupLoad`, and test the order in which it finishes last.

After commit, direct and converged-scope inherited
packages are warmed synchronously before any diagnostic ticket starts. A
bounded convergence overflow clears foreign Rprofile/preamble provenance and
commits only candidate-local facts; there is no delayed stabilization publish.
The shadowed closed artifact tier remains resident while the buffer is open:
open-provider precedence hides it, closed commits still veto, and close can
fall back to it without a transient empty-scope window before disk resync.

`didClose` is the corresponding first-class `OpenClose` transaction. Its
never-reused intent is bound to the open record it targets. Each attempt's
commit basis adds the lifecycle epoch, alias ownership, configuration, graph,
closed-index, raw-cache, and package inputs captured for that attempt. Retries
refresh that context but never rebase the target onto an edit, duplicate open,
or close/reopen lifecycle. A background replacement of the same document, such
as a metadata refresh, is followed instead (see the `didClose` retry policy
above). On lock-free attempts disk roots are read and parsed off-lock,
represented by exact content-hashed snapshots, and revalidated while the
diagnostics publish lock is held immediately before the central state CAS. A
locked attempt does the same work holding both locks. The commit atomically
removes the open record and lifecycle, hands aliases to surviving owners, installs a
retained shadow or validated fresh-disk projection (or removes a
missing/excluded root), updates graph/cache/package/Rprofile/testthat state,
refreshes pins, claims watched generations, and reserves one capped fanout.
The same selected projection feeds every subsystem. The empty diagnostics
publication completes while the publish lock remains held; only afterward are
immutable dependent tickets and retained-shadow disk convergence released.
Close-resync rereads and revalidates its disk snapshot before its own CAS, so a
reopen or intervening write vetoes stale work.

Watcher events on an exact open client URI also drive bounded alias-topology
reconciliation. Alias candidates and graph mirrors are derived off-lock from
an exact open-generation/config/owner basis; one commit swaps the alias map,
invalidates old and new raw identities, hands released canonical roots to the
next open owner, refreshes pins, and reserves one capped fanout. A released
root with no remaining owner is immediately resynced to disk. Canonical-target
events do not mutate alias topology: only the uniquely keyed opened spelling
can have been retargeted, so one event affects at most one open record.

The package-state-local static-source closure walker in `package_state/mod.rs`
owns the traversal mechanics shared by `.Rprofile` and testthat preambles:
depth-first execution frames, rich forward path resolution, active-stack cycle
rejection, and the common depth/file/replay budgets. Caller policies only decide
root harvesting, open-buffer text overrides, exclusions, and the `.Rprofile`
`renv/activate.R` exception. Accepted
missing or unreadable targets remain in the routing closure so a later create or
recreate watcher event can rescan them.

### Module map

Key files under `crates/raven/src/cross_file/`:

- `mod.rs` — Public API (`extract_metadata()`)
- `dependency.rs` — Dependency graph (forward + backward edges)
- `dependency/plan.rs` — `plan_file_edges`: the edges `update_file` would insert for one file, with each candidate's provenance and each dropped entry's reason, without touching the graph. `update_file` is plan plus apply. A graph with tracing on (only `raven graph`, and every graph under `cfg(test)`) keeps each file's latest plan; under `cfg(test)` a debug assertion checks after every apply that the plan's surviving candidates equal the edges that file owns
- `dependency/export.rs` — Joins a traced graph's stored edges to their owners' plans by `GraphEdgeDedupKey` for `raven graph` (`cli/graph.rs`). The rows are the graph's edges, not the plans, so an edge removed later (the `system.file()` pass dropping an orphan) is no row, and its stale record is counted in a warning
- `scope.rs` — Scope artifacts, interface hash, scope-at-position resolution
- `path_resolve.rs` — Path resolution (forward vs backward invariant)
- `revalidation.rs` — Real-time updates, diagnostics gating, debounce
- `source_detect.rs` — AST-based detection of `source()`, `sys.source()`, and related calls
- `binding.rs` — Shared conservative binding-count and `assign()` argument-matching walk used by static path and package-vector inference. Its bounded bare-helper policy recognizes exact local shadowing rather than attempting runtime search-path resolution; the `readLines` direct-effect classification uses a whole-document precheck so later or nested recognized bindings cannot make results traversal-order-dependent. Eager `for` nodes expose a pre-effect checkpoint before installing their unknown-mutation barrier, allowing deterministic loop consumers to snapshot an immutable shared package vector while every post-loop query still sees the barrier; pending persistent invalidations suppress the checkpoint. Code in a top-level `if` branch, assignment value, or trusted `local()` body is *source ordered* (`is_source_ordered_context`): it runs at its position or not at all, so its unknown-mutation barriers are ordered rather than persistent, and shadow queries from it are not deferred. A bare `assign()` the walk can't prove is `base::assign` records its literal name plus a separate unknown-name marker, which `named_alias_may_shadow_assuming_base_assign_lexically_at` (the scope collector's `globalenv` check, which already treats bare `assign` as base) ignores unless `assign` itself may be rebound
- `static_path.rs` — Strict folding of computed `source()` path expressions
- `directive.rs` — Parsing of `# raven:` / `@lsp-` directive comments. `classify_suppression_marker` is the single grammar for suppression markers (`ignore`, `-next`, `-start`/`-end`, `-file`, and their `expect` flavors); the analyzer track, the lint track (`linting/nolint.rs`, which adds only lintr's `# nolint`), and the invalid-assignment collector in `handlers.rs` all classify through it, so they agree on spellings, standalone placement, and `[code]` selectors
- `types.rs` — Shared types (`CrossFileMetadata`, `SymbolKind`, etc.)
- `config.rs` — Cross-file configuration (cache sizes, debounce intervals, feature flags)
- `parent_resolve.rs` — Parent-prefix scope resolution (backward-edge traversal)
- `cache.rs` — `MetadataCache`
- `file_cache.rs` — `CrossFileFileCache` (content + existence)
- `property_tests.rs` / `integration_tests.rs` — Property-based and integration test suites

The open-doc-authoritative provider and the closed two-tier authority live at
`crates/raven/src/content_provider.rs` and
`crates/raven/src/workspace_index.rs`, respectively.

### box::use module imports (#662)

box (`box::use()`) is modelled as a **selective import** — a third kind of
cross-file relationship, distinct from both a `library()` package load
(`ScopeEvent::PackageLoad`) and an ordinary lending `source()` edge. Two crate
modules own it, split by concern:

- `crates/raven/src/selective_import.rs` — the **syntax-agnostic** data model.
  `SelectiveImportRequest` carries an `ImportSource` (a package name, or a
  dialect-bearing resolved local-module identity), optional `NamespaceBinding`,
  `AttachBinding`s, destination, exclusions, and import provenance. Resolution combines it with an `ExportSet` carrying an
  `ExportCompleteness` marker and per-member provenance. It is deliberately
  independent of surface parsing and backs both box and `{import}` (#663). Its
  interface hash folds semantic import/export boundaries,
  not source-line provenance, so moving an unchanged import does not churn
  dependents.
- `crates/raven/src/box_use/` — everything **box-specific**:
  - `detect.rs` parses `box::use()` / `box:::use()` calls. Specs are parsed from
    the raw argument text, not only the argument sub-tree, because R precedence
    makes `./mod[a, b]` parse as `. / (mod[a, b])` (`[` binds tighter than `/`).
  - `exports.rs` parses `box::export()` unions and `#' @export` tags, including
    re-exported imports and symbolic wildcard re-exports. Marker-less modules
    derive their partial legacy fallback from the canonical live top-level
    scope rather than from a separate definition scanner.
  - `search_path.rs` captures project-only `box.searchPaths`, the environment
    inherited at state creation, and an authoritative root `.Rprofile` text
    snapshot (or a deferred disk read). One shared cell resolves each detached
    context at most once. The scanner uses the shared binding analysis for
    masked helpers; absent, known-empty, known-path, and unknown inputs remain
    distinct. This is independent of the suppressive package prelude. A dedicated
    box-input generation retires detached metadata and scan work on profile
    changes without cancelling unrelated diagnostics. The diagnostics-coherence
    boundary spans profile installation and importer refresh. External-root
    watches admit referenced or package-input files, never an entire shared
    library through unrelated file events. Plain boxed-future constructors keep
    refresh, target loading, and watched-transaction temporaries out of nested
    handler poll frames. Preserve those boundaries for default-stack safety.
  - `path.rs` resolves `BoxSpec::LocalModule` and `BoxSpec::SearchPathModule`
    without reusing `path_resolve.rs`. Explicit relative paths use the importing
    file's directory. Qualified imports persist an ordered root list selected
    from the captured static inputs or the nearest `rhino.yml`. Unknown inputs
    remain inert. Explicit lists append the importing directory last. Paths
    ignore `# raven: cd` / testthat WD / ordinary-source workspace fallback,
    remain case-sensitive, and try `path.r`, `path.R`, `path/__init__.r`, then
    `path/__init__.R` per root. Exact matches across all roots precede mismatch
    diagnostics. URIs remain raw/non-canonicalised.
  - `resolve.rs` combines explicit or legacy module exports with package
    snapshots, resolves recursive named/renamed/wildcard re-exports with cycle
    and depth guards, and preserves exact original-definition provenance.
- `crates/raven/src/import_pkg/` owns `{import}` detection, exact literal-script
  path lowering, and its separate partial live-private-environment export
  policy. `CrossFileMetadata::selective_import_requests` is the centralized
  lowering iterator used by scope and graph code. Named destinations stay in a
  lower-priority layer in both recursive and streaming scope; they are never
  namespace aliases.

`CrossFileMetadata` stores `box_imports: Vec<BoxImport>` and
`box_exports: Option<BoxExports>` (both `#[serde(default)]`). Local imports also
persist their detached `LocalModuleResolution` (`Resolved`, `CaseMismatch`, or
`Missing`). Syntax extraction leaves that field unset; open/edit, workspace
scan, watched resync, on-demand indexing, excluded-file, and CLI preparation
seams enrich it only after dropping any `WorldState` guard. Graph construction,
scope/artifact resolution, diagnostics, navigation, references, and hover
consume the persisted outcome and must never probe the filesystem themselves.
Workspace ingestion follows referenced selective-module files outside the scan
roots, bounded by chain depth and 50,000 newly discovered targets. It does not
walk external directories. Initial open prerequisites likewise load selective
targets before committing the importing document. Input changes reuse watched
resync transactions to refresh open and closed importers and cold reexports.
The search context records analysis-config authority and open-profile identity;
stale input snapshots cannot replace newer import metadata. Profile changes
retire old diagnostic work even when package-prelude modeling is disabled.

Watched candidate events, including ancestor `rhino.yml` creation/deletion,
re-enrich unchanged importers off-lock and guard an
open-record replacement by its never-reused analysis generation, so a stale
watch refresh cannot overwrite newer editor text. Marker-only events also load
newly resolved targets and their forward dependencies through the existing
on-demand indexer before committing importer metadata, so a cold module can
supply exports without waiting for an R-file event.

`ScopeEvent::SelectiveImport` places resolved imports in the ordinary ordered
scope timeline; the same `SelectiveImportProvider` seam is used by recursive and
streaming resolution, diagnostics, interactive requests, and parameter
resolution. Namespace aliases retain source identity separately from their
visible symbol so shadowing and removal cannot leave stale member resolution.

The box diagnostics pass reuses the attach-list resolver's export sets to
screen direct `alias$member` accesses. For each possible miss, it checks
`namespace_import_aliases` at the use and requires `membership` to return
`Some(false)`. This includes private dot names in marker-less modules. Scope
resolution lets the last binding win, so `AliasBinding::may_reach` separately
drops a finding when any other binding of the alias, here or in a sourced file,
may be in effect at the use. Importing the same module again doesn't count.
Deferred or truncated scope suppresses these findings and their unused
suppression hints. Attach-list findings share the code but need no scope.

Local module imports produce `DependencyEdgeKind::SelectiveModule`. These edges
are present in full and trimmed graphs and participate in interface-driven
revalidation, but `lends_scope()` is false and ordinary-source-only traversal
excludes them from parent-prefix lending and cross-file `# raven: nse` /
`# raven: func` propagation. This typed distinction must not be replaced with
`non_lending`, whose separate exclusion semantics preserve `S_trimmed ⊆ S_full`.

Package imports reuse `PackageLibrary::namespace_exports_snapshot_sync`; the
query is synchronous and never spawns R or mutates the cache. Completeness is
preserved, so only a `Complete` set proves a selected member absent. Static box
package references enter the existing package-warming lifecycle. Local module
exports and provenance come from canonical `ScopeArtifacts` and metadata, not a
parallel index.

Qualified member resolution for `$`, `@`, and literal `[[...]]` recognizes box
namespace aliases before ordinary structural-member lookup. Local definitions
navigate through re-export chains; package members deliberately have no file
location. Selective-member references are identity-filtered by repeatedly using
go-to-definition, while ordinary structural references retain their historical
name-based pooling behavior. Closed/indexed definition hover extracts statements
from `WorkspaceIndex` before falling back to the cross-file file cache.

### Path resolution invariant (forward vs backward)

There is a deliberate distinction in how relative paths are resolved:
- **Backward directives** (`# raven: sourced-by`, `# raven: run-by`, `# raven: included-by`) are resolved **relative to the child file’s directory**, ignoring `# raven: cd`.
- **Forward directives** (`# raven: source`, `# raven: run`, `# raven: include`) and AST-detected **`source()` calls** resolve using `# raven: cd` when present (otherwise file-relative).

Implementation:
- Backward directives must use `PathContext::new()`.
- Forward directives and `source()` calls must use `PathContext::from_metadata()`.

User-facing explanation/examples live in `docs/cross-file.md`.

### Workspace-root fallback for unannotated codebases

For codebases without `# raven: cd`, `source()` paths are often written relative to the workspace root.

For **AST-detected `source()` calls and forward directives** (`# raven: source`, `# raven: run`, `# raven: include`), Raven attempts:
1. File-relative resolution
2. If the file does not exist *and* there is no explicit/inherited working directory: try workspace-root-relative resolution

Forward directives are semantically equivalent to `source()` calls (see `.kiro/specs/lsp-source-directive/`) and must resolve identically across dependency edges, scope, diagnostics, cmd-click, and path completion. This fallback must **not** apply to backward directives.

### Case-leniency vs workspace-root fallback (decoupled, issue #535)

These are two **independent** concepts; do not re-conflate them:
- **Single-case-insensitive-match leniency** — fold a wrong-cased path to the unique on-disk match (exact wins; 2+ ambiguous stays unresolved; ASCII-only). This is **direction independent**: both forward `source()`/directives and backward directives (`# raven: sourced-by` etc.) get it, so a wrong-cased backward directive resolves on a case-sensitive filesystem instead of dropping the edge and cascading false `undefined-variable` warnings. Issue #530 introduced it forward-only; #535 made it bidirectional.
- **Workspace-root fallback** (above) — try the path relative to the workspace root. This stays **forward-only**.

In `resolve_path_rich`, the `try_workspace_fallback` bool now gates **only** the workspace-root fallback; the case-leniency branches are unconditional. Backward resolution (`resolve_path` / `resolve_backward_path_rich`) passes `try_workspace_fallback = false` — gaining the leniency but never the fallback. The backward case-mismatch diagnostic (`collect_backward_case_mismatch_diagnostics_standalone` in `handlers.rs`) reuses the `source-path-case-mismatch` code and `caseMismatchSeverity` policy but with a message that does not claim R errors (R never executes a backward directive).

### R6 instance scope

`cross_file/scope/r6.rs` extracts immutable class facts during ordinary artifact
construction and resolves them into shared method environments. It retains no
ASTs. `ScopeArtifacts` hashes those facts; package `RFileFacts` retains them
independently of the artifact LRU, and `PackageScopeContribution` indexes only
source declarations with ambiguity and helper-masking checks. Fact equality
reuses existing package refresh and source-graph invalidation. Method ownership
intervals are refreshed with local artifacts but excluded from inherited-interface
equality and hashing, so body-only endpoint edits do not fan out to package consumers.

The scope stream installs instance-parent bindings on method frames, below
parameters/locals and above the creator's lexical environment. Point queries at
R6 scope positions delegate to that stream, so source/import ownership has one
implementation. Captured superclass expressions use a completed parent prefix
plus EOF own-file scope, excluding method locals. Its private execution-order
source mode reuses recursive path/ownership/leak handling while honoring sourced
rebindings and removals; ordinary scope retains its existing merge policy. The
creator prefix and EOF walks use separate fresh memos, outside the ordinary
prefix and persistent standalone caches. Provider/graph URIs remain distinct
from display URIs: superclass facts match exact declaration provenance among
visible contributors. Package source changes also refresh admitted dev-context
consumers such as `demo/`. Diagnostic forward-reference checks distinguish these deferred bindings from same-file source-cycle leaks.

Resolution is lazy per stream, cancellation-aware, depth/member bounded, and
shares immutable member layers across methods. Creator scopes are resolved once
per participating file. Missing isolated siblings can use compact package facts;
retained source/import/removal effects require a complete creator context. Missing
contributors and truncated graph walks fail closed, preserving independently
proven qualified own members. Package snapshots capture omitted creator parents
from the full graph, and any neighborhood budget truncation vetoes creator-context
inference (including in script workspaces). Completed-parent lookup stays at EOF
through every ancestor. Parent-context transitions reuse package-consumer fanout and
existing commit receipts. Conflicting caller/child writes are vetoed per name
without affecting unrelated members. There is no persistent resolved-class cache or separate
lifecycle generation. Ordinary files without R6 facts take the empty path.
`r6_member_scope` covers CLI behavior; module tests compare stream/point lookup
and provenance; the backend lifecycle regression exercises edits, disk restore,
eviction, deletion/recreation, exclusions, and package-mode changes.

### File-level scope contributions

`cross_file/scope/contributions.rs` owns the selection and projection of package,
test-preamble, and `.Rprofile` contributions. `ScopeContributions` classifies the
canonical query path once and borrows the applicable groups. Both point and
streaming resolution use that selection for attachment seeding, name lookup, and
final scope materialization. Local and sourced bindings take precedence.

The selector also owns `.packageName`, borrowing a shared singleton name set
only for package source and testthat namespace contexts. This binding stays out
of the local-dev export overlay: `load_all()` does not export it. Qualified
zero-argument `base::topenv()` hook assignments are extracted in `sysdata.rs`
with a bounded static policy for direct statements. Their source-ordered aliases
remain separate from the legacy namespace-constructor heuristics. Both feed
the existing per-file hook facts and pure package derivation, so open edits,
close-to-disk restoration, and manifest changes use the existing invalidation.

Helper/setup contributions stay within the queried directory and exclude the
queried file itself. Immediate symbol queries use source order; deferred queries
inside functions use all peers when `hoistGlobalsInFunctions` is enabled.
Attachments always use pre-execution source order and seed conditional loaders
before the timeline runs. Profile applicability remains independent of package
mode, with package-layout withholding applied by the shared selector.

The stream lazily builds a membership index of string slices borrowed from the
contribution snapshot, without allocating a string for each name. It caches only
additional later preamble names for deferred lookups. Leaving a function restores
strict visibility. Point queries iterate the borrowed groups without constructing a
membership index. `scope/contribution_tests.rs` checks the same behavioral
contract through recursive resolution, `is_visible`, `symbol_for`, and snapshots,
including canonical aliases and attachment timing.

Helper hover recovers provenance lazily after scope selects a synthetic binding.
It uses the shared contribution directory/order gates to choose the last eligible
preamble contributing the requested name, then resolves that preamble at EOF
with its inherited attachments. Only file-backed definitions produced by that
preamble or its forward sources qualify; parent-only bindings and synthetic
fallbacks do not. This reuses static-source, deferred-body, and removal semantics
without adding locations or per-name allocations to diagnostic contributions.
Unavailable definitions remain location-free instead of falling back to an older
helper or an unrelated workspace definition.

The CLI keeps shared Rope snapshots of package R files from the complete scan
before admitting documents to the bounded workspace index. It converts evicted
files into package inputs and lets the shared hydration path supply resident
files. Seeding only from resident documents loses helper and package definitions
when unrelated files evict them. Both paths reuse scanned text and the shared
R-file classifier, with no second disk read or duplicate text conversion.

### Scope event evaluation

`cross_file/scope/evaluation.rs` owns event timing and environment membership.
`EventContext` classifies each `ScopeEvent` once: the anchor chooses its owning
function, while the activation boundary controls visibility. Definitions use
their recorded boundary, including assignment RHS completion; sources and
removals use a strict call-site boundary;
function-frame events contribute parameters only within their interval; ordered
pre-entry batches retain their separate stage cutoff.

`QueryContext` combines lexical and already-activated Shiny scopes with the
cursor and hoisting setting. Single-file and graph-aware point resolvers ask it
whether each event is positional, hoisted, or hidden before applying mutations.
The streaming resolver uses the same event classification for ordering, frame
routing, and completed-global filtering. Global events may be hoisted inside a
function, while local events remain position-aware within their owning frame.
The positional/hoisted distinction also preserves removal tombstone behavior.

A `local()` body is a synthetic interval too (`push_local_block_scopes`), but an
*immediate* one: it owns its definitions without deferring the query, because
the block runs where it stands. `FunctionScopeTree` records which intervals are
immediate, and every "is this query inside a function?" decision (the
`QueryContext` phase, the point resolvers' and attachment projection's
`query_inside_function`, the cached resolver's prefix-cache key,
`ScopeStream::query_inside_function`, the undefined-variable hoisting fast
path, and `nested_closure_late_binding_resolves`) goes through
`FunctionScopeTree::any_deferring`, so a query inside only immediate intervals
never reads completed globals. A `source(local = TRUE)` call that provably runs
in the file's own frame (`runs_in_file_frame` in `source_detect.rs`) is
promoted to `SourceLocality::Global` at detection, so the graph, the scope
resolvers, and the handler-side `inherits_symbols()` filters agree; one inside a
`local()` block stays `CurrentFrame` and lends to the block's interval. `library()`, `<<-`/`->>`, and calls whose destination is the global environment (`assign()` and `delayedAssign()` with a proven global environment, `data()` and write-mode `textConnection()` by default, `rm()` with `envir = globalenv()` or `pos = 1`) escape a block (`FunctionScopeTree::outside_immediate`, applied in `annotate_event_function_scopes` via `escaping_effect_anchors`, which covers `Def`, `DataLoad`, and `Removal` events), because in R they reach the search path, the enclosing frame, and the global environment.

A file's top-level `<<-` and global-destination definitions (`mark_global_destination` in `scope.rs`), global `rm()` removals, and global `data()` loads are also recorded, in document order, in `ScopeArtifacts::global_effects` (folded into `interface_hash`). A `CurrentFrame` source whose owner reaches the top level only through immediate `local()` intervals (`current_frame_source_reaches_global`) brings the child's net effect (`child_global_net_effects`: the effects folded in order, `data()` loads expanded to their aliases like a direct call) into the caller's global scope after the call: the recursive resolver applies it even when the block hides the source event (`QueryContext::evaluate_escaping`), and both `ScopeStream` paths merge it into the global frame. A net removal acts like an `rm()` at the call. Only the child's own top-level effects count; sources nested in the child aren't followed.

Traversal and mutation stay with their existing owners. Ordered attachment
projection still discovers conditional Shiny scopes; the evaluation module only
consumes those intervals. Source locality, source-batch execution, recursion
budgets, frame lifetimes, and caches are unchanged. Parent-prefix cache selection
continues to use its existing lexical context before conditional scope discovery.
The ordinary active-scope set is borrowed; only conditional-scope unions allocate.
Single-file attachment projection reuses the point query's active-scope set.
Events bypass conditional ownership classification when no conditional scopes
are active. Keep that common path inline, since the classifier runs for every
event. Strict streaming borrows timeline events through a retained artifact
`Arc` and clones only values stored in frames, as the completed-global walk does.
This avoids copying discarded events and source-batch payloads.

`scope/evaluation_tests.rs` asserts independent expected visibility and package
facts, then compares point, cached point, single-file, and streaming interfaces.
Each streaming contract uses both monotonic checkpoints and direct jumps. The
matrix covers assignment RHS boundaries, global hoisting versus local ordering,
sibling frames, full EOF versus an end-of-line column, source/removal boundaries,
data and selective imports, and ordered Shiny activation.

### Parent-prefix scope and forward-source traversal

Scope resolution has two distinct graph traversals:
- **Parent prefix**: when resolving a file, Raven first walks backward edges to model symbols available at the start of that file. Symbols introduced only by this prefix are tracked separately so they can be filtered when a child is re-exported through a forward `source()` edge. `ForwardSource` and `DependencyEdge` carry `SourceLocality` end to end: `Global` and `CurrentFrame` lend ordinary bindings available through their global/call environments, while `NonInheriting` is declared-only and a hard package barrier. `CurrentFrame` is composed with evaluated capture frames before metadata is stored: caller remains current-frame, global promotes to global, and external/unknown becomes non-inheriting. `ForwardSource` stores only this enum at runtime; custom serde projects the legacy `local`/`sys_source_global_env` booleans on output and normalizes them on input for metadata compatibility. Its serde-defaulted `guarded_by_file_exists` bit is diagnostic-only: graph identity, scope, navigation, and revalidation ignore it, while the path collectors use it to suppress only absent/case-mismatched exact optional sources. Existing outside-workspace targets remain errors. Bare `file.exists` uses the project-wide bounded lexical helper policy: same-file exact/dynamic named bindings are considered, while package- and source-provided masking is deliberately outside this syntax-local proof; `base::file.exists` is unambiguous.
- **Forward sources**: Raven then applies the file's local timeline. When following `source()` calls, real forward-source execution uses a path-local copy of the visited map so one sourced sibling's recursive walk cannot make a later sibling source look already visited. Parent-prefix discovery keeps shared visited pruning to avoid expanding every possible parent/forward path while collecting inherited context. Non-inheriting targets retain graph edges for diagnostics and revalidation but never enter the lending timeline.

A parent walk visits every caller of the file it starts from, so what one caller costs must not grow with the number of callers or with what the hub exports. Two structures in `crates/raven/src/cross_file/scope/` keep it that way; their module and type docs hold the correctness arguments:

- `visited.rs`: every frame keeps the visited map as it was before its own parent walk. `Visited` is a persistent map whose clones share immutable layers. With a plain `HashMap`, each caller's frame copied an entry for every caller visited before it.
- `merged_exports.rs`: callers of one hub get the same memoized export back from `ForwardChildMemo`. An ordinary parent walk is first-wins, so once a name is in the prefix, a later caller can leave it out (`MergedExports`). Package state and attached environments are not first-wins and are always merged. Execution-order (R6 creator) queries merge everything.

On a generated project of 1,000 scripts whose `load_all.R` sources 166 utility files, an edit of the `config.R` that `load_all.R` sources went from about 2.2 CPU-seconds to 0.05. The gain is smaller when scripts load their own packages, because the memo key includes the caller's packages: each distinct set resolves the hub again, and those exports are separate entries. The number of frames is unchanged, and so is the depth and cyclic work they spend, so `raven check` on such projects still grows faster than linearly.

`trimming_changes_no_resolved_scope` resolves random projects at many positions through all three entry points, with whole and with trimmed exports, and compares every scope field; run it with a larger `PROPTEST_CASES` after changing the merge code. `hub_callers_copy_few_entries` in `tests/performance_budgets.rs` counts the entries copied per caller instead of timing them.

Ordered source batches share the detached expansion, watch-root ownership, generation fencing, graph identity, and left-to-right scope resolver originally built for `{targets}` `tar_source()`. `SourceBatchKind` separates tar's contextual working-directory semantics, ordinary bounded `list.files()` source loops, legacy Shiny global loading, and Shiny's shared helper support environment. The serialized `tar_source_ordinal` and `tar_source_expansion_watch_paths` names remain for metadata compatibility, but their runtime contract is batch-generic: kind plus call site plus ordinal identify a member, and expansions replace all derived members atomically. The ordinal name was reassessed after adding Shiny batches: no semantic change or rename is warranted because ordinals remain dense, zero-based positions within every ordered batch, while renaming the serialized field would add compatibility churn without clarifying runtime behavior. Detection never touches the filesystem; expansion runs outside state locks, after working-directory enrichment, except that the workspace derivation also expands a batch under each directory a settle round gives its caller (`RoundSourceBatches`; see "Cross-file internals"). Request-bearing `didChange` operations enumerate inside the existing detached OpenEdit derivation and await its atomic document/metadata/graph commit. If any source-file event in one normalized watcher notification belongs to an open source-batch parent, every normalized source-file event in that notification runs as one invocation-owned watched transaction (including any package projection). Config-layer mutations are applied first, but their diagnostic publication joins the same completion boundary. This prevents the parent from publishing after its batch member lands but before an ordinary dependency event from the same notification commits. The owned transaction drains its diagnostic reservations before completing the receipt-backed parent refresh; if package convergence crosses the existing coalesced retry boundary, the parent-refresh obligation moves with that owner and the original handler awaits the shared terminal receipt. A cancelled parent refresh cancels the outer receipt and withholds sysdata admission. Sysdata continuation otherwise keeps the ordinary watcher contract: admission is ordered after the owned transaction, but convergence remains lifecycle-owned. Workspace-replay refreshes use the same generation-owned parent receipts. Workspace graph derivations reuse the expansion already owned by the scan candidate, keeping the complete-graph pin pass and final graph pass on one filesystem observation. Each expansion records the project exclusion patterns used to select its members; reuse fails and re-finalizes both open and closed metadata when those patterns change. Unsafe enumeration and member-cap overflow fail closed without publishing a partial batch; traversal-budget overflow uses the deterministic ordered fallback described below.

Each `tar_source()` call drops its whole batch at the 1,001st distinct `.R` or `.r` path before project exclusions. All calls in one metadata expansion share two search limits, 100,000 ordinary non-R files and 10,000 other entries. The first search overrun drops the current batch and every later tar batch with the same failure reason. Earlier batches stay intact. Keep workspace discovery filters out of this walk. Explicit batches can include scripts in directories such as `renv/`, and pruning a project-excluded directory would change the pre-exclusion member count.

Scope resolution runs a batch up to the queried member's ordinal once for each incoming batch edge, so opening a member re-runs its earlier siblings (`resolve_tar_batch_contribution`). Copying the rolling bindings into every member made checking a batch of n scripts cubic in n. `TarMemberInputs` now classifies each member. One whose top level holds only definitions, function frames, removals and package loads runs without the earlier siblings' bindings and package origins. One that also loads no package, is outside every scope-lending cycle and is not on the ancestor path reads nothing from the batch, so a query resolves it once and shares the result across ordinals and drivers (`ForwardChildMemo::tar_members`). Members with a top-level `source()`, nested batch, `data()`, declaration or selective import still receive the full prefix and cost what they did before: a batch of those is quadratic per query, so checking it is still cubic. Members that each `source()` one shared helper cost more. Each member's execution resolves the helper, and the helper's parent walk visits every member and re-runs the batch up to it. In those nested batches every member is already on the ancestor path (`TarMemberInputs::Revisit`): it skips STEP 1, so it runs with an empty prefix, and a query reuses its resolution while the ancestor entries it read are unchanged (`TarRevisitMemo`). Those reads are recorded by `note_visited_read` at every place the resolver consults a `visited` map. A whole-map read, or a cycle in the graph the query resolves against, turns reuse off. A diagnostic snapshot's graph covers the queried file's neighborhood, so a cycle elsewhere in the workspace leaves reuse on, while one through the helper turns it off (100 such scripts then take about 50 seconds to check). Source paths resolved against a member's supplied context are cached per query (`ForwardChildMemo::source_paths`), since resolving one lists its directory. Checking 50 such scripts took 100 seconds and now takes about 1.5. The fold over those nested batches remains: one per helper parent per executed member, so a query costs time cubic in the batch, and `raven check .` of 200 such scripts still takes two to three minutes (opening the last one, about 8 seconds). The walks of different members differ: each has the executing member on its path, and their chain order, package origins and visible positions reach the result. The equivalence oracle (`tar_member_oracle`) forces every member onto the full prefix and compares contributions, scopes and diagnostics. It also resolves every revisit the memo would reuse again and counts results that differ, because a wrong reuse can change only bindings that the enclosing merge drops.

`try_walk_counted` charges each WalkDir result. A regular file whose name needs only an extension check spends the larger allowance if it isn't an R script or a symlink. Even hidden data files reach that check. Roots, directories, R scripts, links (including links to ordinary files), errors (including loops) and pruned aliases spend the smaller allowance. WalkDir reads and sorts each directory before yielding it. Accepted directories pay for their children as the walk yields them. For pruned directories the walk charges the sort comparisons instead, at least one fewer than the number of readable entries. The check runs at the next yield, so one directory read can overshoot the limit.

The larger limit keeps ordinary data directories affordable. On macOS arm64 a release `raven check` of a workspace with one helper and 100,000 empty text files in `R/` took 2.16 seconds. With one more text file it dropped the batch in 2.11 seconds (medians of three runs, including workspace discovery). The smaller limit still stops a mesh of 20 directories, each linked to the other 19, in about 0.7 seconds even with no R files.

Both `tar_source()` and `list.files()` retain a typed failure reason for member-cap overflow. The latter also records an unreadable directory entry or matching file and a matching `.R` directory. Each failed expansion logs the parent, call site, arguments and reason at debug level. `apply_tar_source_expansion` installs `source_batch_failures` with the members and `reuse_tar_source_expansion` copies both. This keeps the warnings in `raven graph` and the text footer of `raven check` tied to the final expansion after working-directory inheritance. The `raven check` footer collects the failures from each target's computed diagnostic snapshot: the target's own metadata and every file the snapshot read, including chunk documents and providers loaded from outside the scan. So files that fed no checked target add no notes, and a failure seen from several snapshots is listed once. A testthat helper's batch reaches test files through the preamble (`walk_static_source_closure`, which expands it without the helper's own metadata) rather than a snapshot, so when the preamble is the only path to the helper, the footer notes it only when the helper is a target itself. The editor shows one window warning per session after publishing diagnostics for a snapshot with a failed batch. Direct and debounced publishes share that flag so repeated edits and watcher refreshes don't repeat the warning.

The watcher regression suite includes a 32-round create/change/change/delete soak across a tar parent, a Shiny parent sharing the same `R/` member, and a bounded `list.files()` parent. Every mixed notification must advance the global event fence and both watched-root generations, recompute all three parents, converge metadata/graph/artifacts/undefined-symbol diagnostics, release coordinator/completion/revalidation/coherence owners, and return transient registry and closed-artifact cardinalities to their bounded baseline. The test also verifies that deliberate generation tombstones stop growing after the first indexed Shiny helper establishes its own transient watch roots. Current production admission serializes watcher notifications and provides no reproducible path for overlapping independent coherence receipts, so receipt redesign remains deferred. Revalidation also found no current-main regression requiring `lapply`/`sapply`/`purrr::walk` detection; that broadening remains unsupported rather than being added speculatively.

The detector later grew three bounded forms, driven by the common non-package testthat idiom `for (file in list.files(file.path("..", "..", "R"), pattern = "[.]R$", full.names = TRUE)) source(file)` in `tests/testthat/setup.R`. `list.files()` may be the loop's own sequence instead of an adjacent assignment. The directory goes through the same `static_path::fold_string_expr` as a `source()` path. `ListFilesExtensions::from_pattern_literal` accepts an exact allowlist of pattern spellings, and the either-case spellings also select `.r` members at expansion. Two binding-collector facts make the fold possible. `list.files` is on the side-effect-free helper allowlist. A `for` statement whose sequence is side-effect-free installs its unknown-mutation barrier at the body rather than the loop start, because only the body can rebind names, and it runs after the sequence. `helper_use_is_deferred` likewise treats a top-level `for` sequence as immediate. A directory held in a variable still fails closed, because the loop's own barrier invalidates single-assignment candidates file-wide.

The package-state static closure walker that scans `.Rprofile` and testthat preambles follows these batches too. It expands a `StaticPreludeEvent::SourceBatch` when its frame reaches it, through `tar_source::list_files_batch_members`. That is the editor's expansion, so the cap, containment, and whole-batch failure rules are shared. The members are spliced into the frame as `Source` events carrying `resolved_uri`. They must not be re-resolved, because a leading `/` is workspace-root-relative to Raven. The listed directory enters `sourced_files` for routing, and both rescan predicates also match a path whose parent is routed, so creating a member triggers a rescan.

Testthat preamble contributions no longer require package mode. `testthat::test_dir()` sources `helper*.R` and `setup*.R` in a project without a `Package:` field, so `derive` fills `test_helper_symbols`/`test_helper_attached_packages` whenever a workspace root is known and package mode isn't `Disabled`. They are keyed to `PackageScopeContribution::test_preamble_root`, which is distinct from the package-only `workspace_root`. Consumers go through `test_preamble_root()`, which falls back to `workspace_root` because a package workspace always implies a preamble root. Script mode still gets no implicit `library(testthat)`, since that attach is derived from a package `DESCRIPTION`.

Shiny layout discovery is an enrichment-time filesystem operation in
`cross_file/shiny.rs`; scope queries never rediscover mode or membership. The
candidate gate is intentionally narrow, while discovery reads only the direct
application directory and exact direct `R/` directory. The captured project
exclusion matcher filters the current candidate and directory entries before any
mode, marker, ordinal, or batch decision. Selection is case-insensitive with
exact-spelling precedence and ambiguity failing closed; `server.R` selects
legacy mode before `app.R` is considered. Active entries receive pre-entry
source batches: legacy `global.R` is a one-member global batch, then helpers
form an ordered shared-support batch. Single-file mode omits the global batch.
Candidate metadata survives incomplete layouts and inactive conventional files
so watcher ownership can observe entry creation and mode transitions. Candidate
roles remain semantically ordinary: they neither join application identity and
declaration filtering nor receive the application working directory. Semantic
identity for active members is canonical, while `application_working_directory`
keeps the lexical application root; lexical and canonical watch roots map back
to the one raw parent URI.
Discovery also retains the exact selected entry transiently. When a helper or
legacy global is opened before workspace indexing, the existing open-install
prerequisite loop indexes that host and its forward batch, recaptures the
analysis basis, and only then commits the open document and starts diagnostics.

The scope resolver treats pre-entry batches as explicit environment stages.
Legacy global contributions seed support; helper top-level evaluation receives
only its ordered prefix; entry roots receive completed support. Function bodies
inside helpers resolve against completed support to model R's late binding.
Helper removals are layer-local: removing a support shadow reveals an inherited
global binding, while removing a support-only name leaves it absent. `ui.R` and
`server.R` remain sibling environments and never lend entry-local bindings to
one another. Cross-file `# raven: nse` / `# raven: func` collection applies the
same roles in two phases: eager policies use only preceding helper declarations,
while deferred function-body policies may use the completed helper set.
Revalidation deliberately remains a conservative graph superset.

`application_working_directory` is derived during the same enrichment and sits
between explicit `# raven: cd` and inherited working-directory state in
`PathContext`. It is a hard forward-resolution base, suppresses the workspace
fallback, and propagates through ordinary nested sources until `chdir = TRUE`
reanchors at the child directory. Backward `PathContext::new` remains unchanged.
The generic source-batch root registry owns Shiny entry/global/helper/marker
refreshes, so watched mode changes reuse the same generation fences, open-buffer
authority, closed-file indexing, atomic graph commit, and diagnostic receipt
boundary as tar/list batches. Registry overlap is recursively conservative, so
Shiny owner selection refines it with an ASCII-case-insensitive direct-child
check: incomplete candidates react only to `server.R` / `app.R` mode selection,
while selected layouts also react to direct `ui.R`, `global.R`, `R/`, helper, and
disable-marker events. The shared component comparator also equates normal and
extended-length Windows disk/UNC prefixes, so canonical symlink roots match
ordinary file-URI events. Unrelated application-root descendants therefore stay
in the ordinary watcher transaction.
Discovery runs for every file in an `R/` directory, including during the
workspace scan, so its cost per file must not grow with `R/`. Its watch roots are
the lexical and canonical application directories and their `R/` directories,
never the entries, which recursive overlap already covers. It keeps only the
conventionally named entries of the application directory, reads `R/` only when
`server.R` or `app.R` is selected, and stops reading `R/` once the batch fails
closed (more than 256 helpers, or a disable marker). Before this, 4,000 files in
`R/` took about 30 s and 8 GB to scan.

`tar_option_set(packages = ...)` uses a distinct durable metadata channel,
`CrossFileMetadata::targets_pipeline_packages`, rather than synthetic
line-zero `PackageLoad` events. Detection and static-vector resolution happen
once during metadata extraction; query-time scope resolution never reparses the
declaring file. Recursive and streaming resolution project the package-name set
onto the declaring pipeline only after its ordinary timeline, making the set
order-independent without feeding it into ordinary `Source` events. A private
TarSource initial scope is seeded with the same set before ordinal zero executes;
ListFiles batches are not seeded. Targets-only loaded/attached provenance markers
survive parent-prefix and ordered-batch merging so TarSource edges can lend the
contribution while ordinary Source/ListFiles edges filter it. A real lexical
package load clears the corresponding marker, preserving normal propagation
when both channels name the same package. Conditional helper classification
(such as Shiny deferred scopes) reads the stored targets set directly without
installing it in the running frames, maintaining the same propagation barrier.
The interface hash includes the sorted, deduplicated package-name set: package
order and source anchors are hash-neutral, while a semantic set change
revalidates dependents.

The cached/streaming parent prefix is seeded with the queried URI at `(u32::MAX, u32::MAX)` so a single cache slot covers all positions in that file within a snapshot, whereas the uncached point resolver (`scope_at_position_with_graph`) seeds the visited map at the real `(line, column)`. For acyclic graphs the two seeds are identical. In a cyclic graph the cached prefix is a deliberate over-approximation: a back-edge can re-enter the queried file at `(MAX, MAX)` and so could "see" symbols defined later in that file, but the same-file leak filter (a symbol whose `source_uri` equals the queried URI is dropped from a parent prefix) plus `entry().or_insert()` merging keep the result sound at the symbol level, so those later symbols never surface. Tightening this would require position-dependent cache keys, which would defeat the cache; it is therefore pinned as intentional — `test_cyclic_cached_overapproximates_vs_uncached_point_query` observes the cached and uncached resolvers agreeing on every field at the boundary query (issue #374).

### Interface hash + selective invalidation

`ScopeArtifacts` includes an `interface_hash` used to avoid cascading revalidation when edits don’t change a file’s “exported interface”.

The hash is deterministic and includes:
- Exported symbols — each hashed through `impl Hash for ScopedSymbol`, which covers that type's full identity field set (`name`, `kind`, `source_uri`, `defined_line`, `defined_column`, `signature`, `is_declared`) and deliberately excludes only `defined_end_column` (positional highlight metadata). `Hash` must mirror `PartialEq` field-for-field: a field present in one but not the other makes the hash blind to that kind of edit. The `signature` inclusion (issue #482) is what makes a formals-only edit (`f <- function(a)` → `f <- function(a, b)`) bust the hash and revalidate dependents; `scoped_symbol_hash_eq_field_parity` pins the two impls' field sets together.
- Loaded packages (from `library()` / `require()` / `loadNamespace()` and
  static `pacman::p_load()` calls), including whether each event actually
  attaches the package and any attachment prerequisite on a conditional bare
  helper call. Scope results retain a separate attached-package fact because
  `loadNamespace()` remains available for namespace-aware analysis but must not
  enable attachment-sensitive helpers.
- The semantic package-name set from `tar_option_set(packages = ...)`, sorted
  and deduplicated so declaration position and order do not cause needless
  dependent revalidation.
- Declared symbols (from `# raven: var` / `# raven: func` directives)
- Source-edge inputs, including precise `SourceLocality`, call site, path, `chdir`, function scope, and resolved URI. `CurrentFrame` and `NonInheriting` remain distinct runtime/hash values even though old serialized readers see the same lossy `local = true` compatibility projection for regular `source()` calls.

Conditional or inherited package state is also kept out of Raven's immutable
function-scope tree. A bare Shiny deferred helper whose attachment is not
provable from preceding local loads is recorded as a sidecar candidate, not an
unconditional `FunctionScope` event. Recursive and streaming resolution
activate that candidate only when their ordered attached-package projection
contains `shiny` immediately before the helper call. The projection interleaves
source/tar contributions with package events, retains the owning recursion
depth and ancestor cycle guard, and keys reused source contributions by the
inherited attachment set. Inside a function it uses the completed top-level
projection (R late binding); at top level it never admits a later attachment.
This preserves the authoritative timeline for inactive calls while allowing a
later global attachment inside an enclosing function, conditional
`p_load(shiny)`, or an inherited attachment to enable the same deferred-body
isolation in both resolvers.

Package-state `.Rprofile` and test-preamble closure scans replay their static
top-level source and package events in execution order. Sourced children mutate
the same bounded attachment environment before the parent resumes, so a
preceding `library(pacman)` can enable a child's bare `p_load()` and a child
attachment can enable a later parent call. A completed routing path executes
again only after the monotonic environment gains a package required by a known
conditional call; duplicate source calls at the same attachment generation
collapse. Active-stack cycle rejection, the depth/distinct-file budgets, and a
fixed per-file replay multiplier are deterministic completion boundaries.
Missing or unreadable cap-boundary targets remain watcher-routed. Test preamble
roots share this environment in lexical order; incremental rescans replay later
roots only until the new cumulative environment converges with the prior one.

The backend uses `old_interface_hash` vs `new_interface_hash` to decide whether to revalidate dependents.

### Caching model

Cross-file caches use the `lru` crate and are wrapped with locks for interior mutability.

Concurrency choice:
- Reads use `peek()` (no LRU promotion) under read locks.
- Writes use `push()` under write locks.

Implication: eviction is effectively “LRU by insertion/update time”, not “LRU by access time”, which keeps the read path maximally concurrent.

Default capacities are defined close to each cache:
- `MetadataCache`: `crates/raven/src/cross_file/cache.rs`
- `CrossFileFileCache` (content + existence): `crates/raven/src/cross_file/file_cache.rs`
- `WorkspaceIndex` (artifact and full tiers): `crates/raven/src/workspace_index.rs`

Cache sizes are configurable via VS Code settings and applied during initialization/config change.

Path resolution reads a directory's entries to match case (`real_entry_name` and `real_entry_name_unique` in `cross_file/path_resolve.rs`). A pass that resolves many paths opens a `DirListingScope`, a thread-local cache that keeps each directory's listing until the pass ends. Without it, a file with 5,000 `source()` calls into one folder read that folder 5,000 times in each pass, and `raven check` took 35 seconds. These passes open a scope: graph edge planning (`plan_file_edges`), the exclusion filter in `metadata_for_dependency_graph_reporting_exclusions`, the working directories a parent proposes to the files it sources (`parent_wd_proposals`), the didOpen derivation (`derive_open_install_analysis`), `diagnostics_from_snapshot`, the on-disk missing-file and case-mismatch phase, the two scope-resolution entry points, `tar_source()` expansion, the `.Rprofile` and test-preamble source walk, and `{import}` script resolution. Some scopes span many files, so a directory those files share is read once rather than once per file. Without them a pass over a folder of scripts is quadratic in the folder's size: with 2,800 scripts in one folder, half of them with a `source()` call, `raven check` on one file spent most of its time listing that folder. These are the serial loops of the workspace scan (`scan_workspace_reporting`), each round that settles inherited working directories, the edge-planning loops of both whole-graph builds (`derive_workspace_dependency_graph` and `build_dependency_graph_from_workspace`), and a watched-file batch's re-derivation and its commit under the write lock (`rederive_watched_closed_batch_overlay`, `try_commit_closed_batch`). One of these can miss a file created while it runs. The editor still picks it up: the file's watcher event advances the scan generation, so a scan in progress is rejected and retried, and an event after the commit takes the normal watched-file path. `raven check` also holds one while it reads, for every target it opens from disk, the case and symlink aliases and the Shiny application directory (`PreparedDiskOpen`). Those opens `.await` between files, so check reads everything first and seeds each open's own scope with it. Shiny discovery keeps its application-directory entries for the open scope (`dir_listing_scope_id`): every file of an `R/` directory runs discovery, and the directory beside `R/` can hold tens of thousands of entries. Outside a scope, as in single lookups such as go-to-definition and path completion, a lookup scans the directory and stops at an exact match. The cache ends with its pass, so watched-file events need not invalidate it, and an edit after a rename or file creation resolves against the directory as it is now. The guard is `!Send`, so it cannot be held across an `.await` in a spawned future. Don't hold one around code that waits on rayon: a job stolen onto that thread would share the cache. Existence checks (`Path::exists`) are not cached, because they follow symlinks and a directory entry does not.

One cache lives outside the cross-file system: `compile_cached` in `crates/raven/src/linting/config.rs` memoizes compiled object-name regexes in a process-wide `Mutex<LruCache>` (cap 512, not configurable). It exists because per-document `[[linting.overrides]]` resolution re-parses the lint config on every debounced edit, which would otherwise recompile every configured pattern each time. The lock is exclusive but only config parsing takes it; the per-name `is_match` hot loop never touches the cache. See the function's doc comment for the full rationale.

### Scopes one diagnostics pass keeps (#898)

A `ScopeAtPosition` copies every visible symbol, about 3,500 from the default packages alone, so each one costs about 0.7 MB or more. `diagnostics_from_snapshot` shares a small per-pass map of them (`PassScopes` in `handlers.rs`) between the out-of-scope and undefined-variable collectors, and the map must stay small:

- It keeps a full scope at the start of the file when needed. Files without artifacts have no scope stream and fall back to point queries at each use.
- Resolving and retaining a full scope at every `source()` call replayed all preceding calls and copied their bindings (#978). The out-of-scope collector checks uses and candidate providers in one forward sweep. It schedules ordinary pre-call lookups only for names used earlier and still exported by that child. Defaults also need earlier providers to distinguish a repeated call from a binding restored after `rm()`. In a cycle, pre-call provenance needs a point query because the stream's EOF seed blocks a wider-position revisit. Only one such scope is held at a time.
- At a use the scope stream can't resolve, the undefined-variable collector reads `ScopeStream::package_snapshot()` and drops it. A replacement call (`f(x) <- v`) builds a full scope to look its setter up, then drops it.
- At a use the out-of-scope collector resolves for its package guard, the pass keeps only the three package sets of that scope and, for a replacement call, the setter it binds (`UseScope`). The undefined-variable collector reads them back at the same use, so both collectors answer from one resolution of the scope even when a package finishes loading between them. A use at the very start of the file keeps the full scope instead, because the undefined-variable collector reads that one anyway.

Keeping a full scope per unresolved use took about 1.3 MB for each undefined name. `pass_scope_retention_tests` in `handlers.rs` count the entries a pass keeps (`diagnostics_via_snapshot_scope_counts`), and the trace line `Diagnostics computed in ...` (`RUST_LOG=raven::handlers=trace`) prints the same counts.

For binding and package queries, a neighborhood containing only source calls has nothing to propagate. Where no package or named search-path effects can leak through a child, the stream skips parent prefixes for definitions with at most one leading ordinary source, including inactive function frames. Nested forward calls also skip the parent walk for leaves containing only definitions and function frames. This keeps a shared configuration file from walking every step that sources it once per step. A cyclic file with only ordinary sources and top-level definitions needs no undefined-variable scope walk when all uses follow their own definitions, including on the same line. Compare the definition's effect position with the use in UTF-16 columns. Repeated calls to a child with the same working directory and package context share their contribution while preserving each call site. Package probes run outside the state lock and check for possible package loads per connected component, including targets worker packages and contextual source paths.

For diagnostics in a cyclic neighborhood, `DiagnosticsSnapshot::can_deduplicate_forward_visits` checks whether a forward walk can collect the bindings a query observes in one visit per file. Ordinary top-level sources must have fixed targets, including the working directory already resolved by the graph. Each caller still evaluates its timeline at the query position, and the backward walk still visits parents at their call sites. The resolver copies the visited positions before walking the parents. It shares that copy across the timeline's forward branches and skips each forward child's parent prefix. A partial visit can widen to EOF. The stream still applies a separate contribution at each direct call.

- A file can reassign and remove its own names. Its EOF result is fixed, and ordinary sources propagate bindings without propagating removal tombstones. A cross-file removal keeps the full walk because re-sourcing a provider after a removal can restore a name. A function-local `rm()` is inactive at file EOF. A child can still query a caller inside that function, for example through `# raven: sourced-by main.R line=5`. If a scope-lending call site falls after the removal in the same function body, Raven keeps the full walk.
- When several files define a name, every reference in the diagnosed file must already have a local binding. The gate compares UTF-16 effect positions, so a loop variable covers its body and an assignment excludes its own right-hand side. A guard like `if (!exists("helper")) source("helpers.R")` also declares `helper`. A declaration can retain an inherited binding, so references to declared names must also follow the last source. Earlier uses can depend on the exact provider.
- An unconditional top-level `library()` or `require()` in the diagnosed file takes effect at its original position. The package-origin filter keeps a package loaded only by that file from returning early through a child. One eligible direct caller suffices to provide a package at entry. It can attach the package itself or source an acyclic chain of setup files before the call site. A leaf sourced first and only by the diagnosed file can supply its own packages at that first call. Conditional loaders, contextual lookups, ordered batches and execution-order queries keep the full walk.
- `data()` adds literal stems and can also bind dataset aliases. In `data(mtcars)`, the positional name identifies the dataset. It does not read a competing binding before the load. The check still considers earlier uses and expressions in named arguments. A bare call needs stable attachments across forward visits, so a late attachment in the diagnosed file or a package supplied only by its first source prevents sharing. Explicit `package =` bypasses the attached set. When alias expansion is enabled, a standalone boundary, a competing alias owner or removal of an alias keeps the full walk.
- The depth bound counts files that can call another file, plus at most one leaf per direction. A wide fan of leaves therefore fits even when the number of files exceeds half of `maxChainDepth`. If a depth cutoff could hide a longer path, the resolver keeps path-local visits.

In general, cyclic resolution depends on the visited path and the widest position reached in each ancestor. Memoizing by file and position would change those answers. Once per edge revision the graph computes strongly connected components over all dependency edges for memoization. When a cyclic file has a non-lending edge, the graph also computes components over `DependencyEdge::lends_scope` edges for budget accounting. Only files in a scope-lending cycle (including self-sources) spend the work budget per file analysis, `CYCLIC_SCOPE_WORK_LIMIT` (5,500,000 units). An expanded frame costs `cyclic_frame_cost`: four units, plus one per timeline event the frame acts on, plus four more per `source()` call it acts on. A frame acts on top-level events and on events in a function whose body contains its query position. A function's boundary belongs to its own body. A skipped `source(local = TRUE)` whose child's global assignments still reach the file environment, as in a top-level `local()` block, still costs the four units. An event in a function body the frame skips costs a sixteenth of a unit, because classifying it takes about that long. A skipped `source()` costs a quarter, because the frame also indexes its edge. At a sixteenth, a ring of files whose bodies each held 500 local `source()` calls spent about 3.9 seconds in the cyclic walk. A full unit put the budget note on a project whose guarded helpers had long bodies, which the unlimited walk checked in 0.2 seconds. Nothing at all let a ring of files with 5,000-line bodies run for 14 seconds. A refused descent, a depth cutoff and a skip after exhaustion cost one unit each. A flat frame count let a ring of 300-line files run several times longer than a ring of small files before it stopped, so a count large enough for ordinary projects let large cyclic files run for seconds. On rings and mutually sourcing files a unit takes about 0.2 µs in a release build, so dense cycles stop after 1.1 to 1.8 seconds. That figure covers only the cyclic part of the walk. Work outside the cycle is not charged, so a cycle reached through acyclic step files can run longer before it stops. In a differential over generated cyclic projects, every file the unlimited walk checked in under a second needed at most about 4.8 million units, so the limit leaves about 14% headroom. A project whose steps each source a `utils.R` that loads guarded helpers, which source `utils.R` back, still fits at sixteen steps of twenty-four helpers. An allowed charge never takes the counter past the limit and a refused one always does. A revisit that cannot widen the position returns before spending anything. A backward walk visits the parents a file's own backward directives name first, in directive order, then its other parents in URI order. Graph insertion order follows hash order during a workspace scan, and only the directive edges arrive in one fixed order, from the file's own update. The parents share the visited positions and the counter, so their order shapes the walk: in six mutually sourcing files, one query from a caller charged anywhere from 82,875 to 133,051 units depending on the insertion order. Directive order also decides which bindings reach the child. With `sourced-by z.R` before `sourced-by a.R`, URI order visited `a.R` first. `a.R` reaches `z.R` only through a `local = new.env()` barrier at a later line, so the walk recorded `z.R` at that line. It then refused the direct visit to `z.R`, which would have lent everything `z.R` defines and loads before the child's call. Even after truncation, the resolver follows edges to acyclic files. The diagnostic pass shares one counter through its `ParentPrefixCache` across streams, point queries, and isolated prefix, batch and depth checks. Each refused descent increments the counter, including early skips after exhaustion. A forward child's scope, a parent prefix, a stream's source contribution and a `tar_source()` batch enter their caches only when the refused count is the same before and after the computation. Partial results stay out, and later calls still share completed work after exhaustion. The stream takes its sample before computing a child's parent prefix, because a refused parent there leaves the child incomplete too. When any dependency cycle exists, even one closed by a selective import, the forward-child memo skips files in scope-lending cycles and keys other children on all visited positions. This lets repeated calls share work when only a selective import closes the cycle, without charging the work budget. Each direct call site keeps a separate contribution. Within that contribution the resolver keeps each URI once, in first-seen order. Otherwise two calls per level double the contributor list even on memo hits. Every call still merges its effects and visible positions. A depth-limited result stays out of the shared memo. Identical sibling calls in one forward sweep can reuse it because they start at the same depth with the same visited positions. Each nested contribution keeps each cutoff site once.

A shared child's backward walk can revisit an acyclic parent at a different call site and inherit packages from it. Rejected descents at the depth limit also cost a unit because each stores a cutoff. The root keeps its own definitions. A cutoff anywhere in the pass invalidates the file's undefined-variable, source-order and missing-package findings, including earlier results and packages outside the active renv library. The unused-suppression check skips directives that could have covered those findings. A partial scope cannot establish a conditional package attachment. Both the CLI missing-export warning and `packages fetch` share one budget across the file's activation probes and keep only results from completed queries. After truncation, `packages freeze` checks the remaining candidates against the installed library. The editor rechecks any document with an incomplete package probe on library changes and warms package references from the whole snapshot. Detached graphs share the truncation counter with the live graph for the CLI traversal note and the editor warning. The editor can warn again after an edge revision changes.

The graph cache shares identical neighborhoods across roots. Its revision includes adjacency order in both indexes because same-site directives and parent precedence depend on that order. One DFS on a simple ring seeds the cycle cache for every member when the ring fits. Branching cycles still require a search per root. Directory scans in `canonicalize_case_below` still cost time in large flat workspaces: a directory is read once per file pass, but M files that each source into one flat directory of D entries still read M×D entries. `raven check` releases each target's cached neighborhood once its snapshot owns the data.

### Self-contained isolated-scope cache (#483 / WI2b)

`# raven: self-contained` callees (alias: `# raven: standalone`; see `docs/cross-file-analysis-performance.md`) are resolved in isolation: no backward parent-prefix walk (WI2a) and - when resolved as a caller's forward `source()` child - canonical, caller-independent inputs (empty packages, no `data()` provider, the file's own `PathContext`; WI2b "part 2"). That makes a self-contained file's depth >= 1 isolated EOF scope a pure function of the file and its own forward `source()` closure plus the traversal config, independent of who sources it, so it is cached **across snapshots** rather than per-query - collapsing the per-caller, xN-revalidation-fan-out, and per-file-`raven check`-snapshot re-resolutions into one compute plus cheap `Arc` clones. The Rust module and type names still use `standalone` as the historical internal name for this self-contained-file optimization.

- Module: `crates/raven/src/cross_file/standalone_cache.rs` (`StandaloneScopeCache`, `StandaloneScopeKey`, `StandaloneCacheCtx`). Owned by `WorldState` behind an `Arc` so the diagnostics snapshot clones the handle out from under the read lock and consults the cache with no `WorldState` guard held; default capacity is in that module.
- Key = `(callee_uri, edge_revision, closure_interface_fingerprint, max_chain_depth, hoist_globals, backward_dep_mode, skip_redundant_child_prefixes, package_config_generation)`. Diagnostics can skip the parent walk for a binding-only leaf. The skip flag keeps those entries separate so full queries retain every parent in `chain` and `visible_positions`. `edge_revision` pins set membership and must be read from the **real** graph (a cloned per-snapshot `DependencyGraph` resets its own counter); `closure_interface_fingerprint` is an order-sensitive hash over the per-file `interface_hash` of C's **contributing set** - the forward `source()` closure of C plus the backward parents of any non-self-contained closure member (transitively; a non-self-contained member runs its own parent-prefix walk, so those parents' `library()`/defs feed C's scope), never following backward edges out of a self-contained file. So any contributing file's interface edit misses (body/comment/local edits don't). `package_config_generation` (bumped on package-library re-init) is defense-in-depth.
- Hook + soundness: consulted at one place - the top of `scope_at_position_with_graph_recursive`, gated on not being a frame of a parent walk (such a frame can leave out names; see `MergedExports`) + self-contained/standalone metadata + full EOF (`MAX,MAX`) + `current_depth >= 1` (the depth-0 own-root query injects `base_exports` and is excluded) + canonical inputs + acyclic graph + no closure member already in `visited` (a visited member would short-circuit its forward `source()` into a truncated, caller-path-dependent scope). Reuse mirrors `ForwardChildMemo`: store only truncation-free scopes, never under cancellation, and serve a stored `compute_depth` for a `reach_depth <= compute_depth` (keeping the deepest). A cache HIT is byte-identical to the un-memoized resolver; `RAVEN_DISABLE_STANDALONE_CACHE=1` forces every resolution to recompute so `raven check .` cache-on vs cache-off can be diffed (the #483 acceptance gate), and `raven check` logs hit/miss counts at `RUST_LOG=raven::cli=trace`.
- Benchmark: `bench_standalone_cache` (group `cross_file_standalone_cache`) in `crates/raven/benches/cross_file.rs` measures cold-miss vs warm-hit vs cache-off caller resolution, the fan-out aggregate (directive vs no-directive), and steady-state single-completion cost, on a deep/wide hub corpus shaped to mirror real high-fan-out workspaces. The single-completion case is the user-visible "completion menu appears faster" win in `docs/cross-file-analysis-performance.md`.

### Real-time diagnostics & monotonic publishing

Cross-file revalidation is debounced and cancelable.

Every diagnostics publisher (the debounced worker, the direct
`publish_diagnostics_inner` path, and `raven check`) computes a file's
findings in the same three steps: build a `DiagnosticsSnapshot` under the
`WorldState` read lock, run `diagnostics_from_snapshot` off-lock, then finish
with `MissingFileChecks::apply` (`handlers.rs`), which replaces the snapshot's
cache-based missing-file findings with on-disk existence and case-mismatch
checks. `snapshot.missing_file_checks()` captures that phase's inputs
(directive metadata, workspace root, severities) from the snapshot, and
`apply` owns the R-only rule (Stan and JAGS pass through). `raven check`
carries the small `MissingFileChecks` value between its parallel sync pass and
the async pass so the heavy snapshot is dropped in between.

A diagnostics gate enforces monotonic publishing:
- never publish diagnostics for an older document version
- allow “force republish” at the same version for dependency-triggered revalidation
- never let retired work publish into a reused URI lifecycle

The third rule is the per-URI **lifecycle epoch** (#603). Version and revision
cannot identify a lifecycle — a client may reopen at the same version, and
`Document::revision` restarts at 0 on every open, so a worker retired by a
close, tab removal, or shutdown could otherwise pass every freshness check
against the URI's next lifecycle. The gate mints a globally unique epoch when
a URI becomes diagnostic-eligible (`did_open`, or a tab re-addition after the
`editor_diagnostic_uris` replacement), retires it on `did_close`/tab
removal/shutdown, and refuses any commit whose captured epoch is no longer
current — without consuming a force marker. `begin_epoch` also resets the
URI's version/force state so a fresh lifecycle can neither inherit a stale
same-version high-water mark nor orphaned force markers. Both publish
pipelines carry the epoch inside `DiagnosticsTrigger` (`state.rs`), captured
when the work is spawned; the debounced path additionally declines to
`schedule()` on a stale or missing epoch so retired workers cannot supersede
the live lifecycle's pending worker. Lifecycle transitions go through
`WorldState::begin_diagnostic_lifecycle` / `retire_diagnostic_lifecycle` so
the cancel + gate-clear pairing cannot drift between call sites.

See `crates/raven/src/cross_file/revalidation.rs`.

An edit schedules its own file at `editedFileDebounceMs` and then starts a
background task that loads the packages the file needs. Scheduling a file
cancels its pending pass, so that task schedules the edited file again only
after it loaded something, and then also at `editedFileDebounceMs`. It used to do
so on every edit at `revalidationDebounceMs`, so in a file that used a package
`editedFileDebounceMs` had no effect. The default is 200 ms because most
people type with 100 to 300 ms between keys: typing a 16-character call at
200 ms per key published 16 times with a delay of 50 or 100 ms, twice flagging a
half-typed name, and 10 times with 200 ms, never flagging one. "Nothing to load" is judged against the
packages that were warm when the edit committed
(`package_library::WarmPackages`), before its pass could start. The live cache
could not tell: a package that another task loads while the pass runs would look
warm although the pass missed it.

`ScopeProbeSnapshot::packages_for_edit` first compares every package named in the
file's neighborhood with that set, which needs no scope resolution. Only when one
is cold does it resolve which packages reach the file. A cold package that
doesn't reach the file, such as one that a parent loads after the `source()`
call, is not loaded, so each edit repeats that resolution, though not the
diagnostics pass. When nothing was loaded, the task still publishes an edited
file that the commit left unscheduled (deferred routing).

A commit schedules at most `maxRevalidationsPerTrigger` files, so that an edit to
a file with many open dependents doesn't recheck all of them on every key. The
files it leaves out go to `WorldState::postponed_revalidations`, and
`backend::revalidate_postponed_documents` rechecks them in batches of the same
size once nothing has been postponed for `revalidationDebounceMs`. Any new place
that applies the limit must postpone what it leaves out. Before this queue, those
files kept outdated diagnostics until their next edit.

For deterministic race tests, `WorldState::diagnostics_test_pause`
(test/test-support builds only) can park a diagnostics worker in the
post-compute, pre-commit window; see the `#603` regression tests in
`backend.rs`'s `diagnostic_lifecycle` module.

The VS Code extension sends an optional `diagnosticUris` set in both initialization options and `raven/activeDocumentsChanged`. Initialization seeds the policy before vscode-languageclient synchronizes already-open documents; the notification keeps it current. The set is the union of resource-backed tabs (the modified side for a diff tab) and visible text editors (to include peek editors). This is intentionally distinct from `workspace.textDocuments`: review/comment extensions can call `workspace.openTextDocument()` for background files, which sends LSP `didOpen` even though no editor tab exists. Raven keeps those documents synchronized for cross-file analysis but gates their own push diagnostics. An absent set preserves standard `didOpen` behavior for older and non-VS Code clients.

Diff editors expose both sides through `window.visibleTextEditors`, so the tab collector records diff originals and excludes them from the visible-editor union; an original that also has its own ordinary tab remains eligible. vscode-languageclient (12 and later) disposes its push-diagnostic collection whenever the server stops, crash restarts included, so Problems clear while the server is down. The extension listens for every transition to `State.Running`, waits for the current `start()` promise (the state event fires before initialization completes), then resends ownership and indentation state. The activity path then deletes entries outside the current resource set from the running server's collection, which closes any initialization-snapshot race.

Eligibility is checked both before diagnostic computation and at the final atomic gate commit. `WorldState::diagnostics_publish_lock` serializes the final check + client send with tab-removal and `did_close` empty publications; do not remove that serialization in favor of cancellation alone, because a worker can otherwise pass its last state check, lose the clear race, and publish stale Problems afterward. A URI removed from the editor-resource set has pending revalidation cancelled and its diagnostics gate cleared; adding it back explicitly schedules diagnostics because a background text model that remained LSP-open will not send another `didOpen`.

Each `raven/activeDocumentsChanged` arrival owns a process-wide, never-reused
intent; the client timestamp is activity payload, not transaction ordering.
`WorldState::commit_open_lifecycle_batch_if_current` validates that intent and
atomically replaces the diagnostic-resource policy, retires removed epochs,
mints added epochs, and captures immutable added-work triggers from the same
commit. The handler sends every removal clear while still holding
`diagnostics_publish_lock`, then releases it before starting bounded work from
those exact triggers. Do not route the added set through the URI-only fanout:
its later fresh capture could attach delayed work to a remove/re-add lifecycle
that did not exist when the batch committed. An activity-only notification
uses the same arrival sequencer but changes only activity hints.

Raven runs message handlers one at a time, in the order the messages were read, so text-sync notifications remain ordered (see [Inbound message queue](#inbound-message-queue)). Do not run handlers concurrently to speed up diagnostics. Dependency-triggered fan-out is localized in `crates/raven/src/backend.rs`: `publish_diagnostics_for_uris_bounded` runs the normal debounced diagnostic pipeline for an already-computed URI set with a small fixed concurrency limit (`DIAGNOSTIC_FANOUT_CONCURRENCY`). Each worker rebuilds its own snapshot and commits through the monotonic gate.

### Closed-file disk resync and commit (#558, #650)

`resync_file_from_disk` in `crates/raven/src/backend.rs` is the shared primitive that converges one file's cross-file state (disk-content cache, workspace index, dependency graph) to its on-disk content. Two callers use it, so their semantics cannot drift:

- the `did_change_watched_files` CREATED/CHANGED async pass (external disk edits to closed files), and
- the `did_close` resync (`run_close_resync`), which discards graph topology derived from a discarded unsaved buffer.

Key properties (details in the function and commit-seam doc comments):

- All disk I/O, parsing, path-context discovery, and graph projection run off-lock. The resulting `PreparedClosedAnalysis` carries its `AnalysisBasis` to `WorldState::try_commit_analysis`, which performs the reopen veto and every authority mutation synchronously under one write lock.
- A missing file prepares a `ClosedRemove` mutation through the same seam. The watched-files path combines CREATED/CHANGED upserts and DELETED removals with one complete package projection in `PreparedWatchedBatchAnalysis`. Every watched mutation carries an exact `Valid(bytes)`, `Missing`, or `Invalid(bytes)` disk observation which is revalidated immediately before the CAS. Exact watched generations, the full package basis, every open-record token, and the frozen package-disk projection are checked with it, so a rewrite, delete/recreate race, or authority rejection changes neither closed-file nor package state. The last inline attempt of a batch that has the lane's turn skips the two disk checks (see "Watched-file batches take turns").
- The watched package projection is rebuilt off-lock from DESCRIPTION, NAMESPACE, closed `R/` and `tests/testthat/` files, `data/`, `data-raw/`, `.Rprofile`, and testthat preamble closures. Frozen disk is authoritative for closed package-R paths; exact open buffers are replayed above it. `IfChanged` routing ownership is minted only when the effective package name/root changes.
- `old_meta` (for working-directory-change child invalidation) is caller-supplied: the close path must capture it **before** the document stores are wiped, because the unsaved buffer's metadata lives only there.
- Ordinary single-file commits reserve mutation-side fanout at the commit seam. `WatchedBatch` instead reports removal dependents from the pre-commit graph and upsert dependents from the post-commit graph as collect-only candidates; the outer watched finalizer merges them with package and system-file candidates, then deduplicates, activity-caps, force-marks, and assigns tickets exactly once.

If a watched overlay exceeds the traversal budget, Raven preserves arrival
order with per-file commits. Detached batches retain immediate commits;
invocation-owned batches use collect-only watched commits behind a counted,
generation-stamped diagnostics-coherence barrier. Diagnostic computation stays
lock-free, but final publication requires both a quiescent barrier and the same
generation captured with the diagnostic snapshot. A worker that overlaps the
multi-commit window therefore keeps its force marker and deduplicates a fresh
snapshot after quiescence instead of publishing an intermediate graph. The
barrier is admitted under the ordinary diagnostics publish lock, then carried
by the write-once invocation receipt across retries and deferred routing without
holding any lock across I/O. A package-only CAS runs first and installs its
analysis handoff durably before any sequential file commit can mint a
`system.file()` successor. Convergence is attempted only while that exact
package-routing owner remains current; a foreign or ABA-style successor
inherits the handoff and the stale batch stops without deriving or committing
against it. Invocation-owned items retry transient read failures while their
exact watched generations remain current. Source-batch parents are removed
from every reserved, transfer, and fallback handoff; their metadata refresh
commits while the barrier remains active, then the barrier releases before one
fresh parent diagnostic handoff. Supersession or shutdown cancels the shared
receipt; exact lifecycle-scoped marker retirement releases any already-reserved
diagnostic ownership without publishing the partial notification. Mixed
config/source notifications admit the same barrier before applying the config
mutation, so unrelated workers cannot publish the new config against the old
source graph.

Watched-file invalid UTF-8 is treated as potentially transient on the immediate pass: the resync preserves existing state and schedules a delayed retry. The retry carries the exact watched generation, so a newer CREATE/CHANGE/DELETE or close supersedes it. A still-invalid final read becomes a removal inside the same outer watched transaction; a recovered read becomes an upsert. Each batch gets at most three complete inline attempts (initial plus two fresh recaptures). Exhaustion preclaims an additive `PackageSeedRetryLifecycle` owner: unrelated batches remain independently pending, while a same-URI successor makes the stale owner terminate without reseeding itself and return the events of its other files to the lane. Detached batches hand off and return under their existing acknowledgement contract. An invocation-owned immediate pass transfers its entire still-uncommitted notification to the delayed invalid-byte retry, preserving sibling and config coherence, and moves the same write-once completion receipt to that worker. The original handler remains pending until commit, supersession, or shutdown.

After a successful outer commit, package-wide exact open candidates, closed-file candidates, and any immediate routing/system-file transfer are merged through one activity-capped finalizer. If routing must continue asynchronously, that worker retains the entire untouched finalization bundle until the exact routing owner or a validated successor converges; package/closed candidates are never finalized early or recaptured by URI. CREATED/CHANGED handlers keep their asynchronous acknowledgement contract by spawning the batch, while DELETED-only handlers await commit and finalization before returning, unless another batch has the turn.

### Watched-file batches take turns

**Changed folders.** VS Code reports a deleted folder without the files in it, and a renamed or moved one as a deletion and a creation of the folder. The language client's watchers match R files, so none of that reaches the server as a watched-file event. The extension therefore sends every created or deleted path, except under `.git`, in a `raven/pathsChanged` notification, half a second after the first one so that ordinary file events come first. `Backend::handle_paths_changed` compares the folders among them with the disk (`scripts_behind_changed_paths`) and passes on delete, change, and create events for the scripts in them. Paths without scripts must not reach a watched-file batch, because it would invalidate a running workspace scan. Looking them up takes about 11 ms in a workspace of 14,565 files. A folder that is replaced by another within about 75 ms is not noticed: VS Code reports it as one changed folder, and the extension doesn't listen for changes.

`WatchedLane` (`crates/raven/src/watched_lane.rs`) lets one watched-file batch run at a time. Two concurrent batches make each other stale, and so does recording an event, because `tar_source_event_generation` is part of every commit basis. When each notification ran its own batch, ten one-file notifications in ggplot2 cost 26 CPU-seconds, and a batch that lost one of its files to a newer event dropped the updates of the others.

- `did_change_watched_files` takes the turn when it is free, runs `handle_watched_changes`, and hands the turn to the batch it spawns. The turn ends after the batch has published. A batch's diagnostics therefore finish before the next batch replaces them.
- While the turn is taken, a notification's raw events are buffered, one per file, and nothing else happens: no generation is bumped and nothing is collected. A drainer task waits for the turn and passes everything buffered to `handle_watched_changes`, as if the client had sent one notification. Don't collect work on arrival. It would describe the graph as it was before the batch in flight.
- Some events are handled in message order even then. A `raven.toml`, `.lintr` or `.gitignore` event reloads the configuration at once, without a turn. An event for the box profile, or for a member of an open file's source batch, makes its handler wait for the turn (`watched_changes_need_dispatch_order`), because the messages after it may rely on the result.
- Two kinds of notification still keep their handler until their batch has finished, also when the turn is free: a deletion on its own, and an event for a member of an open file's source batch. A burst of them, sent one by one, is therefore never merged and blocks requests while it lasts: 25 members took 14 seconds with `_targets.R` open, 25 deletions in ggplot2 took 8. Moving source batches to a task needs care: the messages behind such an event may rely on its result, and the invocation receipt is built around a handler that waits. Closing a parent during its refresh only drops that refresh (`OpenTarSourceRefreshOutcome::Closed`). The batch still publishes the diagnostics of its other files.
- Delayed retries of a detached batch wait for a turn as well. Retries of an invocation-owned batch must not, because the handler that waits for their receipt keeps its turn.
- When a close or a module refresh takes a file from a batch, the batch stops, and `watched_batch_owns_its_files` returns the events of its other files to the buffer. A close whose own disk read another commit overtakes (`ResyncOutcome::Overtaken`) hands its file to the lane too, since no event will report it again.
- A batch is refused twice when a file it read changes before its commit, so that a half-written file is read again. The third attempt commits what it read. While a formatter or an agent keeps writing, refusing every time would commit nothing until it stopped. In a package any `R/` file counts, because the package projection reads them all. The change that overtook the batch has an event of its own, which the next batch handles.
- The owner of a turn must never wait for the dispatch loop, which may be waiting for the turn.

To test an order of events, stop a batch at `watched_package_pre_commit_test_pause`, send the others, and release it. The `watched_bursts` tests in `backend.rs` do this, including random bursts whose result must equal a fresh server's.

### Inbound message queue

`message_queue.rs` sits between tower-lsp and the handlers. tower-lsp calls it for each message as it reads it, and the message is queued. One loop on its own thread takes messages out and runs their handlers in order, so the reader keeps reading while a handler computes. This is what keeps a burst of typing in a large file from building a backlog:

- A starting `didChange` takes the `didChange`s for the same document that are directly behind it and applies them in one pass. Any other message between two edits keeps them apart, so a request sees the text as of its own place in the queue.
- `$/cancelRequest` answers a queued request with `RequestCancelled` (-32800) without running it, and edits on either side of it can then merge. A request that is running finishes, unless its handler polls a cancellation token (next section).

`start_lsp()` passes `usize::MAX` to `Server::concurrency_level`. That is safe because tower-lsp no longer runs handlers: its futures only wait for replies. Any small limit would block the reader once unanswered requests filled tower-lsp's 100-message channel. That is a deadlock when a handler awaits the client (`initialized` registers file watches and waits), because the client's answer sits behind those messages. Never pass a message to the `LspService` from anywhere but the queue's loop.

The queue is bounded by bytes instead (`HELD_BYTES_LIMIT`, 64 MB), and the loop pauses when the client stops reading replies (`UNSENT_REPLIES_LIMIT`). The limit does not bring the deadlock back: while the client owes an answer to one of the server's own requests, the reader goes on past it. `QueueSocket` tracks those requests. The module doc explains why no wait can depend on itself; keep that argument true when you add one.

`exit`, end of input, and a read error close the queue: queued work is dropped, queued requests get `RequestCancelled`, and the running handler is dropped at its next await. A client that pipes a session in and closes stdin must therefore wait for its replies first. A handler panic still ends the process, so that the editor restarts the server. (It ends when the client sends its next message or closes stdin, because tokio waits for the read that is under way.) Replies that can no longer be written, and answers that arrive after `exit`, are dropped before tower-lsp sees them: it would panic.

The module doc lists the invariants. `message_queue_tests.rs` checks random sessions against strict one-at-a-time processing; after changing the queue, run it with a larger `PROPTEST_CASES`.

### Interactive request cancellation

A request that has already started is not touched by the queue. `RequestCancellationService` sits outside the queue, so it sees every message as it is read. It intercepts `$/cancelRequest` synchronously in `Service::call` and records cancellations in a request-id keyed registry, which running handlers poll. A newer request of the same kind also cancels older ones there.

Interactive handlers that can spend noticeable time in cross-file scope resolution should use a request-scoped `DiagCancelToken` from the registry and poll it through long loops and scope helpers. Qualified-member go-to-definition threads this token through `goto_definition_with_cancel` → `resolve_qualified_member_with_cancel` → `get_cross_file_scope_with_cache`, including per-candidate validation. New interactive multi-position resolvers should follow the same pattern: keep a request-local `ParentPrefixCache`, pass the token into every scope lookup, and check the token between candidate batches while still preserving a single `WorldState` snapshot.

### Deeply nested syntax: stack size and ancestor climbs (#882)

R parses an operator chain as a left-nested tree, so a 2000-term `+` chain, pipeline, or model formula is 2000 levels deep. Raven's analysis passes are recursive, and deep input used to cost them in two ways.

**Stack.** Analysis uses about 5.9 KiB of stack per level in a release build and 24.5 KiB in a debug build (arm64 macOS). On default stacks that aborted the process at about 350 levels on a tokio or rayon thread and 1400 on the main thread. `analysis_stack.rs` now gives every thread that walks a tree a 128 MiB stack: the thread that runs the CLI and the tokio runtime, tokio's worker and blocking threads, the global rayon pool, and the library-routing derivation thread. A new thread that analyses R code must use `analysis_stack::stack_size()`. The size is an address-space reservation; pages are committed only when touched. It shrinks when `RLIMIT_AS` or Linux strict overcommit rations address space, so Raven still starts there. When the OS main thread's own stack (`ulimit -s`) is already at least that large, the CLI runs on it directly instead of on a new thread.

**Depth guard.** `analysis_stack::nesting_limit()` allows 64 levels per MiB of reserved stack in a release build and 20 in a debug build: 8,192 and 2,560 levels on the usual 128 MiB stack, and 128 and 40 on the 2 MiB floor that rationed address space can force. Both use under half the stack measured to overflow:

| Build | 2 MiB | 8 MiB | 16 MiB | 128 MiB |
|---|---|---|---|---|
| Release overflows at | 352 | 1,400 | 2,850 | 22,000–23,000 |
| Debug overflows at | 84 | 335 | 730 | about 6,000 |

These are tree depths at which `raven check`, `graph`, `parse`, `lint`, or the language server answering an editor's requests first aborted, with the guard disabled. Every shape measured cost the same within 2%: `+` chains, `|>` and `%>%` pipelines, nested `function()` and `\(x)` definitions with and without braced bodies, nested `if` (bare and braced) and `for`, `!!!`, `-(-(...))`, `~~~`, nested calls and subsets, `$` chains, and assignment chains. The language server was measured at 2 and 8 MiB. The 16 MiB figures are the CLI commands alone, and the 128 MiB ones are `raven check` on nested `function()` definitions. tree-sitter-r stops matching brackets after about 1,024 levels of nesting, so `((( )))`, `{{{ }}}`, and nested calls past that become syntax errors rather than deeper trees, and bare parentheses and braces could not be measured to overflow. `file_at_the_nesting_limit_is_analysed` in `tests/deep_nesting.rs` runs nested definitions at exactly the limit through every command and the language server, reading the limit from the binary. To check another platform, run it in both profiles. With the debug rate raised to 60 it overflows, so it does catch an unsafe rate. `parser_pool::check_depth` counts edges from the root (depth zero), including anonymous and recovery nodes. Every parse and on-type indentation reparse runs it, so it does not visit every node: a subtree of `n` nodes is at most `n - 1` levels deep, and tree-sitter stores each node's `descendant_count`, so one iterative cursor walk skips every subtree that cannot exceed the limit. A typical file costs one visit per top-level statement. The deepest path is still walked in full, so the reported depth is exact. The walk tracks depth on descent and ascent. Calling `TreeCursor::depth()` per node would scan the cursor stack each time.

- `parser_pool::parse_r` checks every R analysis parse. This includes open documents and edits, masked R Markdown and Quarto, workspace scans, disk resync, on-demand indexing, package and profile scans, and the CLI commands. Standalone parses for semantic tokens, cached definitions and parameters, paths, and commented-code linting use the same guard. The indentation judge uses `parse_r_with_old_tree` for its repaired buffer. Stan and JAGS document trees go through `check_depth` after their native parses.
- An over-limit `Document` keeps the editable text and the depth error. Its absent tree leaves packages, metadata and scope artifacts empty and prevents recursive walks for completion, hover, definition, folding, selections, symbols, tokens and indentation. Closed entries also omit the tree. When projecting such an entry into a document, Raven reparses the cached text to recover the measured depth.
- The language server and `raven check` carry the error through the normal diagnostics snapshot, bypassing the collectors and lints and publishing one `nesting-limit` error at the start of the file. The next successful parse restores analysis.
- `raven graph` reparses an indexed file that has no tree, reports `complete: false`, and names the file with its depth in `warnings`, because none of its call sites reached the graph.

**Bracket pre-scan.** tree-sitter-r's external scanner keeps one stack of open brackets, shared by `(`, `{`, `[`, and `[[`, inside tree-sitter's 1024-byte serialization buffer. Past 1,024 open brackets it fails every further opener, so the text cannot parse cleanly, and the parser's error recovery is quadratic for nested calls: 16,000 nested `f(` took 18 seconds to parse in a release build (about 15,000 syntax errors), 60,000 took almost five minutes, and a language server parsing such a file answered nothing else meanwhile. Parentheses and braces recover quickly, but mismatched closers (`f(}` repeated) and unclosed `f(` are slow too. So `parser_pool::check_brackets` runs before every `parse_r` and refuses text whose brackets nest past `MAX_OPEN_BRACKETS` (1,024) with a `NestingError::Brackets`, which becomes the same `nesting-limit` diagnostic and `raven graph` warning, reporting bracket depth rather than tree depth.

The scan is one pass that tracks brackets as the scanner does: `[[` is one level closed by `]]`, and a closer that does not match the innermost opener closes nothing (the scanner rejects it and keeps its stack). It skips strings, raw strings, backtick names, `%op%` operators (no `%`, `\`, or newline inside, as in the grammar), and comments; an unterminated string runs to the end, as in the parser. Like the scanner, it tries a raw string at every `r"`, even after one with no terminator; each missing terminator (quote, bracket, and dash count) is searched for once, which keeps the pass linear in practice and `O(n√n)` at worst (`RawStrings` in `parser_pool.rs`). Whether `r"` opens a raw string depends on the grammar's context (in a formal list, `r` is a parameter name), so the text is also read a second time with no raw strings at all, as `r` followed by an ordinary string, and the deeper reading counts. That second pass is linear. Misleading the check now takes text that both readings get wrong. The cost is an over-count: a real raw string that holds its own quote can expose the brackets after it to the second reading, up to the next quote, or swap strings and code there for the rest of the file. Refusal still needs more than 1,024 unbalanced openers in that exposed text, which ordinary code doesn't hold. `bracket_depth_matches_the_parser_across_the_corpus` checks the raw-string reading against the parsed bracket tokens of every clean corpus file, plus typical raw strings (the corpus has none), and that neither reading refuses any of them. `brackets_past_the_parsers_capacity_are_refused_before_parsing` pins the 1,024 capacity against the grammar. The limit does not derive from `nesting_limit()`: before the pre-scan, `check_depth` accepted these files, because the recovery trees are shallow, and analysed them as thousands of syntax errors. Refusing them gives up no valid R, since R's own parser stops at 50 nested brackets. The debugger's breakpoint planner (`console/dap/annotate.rs`) and the console's input highlighter also skip text that fails the check.

**Parse work budget.** The pre-scan does not see every way to fill the scanner's stack. After a syntax error the parser can skip a closer without popping its opener, so `f(if)` repeated, or `x <- f(})` on every line, fills the stack while the text nests one bracket deep. Recovery past that is quadratic: on 16,000 repetitions, release parses took 7 and 2 seconds, and `raven check`, which parses a file several times, 44 and 11. So `parser_pool::parse_within_budget` stops any parse that outgrows `work_budget`, with a `NestingError::Work`: the same `nesting-limit` diagnostic and `raven graph` warning, with the message "File is too costly to parse". `parse_r`, `parse_r_with_old_tree` (on-type indentation's incremental reparse), the debugger's breakpoint planner, and the console highlighter all parse through it.

The budget counts bytes tree-sitter reallocates, not operations or time. tree-sitter's progress callback runs every 100 parse operations, but on these shapes the number of operations grows linearly: each recovery step copies the children of an ever larger error node into a new one (`ts_subtree_summarize_children` held about three quarters of the samples in a profile), and counts as one operation. `f(if)` repeated 8,000 times ran 660 callbacks in 1.6 seconds, where a 100,000-line ordinary script ran 40,589 in 0.3. The bytes those copies reallocate do track the cost, and unlike wall-clock or CPU time they don't depend on the machine or its load. tree-sitter builds each node's child array with `realloc`, so `install_allocation_counter` sets tree-sitter's `realloc` to a wrapper that adds each request of 256 bytes or more to a thread-local count and calls the C runtime's `realloc`, as the default does. `malloc`, `calloc`, and `free` keep their defaults. Ordinary nodes have a few children each, since tree-sitter balances long repetitions into trees, so their arrays stay under the threshold. The progress callback compares the count with its value at the start of the parse.

tree-sitter keeps its allocator in process-wide pointers that every thread reads without synchronization, so writing them while another thread is inside tree-sitter would be a data race. So `install_allocation_counter` runs as the process starts, from the platform's initializer list (`INSTALL_ALLOCATION_COUNTER`, in `.init_array` on ELF, `__mod_init_func` on Apple platforms, and `.CRT$XCU` on Windows). That is before `main`, so before the server, a test harness, or a bench can start a thread, wherever they construct parsers and queries. Linux CI runs the whole suite, which covers `.init_array`, and the Windows job runs `parse_past_its_work_budget_is_stopped` for `.CRT$XCU`. No test runs `raven.exe` itself on Windows.

Each budgeted parse gets a new parser, so its count depends only on the text and the old tree. A parser keeps the arrays it grew, so a reused one reallocates less for the same text. Near the cutoff that decided the outcome. With the thread's parser, `f(if)` repeated 1,798 times was refused on a new thread and accepted once the thread had parsed it. Dropping the parser also discards a stopped parse, which tree-sitter would otherwise resume on the next call, whatever text that call passes. `the_work_budget_does_not_depend_on_what_the_thread_parsed_before` pins the first, and `a_stopped_parse_does_not_leak_into_the_next` the second.

**Unterminated raw strings.** At every opener where the parser tries a raw string (`r"(`, `R'[`, `r"-{`, and the like), tree-sitter-r's external scanner reads ahead to the end of the text for the terminator. With none, the scan fails and the parser reads `r` and an ordinary string, so each such opener rereads the rest of the file. `r"("` on 40,000 lines took 19 seconds to parse in a release build, about 4 ns per byte reread. The scanner allocates nothing, so the parse work budget never sees it. So `parser_pool::check_raw_strings` runs before every budgeted parse. It sums the bytes after every opener with no terminator after it, and refuses text whose sum passes `raw_string_budget` (32 MiB plus 16 per byte of text) with the same `NestingError::Work`, before any parse starts. 32 MiB is about 0.13 seconds of rereading. One pass over the quotes records where each kind of terminator (quote, bracket, and dash count) last starts, and a second finds the openers, so the count is linear. An earlier version searched backwards from the end once for each kind, so every `)` after the first opener of a kind was tried once per kind: 8.4 MB of 1,000 kinds and a body of `)` took 13 seconds to refuse. `budget_raw_string_prescan_8mb_many_terminator_kinds` times that file now. The bracket pre-scan's raw-string reading (`RawStrings`) looks up the same index, so an opener with no terminator after it fails without a search. It used to search to the end once for each kind it met, and 1,000 unterminated kinds before 7.4 MB of `)` took 14 seconds to refuse; `budget_raw_string_prescan_8mb_many_unterminated_kinds` times that.

The scanner keeps the quote and the bracket in a C `char`, which holds only the low byte of the character. So `rТ()` opens a raw string as `r"()"` does (`Т` is U+0422), and `r"Ш"` as `r"("` does (`Ш` is U+0428); 40,000 lines of `rТ()` took 24 seconds to parse. The count reads them the same way. The terminator is compared in full, so it is always ASCII.

The count ignores context except for identifiers: it counts openers inside strings, comments, and closed raw strings too. The bracket pre-scan's two readings can't place these openers. In a formal list `r` is a parameter name, so `function(r"(` opens no raw string to the parser and a raw-string reading would run it to a far terminator. After a number `r` starts a new token, while the readings treat `1r` as one word. A quote inside a raw string puts the reading without raw strings out of step. Text built from each of these shapes took 19 to 29 seconds to parse with both readings fooled. What the count skips is an `r` that the lexer reads as part of an identifier, wherever it stands. An identifier runs to the end of its word, so an `r` right after a letter, digit, `.`, or `_` starts no token, and counting it refused real code: 2,000 lines of `data$"year"[i] <- 2026L` counted 53 MB against a 34 MB budget, although the scanner never runs there. Two tokens end inside a word, though. A number ends where its pattern does, so `1r`, `1e5r`, and `0x1Fr` split before the `r`, while `10yr` and `1Lr` don't. And the scanner reads `else` without looking at the byte after it, so after `if (a) b`, `elser"(` tries a raw string; 20,000 lines of that took 21 seconds. So `may_start_token` reads the word before the `r` as numbers and `else`s, and counts the opener when they end exactly at the `r`. Letters that are not ASCII end names too, since the lexer reads identifiers as `\p{XID_Start}` and `\p{XID_Continue}`: 2,000 lines of `data$"år"[i] <- 2026L` counted 51 MB before the rule. The rule needs a character that starts an identifier, not one that only continues it: `\u{301}r"("` (a combining accent) and `1\u{301}r"("` took 14 and 15 seconds at 20,000 lines, since the accent starts no token and the `r` then does. And tree-sitter-r's tables are older than those of the `unicode-ident` crate the rule reads: they lack all 9,132 identifier characters added in Unicode 16 and 17, from `U+088F` on, and an `r` after one of those starts a token. So the rule trusts `unicode-ident` only below `U+0870` (Latin, Greek, Cyrillic, Armenian, Hebrew, Arabic, Syriac) and counts the `r` after any later character; `identifier_tables_agree_with_the_lexer` parses every character it trusts. The walk back to the start of the word stops after 256 characters, and an `r` after a longer word is counted. Many trusted letters also open a raw string by their low byte, so in `rТШ` repeated every `r` is an opener, and walking each back to the start of the file made the count quadratic: 400 KB took 16 seconds. Reading the word from partway through instead could start inside a number, at `e5` in `12345e5`, and miss the opener. `budget_raw_string_prescan_long_non_ascii_word` times 1.6 MB of it. Context the count can't see stays counted. A quote after `$` or `@` usually opens a member name, but a string can end in `$`: `"a$"r"("` took 12 seconds at 20,000 lines, and one stray `"` above 20,000 lines of `data$"r"[i] <- 1L` made their parse take 50 seconds, so the `r` in a one-letter quoted member name is counted. The over-count costs nothing measurable, since it counts only openers with no terminator anywhere after them: none of 3,504 R files has one. They are the repository's 132, and 3,372 from the sources of mgcv, data.table, survival, Matrix, ggplot2, dplyr, shiny, rlang, vctrs, knitr, MASS, lme4, and nlme, with some packages in two versions. The per-byte term means 16 or fewer counted openers can never pass this budget, whatever the file's length, so a raw string typed into a large file before its terminator doesn't trip it. The bracket pre-scan and the work budget still apply. 16 at the top of mgcv's 228 KB `mgcv.r` use a tenth of the budget and add 18 ms to its 19 ms parse. `unterminated_raw_strings_past_the_budget_are_refused` pins the cutoff, `identifiers_ending_in_r_before_a_quote_are_not_counted` the identifier rule, `words_before_an_opener_are_read_as_the_lexer_reads_them` checks it against the parser, and the `unterminated_raw_strings_*_are_refused_quickly` tests in `deep_nesting.rs` cover the binary.

`work_budget` allows 4 MiB plus 4,096 bytes per byte of text. Measured in a release build with a new parser per parse, in counted bytes per byte of text:

| Input | Bytes per byte |
|-------|----------------|
| Every R file in the repo's corpora and in the sources of 11 CRAN packages (mgcv, data.table, survival, Matrix, ggplot2, dplyr, lme4, shiny, rlang, nlme, MASS), 1,796 files | 1.1 at most above 2 KB, 0.06 at most for the five largest (170 to 230 KB); 40 for a 24-byte file |
| The five largest of those with an unclosed `(`, `[`, `{`, `"`, `'`, `if (`, `x <- ((`, or `function(`, or a stray closer, typed in at the start, a quarter, half, or three quarters of the way through | 12 at most (14 in an earlier run on other package versions) |
| A generated 100,000-line script; the same after `x <- ((`, `{`, or `function(` | 0.23; 20 at most |
| `c(1,1,...)` with 400,000 arguments (one token per byte), 100,000 roxygen lines, 8,000-term pipelines | 1.3 at most |
| 200,000 lines of `x <- )`, a syntax error on each | 170 |
| Repository JSON, Markdown, and C files parsed as R | 136 at most |
| `x <- f(})` on 4,000 / 8,000 / 16,000 lines | 3,764 / 9,965 / 22,666 |
| `f(if)` repeated 4,000 / 8,000 times | 28,723 / 78,272 |

A reused parser counted less: 0.37 at most above 2 KB, 0.01 for the largest files, 164 for `x <- )`. In ordinary files the difference is about 3.8 KB per parse, the new parser growing its own arrays, which is most of the count in a small file. So ordinary code stays at least 24 times below the limit, and the slow shapes pass it early: the parse of `f(if)` repeated 16,000 times stops after about 0.2 seconds, that of 16,000 lines of `x <- f(})` after about 0.5, and `raven check` takes under two seconds on either (1.4 and 1.6 in a run where `main` took 52 and 13). Since the budget grows with the file, a pathological file can still take time in proportion to its size, 2 to 3 microseconds per byte of text in these measurements, about 20 times what an ordinary parse of that size takes. Wrapping `malloc` as well cost on-type indentation 1% of its time, an extra call on each of the 55,000 allocations one reparse of its 10,000-line benchmark makes. Measured interleaved against `main` (medians of six runs), on-type indentation, whose reparse goes through `parse_r_with_old_tree`, was 0.6% slower, within this machine's noise. `parse_medium` and `parse_large` in `tree_sitter_parsing`, which use a plain parser and so pay only for the counting `realloc`, were within 0.2%, as was `parse_r` on the same texts, which also pays for its new parser. `ordinary_code_parses_identically_far_inside_the_work_budget` checks that every corpus file, a generated script, and the dense shapes parse to the same tree as an unbudgeted parser while counting under an eighth of the budget. `parse_past_its_work_budget_is_stopped_quickly` in `tests/deep_nesting.rs` runs `raven check` and the language server on `f(if)` repeated 16,000 times. The count depends on tree-sitter's internals: a version that built child arrays without `realloc` would make the budget stop nothing, which `parse_past_its_work_budget_is_stopped` and `parse_past_its_work_budget_is_stopped_quickly` would catch.

Tests and benches run on default stacks (8 MiB under `cargo` via `.cargo/config.toml`). Exercise deep analysis through the binary (`tests/deep_nesting.rs`) or on a thread spawned with `stack_size()`.

**Time.** A tree-sitter node has no parent pointer. `Node::parent` descends from the root, so a loop of `while let Some(parent) = current.parent()` costs one root descent per level climbed, quadratic in depth. The diagnostic collectors run several such climbs per identifier, which made a 2000-term chain take about 90 seconds. `parser_pool::ancestors(node)` returns the same nodes from a single descent. Use it for any climb of more than one level; a single `node.parent()` call is fine. The per-identifier collectors and the metadata walks in `handlers.rs`, `cross_file/binding.rs`, and `import_pkg/detect.rs` use it, and so do the indentation rule's two per-operator climbs (`linting/rules/indentation.rs`) and the on-type judge's string checks (`indentation/judge.rs`). Other loops that run once per request or per error node were left alone.

What remains is one descent per identifier, so checking is still quadratic in depth. A 2000-term chain takes about 2 seconds, and one just under the release limit about 12. `budget_diagnostics_2000_term_chain` in `tests/performance_budgets.rs` guards the climb cost.

Shadow checks in `cross_file/binding.rs` have the same constraint. In a sum of `source("b.R", local=T)` calls, even one assignment to `T` in an unrelated function makes each call check its enclosing functions. Repeated `parent()` calls made the whole sum cubic. After checking the top level, `scope_chain_any` includes the use node itself and walks its ancestors in one descent. The two `budget_source_shadow_chain` tests cover 1,000 calls with bindings in one and 40 unrelated functions.

The library, `tar_source()` and targets walks use `WalkFunctionScope` to look up the enclosing function once at the start of each walk. A lookup per call makes a sum of calls quadratic even with a single descent per lookup. Carry the scope down through ordinary children. When jumping to evaluated parts of a capture, keep the wrapper’s scope across quoted function syntax. A closure inside an evaluated part starts a new scope for its children. The NSE fact walk also tracks whether the immediate parent is the program, since only those assignments bind unconditionally. Unit tests compare both answers with the original lookups at every visited node. `budget_library_walk_2000_calls` times the library pass alone.

The binding walk also uses `WalkFunctionScope`. A package vector passed to `sapply(libs, library, ...)` triggers binding collection for the whole file. Climbing for each assignment and unknown mutation makes a long chain of nested assignments quadratic. Shadow offsets and mutation barriers can depend on the syntactic function even when an evaluated operand runs in the wrapper’s frame. The capture walk carries the innermost quoted function down to each operand. Restarting at the wrapper for each operand makes a sum of unquotes quadratic. Unit tests check both scopes against the original climbs at every visited node. `budget_check_4000_nested_package_bindings` and `budget_check_7000_bquote_operands` exercise both cases through the binary.

The `source()` and `sys.source()` walk carries `WalkFunctionScope` and computes execution order and file-frame context once for all children of a node. An `if` guard reaches only its direct consequence or the sole call in a braced consequence. Look for that sole expression once per block, since scanning the body for every child would make a long run of comments quadratic. The `local()` and Shiny scope checks reject unrelated callee names before looking up execution context. Unit tests compare the carried facts with ancestor lookups. `budget_source_walk_2000_calls` times detection on a sum of calls.

**One chain of ancestors per identifier.** A single `node.parent()` call is cheap, but the undefined-variable checks made about eighteen of them per identifier: each structural predicate looked up the parent or an enclosing construct for itself, and the right-assignment skip called `prev_sibling`, which descends from the root as well. Wide files pay for that too. On 200,000 lines of `x => 1` the undefined-variable pass took about 15% of `raven check`. `parser_pool::lineage_chain(node)` collects a node and its ancestors in one descent, and a `parser_pool::Lineage` over that chain answers `parent()`, `ancestors()`, and `parent_of(ancestor)` with no further descents. The usage collector builds one lineage per identifier and one per `call` node, and the pass over the collected usages builds one per usage. A chain is as long as its node is deep, so the collector drops each one before it visits the node's children: a chain held across the recursion costs one chain per level, about 1 GiB of peak memory on a valid 8,000-call `f()()…` chain, and `usage_collection_holds_ancestor_chains_linear_in_depth` checks this. The predicates come in `_in` forms that take a `Lineage` (`is_structural_non_reference_in` and the rest). Callers such as hover can still use the `Node` wrappers, which build a lineage and call the `_in` form. The right-assignment skip checks the text for a preceding `->` before it calls `prev_sibling`. `budget_undefined_variables_per_identifier` guards the per-identifier cost against a yardstick of one `Node::parent` call per identifier, and `tests/undefined_variable_golden.rs` pins the findings on a file that mixes valid and broken code.

The use-before-source collector (`collect_identifier_usages_utf16`) also shares one lineage per identifier. The structural checks, `for` iterator check and default-expression exemption all read it. Store the default-expression flag with the use so provider selection and visibility checks don't climb again. A closure inside a default starts a new frame, so its body doesn't inherit the outer default's flag. `budget_use_before_source_per_identifier` times the pass against one parent lookup per identifier.

A check that asks about every enclosing construct must also take its parents from the lineage. The Reference Class check (`is_reference_class_method_special_variable_usage`) runs for every usage and looks at the parent, argument, and call around each enclosing function. With a `Node::parent` call for each of those it was cubic in nesting depth: `raven check` took 46 seconds on 1,000 nested lambdas (`\(a0) a0 + \(a1) a1 + ...`, 15 KB with no brackets for the pre-scan to refuse) and 23 seconds on 600 nested braced functions. Its helpers now take a `Lineage` and climb with `Lineage::parent_lineage`, which steps to the parent's lineage without the search `Lineage::of` makes, and the two files take under a second. `budget_check_1000_nested_lambdas` and `budget_check_600_nested_functions` guard them.

**Operator chains and indentation (#906).** The indentation rule climbs twice from every operator whose right-hand side starts on a later line, to find the owning statement and to test the assignment suppression. A pipeline written one step per line has one such operator per step. With `Node::parent` loops the lint pass over a 2100-step pipeline took 30 seconds, and so did one Enter near the top of it, which held up every later request. Enter asks about two rows, but the chain nests to the left: every operator node starts on the chain's first row, so the collector's subtree pruning keeps them all. Two changes fixed it. The climbs use `ancestors`. For an Enter request, `operator_change` also skips an operator whose change begins below the requested rows, before it climbs. Enter there now takes about 2 ms. The lint pass asks about every row, so it still pays one descent per operator: about 0.3 seconds at 2100 steps, quadratic in the number of steps. `budget_enter_in_2100_step_pipeline` guards the row bound and `budget_lint_2100_step_pipeline` the climbs.

### Line lookups per node

To convert a node's tree-sitter column, which counts bytes, to an LSP column, which counts UTF-16 units, Raven needs the text of the node's line. `text.lines().nth(row)` walks every earlier line, so a pass that calls it per node is quadratic in file length. `raven check` took 46 seconds on 100,000 comment lines, because the `# raven: ignore` check looked up each comment's line this way. The box-module `#' @export` check added to that by scanning back over every earlier comment from each one. It now skips comment nodes when looking for definitions and imports. `raven check` also took 67 seconds on 40,000 `library()` calls, because metadata extraction looked up each call's line to place its attach position. `utf16::line_at_byte(text, node.start_byte())` returns the same line and scans only that line. Pass `end_byte()` for a node's end. It matches `lines()` on CRLF endings, a bare `\r` at the end of the text, and the empty line after a trailing newline. When only a row near a node is known, `utf16::line_at_row_near` walks from the node instead of from the top of the file. The diagnostic collectors, syntax-error ranges, document symbols, find-references, and the metadata detectors in `cross_file/source_detect.rs`, `cross_file/targets.rs`, `box_use/detect.rs`, and `import_pkg/detect.rs` use these helpers. The opt-in lint rules share one `linting::lint_text::LintText` per pass, built in `run_lints_with` and `run_semantic_checks_with`. Each finding's columns come from it, by a byte offset on the finding's line. With `lines().nth`, 80,000 lines of `c(1 ,2)` took `raven check` about 100 seconds, against about 8 now, of which about 6 is analysis that runs with linting off. Lookups that run once per request from an LSP `Position` still call `lines().nth`, and so do the Stan/JAGS foreign-syntax ranges. `budget_check_100000_comment_lines`, `budget_check_40000_library_calls`, and `budget_check_lint_80000_comma_lines` in `tests/performance_budgets.rs` guard the three shapes, and `tests/lint_golden.rs` pins every lint rule's ranges.

**Wide trees and many syntax errors.** A file with a syntax error on every line, such as 1 MB of `)\n`, gives the root one child per line, and the syntax-error pass works on each of them. The line lookups described above keep each error's range cheap. Two other steps were quadratic. Tree-sitter answers `Node::parent`, `prev_sibling`, and `next_sibling` by searching the parent's children, and the `else` check called them for every `else`, so it now reads the parent's child list instead. Its share of the syntax pass on 400,000 lines of `if (x) 1` / `else 2` went from 2.0 seconds to 0.7. The delimiter scan looked up each opener's node by searching the ERROR subtree, and each unclosed opener's same-row neighbor by searching the rest of the stack. It now builds one start-byte map per ERROR, and reads the neighbor from the next stack entry. On 10,000 lines of `f(x, [y` the pass went from 31 seconds to 0.03, though `raven check` stops such a file at the nesting limit. `budget_check_500000_stray_closers` in `tests/performance_budgets.rs` guards the 1 MB `)\n` shape, and `syntax_diagnostics_match_golden_corpus` in `handlers.rs` pins the messages, ranges, and order.

The package walks in `state::extract_data_packages` and `cli::packages::collect_referenced_packages` use `Node::children` with a reusable cursor. On a flat recovery node, looking up each child by index repeatedly scans earlier siblings. For example, 800 broken lists containing `source("b.R")` give tree-sitter 0.26 a single `ERROR` node with 7,200 children. Each walk appends the children in one pass and reverses only the new stack entries to preserve left-to-right preorder. `budget_data_packages_wide_recovery_node` times the walk on a parsed tree and checks the order of named `package` arguments across nested `data()` calls. `budget_referenced_packages_wide_recovery_node` compares the CLI package walk on the recovered tree with the same walk on an equally sized, error-free input.

**Independent statements after an R syntax error.** `handlers/recovery.rs` runs only when the original tree has a parser error. The bracket pre-scan identifies possible cuts at newlines and semicolons outside comments, strings, backticks and infix operators. A suffix must balance up to EOF or its enclosing brace. A newline after an operator, opening delimiter, comma, control-flow keyword, `function` or `\` continues the same expression. The same holds after the closing `)` of an `if`, `while`, `for`, `function` or `\` header because its body must follow. A trailing comment does not change either rule. The scan skips a cut immediately before `else` and can still use a later separator. A more deeply indented argument can continue an open call. Inside a block, the scan supplies braces only for a line-initial `else` that would otherwise lose its block. A suffix cannot include an infix operator containing a backslash because R accepts it and the grammar does not. The original tree still drives all other analysis.

Before trying cuts, `block_faults` can split a block's single unclosed-string report into a body error and a later unmatched quote. The first physical newline after the broken body statement must appear in the recovery tokens. A missing or stray quote can hide that newline and make a newline inside a later multiline string look like code. When the first newline is hidden, Raven uses the body error only if there is exactly one. Otherwise it keeps the original string report. A missing opening quote can make string contents look like a complete nested call with a missing comma.

The pass skips files with more than 32 distinct fault rows. It tries at most 32 cuts; each candidate uses one, including candidates skipped as overlapping or rejected by the tail check. Only a suffix that reaches the parser charges its length against twice the file length, even when that parse is refused. When a suffix has another fault, a separate parse of the complete lines before it can confirm juxtaposed expressions. This parse counts toward both limits. Separate checks cover at most one preceding line, one later call with a missing token and one prefix before a semicolon. Each parse uses `parser_pool::parse_r` with the usual limits. A refused parse or an `ERROR` spanning multiple lines of code leaves the original reports in place. A complete conditional in a failed wrapper can provide another cut. The first fault in a replacement can start a shorter suffix in the same loop. Neither path recurses. `budget_check_overlapping_statement_tails` doubles a cluster of errors and its valid tail together and checks that a separate fault was recovered.

**Whole-file syntax recovery.** Before suffix recovery, `handlers/recovery/headers.rs` scans the same tokens under the same 32-row limit. It considers one fault per file, with one exception for a call in a `tryCatch` handler. For the first conflicting closer it tries each removal of that kind in the enclosing region. For a missing closer, it tries every token boundary after the unmatched opener through the conflict, including both sides of a newline and positions inside nested delimiters of other kinds. Multi-byte operators count as one token. Inserting `]]` immediately before or after a single `]` produces the same text. As with other runs of identical closers, Raven tries only the last position.

R accepts a split `] ]` to close `[[`. A single `]` can also turn `b[[i]` into `b[][i]`. Tree-sitter treats double brackets as single tokens, so it can miss these alternatives. Raven declines a single bracket edit when a double bracket token lies strictly between the opener and the fault. The opener itself can still be `[[`.

The same search applies to an unclosed `if` condition. An absent condition opener has one position after the keyword. A missing argument comma is a separate fault with one position per string followed by a block argument. Each candidate set allows at most 12 trial parses. If there are more candidates, Raven declines the entire set.

When the delimiters balance and no header or argument repair takes priority, Raven scans for gaps before `*`, `/`, `)`, `]` or `;` after a left assignment arrow or arithmetic operator. Adjacent arithmetic operators qualify only inside parentheses and subscripts. A braced body starts a fresh statement context. An assignment arrow or a terminating semicolon can establish a missing operand anywhere, as in `x <- * 1` or `x <- 1 + ;`. The scanner visits token boundaries once, skipping compound operator interiors. Only horizontal whitespace separates the tokens, so looking back over each gap costs linear time in total. Two or more operand sites rule out a single repair, so Raven skips trial parsing. At a single site it inserts a `0`, which must be an operand of a binary operator in the repaired tree. Raven declines the insertion if the tree still contains adjacent expressions with no gap that the juxtaposition check skips, such as `2x`. An independent parser error leaves the trial dirty.

An unclosed call can swallow the next statement in a braced `tryCatch` handler. Raven matches the header before the brace to a function or shorthand lambda supplied as a named handler. An `if` body inside the handler, the protected expression and `finally` keep ordinary closer recovery. In this search a comma immediately after the proposed closer would be illegal directly in the block. Raven skips those boundaries before counting trials, keeping commas in nested calls. A space after the trial closer exposes adjacent expressions to the juxtaposition check. The repaired tree must match the exact call delimiters and handler braces and put that function in the original argument list.

If the same scan finds one operand gap after an assignment arrow on a later line outside that call, every trial also fills that gap, even when the broken call is the last statement in the handler. The two edits share one parse. Neither edited row can have a syntax report. Raven maps reports and targets back across the operand first and then the closer. Multiple gaps skip the handler trials.

If handler trials are ineligible or fail to agree on a verified repair, Raven tries ordinary closers on the original text before suffix recovery. This restores all comma boundaries and uses a bare `)` without an operand edit. Only a declined handler can require two sets of trials, at most 24 whole-file parses in total. Each set must agree independently. A trial tree never starts another search.

A repeated `)` before `} else` inside a block can leave the alternative detached. Raven tries each removal in the consequence and checks that the same `if` owns both the opening brace and the exact `else` token after removal. A lone `)` may instead indicate a missing opener. Both context repairs decline on silent gapless pairs. A parser-clean orphan `else` stays on the ordinary diagnostic path without a recovery scan.

Each trial must parse the whole file without any `ERROR` or `MISSING` node. For delimiter, condition, argument and operand repairs, a syntax report starting on the edited row also disqualifies the trial. This catches juxtaposed expressions such as `f() x`. A verified trial excluded on that basis vetoes a different opener or repair kind. It can end an `if` condition early without vetoing the same opener. Condition ranges omit trailing whitespace and comments. Existing function and loop header repairs retain their fixed boundaries and can still report independent errors in same-line bodies.

At least one trial must be clean. All clean trials must agree on the complete ordered syntax reports, including the repair itself, and on the assignment targets after mapping both back to the original file. For example, `g(df)[1]` and `g(df[1])` identify the same unclosed call. Moving a bracket across `<-` can change which expression is an invalid assignment target even when the syntax reports agree.

A brace after `in` starts a sequence, and a nested control form takes its own body before the outer loop can start. The repaired parameter list must have exactly the predicted byte range. For a loop, condition, block or argument list, the predicted delimiters must match the `open` and `close` fields of the same node. A placeholder for a missing default must not become an assignment target or trigger a report, including a chained comparison on the operator that needed the operand. Even a distant parser error disables juxtaposition checks and can change assignment targets. A refused parse or disagreement between clean repairs leaves the original reports and targets for suffix recovery. A successful trial supplies all syntax reports and assignment targets, mapped back across the ASCII edits, plus their repair diagnostics. Reject a trial if a report or target overlaps the replacement or spans a deletion. Trials never build on earlier edits.

A report from the broken header or missing operand can disappear if Raven would also be silent on the hand-corrected file. Examples include adjacent expressions without a gap (`1"a"`, `a()"a"`, `a[1]1`, `{a}y`) and invalid escapes such as `'\q'` or a bare exponent such as `1e`. Operand repairs decline when the repaired tree contains a gapless pair, but not for invalid literals. A report on that row can be misleading even for valid code. For example, recovery can mistake a valid string in the body of `function(x {` for an unclosed string.

`budget_check_broken_function_headers`, `budget_check_broken_loop_headers` and `budget_check_broken_closers` double a cluster of faults and a long valid tail, and check a successful single repair at each size. The closer budget also times two searches at the twelve-trial limit against a growing tail. One has an independent operator error and the other has nine agreeing clean parses. `header_trial_properties`, `loop_header_trial_properties` and `closer_trial_properties` sample both paths in CI. `closer_positions_from_deletions` checks reported positions against the original balanced source. `operand_trial_properties` compares 16 clean and 24 dirty trials with the ordinary collectors and fallback respectively. `budget_check_missing_operands` doubles the fault cluster and a long valid tail and checks a successful insertion at each size. The handler and stranded `else` properties cover 14 clean and 14 dirty cases. `budget_check_broken_handlers` doubles the operand cluster, the number of potential removals before `else` and the valid tail. Run the full 21,696 cases with `cargo test -p raven --lib all_header_trial_properties -- --ignored`.

Both `raven check` and `raven parse` use the same syntax pass. Check also recomputes assignment targets in the clean prefix of each accepted suffix, preserving the top-level package data exemption only at program scope. Recovery maps target byte ranges and rows to file coordinates. After suppression, a shared UTF-16 cursor converts only the surviving ranges. `budget_check_suppressed_assignment_targets` checks scaling on a long non-ASCII line. Only the first line shares the separator's UTF-16 column offset. `diagnostics_after_a_fault_match_the_standalone_tail` compares the full diagnostics with a standalone parse in 1,248 combinations.

**Long lines.** `line_at_byte` and `byte_offset_to_utf16_column` scan the line from its first byte, so a pass that calls them once per node is quadratic when the nodes share one long line. `raven check` took 78 seconds on a 400 KB line of mis-decoded text (`rÐ¢Ð¨` repeated), which is 89,000 syntax errors, and scope analysis took 13 seconds on one line of 30,000 `é <- 1;` statements. A pass that converts many nodes in source order holds a `utf16::Utf16Cursor`, which keeps the last line's bounds and the UTF-16 column of the last offset, so each conversion costs the distance from the previous one. With a `scope::LineIndex`, call `LineIndex::utf16_column(row, byte_column)`, which keeps the same anchor per row. The syntax-error pass, the `else`, chained-comparison, and juxtaposition checks, scope analysis, the undefined-variable, use-before-source, and infix-operator collectors, and the lint rules (through `LintText`) use them. Both return exactly what the free functions return. The metadata detectors in `cross_file/source_detect.rs` still convert once per call from the start of the line: one line of 20,000 `"é"; library(stats);` takes 15 seconds, against 2.4 without the `é`. What remains on a long line of syntax errors is mostly not Raven's per-error work: on 40 lines of mis-decoded text, tree-sitter's parse takes about 60% of the time and `Node::parent` climbs on the wide root about 30%. `end_of_meaningful_content` reads a whole line once per unclosed opener on it, which the nesting limit bounds. `budget_check_one_long_line_of_syntax_errors` guards the 400 KB line.

**Positions in `raven parse`.** Expression ranges and name lookups visit offsets out of order. Counting from the start of a line each time made doubling the number of statements on it cost about four times as much. The document's `LineIndex` and the resolver's `ScopePoints` use `Utf16Marks` to count from a nearby character boundary in either direction. ASCII files need no marks. Find line ends from the next line start so that converting each diagnostic back to bytes also avoids scanning the whole line. Keep the two line conventions distinct. A lone `\r` ends a document line but stays in the scope column until the next `\n`.

**Statement errors in `raven parse`.** Scanning all diagnostics for every statement is quadratic even on short lines. Sort the private error spans once by start and end byte, leaving the JSON diagnostics in source order. The `statement_errors` lookup includes zero-width errors at the statement end, including a missing token at EOF. A nonempty error starting at that same byte belongs to the next statement. The release budgets cover 24,000 errors on one line and 40,000 on separate lines.

### Find references searches text before trees

Find references looks at every open and indexed R file, and the server answers nothing else until it finishes. It used to visit every node of every tree and compare node kinds as strings, so a name used once cost as much as a common one: about 70 ms of CPU on ggplot2 (349 files). `for_each_node_containing` in `handlers.rs` now searches the analysis text for the bare name. It moves a tree cursor through the nodes in source order and skips any subtree without an occurrence. A file without the name costs one substring search.

The search looks for the bare name anywhere, not for whole words. Text around a name does not say whether tree-sitter made it an identifier: `2x` contains the identifier `x`, and a no-break space can follow a name. `is_reference_to` still decides which visited nodes match. If you add a spelling there that does not contain the bare name, such as a string with escapes, change the search too. `matches_a_walk_over_every_node` compares the ranges and their order with a full walk on random text, and `budget_references_visit_only_files_with_the_name` times a request against one cursor walk over the workspace.

Two limits did not change. A closed file whose full record has left the workspace index's LRU list is not searched. References to a member imported through `box::use()` or `import::` still visit every node (`collect_selective_namespace_references`, `collect_selective_member_references`), and so does the Stan and JAGS search, which reads each file of that language again.

### Document outline nesting

`HierarchyBuilder` in `handlers.rs` turns the flat outline symbols into the `documentSymbol` tree in three passes: section ranges, nesting under sections, then nesting under functions, loops, and chunks. Each pass placed a symbol by scanning a list of earlier symbols, so the outline was quadratic in the number of symbols. VS Code requests it on open and after edits, and the server handles one message at a time, so everything waited behind it. 40,000 one-line assignments took 14 seconds, 100,000 took more than 80, and 50,000 `# Section ----` dividers took 28. Every search asks which entry of a list, first or last in list order, covers a start line, and the start lines arrive in sorted order. An entry the queries have passed can never match again, so `OpenSpans` keeps each list's candidates in two heaps and a set, and each placement is logarithmic. Clamping sections to their enclosing function, loop, or block is one sweep over the section starts with the open boundaries in a heap. The placement rules did not change, including the surprising ones: a non-section symbol goes under the first root whose lines contain it, even a variable, so `a <- 1; b <- 2` nests `b` under `a`. `handlers/document_symbol_nesting_tests.rs` keeps the old algorithm and checks that both build the same tree for real R, R Markdown, JAGS, and Stan files and for random symbol sets. Three extractors also looked lines up from the top of the file for each symbol: JAGS relation ranges, loop headers, and Stan/JAGS block detection. The `budget_document_symbol_*` tests in `tests/performance_budgets.rs` guard these shapes, each of which now takes under a second.

### NSE policy and default-parameter lookups

Two checks in the undefined-variable collector looked names up in lists that grow with the file. Each bare call asked every in-play package for an NSE policy, so 20,000 `library()` calls of distinct packages took 5 seconds to check and 80,000 took more than 30. `NseAnalysis::build` now keeps `policy_packages`, the in-play packages that may return a policy, in in-play order, and step 2 of `table_verb_policy` scans only those. It drops a package only when it has no built-in table (`nse::has_package_policy_table`, which `nse::package_policy` requires, so a table missing from it is dead code and its tests fail) and the package library knows it declares no `[[function]]` policy: it is cached without one, or the library has no library paths, so nothing can ever load one. A package not yet cached stays in, because prefetch may cache it with its policies partway through the pass, and calls visited after that must see them. Step 3.5 of `table_verb_policy`, step 4 of `resolve_call_arg_policy`, and `declared_infix_operator` still scan every in-play package. Each identifier in a default expression was compared against its function's formals one by one, so a function with 20,000 formals, each defaulting to the one before, took 44 seconds. `FormalNames` reads each parameter list's names into a set once per pass. It is keyed by node id, so one instance serves one tree. `budget_check_80000_distinct_library_calls` and `budget_check_20000_chained_default_parameters` guard both shapes. With package loading on, many uncached packages still cost time quadratic in their number: `insert_package_under_lease` and `update_combined_entries` clone the whole cache map for each package that prefetch inserts.

### Package lookups per name and per package

Two package checks run for every undefined name and every attached package. `raven check` on 8,000 `library()` calls of uninstalled packages and 8,000 undefined names took two minutes, half of it in the kernel. The renv check, which asks whether an attached package installed outside the active renv library exports the name, first looked the package up in every library path, even when there was no renv project. `package_available_outside_active_renv` and `outside_active_renv_has_explicit_export` in `package_library.rs` now consult the renv overlay first and probe the library paths only on a hit, which also ends the name's search. The same file takes 38 seconds now. Most of what remains is scope materialization and `is_symbol_from_loaded_packages`, both per name and per attached package. `budget_undefined_names_with_1000_attached_missing_packages` guards the probe order, and `outside_active_renv_queries_answer_from_the_overlay_before_disk` in `package_library.rs` counts the probes.

Package names are queried through R in batches of about 8,000 bytes of code. A name of thousands of characters filled a batch alone, so 800 `library()` calls of 7,900-character names started 800 R processes and took two minutes. `is_valid_package_name` in `r_subprocess.rs` now rejects names over 255 bytes (`MAX_PACKAGE_NAME_LEN`), which no file system can install. A rejected name is left out of R queries and the missing-exports footer, like any other invalid name. The number of R processes still grows with the total length of distinct package names: about 24,000 distinct 255-character names (6.3 MB) take two minutes. `budget_check_400_overlong_package_names` guards the long-name shape when R is on `PATH`.

### Semantic tokens

Raven advertises full-document semantic tokens for R documents and currently emits the standard LSP `function` token type for function-definition names and call heads. The token legend order is part of the LSP contract: keep `SemanticTokenType::FUNCTION` at index 0 unless all encoded token-type indexes are updated together.

### Oversized files in `raven check`

The workspace scan parses files above the full index's 512 KiB limit. The
index keeps only their metadata and scope artifacts. Before admission,
`raven check` keeps one extra tree for the largest successfully parsed R
file over the limit. It drops a non-target before diagnostics. Neither
index tier changes capacity or admission order.

The target still goes through the ordinary disk read and open. Reuse requires
the same URI, identical decoded text and both original `Arc`s in the artifact
tier. The disk open derives metadata again from the tree, since a working
directory inherited during the scan can differ from the one seen on open.
Only equal finalized metadata permits reusing the scope artifacts. The open
updates the graph and resolves contextual providers as usual, and closing the
target releases the tree. `check_parses_once_across_the_full_index_limit`
counts parses just below, at and above the limit. `budget_check_oversized_scan`
times the same script on either side of it.

### Scope artifacts in a workspace scan

Scope artifacts are the most expensive thing a scan computes for a file, and
they depend on metadata that other files can change: an inherited working
directory, the members of a source batch, a resolved import. They used to be
computed up to five times per file, all but the first on one thread. On 3,100
files that was most of the 20 seconds before the editor had cross-file results.
Now each file's are computed once, in this order:

1. rayon reads and parses every file and extracts its metadata. No artifacts yet
   (`parsed_workspace_document`).
2. Serial loops settle that metadata under one `DirListingScope`
   (`settle_scanned_metadata`). They stay serial because they are cheap, and
   because splitting them would list a shared directory once per chunk.
3. After the scope closes, `compute_entry_artifacts` computes every file's
   artifacts on rayon. One file's artifacts depend on its own URI, tree, text and
   metadata and on nothing else, so thread order cannot change them.
4. `derive_workspace_dependency_graph` keeps a file's artifacts if its metadata
   comes out equal to what they were computed from, and otherwise recomputes them
   the same way.

Step 4 is safe only if every incoming entry's artifacts match its metadata. A
fresh scan's do. An entry the index already held and the scan did not read again
(a file outside the workspace, an R Markdown report) may not, because
`replace_complete_metadata` replaces metadata alone. `prepare_workspace_scan`
recomputes those first.

An index entry keeps a report's raw text beside the tree of its masked text, and
the editor can call any `.R` file a report. `text_parsed_into` picks the text a
tree's offsets fit by comparing lengths, so no caller has to know the file's
kind.

Package mode needs each file's top-level names and R6 classes. `r_file_facts`
takes them, and the tree, from the index entry when the entry holds the input's
exact text and only syntax gave it definitions
(`definitions_come_from_syntax`). Otherwise it parses the file once. Eight or
more files run on rayon. Fewer run on the calling thread, because an edit derives
one file under the `WorldState` write lock and must not wait for a scan that has
every worker busy.

`test_utils::artifact_computations` counts computations on every thread for the
files under one directory. `budget_package_index_computes_artifacts_once` and
the tests in `state_scan_artifacts_tests.rs` and
`backend_scan_artifacts_tests.rs` use it.

### On-demand indexing

On-demand indexing pulls in files that are not currently open in the editor so their
symbols are available before diagnostics run. It happens **synchronously** in `did_open`
(gated by `raven.crossFile.onDemandIndexing.enabled`), covering, in order:
- direct sourced files
- the forward source chain (bounded by `maxForwardDepth`)
- backward-directive targets (bounded by `maxBackwardDepth`)

See `index_file_on_demand` / `index_forward_chain` / `index_backward_chain` in
`crates/raven/src/backend.rs`.

### Rmd/Quarto raw-content vs masked-analysis split (#343)

Chunk detection computes one static eval flag for both header and leading
`#| ` YAML body options. The Rust detector and VS Code detector share the
fixtures in `crates/raven/tests/fixtures/chunk_eval.json`. Body precedence,
unknown-value fallback, and parsing bounds are documented beside
`body_eval_false` in each implementation. YAML parsing never evaluates R or
loads includes. Disabled bodies are blanked before metadata extraction, so
their definitions, imports, and source edges cannot enter live analysis.
The `chunk_mask` startup benchmarks cover documents with and without body
options.

For `.Rmd` / `.Rmarkdown` / `.qmd` documents, everywhere we store or extract cross-file data we keep two views distinct (mirroring the `Document` type docs in `state.rs`):

- **Raw content** — `OpenDocumentRecord::document().contents`, `IndexEntry.contents`, and the `cross_file_file_cache` entry stay verbatim. `ContentProvider::get_content` returns raw, serving snippets and non-R-language text scans.
- **Masked analysis** — the `tree`, `metadata`, `artifacts`, and `loaded_packages` on those same records are derived from `chunks::mask_to_r` (chunk bodies only). Byte offsets in the stored `tree` index into `Document::analysis_text()`; pairing the tree with raw content mis-slices.

The state-aware closed-file chokepoints live in `state.rs`: `WorldState::analysis_text_for_uri(uri, content)` and `WorldState::extract_metadata_for_uri(uri, content)`. They consult `WorldState::editor_chunk_kind_overrides` first, then fall back to path classification, so extension-mismatched Rmd/Quarto files keep masking after close. The pure path-based helpers in `cross_file/mod.rs` — `analysis_text_for_path(path, content)` and `extract_metadata_for_path(path, content)` — remain for call sites that have raw content but no `WorldState`; their classifier masks `.Rmd` / `.Rmarkdown` / `.qmd` documents and borrows raw otherwise. Raw-content fallbacks therefore still contribute outgoing edges from chunks, never spurious prose-derived ones. `.Rmd` / `.Rmarkdown` / `.qmd` are intentionally excluded from the proactive workspace scan (outgoing-only); incoming relationships come from an open Rmd/Quarto document or a `.R` file's `# raven: sourced-by` backward directive.

## Workspace Trust

VS Code's Restricted Mode reaches the server as the client-only
`workspaceTrusted: false` initialization option. The server reads it once, at
`initialize`, into `WorldState::workspace_trust`, and never re-reads it from a
`didChangeConfiguration` payload or `raven.toml`. The extension restarts the
server when the user grants trust. A restricted server must not execute
workspace code. The gated sites, and the rule for adding a new R spawn, are
listed in the `crates/raven/src/workspace_trust.rs` module doc: project-layer
`packages.rPath`/`additionalLibraryPaths` are stripped before the merge, the
package-library build runs R discovery, probes, and queries in a private
owner-only directory without renv activation, help runs R with `--vanilla` in a
fresh private directory, and the `R/sysdata.rda` fallback is skipped. A
restricted walk (the workspace scan, and `raven check`/`lint`/`parse` targets)
also follows a link only to a file it would read on its own (inside the
workspace, outside pruned directories, with a collected extension), through
`workspace_walk::LinkContainment`; CLI config discovery applies the same rule
to a linked `raven.toml`/`.lintr`, and a restricted `raven graph` leaves out
the rows whose call site or directive is in a file containment wouldn't admit.
Source paths must stay inside the workspace folders both as written after
normalization and after resolving links. `SourceBoundary::contains` checks the
longest existing ancestor so a missing file under an outside link gets the
same refusal as an existing file. This covers `source()`, directives,
`tar_source()`, and `import::from()` through `path_resolve::resolve_path_rich`.
Box checks its bases and each module component. Path completion, Rhino root
discovery, and Shiny application discovery stop at the workspace folders.
All of them ask `workspace_trust::source_boundary`, which
reads the folders each `WorldState` records in its own
`WorkspaceFolderRegistration` (`WorldState::register_workspace_folders`) at
`initialize`, on folder changes, and in the CLI setup. Each caller passes the
workspace root, so a file in no folder (an open buffer in a removed folder) is
still confined. The on-demand loaders read stored URIs as they are, so they
refuse a closed file outside the folders and library paths
(`WorldState::restricted_read_refused`). CLI
workspace commands default to trusted. `--untrusted` or [`RAVEN_UNTRUSTED`](cli.md#untrusted-workspaces)
applies the same restrictions and disables console startup. For `raven --stdio`,
the client can tighten the startup restriction at initialization but cannot
loosen it.

The VS Code extension gates its own features separately. Each gated command
reads `vscode.workspace.isTrusted` when it runs, so granting trust needs no
reload, and refuses through `refuse_in_restricted_mode`. The module doc of
`editors/vscode/src/workspace-trust.ts` lists every gated site: Knit Preview
and export, Quarto, Generate Package Database for CI, the R console
(`resolve_send_target`, the `get_or_create_*` terminal functions, the R
terminal profile, `send_code`, `send_to_vscode_r`), the debugger, and the
package build commands. A new feature that starts R or another program, or
sends code to one, must be added there. Menus that lead only to gated
features carry `isWorkspaceTrusted`; key bindings don't, so a key press
explains why nothing ran.

## Reading files a repository ships

Everything in an opened folder can come from someone else's commit, and Raven
reads much of it without being asked: R sources during the workspace scan,
`DESCRIPTION`, `NAMESPACE`, `raven.toml`, `.lintr`, `.gitignore`, `renv.lock`,
`.raven/packages.json`, `R/sysdata.rda`, package libraries kept inside the
project. A committed symlink to `/dev/zero` makes a plain `fs::read` run until
memory is gone, and a FIFO named `evil.R` makes the `open` block forever (both
reproduced against `raven check` before the fix).

- **Check recursive scans with `crate::workspace_walk`.** Compare canonical paths
  before descending, including when reading nested `.gitignore` files. Skip
  directory links to the containing workspace folder, its ancestors, or any
  filesystem root. Outside directory symlinks, keep plain paths even if a
  symlink reaches them first. Start a fresh visited set for each outermost
  directory symlink below the search root. Within that subtree, accept each
  directory once in depth-first file name order, using its identity or, if
  unavailable, its canonical path; a plain path there can lose to an earlier
  alias. The bound counts accepted directories; WalkDir may still read a
  directory's entries before rejecting a duplicate.
  Skip directories in that subtree when neither is available. Check every directory's
  identity because bind mounts and the macOS `/System/Volumes/Data` mount appear as
  ordinary directories. Treat that mount as an alias for `/`. Ignore zero
  inode numbers or file indexes, which some filesystems report for every entry.
  Unrelated external mounts remain available. Check the starting
  directory too, even without a symlink. For example, a top-level
  `targets::tar_source(".")` may scan the workspace, but `tar_source("..")`
  must skip its parent. A workspace can itself be a filesystem root. If a
  volume doesn't support canonicalization, compare lexically normalized absolute
  paths for the start check. If those are unavailable too, the package watcher
  keeps existing inputs. Follow directory links only when both the workspace
  and the link target resolve to canonical paths.
- **Reads go through `crate::bounded_read`.** `read_regular_file` /
  `read_regular_to_string` (and `open_regular_file` + `read_capped` where the
  caller needs the handle) refuse anything that isn't a regular file after
  following symlinks, open with `O_NONBLOCK | O_NOCTTY` on Unix and re-check
  the opened handle (`GetFileType == FILE_TYPE_DISK` on Windows), and read at
  most `MAX_UNTRUSTED_FILE_BYTES` (64 MiB). `state::read_source`, the source
  reader most callers use, is built on it, and the workspace walk queues only
  regular files. A new reader of a project file should use these helpers, not
  `fs::read` / `read_to_string`. Known limits: a source file over 64 MiB is
  not indexed (and `raven check` reports it as unreadable); an `R/sysdata.rda`
  over 64 MiB contributes no symbol names.
- **Project config is bounded tighter.** `raven.toml` and `.lintr` are read
  with a 1 MiB cap, and their glob lists are capped by count
  (`config_file::MAX_WORKSPACE_EXCLUDE_PATTERNS`, `MAX_LINT_OVERRIDE_GLOBS`,
  `MAX_LINTR_EXCLUSIONS`). The loaders truncate and return a warning; the
  compile functions clamp again for other settings layers. Config globs are
  compiled into shared `GlobSet`s (`config_file::glob_groups`), never one
  `GlobMatcher` each: a matcher costs tens of KB once used, and
  `Glob::compile_matcher` panics on a glob over globset's regex size limit.
  The compiled exclusions and their pattern list are shared through `Arc`.
  Per-document stamps and cross-file metadata keep
  `CompiledWorkspaceExclusions::shared_patterns()`, never a copy: a copy per
  file made 1,000 long globs on 3,000 files take 9 GB.
- **Writes into the workspace publish by rename and stay inside it.**
  `raven packages fetch` / `freeze` resolve `--workspace` canonically, then
  `resolve_packages_output` (in `cli/packages.rs`) checks, before creating any
  directory, that an output meant to be in the workspace doesn't resolve
  outside it through a committed symlink such as `.raven -> /elsewhere`; an
  output spelled outside the workspace is the user's choice. The file is then
  written to a temporary file and renamed over the destination, which replaces
  a symlink at the destination instead of writing through it.

The debugger reads breakpoint files with the same helpers, because the editor
mirrors breakpoints of files that aren't open. The ordering tests that once
used a FIFO to stall that read now use the `test-support`-only
`RAVEN_TEST_BREAKPOINT_READ_STALL` hook in `console/dap/mod.rs`.

## Package library internals

Raven prefers static parsing for package exports and uses R subprocesses selectively.

Key ideas:
- Parse `NAMESPACE` exports when available (fast)
- Detect `exportPattern()` and expand it from the package's own metadata files, or an R subprocess when those can't settle it (next section)
- If R is unavailable, fall back to `INDEX` parsing (best-effort)
- When merging `Depends` with meta-package `attached_packages`, keep a companion `HashSet` for dedupe; repeated `Vec::contains()` checks make recursive export expansion quadratic.

### R's metadata files, and answers only R can give

Starting R costs 0.15 s or more, and loading a package such as `raster` costs
seconds and 500 MB. `r_metadata.rs` therefore reads what R would read:

| Question | Source | When R is still asked |
|---|---|---|
| Datasets | `Meta/data.rds` | the file is missing or unreadable |
| Exports of `exportPattern()` packages | `Meta/nsInfo.rds`, `R/<pkg>.rdx`, `R/sysdata.rdx` | loading may create names: an `.onLoad` hook, registered native routines, S4 metadata |
| Exports of base, methods, tools, tcltk | the same files plus the embedded base table | the table was made from another R minor version |
| Objects in `R/sysdata.rda` | the tags of its top-level pairlist | xz, ASCII or damaged files |

A reader answers "ask R" for anything it doesn't fully understand, never
"nothing there". `r_serialize.rs` parses the serialization format, with limits
for hostile files in its module doc. `r_answer_cache.rs` keeps R's export answers
on disk, stamped with the package's own files so that a reinstall makes them
stale; its module doc covers sharing between processes and workspace trust.
`PackageLibrary::query_exports` and `query_datasets` tie the three together.

`.libPaths()` is the one question no file answers. `r_library_paths.rs` remembers
it in the same cache, on Unix, after R has reported what it computed the paths
from and Raven has reproduced the result. Its module doc lists the inputs and how
a change to each is noticed. A valid entry also stands in for the `R --version`
probe, so a warm start runs no R. To see which questions still reach R, run with
`RAVEN_PERF=1 RUST_LOG=info` and look for `R subprocess call`.

Check the readers against R after changing them, or when a new R version is out.
This asks R about every installed package:

```bash
RAVEN_R_PARITY_ALL=1 cargo test -p raven --features test-support --lib \
  readers_agree_with_r -- --nocapture
```

Without the variable the same test runs with the suite and compares R's own
packages and every dataset index. Test builds don't use the user's cache unless
`RAVEN_CACHE_DIR` is set.

The decompressors are `flate2` (gzip, on `miniz_oxide`) and `bzip2` (on
`libbz2-rs-sys`), both pure Rust and maintained. gzip is what R writes when it
installs a package; bzip2 is `usethis::use_data()`'s default, and 12 of 16 CRAN
packages surveyed use it for `sysdata.rda`. Two of the 16 use xz, which isn't
worth a third dependency: R takes 0.2 s for each.

### Library paths and renv

Library-path discovery keeps renv activation and diagnostic provenance in one
bounded R subprocess. For an explicit workspace containing
`renv/activate.R`, the probe records `.libPaths()` before and after the existing
activation, then emits a versioned hex-encoded frame. Rust accepts only the last
complete valid frame and verifies the activated project reported by renv
against the canonical workspace root. Source failure, malformed/truncated
output, missing paths, or a project mismatch fail closed to no renv evidence;
the ordinary active-path/fallback contract remains unchanged.

The pre-activation paths never enter `PackageLibrary.lib_paths`. They are
reduced immediately to conservative package evidence: a real package directory
with a readable regular `DESCRIPTION` whose `Package:` field agrees with its
valid directory name, plus its explicitly declared `NAMESPACE` exports. Names
present in the active paths, configured additional paths, or the base-priority
set are removed. The surviving `renv_outside_active_overlay` drives the
`package-outside-active-library` diagnostic and supplies positive-only export
evidence solely to the undefined-variable collectors after a true search-path
attachment. It must never feed ordinary export lookup, completion,
`package_exists()`, `system.file()`, watchers, enumeration, or freeze/build
commands. Library forks retain it, full rebuilds recompute it, and `clear_cache`
leaves it intact; adding an active library path prunes its names and exports
immediately. Outside-library filesystem changes intentionally require an
explicit package refresh. Diagnostic collection consults the overlay only when
the snapshot has exactly one workspace folder; multi-root routing activates the
first root globally, so attributing that evidence to any document in a
multi-root session would be ambiguous (especially for nested workspace roots).

`PackageLibrary` owns two in-memory side caches: `packages` for direct per-package metadata and `combined_entries` for aggregate availability/ownership snapshots. Both are atomic read-copy snapshots (`arc_swap::ArcSwap<HashMap<...>>`) with a small writer mutex per map to serialize copy-on-write publication. Synchronous cache readers load an immutable snapshot and do normal `HashMap` lookups, so an in-progress writer publication is never semantic absence and cannot produce transient diagnostics. Writers clone the current map, mutate the clone, and publish a new `Arc<HashMap<...>>`; keep those publication sections small and never hold a writer mutex across `.await`, R subprocess calls, disk/provider reads, or recursive package expansion. Multi-map operations such as invalidation publish the two maps sequentially rather than nesting writer gates. Because each publication copies the whole map, code that inserts many entries publishes them as one batch: a prefetch publishes the per-package map once per step of each dependency level (`insert_packages_under_lease`) and the combined map once (`publish_combined_entries`). Publishing once per package made a prefetch of n packages O(n²); 20,000 uninstalled packages took 14 to 25 seconds in `raven check`. Completion readers should clone only the relevant `Arc<PackageInfo>` / `Arc<CombinedEntry>` handles from snapshots before doing string iteration/dedupe.

Logical cache operations also hold one shared library-operation lease from their
first load through every direct and aggregate publication. Library replacement,
explicit refresh, and libpath Changed/Dropped events take the exclusive side to
fork a coherent unpublished successor and again at the final routing commit.
Every started logical mutation advances an operation epoch; a candidate derived
from an earlier epoch cannot retire the current cache. Retiring a library makes
late cache writers return a typed retry signal, and authoritative warm callers
reacquire the current `WorldState.package_library` with a bounded retry. Never
wait on a library lease while holding `WorldState`: the only finalization order
is old-library exclusive lease, then `WorldState` write.

`WorldState::try_commit_library_routing` is the production commit seam for LSP
library replacements and content successors. Its typed basis binds the exact
old `Arc`, operation epoch, install/content/routing identities, readiness,
package configuration and inputs, workspace folders, and (for watcher events)
the never-reused watcher owner. Detached work derives the complete future
`system.file()` projection against a prospective routing stamp; the commit
revalidates external file observations and atomically publishes the new
library, identities, readiness/overlay, index/open metadata, graph/pins, watcher
owner, and one analysis-transfer handle. Help-cache clearing, watcher restart,
user-visible cleared counts, and diagnostic finalization are winner-only
effects after that commit.

Replacement drivers run two foreground attempts and one retained two-attempt
lifecycle, so their maximum is four complete attempts, not an open-ended loop.
Configuration reconciliation escrows every preexisting handle and exact
candidate while a replacement is deferred; repeated exhaustion retains the
same ledger with capped cancellation-aware backoff. Only typed `Superseded`
work may acquire a transfer from the current routing before finalizing that
ledger. `refreshPackages` returns a JSON-RPC error on either supersession or
exhaustion so the extension cannot report an uncommitted refresh as
“refreshed 0”. Libpath Changed/Dropped instead refork the exact watcher event:
two foreground attempts are followed by an awaited owned retry with capped
backoff until commit, shutdown cancellation, or watcher-owner supersession.
Scheduling unrelated configuration work is additive and cannot cancel that
event.

### Availability vs. ownership: unified aggregate entries (#407)

`combined_entries[pkg]` is the aggregate cache built by `get_all_exports` / `collect_exports_recursive`. Each `CombinedEntry` stores two projections from the same traversal:
- `exports`: *availability* — "is this symbol visible through `pkg`?" This flat aggregate suppresses undefined-variable diagnostics.
- `owners`: *ownership* — "which package owns the help topic / NSE policy?" For `library(tidyverse)`, `exports` contains `mutate` under the `tidyverse` key while `owners` records `mutate -> dplyr`.

The entry is published and invalidated as one immutable snapshot so a reader cannot observe aggregate availability without matching ownership. As recursion visits each contributor it records `owners.entry(symbol).or_insert(contributing_pkg)`. **First contributor wins**, and because the aggregate root is visited before its `depends`/`attached` members, the root owns its own exports while a member owns only symbols the root does not export itself. A symbol the root genuinely re-exports in its own namespace is attributed to the root — an accepted limitation, since names alone cannot tell a re-export from an original export.

Lookups:
- `find_package_owner_for_symbol(symbol, loaded_packages)` consults the unified entry through the snapshot cache contract above. If a present aggregate entry says the symbol is available but lacks ownership, it fails closed instead of falling back to aggregate attribution. If no aggregate entry is warmed, it falls back only to direct per-package exports. Used by hover, the help panel, signature help, the parameter resolver, and the NSE callee resolver (`table_verb_policy` step 3.5, consulted by `resolve_call_arg_policy` before its standard-eval fallback and by the issue #433 dots-forwarding inference in `NseAnalysis::build`).
- `get_owned_exports_for_completions(loaded_packages)` mirrors `get_exports_for_completions` but attributes each symbol to its owner for completion detail / resolve `data.package`.
- `is_symbol_from_loaded_packages` reads `exports` only — availability stays a pure yes/no check.
- `declared_operator_form(pkg, op)` reads a package's `[[operator]]` entries under the same cached-only contract. The collector consults it, together with `declared_nse_policy` for infix `[[function]]` entries, only for `binary_operator` nodes whose operator is `:=` or a `%op%` special (`collect_declared_infix_usages` in `handlers.rs`). It resolves the providing package at the operator's call site. `infix_sites_from_snapshot` reads, from the undefined-variable collector's scope stream, whether a binding of `` `op` `` that isn't a package's and isn't the file's own top level (an enclosing function's, a sourced file's, a caller's) shadows it there, and which packages are attached there (`inherited_packages`, `loaded_packages`, `full_imports`): the same position-aware set the collector uses for package exports. `declared_infix_operator` then honors a top-level `` `op` <- pkg::`op` `` alias; any other top-level binding of `` `op` `` shadows every package and stops resolution. Otherwise it tries the packages attached at the call, the self package, and the export's owner, in that order. It skips operators Raven models itself (`raven_models_infix_operator`).
- `declared_nse_policy(pkg, name)` and `declared_bracket_nse_packages()` read the per-package `raven/nse.toml` declarations (`PackageInfo::nse_declarations`) from the `packages` ArcSwap snapshot. Both are synchronous and cached-only: they run inside the undefined-variable collector (`package_arg_policy` / `BracketNsePackages::assemble` in `handlers.rs`), which must never block on a package load, so an uncached declaring package simply contributes nothing until the normal load path warms it. `BracketNsePackages::assemble` runs once per `NseAnalysis::build` and merges the declared `[subset]` entries under Raven's built-in `data.table` entry (built-in wins on collision, and the built-in data.frame-family / `setDF` / `setattr` names are checked before any declared list). Each declared entry is marked bare-callable only when its package is in `in_play_packages`, named by a `pkg::` qualifier in the file (`collect_namespace_qualifiers`, a pre-scan run before the fact walk), or is the `self_nse_package`; the built-in `fread`/`setDT` names classify unconditionally.

All R subprocess calls must:
- validate user-controlled inputs (package names, paths)
- use timeouts to avoid hangs
- route through `RSubprocess::execute_r_code{,_with_timeout}` rather than spawning `R` directly, or through `RSubprocess::stream_r_code` when answers should be published while R is still running
- give R a null stdin (the helpers do), so R never reads the terminal or the LSP's JSON-RPC stream
- keep `-e` code short: R drops an `-e` argument longer than 9,998 bytes, counting each space, newline, and tab as three, and then reads stdin. `execute_r_code_with_timeout` rejects longer code. The batched package queries (`get_multiple_package_exports` / `get_multiple_package_datasets`) split long name lists into several calls.

Each `R` spawn is CPU-heavy — loading the base packages alone is 6–11s and pins a core. A global semaphore (`r_subprocess_semaphore` in `r_subprocess.rs`, sized to the available parallelism clamped to the range 2–8) caps how many R processes run at once, so a burst of callers (a 16-way test run, or many documents warming packages at once) cannot oversubscribe every core and starve the latency-sensitive 5s `formals()` queries past their timeout. For ordinary calls the permit is taken outside the per-call timeout, so queue-wait does not consume that child-execution budget. Package-routing calls additionally carry one outer wall deadline across semaphore queueing and child execution. `get_lib_paths()` may degrade ordinary R execution or semantic failures to fallback paths, but it must propagate a typed `OuterDeadlineExpired` unchanged; caching fallback paths after an expired routing authority would let stale work look successfully initialized. If you see ordinary R-gated tests time out only under heavy machine load, suspect spawn volume, not the child timeout value.

See `crates/raven/src/package_library.rs` and `crates/raven/src/r_subprocess.rs`.

### Function arguments are read ahead, never on request

The server handles one message at a time, so a request that waits for R holds up the next keystroke. Completion used to start one R process per function (150 to 240 ms, up to a second for ggplot2) while holding the `WorldState` read lock, and started it again for every keystroke when the lookup failed. `signature_cache.rs` replaces that:

- `SignatureCache::lookup` answers from memory: `Found`, `Pending`, or `Missing`. It never waits.
- One background worker runs at most one R process at a time. One run reads the arguments of every export of up to 40 packages and publishes each package as its output arrives. The default packages take about 0.35 CPU seconds and 150 MB, ggplot2 about 0.7. The result is kept as R's text (125 KB for the default packages) and parsed per lookup.
- `prefetch_current_package_library` and `prefetch_packages_for_open_documents` start the reading, after the package's exports are cached. A lookup for a package nobody asked for starts it too.
- `try_commit_library_routing` calls `SignatureCache::library_changed`, the only invalidation. It kills the running R process and reads the packages in use again. Failed lookups are remembered for 60 seconds, or until then.
- `Pending` completions are sent with `isIncomplete`, so the editor asks again at the next keystroke.
- Signature help waits at most `SIGNATURE_HELP_WAIT` (100 ms) for the help text. After that it shows the arguments without descriptions, and `HelpCache::fetch_in_background` finishes the lookup for the next request. Only one such lookup runs at a time, so abandoned ones can't delay a hover.

`package_symbol_owner` (`parameter_resolver.rs`) finds the package to ask. Scope pools the default packages under `package:base`, so `lm` has to be mapped back to stats, and an attached package that exports the same name masks it.

`budget_one_r_process_for_the_arguments_of_all_packages` counts R processes, and `typing_a_call_never_waits_for_r` checks that a slow R holds up neither the requests nor the state lock.

### One R process renders help text

`help/process.rs` keeps one R process for hover, signature help, and completion documentation. A topic takes 5 to 60 ms there, against 200 ms or more with an R process of its own. Its module doc holds the rules; the ones that cross files are:

- `HelpCache` owns it. `HelpCache::get_or_fetch` asks it first and falls back to `get_help`, the one-shot lookup, whenever it can't answer. After a crash only the fallback is used for 60 seconds.
- It is started by `HelpRuntime::command`, like the one-shot lookup, so trust, the working directory, and the startup files work the same. It is replaced when the R path, the trust, or a startup file (`.Rprofile`, `.Renviron`, `renv/activate.R`) changes, and stopped by `try_commit_library_routing` and when the workspace folders change.
- `WorldState::prestart_help` starts it before it is needed: when the package library is committed with a document open, or when the first document opens. It holds about 90 MB and stops after 10 idle minutes; then the next lookup starts it again.
- `shutdown` and the drop of `WorldState` close it. If the server is killed, R sees the end of its stdin and exits.
- HTML help (`help/html.rs`) still starts R for each topic.

## Package-export databases (CI / R-free resolution)

This subsystem lets Raven resolve package **export names** without an installed
package or a running R — the case that makes `raven check` usable in CI. It is an
**ordered fallback over three tiers**: Tier 1 (installed, authoritative — the
existing path above) → Tier 2 (a committed, repo-specific `.raven/packages.json`)
→ Tier 3 (a `names.db` sidecar). `names.db` is not bundled with the binary; installs download it with `raven packages update` for broad CRAN/Bioconductor coverage. R's base-priority packages are embedded in the binary (all 14; only the default-attached base-7 are always in scope). The user-facing contract lives in
[`docs/package-database.md`](package-database.md); this section is the internals.

**Critical invariant — names ≠ install status.** The databases feed *export
resolution* only (they suppress the undefined-variable storm when R is absent).
They **never** make a package count as installed. The missing-package diagnostic
is Tier-1-only and is suppressed by default in `raven check` (re-enabled with
`--report-uninstalled`). `package_exists()` is never wired to consult providers.
See `docs/diagnostics.md` and `crates/raven/src/handlers.rs`.

### The `package_db` module

A new top-level module (`crates/raven/src/package_db/`) — declared in
`crates/raven/src/lib.rs` only, while `main.rs` remains a thin shim — owns all
encoding/decoding. `package_library.rs` is not moved or rewritten; it only gains
the seam.

- **One serializable record:** `model::PackageRecord` is the on-disk projection
  of `PackageInfo` — `{ name, version, exports, depends, lazy_data }`, with all
  vectors kept **sorted and de-duplicated** so the Tier 2 JSON is deterministic
  and diff-friendly. `version` (the `DESCRIPTION` `Version`, `""` when unknown)
  rides in both encodings and drives the Tier 3 monotonic merge (see below);
  `PackageInfo` itself carries no version, so `from_info` defaults it to `""` and
  `into_info` drops it — the field is populated only by the capture paths
  (reference-R seed, `freeze`, r-universe ingest). `is_meta_package` /
  `attached_packages` are a pure function of the package name, so they are
  **re-derived on read** (via `PackageInfo::with_details`), never stored.
- **Two encodings, one reader each:**
  - **Tier 2 — `json_db.rs`** (`RepoDb`): deterministic, sorted, pretty JSON,
    committed as `.raven/packages.json`. Carries minimal provenance (Raven
    version, R version, generation epoch) and a `schema_version`
    (`REPO_DB_SCHEMA_VERSION`).
  - **Tier 3 — `binary_db.rs`** (`ShippedDb`): a compact, lazily-decoded
    container, read whole into owned memory at open (at most
    `MAX_NAMES_DB_BYTES`, 256 MiB). Layout: `MAGIC(8) | version(u32) | header_len(u32)
    | header(postcard) | payload`. The header (provenance + a `blake3` hex of the
    payload region + an index of `{name, offset, len}`) is decoded **once at
    open**; per-package `PackageRecord`s in the payload are postcard-decoded
    **lazily** on lookup. Versioned by `FORMAT_VERSION`. Dependencies: `postcard`
    (added in Milestone 1); `blake3` was already a dep. It used to be
    memory-mapped; that was dropped because a `names.db` Raven didn't write
    (`RAVEN_NAMES_DB`, a project's own tooling) can be truncated in place, and a
    truncated mapping crashes the process on the next page read. `open` hashes
    every payload byte anyway, so the mapping saved little.
- **Typed reader errors, explained not dropped (decision #9):** each reader
  returns `Absent` (normal, silent) vs `UnsupportedSchema { found, supported }` /
  `UnsupportedFormat` vs `Corrupt`. A present-but-unusable file (e.g. a
  `.raven/packages.json` written by a newer Raven) is **explained and the surface
  continues**: `raven check` prints a specific note (on stdout with the
  diagnostics for `text` output, on stderr for `json`/`sarif` — it rides the
  shared footer; see `footer_stream` in `cli/check.rs`), the language server
  raises `window/showMessage`, then resolution degrades to the next tier. A
  missing or unreadable database never hard-fails the LSP or the build.
- **The used set comes from syntax trees, not the index:** `raven packages
  fetch` and `freeze --used` list the packages a project names with
  `scan_workspace_referenced_packages` (`cli/packages.rs`). It parses files in
  parallel through `state::map_workspace_trees`, which walks the same files as
  the workspace scan but builds no metadata, scope artifacts, or graph. A bare
  `p_load()` is the exception: it counts only where `pacman` is attached,
  perhaps by another file, so one anywhere in the workspace makes the command
  build the full index as well. A new loader form that depends on another file
  must set `LibraryCall::requires_attached`, or this pass will count it
  everywhere. Skipping the index cut the local work before `fetch`'s first
  request from 76 s and 4.1 GB to 7 s and 77 MB on a 15,000-file workspace;
  `budget_fetch_package_names_builds_no_index` counts index builds.
- **Tier 3 locator order:** environment overrides still win, then the user-data
  sidecar installed by `raven packages update`, then an exe-relative sidecar
  (e.g. one placed next to the binary by hand). Installs normally have only the
  user-data candidate, since `names.db` is not bundled with the binary.
- **`fetch` on a bad network:** each r-universe host is a `RuniverseHost`
  (`cli/packages/runiverse_host.rs`) shared by all of a fetch's requests. It
  owns the stall limit, the retries, and the decision to give up on a host; the
  module doc has the rules and the time bounds. A host that has answered is
  dropped only when two full sets of parallel requests fail in a row, and only
  for that round of dependencies: a few packages it can't serve can fill every
  worker, or be all that is left at the end of a round, while the host is fine
  for the rest. HTTP errors are read from the status that `--write-out`
  prints, never from curl's exit code, which differs between versions. Any new
  curl option must exist in the oldest curl Raven may meet, since each
  distribution ships its own and Raven doesn't check the version.

### The `PackageMetadataProvider` seam

Tier 1 stays a bespoke first step inside `get_package` — its subprocess/INDEX
logic is intertwined with `lib_paths` and the caches, and wrapping it would risk
regressing the authoritative path. The new tiers are pure pre-built reads, so the
seam is a small **synchronous** trait:

```rust
pub trait PackageMetadataProvider: Send + Sync {
    fn lookup(&self, name: &str) -> Option<PackageInfo>;
}
```

`PackageLibrary` gains an ordered `providers: Vec<Arc<dyn PackageMetadataProvider>>`
(Tier 2 repo DB at index 0, Tier 3 shipped DB next), empty by default. The **one**
hook is in `get_package`: when `find_package_directory` misses (Tier 1 has no
directory), it consults the providers in order; the first hit is cached like any
other `PackageInfo`. A package no provider knows is left **uncached**, so
`package_exists()` still reports it missing.

`prefetch_packages` is **unchanged** (decision #12): its Step 3 already funnels
every loaded package — and transitive `Depends` and meta-package
`attached_packages` — through `get_all_exports → collect_exports_recursive →
get_package`, which carries the hook. So `library(tidyverse)` and `Depends`
chains resolve in CI for free.

**Construction split (decision #6):** `freeze` (and the Tier 3 reference-R seed)
must capture a *provider-less* library so a "frozen Tier 1" file can't be
contaminated by Tier 2/3 guesses. Construction is split into
`build_library_inner` (no providers) feeding both
`build_package_library_tier1_only` (capture) and `build_package_library`
(runtime: inner + provider wiring). Existing 4-arg callers of
`build_package_library` are unchanged.

Runtime Tier 2/3 opening is globally coalesced by the exact repo/shipped-input
key. Each physical generation runs on one dedicated standard thread, independent
of any caller's Tokio runtime, under a process-wide cap of four. `Share`
callers—startup, didOpen/on-demand initialization, and ordinary builders—follow
the newest same-key watch generation and reuse its immutable `Arc` providers,
even while the physical cap is full. Explicit replacement authorities
(`refreshPackages`, configuration rebuilds, and libpath watcher rebuilds) use
`FreshAfterActive`: after FIFO capacity admission they replace the generation
that was active when they arrived, and every later `Share` caller follows the
successor. Old waiters retain the old terminal result; the two physical
same-key generations may temporarily consume two permits.

Registry installation and standard-thread spawn occur in one synchronous
critical section with no await. The thread-owned completion guard catches
unwind, publishes exactly one terminal watch state, compare-removes only its
exact `(key, generation)`, and drops the capacity permit last. Spawn failure
performs the same terminal publication/cleanup and returns a typed error. A
caller deadline or complete runtime shutdown can discard a receiver, but cannot
cancel the physical generation, release its permit early, or let an old
completion erase a newer generation.

Each Tier 2 or Tier 3 file is parsed from an already-open handle. The loader
captures that handle's stable identity (platform file ID plus size/timestamps),
then compares both the handle and the path after parsing. An atomic replacement
or in-place mutation retries once under the original load deadline; a second
identity mismatch returns typed `ConcurrentModification` instead of publishing
stale or mixed metadata. Tier 3 reads the same verified handle—it never stats one
path and reads a separately reopened file. Both opens go through
`bounded_read::open_regular_file` (see [Reading files a repository
ships](#reading-files-a-repository-ships)), so a `.raven/packages.json` that is a
FIFO or a device symlink is an error, not a hang; Tier 2 reads at most
`MAX_UNTRUSTED_FILE_BYTES` (64 MiB), and `fetch` / `freeze` refuse to write a
document larger than that.

### Performance discipline (§12)

The LSP hot path (diagnostic collection) reads the in-memory package caches from
already-published snapshots and must not take a disk/page-fault stall. So:

- the Tier 3 file is **read whole at open** and its index preloaded;
  per-package payloads decode lazily from those bytes on first lookup;
- the `blake3` payload checksum is verified **at open on the dedicated provider
  thread** (decision #13) — ~10–20 ms once during library init, off the async
  runtime — catching truncation/corruption/tampering;
- provider results feed the existing per-package cache, so steady-state lookups
  stay in-memory and make no provider call.

### Tier 3 build pipeline

The shipped `names.db` is built **append-only** from an authoritative reference-R
capture of the build machine's **entire installed library**
(`enumerate_installed_packages` across all lib paths, via the Tier 1 path:
`NAMESPACE` + subprocess `exportPattern` expansion + `data/` datasets) **∪** CRAN
+ Bioc r-universe (`cran.r-universe.dev` and `bioc.r-universe.dev` per-package
`_exports`/`_dependencies`/`_datasets`). Each rebuild **seeds from the previous
database by default** (append-only; `--fresh` rebuilds from scratch) and **never
drops** a package. **The merge is version-driven and monotonic (decision #16):**
for each package it keeps the record with the **highest version across all three
sources** (prior DB, reference-R, r-universe), so a package is never moved to an
older export set — a newer CRAN/Bioc release beats an older reference-R install, a
newer local/dev build beats an older CRAN release, and a still-newer prior capture
is retained. Equal versions tiebreak reference-R → r-universe → prior. The
comparison reads a `version` field on `PackageRecord` (captured from `DESCRIPTION`
`Version` by the reference-R seed and `freeze`, or the r-universe JSON `Version`);
the field rides in both encodings, so Tier 2 `.raven/packages.json` shows version
changes in `git diff` too. The full
installed library is the point — hard-to-install / GitHub-only / internal
packages enter the floor only this way, and append-only keeps them. The
maintainer **bootstraps** the floor once from a richly-provisioned machine; teams
can build a private `names.db` from their own library for richer in-house
coverage.

- **Entry point:** `raven packages build-shipped-db` (maintainer/CI-only — the
  shipped binary itself is **network-free**; `scripts/build-names-db.sh` uses
  `curl` to download the r-universe metadata that the command then transforms).
  **Fetch is one bulk `/api/dbdump` per universe — 2 requests, not ~24k
  per-package (issue #371).** The per-package crawl ran 1h+ and needed a 5% skip
  tolerance; the BSON dump is the full-coverage single artifact (crates.io
  `db-dump` analogue) and runs in seconds. `cran.r-universe.dev`'s
  array/stream `/api/packages` endpoint is **not** usable — on that meta-universe
  it silently returns only the ~13% directly-hosted subset, so the dump is the
  only complete bulk source. `--runiverse-cran`/`--runiverse-bioc` accept either
  a `.bson` dump file (parsed by `parse_runiverse_dbdump`) or a directory of
  per-package JSON (the legacy fixture layout); `ingest_runiverse_path`
  dispatches on file-vs-dir. The script's `/api/ls`-count sanity gate aborts on a
  truncated dump. Code: `cli/packages.rs`, `package_db/{merge,runiverse}.rs`.
- **Embedded base packages (ADR 1):** all 14 of R's base-priority packages
  (`installed.packages(priority="base")`) are compiled into the binary as a
  `// @generated` per-package table in
  `embedded_base.rs` / `embedded_base_generated.rs`. Regenerate with
  `raven packages build-embedded-base --reference-lib <DIR>`. `initialize()`
  loads every package into the per-package cache (datasets → `lazy_data`) so
  `library(grid)` etc. resolve offline, but only the 7 default-attached packages
  (`get_fallback_base_packages()`: `base`, `methods`, `utils`, `grDevices`,
  `graphics`, `stats`, `datasets`) seed `base_exports` and `base_packages`.
  The LSP clears the package cache before warming open files. Keep the
  original `base` record and the default package owners with that seed across
  cache clears. Box module diagnostics need both to distinguish base R from
  names such as `stats::quantile`. `names.db` excludes all base-priority packages
  post-merge (the `build-shipped-db` filter strips everything embedded, via
  `embedded_base_packages()`). A real R install
  still wins.
- **Delivery (decision #14):** one sidecar — `names.db` + checksums — lives on a
  **GitHub Release** (moving `names-db` tag) — durable across runs, unlike a
  per-run CI artifact. `raven packages update` is the explicit network boundary for
  source/Cargo installs and should be part of CI image setup/cache warmup, not
  normal LSP startup, completion, hover, package lookup, or `raven check`. A
  `workflow_dispatch` + scheduled job
  (`.github/workflows/build-names-db.yml`; weekly schedule `0 6 * * 1`) downloads
  the current asset (the seed), rebuilds via the shared
  `scripts/build-names-db.sh`, and re-uploads. `raven packages update` refuses
  a `names.db` whose SHA-256 doesn't match the `checksums.sha256` beside it, so
  the publish steps keep each Release's pair from one build: one run at a time
  (a `concurrency` group), a re-download check after each upload, and, for a
  dated snapshot an earlier run left half-published, a checksum derived from
  the `names.db` already there (assets on a dated Release are never replaced). `release-build.yml` does not
  bundle `names.db`: release archives ship only the `raven` binary, and the VSIX
  omits it too (VS Code users resolve their locally installed packages via Tier 1).
  A Git LFS seed is committed at
  `crates/raven/data/names-db-seed.db` for bootstrap/disaster-recovery only (not a
  build input). Located via the Tier 3 candidate locator — `RAVEN_NAMES_DB`
  override, then user data, then exe-relative. **Not** `include_bytes!` (avoids
  binary bloat), **not** committed to git (except tiny back-compat fixtures).
- The scheduled `build-names-db.yml` workflow stays on the default branch so GitHub Actions can run its cron, but its `actions/checkout` step is pinned to the protected `names-db-builder` branch. That branch is the production source line for the DB builder; merge only reviewed, release-compatible DB-builder changes into it.
- `release-build.yml` does **not** bundle `names.db`; release archives contain only the `raven` binary (plus `LICENSE`), and users obtain the sidecar with `raven packages update`. Before fanning out the platform builds, a `names-db-compat` job runs `raven packages validate-shipped-db` against the current `names-db` Release asset — a compatibility gate confirming the Raven being released can open and validate the database users will download — without bundling it.
- **Replacing the file:** writers (`raven packages install`, `build-shipped-db`
  via `write_shipped_db`) publish by **atomic rename** — write a temporary file
  in the destination directory, then rename it over the old one — and never
  truncate or rewrite `names.db` in place. Readers hold their own copy of the
  bytes, so a running server keeps its database until it reopens.
- **Skipping an unchanged download:** `raven packages update` fetches
  `checksums.sha256` first and stops when the installed `names.db` already has
  that digest (`installed_if_current` in `cli/packages.rs`). It opens the file
  once and hashes the bytes that open read, so a file replaced meanwhile can't
  pair one version's digest with another's provenance. Anything `open` rejects
  (missing, truncated, another format version) counts as a mismatch and takes
  the full download and its checks. A repeat run costs one 75-byte request
  instead of 11.4 MB.
- **Growth bound:** append-only means the file grows monotonically, but slowly —
  at CRAN's ~2k-packages/year rate, ~1.7 MB/year, so a ~20–25 MB database stays
  under ~40 MB a decade out. Names-only storage keeps the bound comfortable; no
  pruning is planned.

### Dependency on #350 (package-dataset resolution)

`PackageRecord` captures `lazy_data`. [raven#350](https://github.com/jbearak/raven/issues/350)
(landed) wired dataset resolution into `collect_exports_recursive`, so a Tier 2/3
record's `lazy_data` is folded into the resolvable set automatically — *non-base*
package datasets resolve in CI with no extra work in this subsystem. (Base
datasets come via the embedded base table, above.)

### Testing approach

- **Runtime tempdir fixtures** for round-trip tests (write → open → lookup) of
  both encodings, plus bad-magic / version-skew / payload-tamper rejection.
- **Committed back-compat fixtures** (decision #15): tiny `names.db` +
  `.raven/packages.json` under `crates/raven/tests/fixtures/package_db/` guard
  format back-compat ("old fixtures still load").
- **No-R consumer integration test** (`tests/package_db_consumer.rs`): empty
  libpaths, `library(dplyr); mutate(...)` yields no undefined-variable;
  `library(dpylr)` behaves per the names-vs-install-status split.
- **Build-side differential** (deferred to the `build-names-db` job, where R + a
  sample corpus are available): diff `names.db` against `getNamespaceExports()`.
- **Generation round-trip** (on a machine with R): generate `.raven/packages.json`,
  read it back, assert parity with the live Tier 1 result.

## Other subsystems

Brief orientation for modules outside the cross-file and package-library subsystems.

### Native R console (`raven console`)

`crates/raven/src/console/` is a terminal front end for R. The VS Code extension opens it when the user chooses it, when `auto` doesn't find arf, and for the debugger, which works in no other console. Behavior and invariants are documented on the code: the module doc in `console/mod.rs` covers the thread model and input state machine, and the header of `console/shim.c` covers the longjmp boundary. In brief:

- **Embedding.** `discovery.rs` finds R (`--r-home`, then `R_HOME`, then `R RHOME`). It replays the launcher's environment (`bin/R` resource-dir assignments plus `etc/ldpaths`) in `sh` and re-execs once, so the dynamic loader sees R's library path from process start. `libr.rs` then `dlopen`s `libR` with `RTLD_GLOBAL` and resolves every symbol up front. Any failure before R starts falls back to `exec`ing that installation's `bin/R` with the R arguments.
- **Main thread.** R owns the main thread. `main.rs` dispatches `console` before building the tokio runtime used by every other subcommand.
- **The C shim.** All R work the console starts itself (helper calls, `R_ParseVector` probes, event pumping) runs in C under `R_ToplevelExec` (`shim.c`, built by `crates/raven/build.rs`), so R errors and interrupts never `longjmp` over Rust frames. The R-side helpers live in `console/helpers.R`, evaluated into an environment that is attached nowhere.
- **Completion** (`env$complete` in `helpers.R`) runs R's own completer. Inside a call that completer looks up every method of the function, and `utils::find()` lists every attached package for each one, so `print(` took over a second. The helper runs copies of the six `utils` functions involved, with a `find()` that asks each package for the name instead. It keeps the argument names it looked up until R code may have run (`R_RAN` in `mod.rs`): a new prompt, an event handler, or a debugger request. The names are not kept between keys on Windows, where R doesn't say whether its event loop ran anything. If this R's functions don't fit together as expected, R's completer runs unchanged; `argument_completion_matches_r` in `console_pty.rs` fails on such a version, and compares the answers with R's.
- **Output** (`output.rs`) never calls R. It keeps stdout and stderr in order through one buffer, flushed by a background thread every 8 ms and before each prompt, and styles stderr by recognizing R's localized condition headers. A forked child (`mclapply` workers) inherits none of the threads, so it bypasses the buffer and writes straight to the terminal.
- **Editor sends** arrive over `--ipc` (`ipc.rs`, NDJSON). The socket thread only enqueues; the R thread feeds requests through `ReadConsole`. The client half is `editors/vscode/src/send-to-r/console-ipc.ts`.
- **History.** Up, Down and `Ctrl+R` search reedline's plain `FileBackedHistory`. The suggestion as you type comes from a second one beside it (`PATH.folders`), whose rows are each entry behind a hash of the working directory it was submitted in, written by the same `History::save` call (`folder_history.rs`; its module doc has the rules).
- **A closed terminal** (`sys.rs`; its module doc has the rules). A sleeping thread waits for the hang-up, because crossterm 0.29 retries a read at end of file for ever (#917). It sends SIGHUP only if the terminal does not control the console: otherwise the kernel and the shell have already decided, and a disowned calculation must be left to finish. reedline 0.54 checks for a hang-up before it reads, but still spins if one arrives during crossterm's own read, so upgrading does not replace this thread.

- **Windows.** R is embedded through `structRstart` instead of `Rf_initialize_R` and the `ptr_R_*` globals (`libr.rs` `Rstart`, `mod.rs` `init_r`; R 4.2+, `RSTART_VERSION` 1), following R's `src/gnuwin32/front-ends/rtest.c`. Interrupts set R's exported `UserBreak`, from the console's Ctrl-C handler and from other threads (`sys.rs`); R's event loop is `R_ProcessEvents`. `--ipc`/`--dap` are named pipes with an owner-only DACL, using overlapped I/O so one thread can read while another writes (`local_socket.rs`); the extension derives the same pipe name (`editors/vscode/src/send-to-r/console-endpoint.ts`). `raven.exe` embeds a manifest (`crates/raven/raven.exe.manifest`, linked by `build.rs`) that makes UTF-8 the active code page, which is what makes UTF-8 R's native encoding, as in Rterm.

**Testing.** Unit tests sit next to each module. `crates/raven/tests/console_pty.rs` drives the real binary through a pseudo-terminal: editing, interrupts, nested prompts, sockets, events, and fallback. Each test skips itself when no R with a shared `libR` is installed; the `Cargo Tests` CI job installs `r-base-core`, so they run there. On Windows, `crates/raven/tests/console_windows.rs` drives the binary through ConPTY (typed input and UTF-8, Ctrl-C, the IPC pipe, a debugger stop); the `Windows Console` CI job installs R and runs it with clippy for the Windows target. To see what a user sees, run the console inside tmux and use `tmux capture-pane -p` (add `-e` to keep escapes). reedline paints to stderr, so don't redirect stderr while watching the screen.

### Choosing the R console (VS Code)

Where editor sends go is decided in `editors/vscode/src/send-to-r/` (design and review history: `docs/superpowers/specs/2026-10-31-r-console-picker-design.md`). The default, `ask`, shows a menu on the first send. The menu's order is `CONSOLE_ORDER`: arf, because it is a project devoted to the R console; then vscode-R, because a user who installed it has a working R terminal with its own viewers; then Raven's console, for machines without arf and for the debugger. `auto` doesn't ask, and is arf if it is installed, else Raven's console. In Positron, both mean Positron's console. The rules live in doc comments on the code:

- `console-choice.ts` (no `vscode` import; tested by `tests/bun/console-choice.test.ts`): the recommended order (`CONSOLE_ORDER`) and what `auto` launches (`auto_program_for`, which says why it is never vscode-R); the session choice beats `raven.rTerminal.program`, and a setting change keeps the choice only if it equals the new Global or effective value, so the picker's own "All sessions" write never clears it, whenever its change event arrives.
- `r-terminal-manager.ts`: tracks each managed terminal's program. While any is open, sends go to the one the user was last in or opened last; the choice and the setting only pick the console to open when there is none. That is how code reaches the debugger's console on a machine with arf. Two exceptions are in the module doc: right after a choice, and vscode-R. Each program has its own terminal profile (`raven.rTerminal.<program>`), declared in `package.json`; VS Code can't show a declared profile conditionally, so a missing arf is reported when its profile is opened (`installed_program`). One picker is open at a time, and callers that arrive while it's open wait for it and then re-resolve. Profile-dropdown terminals are matched to their launch by a `RAVEN_TERMINAL_ID` env var (`pending-profiles.ts`), never by name.
- `console-send.ts`: sends run one at a time in invocation order; vscode-R 3.2 and later gets code through its `r.runSelection` with a code argument, which unlike `r.runCommand` reports whether anything was sent; older releases get it through `r.runCommand` (`run_in_vscode_r`).
- `positron-console.ts`: in Positron, `ask` and `auto` mean Positron's own R console, reached through the global `acquirePositronApi().runtime.executeCode`. A send doesn't wait for that promise, which settles only when R has finished. The module doc says how Positron picks the session. The API reports no code location that Ark could bind breakpoints to, so none is sent. Positron's own key bindings rank below any extension's, which is why `auto` leaves Raven's off there (`r-console-activation.ts`: `raven.rCommandsEnabled` gates the commands, `raven.rConsoleEnabled` what Positron doubles). Tested by `tests/bun/positron-console.test.ts` with a fake API.
- `console-picker.ts`: the quick pick, and once-per-session detection of arf, which `auto` uses too; opening arf's profile after it was missed searches again. Loading the extension never starts it. The menu lists nothing until it is done, because arf goes first: VS Code identifies rows by position, so adding arf to a list already on screen could turn an Enter on the first row into arf. A detected program is launched by the path the login shell found it at, because VS Code's own PATH can be older than the shell's (arf installed since VS Code started).

The VS Code test run pins `raven.rTerminal.program` to `raven` in its user settings (`.vscode-test.mjs`), so suites that send code don't stop at the picker; `src/test/send-to-r/console-picker.test.ts` covers `ask`, and `tests/bun/send-to-r-console-regressions.test.ts` covers the menu itself and `auto`.

### R debugger (`raven console --dap`)

The debugger runs inside the console (design and review history: `docs/superpowers/specs/2026-10-29-r-debugger-design.md`; prior art: `2026-10-29-debugger-prior-art.md`). The module doc of `console/dap/mod.rs` covers threads, stops and breakpoints; `console/debug.c` covers the native routines; `console/dap/debug.R` covers the R side. In brief:

- **Transport.** `--dap PATH` is a local socket speaking DAP (`dap/server.rs`; a named pipe on Windows, see below). The extension connects with `DebugAdapterNamedPipeServer` (`editors/vscode/src/debugger/index.ts`). The IPC socket gains `subscribe` (the console pushes `stopped`/`running`, and `error` when an error from a file reaches the prompt without a stop, for the editor's error marker) and `breakpoints` (the extension mirrors VS Code's breakpoints while no session exists). `stopped` is pushed when R stops and again if the session showing the stop loses its connection without ending or resuming it (`on_close`); `running` is pushed when a resume consumes the stop (`leave_stop`) and when R is back at the top-level prompt. One console listens on a socket path at a time (`local_socket.rs`, `lock_endpoint`). On Unix the socket file exists from the console's `bind()` and accepts from its `listen()`, a moment later, so the extension's first control connection (`ConsoleLink.open_control`) retries a refused connect every 20 ms within the same 10 s budget as its wait for the file, and logs a warning to the extension host log if it gives up (#912). The DAP connection is VS Code's and is not retried.
- **Threads.** The DAP reader thread answers what needs no R; R work is queued and run at the console's service points (the editor's idle callback, the poll loop in nested reads, and every REPL prompt before the console feeds it more input, so a breakpoint acknowledged while R ran binds before a queued request or the next line runs). Resume commands go through the editor's break flag. No lock is held across an R call.
- **Breakpoints are injected, not traced.** Code sent with a `location` is split into top-level expressions with R's parser and each is fed as `{ #line … }` with probe statements before breakpoint lines (`dap/annotate.rs`, which also decides where injection is safe). `source()` is hooked while breakpoints exist, and pkgload/shiny call Ark's `.ark_annotate_source`, bound into base by writing the symbol's value cell. Probes carry the marker srcfile `<raven-probe>`; the console steps through marker stops with hidden `n` input and captures the stack at real stops with hidden input evaluated in the browsed frame.
- **A probe runs at every pass.** Its hook (`hook` in `debug.R`) decides in R whether to stop, so a breakpoint in a loop pays for whatever it does millions of times. What a breakpoint's text comes to (the parsed condition, the hit count's test) is kept per breakpoint and compared with the text the console holds now, which is how an edit counts at the next pass. About 6 µs with a hit count and 9 µs with a condition.
- **Never run user code by default.** Variable previews and hover use `typeof`/`oldClass`/`attr`/`.subset2` and the natives in `debug.c`; nothing on the default path dispatches.
- **Work at every prompt.** `env$at_prompt` in `debug.R` runs at each top-level prompt, `+` included, so an expression sent from the editor pays for it about four times. Keep it independent of the number of attached packages. Its check for masked base functions asks the native `dbg_finds_base` first, which walks the search path without running R code; only names that walk can't settle are looked up in R. `prompt_work_does_not_grow_with_attached_packages` in `console_debugger.rs` counts the R lookups.

**Testing.** `crates/raven/tests/console_debugger.rs` drives the real binary through a PTY and speaks DAP to it (breakpoints, stepping, conditions, logpoints, exceptions, pause, function breakpoints, `source()`, virtual sources). Like `console_pty.rs`, it skips when R isn't installed. `annotate.rs` has unit tests for anchoring and the injection-safety rules.

### Stan parsing and generated builtin catalog

Stan documents have their own tree-sitter parse path, pinned by git revision in
`crates/raven/Cargo.toml`. `Document` retains one Stan tree per text revision;
diagnostics reuse that tree. The syntax collector walks only outer `ERROR`
nodes and standalone `MISSING` nodes in source order. The semantic collector in
`stan_diagnostics.rs` uses the same tree at the shared diagnostics-snapshot
dispatch seam. Stan documents deliberately contribute empty R
metadata, scope artifacts, and package sets, and R-only async filesystem
diagnostics never run for them. Keep those boundaries explicit when adding a
new document lifecycle or disk fallback path.

The native Stan/JAGS syntax collector builds exactly one language-specific
`foreign_syntax::DelimiterIndex` from the same geometry-preserving source used
for diagnostics. The scan is bounded to 4 MiB, 65,536 delimiter events, and
65,536 lexical spans, with cancellation checks at least every 4 KiB and after
scanning. Ambiguous spans have a separate source-ordered index so recovery-window
reliability checks remain logarithmic rather than rescanning all ordinary spans.
Stan strings, comments, and complete recognized `#include` lines are opaque;
unknown hash syntax and unfinished includes or other opaque constructs make
intersecting recovery ambiguous. JAGS `%...%` operators are atomic (including
`%#%`), comments are
trivia, and quote-bearing spans are deliberately ambiguous rather than treated
as invented JAGS strings. Reaching any bound makes later windows unreliable;
it must never produce a partial specific explanation.

Each outer `ERROR` owns its nested `ERROR` and `MISSING` recovery, so one grammar
recovery unit emits at most one finding. Delimiter classification uses the
highest bounded ancestor whose parent is `program`: smaller windows can miss a
closer borrowed by recovery, while a whole-document window lets independent
blocks interfere. For a parser `MISSING` closer, the collector requires the
parser-confirmed opener to be the lexical stack top, virtually inserts the
closer, and scans the remainder of that recovery unit. A structural mismatch is
specific only when a lexical scan finds exactly the same opener kind and closer
byte range as its sole mismatch and becomes fully balanced when that wrong
closer virtually replaces the expected one. A second mismatch, stray closer,
remaining opener, opaque span, or structural/lexical disagreement keeps the
owner generic. Pure lexical unclosed/stray fallback additionally requires the
same exact imbalance document-wide so a parser-borrowed closer cannot turn a
balanced document into a false explanation.

Delimiter classification runs before program-structure classification. The
latter accepts only direct, uniquely complete program recovery and validates
fragments with bounded in-process Tree-sitter reparsing: at most 256 KiB per
candidate and 4 MiB cumulatively per collection. Each attempted Stan block
wrapper spends the fragment bytes independently, so trying all canonical block
contexts cannot multiply the effective cumulative parser budget. Preliminary
child and sibling walks stream without proportional allocations, check
cancellation, and fail closed after 65,536 visited nodes. Stan tries the shared
canonical `stan::PROGRAM_BLOCKS` wrappers but never guesses a destination block.
JAGS checks complete model content, missing/duplicate/out-of-order sections, and
empty models with the in-tree clean-room parser and a legal synthetic sentinel;
it never invokes JAGS, R, a network service, or another runtime oracle.

Before delimiter classification, finite retention may skip work only when the
earliest possible recovery anchor (the top-level recovery window start) is later
than the last retained finding. After a non-specific delimiter result rules out
an earlier opener anchor, the collector may use the actual `ERROR` start to skip
program-structure and generic-range work that cannot displace the saturated
retained window. Equal starts remain eligible because range ends and messages
also participate in ordering. Traversal and cancellation checks continue after
retention saturates, preserving the rule that every finite result is the sorted,
exactly deduplicated prefix of unlimited output. After a Tree-sitter runtime or
Stan/JAGS grammar update, re-audit the exact recovery fingerprints in
`crates/tree-sitter-stan/test/corpus/error.txt` and
`crates/tree-sitter-jags/tests/quality_gates.rs` before changing policy.

Before Stan diagnostic parsing, `stan::mask_raven_directives` replaces
canonically recognized full-line Raven directives, plus the comment suffix of
a recognized trailing same-line ignore, with spaces while preserving every
byte offset, line ending, code prefix, and leading UTF-8 BOM. It reuses the
directive parser's recognition rules; Stan `#include` and unknown hash lines
remain visible to the grammar. Diagnostic masking and the local directive
metadata used by Stan semantic diagnostics must first use
`stan::directive_eligibility_view`, a geometry-preserving, full-document lexical
scan that blanks only hash bytes inside double-quoted strings, `//` comments,
and `/* ... */` comments. String and block-comment state persists across lines;
line-comment state resets at each LF. Within this diagnostic path, never run
canonical directive regexes on raw Stan lines, because marker-shaped prose
inside a multiline comment could otherwise become active diagnostic metadata
or suppression.
The only grammar compatibility check is a zero-width required file child on
`preproc_include`, which matches stanc's rejection of bare `#include`.

The fragment-aware semantic pass is eligible only when `program` has a direct
recognized block. It never discovers blocks below recovery nodes, never
descends into `ERROR`/`MISSING` for semantic roles, and propagates a
declaration-incomplete taint only through scopes that recovery may have made
uncertain. Top-level data, transformed-data, parameter, and
transformed-parameter taint flows to later blocks; model/generated-quantities
and lexical taint do not escape their scopes. Any `preproc_include` anywhere
fails the whole semantic pass closed because preprocessing is explicitly out of
scope, including includes after blocks or inside nested scopes. Shared
declaration type dimensions/constraints precede every name, while declarators
bind left-to-right and the current local is visible in its initializer, matching
the pinned stanc oracle. `profile_statement` owns a lexical frame even though
the grammar exposes its statement list directly. A direct recovery node in the
functions block contributes one or more exact, narrowly inferred likely
callable-name candidates; it never suppresses unrelated variable names.
Concrete/MISSING identifier validation prevents zero-width recovery
diagnostics. The fixed
`MAX_STAN_SEMANTIC_DIAGNOSTICS = 500` ordered retention set is
independent of the configurable syntax cap and remains bounded during
traversal; traversal does not stop at saturation so cancellation remains
responsive. Tests exercise traversal beyond saturation and 256 nested lexical
frames.

Stan snapshots parse local directive metadata solely for `# raven: var` /
`# raven: func` and suppression filtering. This does not populate R artifacts,
metadata indexes, source edges, packages, or cross-file scope. Combined Stan
syntax and semantic findings are stable-sorted by source range and exact-
deduplicated only after both independent collectors finish.

The fixture corpus under `crates/raven/tests/fixtures/stan/` separates compiler-
valid models, syntax-valid semantic/type failures, syntax-invalid models,
Raven-extension cases, include cases, and a deterministic generated matrix.
`editors/vscode/scripts/check-stan-diagnostics-fixtures.mjs` uses the exact-
pinned stanc3 package as a development-time oracle; it is not part of Raven's
runtime. CI runs the oracle after `npm ci`. Rust integration tests assert that
Raven stays silent for compiler-valid groups, distinguishes clear undeclared
variables in the semantic/type-invalid group, and reports bounded, stable,
UTF-16-valid syntax findings for every syntax-invalid case.

The separate external-model holdout is controlled by
`scripts/diagnostic-corpora.py` and documented in
`docs/diagnostic-corpora.md`. Its committed `check` is offline; full validation
materializes checksum-pinned official upstream models under
`target/diagnostic-corpora/`, runs the Stan oracle with `--check-external`, and
runs the ignored `external_model_diagnostics` Rust integration target. The
holdout is post-hoc and must not become a syntax authority. In particular, the
JAGS leg is fetch-only: it does not inspect JAGS implementation, parser sources,
or manual prose, and its official models were not manually inspected or used to
derive the clean-room grammar. Integration CI always keeps
the stable offline check present, expands to full validation on conservative
relevant paths and `main`, and release builds require full validation before any
platform build.

Stan and JAGS diagnostic enablement is enforced at the shared diagnostics-
snapshot dispatch seam before either collector runs. The per-language switches
do not affect document identity, parsing, target discovery, completion, hover,
or navigation; a disabled diagnostic branch returns a successful empty result so
live reconfiguration can clear stale publications. Both languages then dispatch
through the same native-syntax collector limit from the diagnostics snapshot.
`maxSyntaxDiagnosticsPerFile = 0` maps to unlimited;
every finite value retains at most that many unique candidates in an ordered
vector while the traversal continues to check cancellation. The observable
result removes exact duplicates before applying stable source-order truncation.
Do not move this limit onto the combined diagnostics vector: it intentionally excludes R
syntax, semantic, lint, package, and cross-file findings. The manual release
evidence harness reuses an already-parsed 100 KB tree to isolate collection and
reports serialized LSP payload bytes:

```sh
cargo test --release -p raven --lib benchmark_foreign_syntax_diagnostic_caps -- --ignored --nocapture
```

Stan completion and hover share `crates/raven/src/stan_builtins_generated.rs`, generated from compiler metadata exposed by the exact-pinned `stanc3` development dependency in `editors/vscode/package.json`. The npm package version (currently 2.39.1) and its exported compiler version (currently 2.39.0) are validated and recorded separately. Raven bundles the generated Rust data; it does not load `stanc3`, start a compiler subprocess, or use the network at runtime. Hover retains every callable name and at most 12 representative signatures per name, plus the full overload count. The generator also adds `_lupdf` / `_lupmf` aliases from their normalized compiler signatures, restores higher-order and embedded-Laplace callables omitted from the flat signature dump, and maintains the mapping from sampling-statement distribution names to canonical density or mass functions.

After changing the `stanc3` pin or the generator, regenerate and check the catalog from the repository root:

```sh
bun editors/vscode/scripts/generate-stan-builtins.mjs
bun editors/vscode/scripts/generate-stan-builtins.mjs --check
```

Keep the package pin, `EXPECTED_STANC_PACKAGE_VERSION`, `DOCS_VERSION`, generated version constants, `docs/hover.md`, and the stanc3 attribution in `README.md` and `NOTICE` aligned. CI runs the check after `npm ci`; `#[rustfmt::skip]` on the large generated arrays makes the generator output independent of the host Rust toolchain while the surrounding hand-written module remains subject to the normal formatting gate.

### Vendored Stan grammars

`crates/tree-sitter-stan/` vendors the MIT-licensed Stan and Stan-functions
Tree-sitter grammars used by Raven. Their generated C sources and JSON metadata
under `grammars/stan/src/` and `grammars/stanfunctions/src/` are committed. The
crate's `package-lock.json` and exact `tree-sitter-cli` 0.25.5 development pin
match the generator recorded by the committed parser and keep regeneration
independent of whichever Tree-sitter CLI happens to be installed globally.
Both grammars are generated with ABI 14.

After changing either `grammar.js`, regenerate and verify the committed output
from the vendored crate directory:

```sh
cd crates/tree-sitter-stan
npm ci
npm run generate
npm run check:generated
```

`check:generated` regenerates both parsers with the pinned local CLI and fails
when any committed generated source differs. Integration CI runs this check in
the formatting job, so grammar changes must include their regenerated output
and lockfile changes must remain intentional.

JAGS completion, hover, signature help, and built-in go-to-definition exclusion share `crates/raven/src/jags_builtins_generated.rs`. Its input is the checked-in factual manifest `editors/vscode/scripts/jags-builtins-4.3.2.tsv`, pinned to the official JAGS 4.3.2 SourceForge tarball and SHA-256 recorded in that file. The manifest contains independently verified names, aliases, arities, roles, and automatically loaded module ownership only. It deliberately contains no JAGS implementation code, source structure, manual prose, tables, examples, or comments. JAGS is GPL-2.0-only; Raven's catalog is a clean-room factual interoperability artifact, not copied JAGS expression. This is a maintainer provenance boundary, not legal advice.

Regenerate and validate the catalog from the repository root without network access or an installed JAGS runtime:

```sh
bun editors/vscode/scripts/generate-jags-builtins.mjs
bun editors/vscode/scripts/generate-jags-builtins.mjs --check
```

The generator validates the exact version, source URL/hash, default `basemod`/`bugs` boundary, schema, ASCII sort order, uniqueness, syntax classification, and module ownership before producing Rust. Keep the manifest header, generated constants, `docs/completion.md`, `docs/hover.md`, `README.md`, and `NOTICE` aligned. Runtime editor assistance combines the native parse tree with the recovery-oriented scanner in `crates/raven/src/jags.rs`; it never consults R scope/help/package machinery and never starts JAGS, R, or a network request.

### In-tree JAGS grammar

`crates/tree-sitter-jags/` is a clean-room Tree-sitter grammar targeting JAGS
4.3.2. It remains independently testable as a workspace crate and is also the
native parser for Raven JAGS documents. `Document` retains one JAGS tree per
text revision. Each edit in an LSP change batch is applied to the retained tree
with Tree-sitter's byte-and-point `InputEdit`; Raven then incrementally parses
the batch's final text once against that edited tree. Diagnostics reuse the
stored result without reparsing. Representative valid-to-invalid edits must
preserve the same diagnostic invariants as a fresh parse. Do not require
arbitrary invalid-to-invalid edits to produce an identical recovery topology:
Tree-sitter may legally retain a different error shape, so tests should assert
bounded, in-range, conservative findings rather than canonizing that shape.
This optimization is JAGS-only: R Markdown
masking and Stan directive masking make their raw-text edit coordinates
incompatible with the previously masked tree. JAGS documents contribute empty
R metadata, scope artifacts, and package sets, and every R-only async
enrichment, filesystem, formatting, and reference-search path rejects them
explicitly.

The syntax authority is the public JAGS command-line parse phase, captured by
the independently authored matrix and harness under `oracle/`. Do not inspect
or copy JAGS's GPL-2-only parser source or manual prose when maintaining the
grammar. Tree-sitter R and Stan are pinned MIT implementation references; the
production mapping and complete quality evidence live in
`PRODUCTION_MAPPING.md` and `QUALITY_GATES.md` inside the crate. The fetched
official-model holdout is post-hoc evidence only: it is not a third syntax
authority and must not be used to reverse-engineer or revise productions from
model contents.

Generated parser artifacts and an 806-outcome oracle manifest are checked in.
The manifest binds the deterministic matrix and quality corpus to their exact
sources, generator, harness, and pinned JAGS executable hashes. After editing
`grammar.js`, an oracle input, the generator, or the harness, run `npm ci`,
`npm run generate`, `npm run check:generated`, `npm run check:oracle`, `npm run
check:evidence`, and `npm test` from the crate directory, followed by `cargo test -p
tree-sitter-jags` from the repository root. The ignored live-oracle and
release-performance commands are documented in the crate README. CI checks
generation, oracle-manifest, and parser-evidence drift, the Tree-sitter corpus, Rust tests,
rustdoc, and release performance without installing JAGS. Raven's diagnostic
integration imports both committed manifests directly and asserts the complete
mapping through `.jags`, `.bugs`, and `.bug` independently: all 460 accepted programs are
silent and all 346 rejected programs produce at least one stable, in-bounds
syntax finding. The independently maintained
`crates/raven/tests/fixtures/jags/invalid_expectations.json` manifest pins exact
defect lines and bounded finding counts for all 75 curated syntax-invalid
cases, without copying their source text. The integration test requires exact
ID-set equality between that manifest and the corpus and exercises every case
through all three extensions. Separate malformed-input and release tests cover
mid-traversal cancellation, UTF-16 positions, exact-dedup-before-stable-order-
before-cap behavior for the shared configurable limit, edited-tree reuse, and
100 KB diagnostic latency.

Strict JAGS-dialect diagnostics claim `.jags`, `.bugs`, and `.bug`
(case-insensitively), plus untitled buffers explicitly identified by the client
as JAGS. All three suffixes share `FileType::Jags` and must follow identical
parser, diagnostic, lifecycle, CLI, and editor-assistance routes. They do not
claim general OpenBUGS, WinBUGS, MultiBUGS, or NIMBLE compatibility. Do not
broaden extension matching beyond these suffixes accidentally. Disk reads use the shared
BOM-aware decoder, while raw in-memory text remains byte-preserving so
diagnostic ranges stay correct.

### Quarto process lifecycle

The VS Code extension's Quarto implementation lives under
`editors/vscode/src/quarto/`. One activation-scoped lifecycle owns the
`QuartoCommandLifecycle`, `QuartoRuntime`, `QuartoRenderEngine`, preview panels,
and shared **Raven: Quarto** output channel in that extension-host window. The
`QuartoCommandLifecycle` owns each command's asynchronous continuation
(preview, render, and stop): `run` invokes the body synchronously — so Preview
can register its pending-start intent before yielding — then retains the
promise through preflight, binary discovery, subprocess work, and outcome
handling, rejecting new bodies once shutdown begins. The render engine
registers every child synchronously when it spawns and rejects new renders as
soon as lifecycle shutdown begins. Render stdout/stderr still stream in full,
but only a bounded tail is retained for result parsing and failure context.
Preview stop and both engines' deactivation paths detach Raven's exact stream
listeners before signaling. Each child has one shared ladder: deactivation
tightens an in-flight graceful stop instead of starting a competing sequence.
If a child does not confirm `close` after the bounded SIGKILL wait, teardown
logs a non-throwing abandonment warning and continues; cancelled or timed-out
renders also resolve their result at that bound. The detached child can no
longer write through the subsequently disposed output channel.

Preview startup failures capture their bounded raw tail and then claim that
same idempotent stop ladder themselves; the runtime's defensive stop cannot
double-signal. Runtime `Session` stop, shutdown, and recursive teardown convert
injected rejections into output-channel diagnostics plus settled ownership, so
a rejected promise cannot poison a predecessor chain or strand a generation.
One-shot render checks an already-cancelled token before spawn, preventing any
document code from running before the post-spawn cancellation hook exists.

Preview replacement is generation-based. `startOrRestart` claims and installs
the new generation synchronously before its first `await`; every asynchronous
continuation carries `{ key, generation }` and becomes a no-op unless that pair
still owns the live session. This applies to process exits, readiness probes,
external-URI mapping, panel updates, and panel-dispose stops. Keep that
discipline when adding another async phase so an old preview cannot overwrite
or terminate its replacement. If intentional Stop closes a child before
readiness, the resulting startup rejection is superseded rather than failed;
the stop owner alone emits `stopped` and removes the session after teardown.

Removing a predecessor from the live map does not remove it from lifecycle
ownership. The runtime registers it in a retirement set until its shared stop
promise settles. Each newly claimed session also records the exact predecessors
it displaced. Its memoized teardown stops itself and recursively tears down that
acyclic predecessor graph, so a replacement that supersedes an unspawned
intermediate session inherits the intermediate session's complete pending
drain. Retirement membership remains tied only to each session's own stop, not
the recursive teardown during replacement. Explicit and panel-dispose stops
keep the session current and add a retirement hold through teardown, so a
concurrent replacement can still discover and inherit the drain. Successful
pre-spawn drains clear the new session's predecessor array, and teardown clears
its captured predecessor references on settlement; do not retain historical
session/process wrappers from the live generation. Deactivation snapshots the
identity-deduplicated union of live and retiring sessions and starts immediate
shutdown on all of them; keep detached stopping children in that union when
changing restart sequencing.

Treat `vscode.env.asExternalUri()` results as installation-scoped: obtain a
fresh mapping for every iframe installation, and derive the iframe URL and CSP
from that same value. Never cache a mapped preview URI. Webview serializer
restore is deliberately inert: it restores a placeholder panel and never
spawns Quarto or executes workspace code. Deactivation disposes all preview
panels and clears their static registry; otherwise a disable/enable cycle would
retain callbacks and generation counters from the disposed runtime.

Extension deactivation awaits `stopAllQuartoForDeactivation()`. That one
thenable rejects new command bodies and starts preview and render shutdown
before disposing panels, so panel callbacks cannot start a second graceful
ladder. It waits for all three bounded aggregates — command lifecycle, preview
runtime, and render engine — and disposes the shared output channel last;
`context.subscriptions` disposal alone is not the awaited process-kill
mechanism. For debugging, run
**Raven: Show Quarto Output** and inspect the **Raven: Quarto** output channel.

### Judge-backed Tier 2 indentation (#611)

Tier 2 enters through `indentation::on_type_indentation` and uses the
judge-backed path in [`indentation/judge.rs`](../crates/raven/src/indentation/judge.rs).
The judge queries the same expectation engine as the indentation lint; see
`accepted_indents_for_lines`, `LineIndentExpectation`, and `IndentKind` in
[`linting/rules/indentation.rs`](../crates/raven/src/linting/rules/indentation.rs).
There is no secondary indentation engine: when repair-and-ask returns `None`,
the backend emits no edit and preserves the Tier 1/native indentation the
editor applied before sending `textDocument/onTypeFormatting`.

Maintain these boundaries:

- Repair-and-ask builds a virtual buffer with a sentinel identifier on an empty
  or closer-only cursor line, splicing exactly one region so the document's
  tree can be reparsed incrementally (`InputEdit` in `VirtualBuffer`). The
  probe line's own leading closers consume their openers from the scanned
  stack; pushed-down closers reappear once, below the sentinel and before the
  closers synthesized for the still-open outer delimiters, each on its own
  line so bracket changes retain the lint's closer-on-own-line classification.
  Its delimiter scan (`unclosed_delimiters_for_judge`) masks tree-covered
  strings, comments, and backquoted identifiers before synthesizing closers.
- The judge returns `None` for multiline string and
  backtick-identifier interiors; unanswerable positions; a tabs-mode editor
  (`insertSpaces: false`) or a real (non-string) tab inside the active
  context — the rows from the outermost unclosed opener or the reference
  line down to the probe — because the expectation engine measures character
  columns while the editor renders tab stops; a repaired buffer whose parse
  still holds an error intersecting the reference-to-probe row window; and a
  nearest checkable line above the probe (the reference line) that does not
  sit at a lint-accepted column — the expectation model accumulates from
  column 0, so only lint-conforming context can be answered without
  collapsing a user's offset indentation. Tabs and syntax errors on unrelated earlier
  statements do not disable the judge — the lint's own fold tolerates both.
- On-type queries use the per-line expectation fold
  (`accepted_indents_for_lines`), which collects and sorts the change list
  once and folds only the requested lines — never the whole-document maps the
  diagnostic pass builds.
- Whole-document `Either` linting also collects and sorts one style-neutral
  change list. It folds `Indented` first and returns immediately when that
  pass is clean (because `Either` is a superset); otherwise it folds `Aligned`
  from the same changes. Aligned-comment exemptions remain separate per pass,
  and accepted columns are merged only for lines rejected by every pass — do
  not restore a third eager whole-document union map.
- The judge always queries `accepted_indents_for_lines` with the internal
  `Either` union. `SelectionPrefs::from_config` is the direct image of the
  producer's independent `argumentStyle` and `infixContinuationStyle` axes;
  lint configuration never enters selection. Compatible same-named infix
  pairs and lint `Either` are clean by construction, while mismatched strict
  pairs remain observable configuration states.
- The lint-resolved indentation unit is deliberately shared while the
  indentation rule is active, including per-document `auto` resolution and
  overrides. If the rule is disabled the editor unit is used. Do not confuse
  this unit coupling with style coupling.
- Mismatch advice reuses the opposite strict producer fold, but it may credit
  the producer only when the nearest checkable reference line conforms to the
  union of the lint and producer passes — the same `Either` conformity gate
  the judge applies. An offset/nonconforming context makes the judge emit no
  edit and must keep the ordinary lint message. The lint does not construct
  the judge's repaired buffer, so any syntax-error tree conservatively keeps
  the ordinary message rather than risking false producer attribution.
- The per-document effective-lint-config cache is only for URIs in
  `WorldState::documents`. `raven check` workers pass one-document overlays
  while the shared document store remains empty; those one-shot resolutions
  must bypass the cache to avoid a contended, workspace-sized map with no hits.
- The VS Code client memoizes options last observed on visible editors so
  hidden tabs retain `detectIndentation`/status-bar values. A document becoming
  visible must resynchronize the payload, and `editor.tabSize` or
  `editor.insertSpaces` changes must invalidate the matching cached field;
  `editor.detectIndentation` changes invalidate both. Invalidation applies
  only to document scopes affected by that setting event;
  a folder-specific change must not erase another folder's detected values.
  Resource/language-scoped `editor.formatOnType` is synced too. The server
  compares the replacement map before resolving overrides or clearing its
  cache, making ordinary unchanged visibility syncs cheap. The
  `raven/documentIndentUnitsChanged` payload preserves the v0.14
  `units` contract exactly (`indentUnit` required in auto mode, empty in fixed
  mode); current producer gates travel in a separate optional `options` array
  that old serde consumers ignore wholesale. This prevents a custom old
  server from treating the lower-priority fixed client unit as a per-document
  override of a project `indentationUnit`.
- Each indent-unit payload covers every open document, so its cost grows with
  their number. Replace All and multi-file refactors open and close one hidden
  document per file, so `editor-state-sync.ts` merges those events
  (`burst-throttle.ts`) instead of sending per event. Only hidden documents may
  wait. The server must have a document's unit before it may publish
  diagnostics for it: documents with a tab or a visible editor are sent at
  once, and a waiting payload goes out before any
  `raven/activeDocumentsChanged`. A time limit alone is not enough. A lint that
  started with the placeholder unit can publish after the real unit arrives and
  use up the force-republish marker, so the corrected result is refused and the
  wrong one stays until the next edit. New per-open or per-close work in the
  extension should not scale with the number of open documents.
- `IndentKind` tags preserve each column's provenance: neutral `Block`,
  argument `ArgumentBlock`/`OpenerAligned`, and infix
  `InfixBlock`/`ChainStart`. This lets an axis-level `off` return no answer
  only when that axis decides the probe, without disabling brace or assignment
  indentation. `TopLevel` merge contributions are never preference targets.
- `Aligned` infix changes use the shared expectation engine's owning-statement
  floor: `max(first_operand_column, statement_indent + unit)`. Program/brace
  children are statement owners, call arguments are statement-like owners,
  and transparent parenthesis/unary/assignment ancestors must not add a
  second floor.

#### Latency budget

On-type indentation must answer in p95 ≤ 16 ms at the bottom of a 10,000-line
R document and ≤ 50 ms on a 100,000-line stress document in a release build.
The Criterion benchmark
`on_type_indentation/enter_bottom_10000_lines` in
`crates/raven/benches/indentation.rs` measures the full
`on_type_indentation` path. Per-request recomputation of the line index,
masked intervals, and indentation-change collection is deliberate because
those inputs cannot be stale. Revision-keyed caching is declined until a
measured budget breach justifies the added invalidation state.

The same benchmark file measures whole-document default-`Either` linting on
both indented-clean and aligned-only 10,000-line inputs. Keep both cases: the
first guards the `Indented` fast path, while the second forces the shared
change list through both strict folds.

#### Declined findings registry

- **Escaped backticks in backquoted names:** R rejects them; commit
  `93a3ca03` pins this as a does-not-fire test. Reconsider if R's grammar or
  the supported parser begins accepting that spelling.
- **Scanner unification:** moot because the legacy scanners and fallback
  engine are deleted. Reconsider only if a second indentation producer is
  intentionally introduced.
- **Per-Enter O(document) prefix work:** accepted while it remains below the
  latency budget above. Reconsider after a reproducible benchmark breach.
- **Indent-unit-change republish filter resolves open documents twice:** this
  is a cold O(open documents) path that runs only on indent-unit-change
  notifications. It diffs both the effective indent unit and the resolved
  mismatch-advice producer policy (the notification also carries per-document
  `insertSpaces` and `formatOnType`, issue #614); the policy resolution is a
  few field reads on top of the config resolution. Reconsider if profiling shows those
  notifications on a hot path or workspaces with many open documents miss
  their budget.
- **Rmd language-config generator matches the assignment rule by regex text:**
  its exact-count assertion fails loudly. If that generator is touched, a
  shared regex constant is the preferred upgrade.
- **Deleting Tier 1 `onEnterRules`:** declined because issue #611 specifies
  the `<-`/`<<-` Tier 1 rule and #610 defines per-axis `off` as “Tier 2
  stands down; Tier 1 stands.” Reconsider only if those product contracts
  change.
- **Tabs-mode Tier 2 stand-down:** with `insertSpaces: false` or a real tab
  in the active context, the judge returns `None` and no Tier 2 edit is
  emitted (the deleted legacy fallback used to answer here). Deliberate: the
  expectation engine counts characters, not tab stops, and the indentation
  lint skips tab-led lines, so there is no lint-accepted set to select from.
  Reconsider only alongside a visual-column model for the lint itself
  (tracked as issue #618).
- **`rstudio-minus` alias does not map to the infix axis:** the permanent
  `raven.indentation.style` alias sets `argumentStyle` only, matching the
  last released behavior (v0.14, where chain alignment was unconditional and
  the style governed paren arguments only). The brief window on `main` where
  the judge projected `rstudio-minus` onto both axes was never released and
  is not a compatibility target. Reconsider only if a release had shipped it.
- **Strict lint `indented` flags formatter-`aligned` output:** deliberate
  combined-model semantics — a mismatched producer/lint pair is a valid user
  configuration state, not a bug; the deeper-only chain-start tolerance moved
  into `either` (the default), and the mismatch-advice suffix names the
  settings to reconcile only when the rejected column exactly matches the
  resolved producer pass. Reconsider only if the combined settings
  doctrine itself is revisited.
- **Mismatch advice cannot see the per-Enter tab-shaped-context bail:** the
  stable editor-policy half of this limitation was fixed in issue #614 — the
  additive options array now carries per-document `insertSpaces` and
  `formatOnType`, and `resolved_indentation_producer_policy` returns `None`
  when either disables the Enter producer. The judge's remaining bail — a
  real (non-string) tab inside the per-Enter active context — is
  position-dependent (the window runs from the
  outermost unclosed opener or reference row down to the probe) and has no
  stable per-document analog at diagnostics time, so it stays unmodeled: in
  a spaces-mode editor with a stray tab elsewhere in a flagged line's
  context, the advice can still attribute a column to a producer that would
  stand down on that exact Enter. Narrow by construction (the lint already
  skips tab-led lines themselves), and the settings-reconciliation guidance
  stays correct. Reconsider alongside a visual-column model (issue #618).

- **`package_state/`** — Derived state for R package mode. Owns workspace detection result, namespace model, per-file facts (exported symbols, roxygen tags), and the aggregate scope contribution. Fully derive-based: `derive_package_state()` recomputes the entire `PackageState` from inputs.

  **Local-dev overlay for `load_all()`.** `PackageLibrary` maintains a local-dev overlay that surfaces the workspace package's internal symbols (non-exported `R/` definitions, sysdata, `.onLoad` names, NAMESPACE imports). The overlay is keyed on a fixed sentinel package name (the `LOAD_ALL_SENTINEL` constant, `__raven_load_all__`), **not** on a name derived from `DESCRIPTION` — the workspace `DESCRIPTION` `Package:` name feeds only the user-facing display label (`load_all_owner_display`), never the overlay key. When Raven detects a `load_all()` call in a file, it resolves the internals through this overlay exactly as it would resolve an installed package via `library()`. The shared derived-package installer refreshes the overlay for both event-driven updates and complete prepared projections, so adding, editing, deleting, opening, or closing package inputs keeps it in sync without restarting the LSP. Every code path that *replaces* `package_library` (LSP libpath rebuild/init, and `raven check`'s `maybe_init_r`) must separately call `refresh_local_dev_overlay` afterward, since a fresh library starts with a `None` overlay. The overlay integrates with the three-tier export resolution model (Tier 1 always wins for an actually-installed package).

  **R/-change revalidation closure.** In `did_change_watched_files`, when a file under `R/` changes, Raven computes the set of URIs to republish diagnostics for using **graph reachability and artifact booleans only** — no scope resolution, no `WorldState` read lock held across the walk. The closure (`extend_affected_for_load_all_revalidation`) seeds from three routes: (1) the `load_all()` **carriers** — open docs whose artifacts have `calls_dev_load_all == true` and that sit under the package root; (2) for each carrier, its forward `source()` descendants and backward `source()` ancestors; and (3) when the workspace `.Rprofile` itself attaches the sentinel, every open doc the `.Rprofile` prelude applies to, plus that doc's graph neighborhood. This respects the locking discipline that diagnostic computation must not hold the `WorldState` read lock across cross-file scope resolution (see `CLAUDE.md`).
- **`package_namespace.rs`** — R package workspace detection (DESCRIPTION-based) and namespace model. Detects roxygen-managed packages by scanning for `#' @export` in `R/*.R` files.
- **`help/`** — R help text and HTML rendering. `text` submodule provides Rd2txt for hover/completion; `html` submodule shells out to R's `tools::Rd2HTML` for the webview help panel. Results are cached via `HtmlHelpCache`. `process` submodule keeps one R process that renders text; see "One R process renders help text".
- **`libpath_watcher.rs`** — Filesystem watcher for `.libPaths()` directories using the `notify` crate. Watches recursively, debounces events, diffs directory snapshots, and emits `LibpathEvent::Changed` with added/removed/touched package deltas.
- **`qualified_resolve.rs`** — Resolves the RHS of `$` and `@` operators for go-to-definition. Collects member-assignment candidates from the defining file and cross-file scope contributors, validates via re-resolution, and tie-breaks by dependency-graph distance.
- **`parameter_resolver.rs`** — Resolves function parameter info for completion suggestions. Extracts parameters from AST for user-defined functions; looks package functions up in `signature_cache.rs`. Never waits for R.
- **`signature_cache.rs`** — Arguments of package functions, read from R in the background. See "Function arguments are read ahead, never on request".
- **`roxygen.rs`** — Parses roxygen2 (`#'`) and plain comment blocks above function definitions. Extracts title, description, and `@param` entries for hover and completion documentation.
- **`content_provider.rs`** — Unified file access abstraction. Respects the "open docs are authoritative" rule: open documents are read from the document store; closed files fall through to disk/cache.
- **`editors/vscode/src/knit/knit-output-panel.ts`** — Per-source-path webview-panel registry for the `Raven: Knit` output viewer. Keyed by `sourceUri.fsPath` (aligned with the in-flight gate in `knit-commands.ts`). Tracks a `previewColumn` static so new panels stack as tabs in a single column rather than scattering; `recomputePreviewColumn` runs on every `onDidChangeViewState` / `onDidDispose` and adopts a surviving panel's column when the recorded one empties. The companion `help/help-panel.ts` remains a singleton (one R-help context per session is the right shape for that domain). See `docs/superpowers/specs/2026-05-17-knit-panel-per-file-design.md`.
- **`editors/vscode/src/viewer-tab-icon.ts`** + **`version-gate.ts`** — Editor-tab icons for the four webview viewers, assigned via `WebviewPanel.iconPath`. Codicon ids: help → `question`, data → `table`, plot → `graph`, knit → `book`. `WebviewPanel.iconPath` only honors a `ThemeIcon` at runtime on VSCode ≥ 1.110 (microsoft/vscode#282608); Raven's engine and `@types/vscode` floors both stay at `^1.91.0`, so `viewerTabIcon` returns `undefined` on older hosts (leaving the default page icon) and `applyViewerTabIcon` is the single helper callers should use. `applyViewerTabIcon` centralizes the locally widened `WebviewPanel.iconPath` cast required because the 1.91 typings only accept image `Uri` icons even though VSCode ≥ 1.110 accepts a `ThemeIcon` at runtime. `version-gate.ts` stays free of any `vscode` import so the pure `meetsMinVersion` is bun-testable (`tests/bun/version-gate.test.ts`).

### `package_state/sysdata.rs` — sysdata symbol extraction

`crates/raven/src/package_state/sysdata.rs` extracts the symbols written to `R/sysdata.rda` (package-internal data) and the names bound by `.onLoad`/`.onAttach`. The strategy is AST-first:

1. **AST scan** — walks `data-raw/**/*.R` (recursively) looking for `usethis::use_data(..., internal = TRUE)` (also the `devtools::use_data` re-export and bare `use_data`) and `save(..., file = "...sysdata.rda")` calls. Also scans `R/*.R` files for `.onLoad`/`.onAttach` definitions and collects `assign("x", ..., envir = <ns>)` and `<ns>$x <- ...` bindings where the receiver is provably namespace-like (`topenv(environment())`, `asNamespace(...)`, `getNamespace(...)`, `parent.env(environment())`).

2. **R-subprocess fallback** — only when the AST scan finds nothing *and* `R/sysdata.rda` actually exists (e.g. sources that commit the binary `.rda` with no `data-raw/` generating script, like r-lib/cli). Loads the file via a one-shot R subprocess (`load()` into an empty env, then `ls()`), subject to the subprocess helper's 10-second timeout. The loader first freezes the exact bytes in a temporary file, and its cache key combines their digest with the R executable identity (configured path, canonical target, and stable metadata/file identity), so neither a workspace rewrite nor an in-place R replacement can silently reuse the wrong result.

   LSP startup installs the names as one detached `PreparedPackageProjection`, never as separate raw-input, derived-state, marker, and diagnostic writes. Its basis binds the exact seed/root, package raw+derived generations, package-library install/content generations, configured and active R identity, analysis config, exclusions, workspace folders, and open-document context. The R subprocess and derivation run off-lock; the frozen file observation and every authority are revalidated immediately before the atomic commit. Stale work gets three complete attempts before one lifecycle-owned delayed retry; a true seed/root successor retires the old owner. If that retry observes the same Missing/Invalid file state for one debounce, it drains without R, package, or diagnostic work instead of polling forever. A later exact `R/sysdata.rda` create/change watcher event schedules a fresh lifecycle. Commit returns the exact diagnostic candidates and optional `system.file()` routing owner, which converge through one capped finalization ledger. Startup starts this work once both the package seed and a library are in, whichever comes last (`start_startup_sysdata_load`), and withholds undefined-variable findings until it ends (see "Package data at startup"). Any R failure is fail-soft and cannot partially mutate package or diagnostic state.

   The trigger predicate is single-sourced in `backend::sysdata_r_fallback_needed` and the fallback runs in **both** the LSP startup path (`backend.rs`) and `raven check` (`cli/check.rs::maybe_load_sysdata_fallback`), so editor and CLI agree that a package's own `R/` code can reference its sysdata objects. The CLI keeps the synchronous compatibility adapter; the detached ownership protocol is LSP-specific. The names feed only package-mode scope — a user script doing `library(cli); emojis` still flags.

### `system.file()` source resolution

`system.file(package = "pkg", "path/to/file.R")` calls are used by packages to reference installed data files. Raven resolves these to concrete paths and adds them as forward-source edges so cross-file analysis works across package boundaries.

**Lifecycle:** Resolution is deferred until `lib_paths` are ready — the workspace scan may run before the package library is initialized. Startup, library replacement, every `LibpathEvent::Changed` (package install/removal under a watched libpath), and DESCRIPTION/NAMESPACE manifest changes run one detached convergence transaction (`backend.rs`). Each exact routing owner gets at most two complete attempts; a newer routing/library owner supersedes old work immediately. Package-seed callers additionally carry the exact installed-seed identity (raw-input, derived package-state, routing, and library generations plus a unique install ID) through capture and commit. Once a seed installs, cancellation cannot abandon its owner: contention returns a typed deferred result and schedules one coalesced exact-seed retry, while supersession returns a transfer owned by an explicitly validated current successor. Routing-changing open/close commits likewise retain their exact outer candidates until the required owner or a validated successor converges, then combine both ownership domains in one finalization; delayed retries never recapture candidates by URI.

Package-library replacement also has a synchronous pre-seal ledger in
`WorldState`'s replacement lifecycle. Cancellation may deposit transfer
handles, exact candidates, fallback URIs, post-seed ownership, and build notes
there without reacquiring the async state lock. A successful replacement CAS
adopts that ledger and collapses it with predecessor transfers into one fresh
`SystemFile` transfer; post-seed tails remain on the pending transfer until a
state-locked finalizer registers the existing retry owner. They are not carried
in caller-local commit effects. Routing-owned detached tasks are registered
through a shutdown-linearized task gate: shutdown retires diagnostic epochs,
fences new routing registrations, drains tails/retry owners without publishing,
closes the spawn gate, releases all locks, and only then waits for tracked
tasks. Do not introduce a raw `tokio::spawn` for work that owns or consumes
these ledgers. Watched-file retries and deferred routing finalizers inherit a
tracked parent token or register as a root at an untracked handler boundary;
their sleeps select the task owner's shutdown token, and spawn refusal retires
exact retry currency synchronously. A `packageMode = "disabled"` transition
likewise preserves the exact routing owner minted while removing the workspace
package and completes its tracked `system.file()` convergence before config
diagnostics are republished. That worker is exact-owner only: a re-enable or
newer routing writer supersedes it without letting the stale Disabled task
derive, commit, or finalize the successor. If its config caller is cancelled
after a commit, an acknowledged two-phase handoff keeps an exact fallback copy
with the surviving tracked root until the caller has finalized the transfer or
placed it in durable escrow; a dropped acknowledgement makes the root consume
that copy itself through the same one-shot transfer gate.

Libpath watching uses a state-owned lifecycle rather than a loose task and
handle. A prospective watcher journals events while buffering and becomes
active only in the same validated CAS that installs its exact owner; every
active install starts with a full rescan. Journal deliveries are RAII claims
acked only by the winning routing CAS, so cancellation remerges them with newer
events. Prearm owns close guards on both sides of the blocking setup boundary,
and setup pauses are journal-local in tests; cancellation or shutdown closes
the buffering journal immediately, while a late OS handle is torn down instead
of reactivating it. Consumers claim against the routing-task shutdown token.
`Changed` is a durable targeted invalidation, `Rescan` is a sticky full-scan
obligation used for bounded overflow, and `Dropped` is terminal for that
attachment. Retry delays select only their timer, journal closure, or shutdown,
so an event storm cannot collapse backoff. One primary attachment failure
may install one exact recovery watcher. If that recovery also fails, the
watcher-only CAS records an exact terminal-degradation reconcile obligation;
its tracked worker clears and fully warms the current library without a third
watcher attachment, retries in a bounded paced batch, then parks on routing
edges with a heartbeat. The shared `Notify` is paired with a monotonic wake
generation advanced before every notification, so another consumer cannot
drain the only edge while degraded repair is between its final attempt and
park; notifications are still consulted only at that boundary, preserving
retry pacing. Publishing a successor watcher owner and server shutdown are
both wake-generation edges, so an already parked degraded root exits promptly
instead of remaining tracked until the heartbeat. Routing-CAS attachment
failure does not create this
extra obligation because its clear/warm/derive transaction has already
committed.

**Retention:** `resolve_system_file_sources()` never clears `ForwardSource.system_file` and never drops unresolved entries — resolution state (`path`, `resolved_uri`) is recomputed from scratch on every pass. This is what makes the lifecycle events above recoverable without re-extracting metadata: an edge to a not-yet-installed package forms once the package appears, a stale edge to a removed package is cleared, and a workspace `Package:` rename re-targets self-package (branch 1) references. An unresolved entry is inert (empty `path`, no `resolved_uri`): the dependency graph and scope resolution produce no edge for it and the missing-file collectors skip it (`ForwardSource::exempt_from_missing_file_diagnostics` is the single predicate). Convergence covers both metadata stores — the workspace index (closed files) and the authoritative document store (open buffers) — and commits metadata, external installs/removals, graph edges, pins, and open metadata as one validated unit. The libpath consumer supplies a package filter, so unrelated sources are neither resolved nor disk-probed.

**Ownership and locking:** Capture clones the exact routing/library/package, index, graph, configuration, and open-record authorities under a short read lock. Resolution, external reads/parsing, and graph derivation run on owned data in a blocking worker with no `WorldState` guard. Every external candidate is opened and read once; its valid/missing/invalid identity and any parsed artifacts come from those same bytes. Existing dynamically indexed targets are refreshed in the same atomic transaction when a still-referenced URI has a different valid snapshot; open-authoritative, workspace-owned, pending, missing, invalid, and unchanged targets retain their current owner/content. A refreshed target replaces its full record, artifacts, outgoing graph node, and interface-change fanout even when the resolved URI itself is unchanged. Immediately before the central CAS, Raven rereads and compares every identity, then validates all central authorities and final open targets before mutating any tier. Index admission receives the pin set derived from the prepared graph, not the pre-transaction graph, so a tight LRU cap cannot evict newly reachable external targets before their graph edges commit. Raw file-cache contents are inputs only, never freshness authority. `raven check` retains one explicitly named CLI compatibility writer until CLI index installation is migrated as a separate ownership family; LSP callers and lifecycle tests do not use it.

`system.file()` graph derivation has one process-wide production execution
lane. Its semaphore and exact `(worker id, derivation key)` slot are one
ownership unit. After deadline-bounded admission, Raven installs the slot and
starts a dedicated standard thread. The waiter owns a shared
result/notification object, while the thread's completion guard retains the
exact lane, stores and notifies the result (including caught unwind),
compare-clears only its slot, then releases the sole permit last. A stale
completion token therefore cannot clear a successor, and immediate
back-to-back work never depends on asynchronous `JoinHandle::is_finished()`
bookkeeping. Thread-spawn failure synchronously clears the exact slot and
releases capacity.

Watched closed-file batches normally rederive every prepared peer against one whole-workspace overlay and commit atomically. If that overlay exceeds the configured traversal budget, the narrow fallback first commits any paired package projection under its exact watched CAS, then replays the prepared closed mutations in deterministic event order through the existing single-item immediate transaction. The fallback never acknowledges a watched generation by returning without a commit or durable retry.

**Re-resolution:** If a `system.file()` source edge resolves to a path that was previously reported as an error (`unresolved-source-path`), the diagnostic is retracted once resolution succeeds.

### Package-corpus workflow

`crates/raven/tests/package_corpus.rs` is a long-running `raven check` regression suite against real R package sources. It is `#[ignore]`d by default because it requires network access to fetch package tarballs.

**Two TOML ledgers** — committed at `crates/raven/tests/fixtures/package_corpus/`:
- `accepted_real_diagnostics.toml` — diagnostics that are real bugs in the package (true positives, accepted as known findings).
- `known_false_positives.toml` — diagnostics Raven emits incorrectly (tracked false positives, expected to shrink over time).

**Running the corpus:** Use `--ignored --nocapture` to activate:
```bash
cargo test -p raven --test package_corpus -- --ignored --nocapture
```

**Env-var filters** (combine freely):
- `RAVEN_CORPUS_GROUPS=base,recommended` — run only packages in the named group(s).
- `RAVEN_CORPUS_PACKAGES=dplyr,DT` — run only the named packages.
- `RAVEN_CORPUS_ALLOW_UNCLASSIFIED=1` — pass when a new diagnostic appears that hasn't been triaged yet; without it, unclassified findings fail the run.
- `RAVEN_CORPUS_KEEP_TEMP=1` — preserve fetched package sources for local inspection.

The opt-in `RAVEN_CORPUS_GROUPS=modules-r6` group checks Rhino, box, box.lsp,
and targets at full pinned Git revisions. It requires zero diagnostics in their
production `R/` trees. Reports record the full revision and `diagnostic_scope`;
raw test fixtures and external harness scripts are outside this group's assertion.
The scanner still analyzes the whole checkout so package context is preserved.
No fallback to a different source revision is allowed. Run it with:

```bash
RAVEN_CORPUS_GROUPS=modules-r6 cargo test -p raven --test package_corpus -- --ignored --nocapture
```

## Docs tooling

User docs live in `docs/` as plain GitHub-flavored Markdown, and GitHub renders them directly. Runtime links point there: the `raven check` footer, a VS Code notification, a setting description, and the Marketplace README. The design and the reasons behind it are in `docs/superpowers/specs/2026-10-29-docs-redesign-design.md`.

- **Manifest.** `docs/user-pages.json` lists every user page, its hub group, and a one-line description. `bun scripts/generate-docs-hub.ts` regenerates `docs/README.md` (the hub), the root `llms.txt`, and the nav block in `zensical.toml` from it. `--check` is the drift test (`tests/bun/docs/generated.test.ts`). To add a page, add it to the manifest, give it the breadcrumb `[Docs](README.md) › <Group>`, and regenerate.
- **Docs tests** (`bun test tests/bun/docs`, part of the integration `bun test` job):
  - `links.test.ts`: every relative link and `#anchor` in user pages, both READMEs, the hub, and `llms.txt`, plus `blob/main/docs/…` URLs in `crates/`, `editors/`, and `scripts/`.
  - `anchor-baseline.test.ts`: every anchor in `tests/bun/fixtures/docs-anchor-baseline.json` still resolves. Old releases link to them, so the fixture is frozen. When you rename a heading, put `<a id="old-slug"></a>` above it.
  - `lints.test.ts`: the page template, voice, paragraph length (150 words), no em dashes in prose, no issue numbers or source paths, `<details markdown="1">`, and absolute links for files the site doesn't publish.
  - `examples.test.ts` with `escape-detector.test.ts`: doc blocks bound with `<!-- example: … -->` equal the example corpus, and any unmarked block that looks like CLI output fails.
  - `snippet-syntax.test.ts`: JSON, TOML, and Lua snippets parse.
  - `readme-parity.test.ts`: both READMEs link the same feature pages.
  - `tests/bun/docs/_lib/report.ts` holds a `PENDING` set for checks that report instead of failing. Keep it empty.
- **Executable examples.** `docs/examples/snippets/<name>/` holds a mini-workspace with `cmd`, `stdout.txt`, `stderr.txt`, and `exit`. `crates/raven/tests/docs_examples.rs` runs the real binary on each, isolated from R and user config. After an intended output change, run `UPDATE_DOCS_EXAMPLES=1 cargo test -p raven --test docs_examples` and review the diff. The pages bound to that example then fail `examples.test.ts` until you update them too.
- **Docs site.** `zensical.toml` at the repo root builds the same Markdown into a searchable site in `target/docs-site`:

  ```sh
  uv venv /tmp/docs-venv && uv pip install --python /tmp/docs-venv --require-hashes -r docs/site/requirements.txt
  /tmp/docs-venv/bin/zensical build --strict && bun docs/site/search-check.ts
  ```

  `.github/workflows/docs.yml` runs that build on docs PRs (a check, not a required one). On `main` it deploys to GitHub Pages at <https://jbearak.github.io/raven/>. Pages uses "GitHub Actions" as its source, and the deploy runs only while the repository variable `DOCS_PAGES_ENABLED` is `true`; set it to anything else to pause deploys. `site_url` in `docs/user-pages.json` makes the generated hub and `llms.txt` link the site. The two READMEs link it by hand.
- **Tutorial checks.** `editors/vscode/src/test-getting-started/getting-started.test.ts` walks through `docs/getting-started.md` in VS Code. It runs as the `getting-started` label in `.vscode-test.mjs`, with a temp copy of the tutorial files as its workspace. `scripts/fresh-install-check.sh` packages the VSIX, installs it into an empty profile on a machine without R or `raven` on PATH, and runs the same test against the installed extension. It refuses to start when R is on PATH or in any other location the server probes. The cargo test `fresh_install_check_lists_every_common_r_path` fails if `get_common_r_paths` gains a location the script does not check. Run it under `xvfb-run -a` on Linux.

## Docs verification

What backs the claims on editor-only pages. `raven check` output on any page is asserted by the example corpus. Re-check a page's row when you change that page (the PR template asks).

| Page | How its claims are verified |
|---|---|
| getting-started | `getting-started.test.ts` (VS Code), `docs_examples.rs` (CLI output), `scripts/fresh-install-check.sh` (fresh install, no R) |
| completion, hover, go-to-definition, find-references, document-outline | `editors/vscode/src/test/lsp.test.ts`; Rust handler tests in `crates/raven/src/handlers.rs` |
| indentation | `crates/raven/tests/indentation_integration.rs` |
| syntax-highlighting | the Grammar Validation CI job; `tests/bun/grammar-*.test.ts` |
| snippets | `editors/vscode/src/test/snippets.test.ts` |
| editor-integrations | Snippets parse (`snippet-syntax.test.ts`). The Neovim 0.11 config was run headless against a real `raven` on 2026-10-29. Other editors' configs are checked by hand against each editor's LSP documentation. |
| r-console | `editors/vscode/src/test/send-to-r/`, `r-console-activation.test.ts`; `tests/bun/send-to-r-console-regressions.test.ts`. Sends, `plot()` and `View()` in a real arf (0.7.4, macOS) were checked by hand on 2026-12-28 |
| debugger | `editors/vscode/src/test/debugger.test.ts`, `debug_workspace.test.ts`; `crates/raven/tests/console_debugger.rs` |
| plot-viewer | `editors/vscode/src/test/plot/`; `tests/bun/plot-*.test.ts` |
| data-viewer | `editors/vscode/src/test/data-viewer.test.ts`; `tests/bun/data-viewer-*.test.ts` |
| help-viewer | `editors/vscode/src/test/help-viewer.test.ts`; the manual [help viewer smoke test](#help-viewer-smoke-test) |
| chunks | `editors/vscode/src/test/chunks.test.ts`, `rmarkdown-quarto.test.ts` |
| knit | `editors/vscode/src/test/knit-*.test.ts`; `tests/bun/knit-*.test.ts` |
| quarto | `editors/vscode/src/test/quarto-*.test.ts` |
| coexistence | `editors/vscode/src/test/r-console-activation.test.ts`, `language-activation.test.ts` |
| Everything, by hand | Open the `demo/` workspaces (see `demo/README.md`) and follow each page's examples |

## Help viewer smoke test
From docs/help-viewer.md "Manual smoke test plan". `editors/vscode/src/test/help-viewer.test.ts` points here; keep this heading name.

1. Hover over `dplyr::filter` in an R file → bold `dplyr::filter` heading at the top of hover; click → panel opens beside.
2. Panel shows R help with package header, title, usage, arguments, examples.
3. Click "See also: arrange" → panel navigates, back arrow now enabled.
4. Back arrow → returns to filter, scroll position restored.
5. Hover `plot(1:5)` → bold `graphics::plot` heading; click → navigates correctly even cross-package.
6. Hover an operator: `` ?\`[\` `` or `` ?\`%in%\` `` → bold heading uses the operator, click navigates and renders correctly (verifies percent-encoding round-trip and `is_valid_help_topic`).
7. Trigger a help page with images (e.g., `?ggplot2::theme` if installed) → images load.
8. Trigger an unknown topic (hover a symbol whose topic cannot be resolved, or invoke `raven.openHelpPanel` programmatically with a bogus topic) → panel shows the not-found message; previous content & history preserved.
9. Configure a non-default R via `raven.packages.rPath` and verify help renders against that R installation (open a topic only available in a package installed for that R; should succeed where it would fail against system R).

### Help viewer internals (from docs/help-viewer.md)

- Internal cross-references are rewritten to a custom URL scheme that round-trips operator topics like `` \`[\` `` and `` \`%in%\` ``.
- `tools::Rd2HTML()` output is sanitized with ammonia. Remote `<img>` sources are stripped by the sanitizer; local images are served via webview URIs from package help directories.
- Bundled-manual links: `Rd2HTML` emits `<a href="/doc/manual/<name>.html">`; the renderer rewrites the allowlisted names (`R-intro`, `R-admin`, `R-data`, `R-exts`, `R-FAQ`, `R-ints`, `R-lang`) to `https://cran.r-project.org/doc/manuals/r-release/<name>.html`, percent-encoding the anchor.
- `Run examples` and per-package `Index` footer links are stripped because they target R's dynamic-help-server endpoints, which the panel doesn't run. Vignette links (`../../<pkg>/doc/<vignette>.html`) are neutralized.

## Internals moved from user docs

The 2026-10 docs redesign moved implementation detail out of the user pages (see `docs/superpowers/specs/2026-10-29-docs-redesign-design.md`). It is kept here, grouped by the page it came from, so maintainers don't lose it.

### From docs/diagnostics.md

- Issue references removed from user text (state as maintainer notes if wanted): issue #503 (namespace-member diagnostic republishes across other open documents after background package warming); issue #505 (a `::`-accurate data-member authority is a tracked follow-up; user text now says "a precise check for data members is planned").
- Internal detail dropped from user text: the namespace-member authority is "synchronous and never spawns R" (user text now: "Raven never starts R to check a member").
- Code facts the reworded page now states that came from source, not the old page (reviewers: keep in sync with `handlers.rs` collectors): `box-module-not-found` / `import-module-not-found` use `crossFile.missingFileSeverity`; `box-module-case-mismatch` always resolves `caseMismatchSeverity` with the case-sensitive regime (warning under `auto`), `import-module-case-mismatch` uses the host regime; `box-export-not-found` / `import-export-not-found` use `packages.namespaceMemberSeverity`; circular-dependency and redundant-directive diagnostics carry no code (CLI prints `[]`).

### From docs/cross-file.md

- Computed-path folding (`file.path`/`normalizePath`/single-assignment variables) landed with issue #638; the testthat helper preamble's transitive `source()` following came in the same change. The `readLines` carve-out (exact and `base::`/`base:::` calls never invalidate an unrelated static path variable; bare `readLines` needs a document-wide unshadowed name) is tested in `crates/raven/src/cross_file/static_path.rs` (`pristine_read_lines_does_not_invalidate_unrelated_static_paths`, `bare_read_lines_requires_a_document_wide_unshadowed_name`).
- `list.files()` directory source loops: when expansion is dropped (directory match, unreadable entry, >256 matches) the reason is logged at debug level. `tar_source()` and `list.files()` batch failures in files a checked target's snapshot read also reach the `raven check` text footer and a once-per-session editor warning, rather than a diagnostic: filesystem failures can be transient and expansion runs from several detached analysis paths, so a stable diagnostic would need lifecycle-aware deduplication. Failures in the `.Rprofile` and testthat preamble closure walks (`list_files_batch_members`) stay debug-log only.
- Shiny application topology: lexical and canonical watch roots are both retained so a symlinked app reacts to events on the real path without creating a second application scope. Opening only a helper or legacy `global.R` materializes the selected `app.R`/`server.R` host on demand before initial diagnostics.
- `targets::tar_source()`: finalized metadata and the dependency graph are URI-keyed, not execution-occurrence-keyed. Scope carries the two-valued supplied-`PathContext` mode through ordinary nested `source()` calls, but this creates no second metadata or graph identity, so go-to-definition, missing-file checks, and edit-triggered revalidation use the single URI-global edge. A nested `tar_source()` batch is finalized once under that URI's global metadata context; context-dependent forward directives and propagated `# raven: nse` / `# raven: func` facts are URI-global. The user page now says "one file, one target per `source()` call" and recommends wrapper scripts.
- tarchetypes report edges participate in watching and revalidation in both directions but are non-lending. Target authority starts from the declaring pipeline and its ordinary lending source relationships. Canonical filesystem identities are shared across case/symlink aliases; navigation prefers the URI of a matching live open document.
- Open-buffer authority is alias-aware for file URIs (case-only spelling or symlink to a workspace file): the corresponding graph URI is treated as open for dependent revalidation, live scope reads, package-internal symbols and package-sibling revalidation (canonical package file), self-package NSE policy and parameter/signature package scope (canonical workspace identity), and watched-file resync skipping. Closed-file graph/index keys stay raw path spellings rather than symlink-canonicalized, because full canonicalization follows symlinks and can diverge from the uncanonicalized workspace-index keys; the source-path resolver may still case-correct to the on-disk spelling.
- File-backed Rmd/Quarto documents whose extension doesn't identify them as chunk documents: the last client language classification is remembered after close, and watched disk changes and closed-file cache fallbacks keep chunk masking until that file's cross-file state is removed.
- NSE propagation set is the revalidation-consistent set `S(Q) = ancestors(Q) ∪ descendants(ancestors(Q) ∪ {Q})` (already documented in CLAUDE.md and `DependencyGraph::revalidation_consistent_set`). The user page now says "ancestors, and everything those ancestors or the file itself source".
- "Tier 1 / Tier 2 / Tier 3" labels were removed from cross-file.md and r-package-dev.md in favor of "installed packages / repo database (`.raven/packages.json`) / `names.db`". package-database.md and diagnostics.md still use the tier labels; reconcile if the tiers should be user vocabulary.

### From docs/r-package-dev.md

- Build-command visibility is gated by the VS Code when-clause `raven.rCommandsEnabled && raven.isRPackage` (Command Palette and editor-title submenu). The user page now links coexistence.md for when the console is active instead of restating `raven.rConsole.activation`.
- Testthat helper `source()` following was issue #638 (see cross-file note above).

### From docs/directives.md

- Positional `# raven: nse` matching for installed-package callees needs a paired `# raven: func` because installed-package functions expose only export names (not formals) to the synchronous diagnostic pass.

### From docs/cli.md

#### Maintainer `raven packages` commands (was "Appendix: maintainer and advanced topics")

cli.md keeps `<a id>` anchors `raven-packages-build-shipped-db`, `raven-packages-validate-shipped-db`, `raven-packages-build-embedded-base` on a one-line pointer to `development.md#tier-3-build-pipeline`. The user-facing `--base-url` self-hosting section stayed in cli.md (under `raven packages update`), with the `appendix-maintainer-and-advanced-topics` anchor on it.

##### `raven packages build-shipped-db`

**Maintainer / CI-only.** Builds Raven's Tier 3 `names.db` database. All base-priority packages are excluded from `names.db` (they are embedded in the binary). The shipped binary is **network-free**: this command transforms r-universe JSON that the build workflow has already downloaded with `curl`, merging it **append-only** over an authoritative reference-R capture of the build machine's installed library. The reference capture **auto-discovers every R `.libPaths()` entry**. The result is published to the `names-db` GitHub Release, where `raven packages update` downloads it on demand. It is **not** bundled with the binary, and the VSIX omits it too (VS Code users resolve their locally installed packages via Tier 1). Its Tier 3 reference-R capture (always on) picks up authoritative dataset lists for LazyData packages when R is available at build time (this sentence was in package-database.md "Base packages and datasets").

##### `raven packages validate-shipped-db`

**Maintainer / CI-only.** Opens a `names.db` database with the current Raven binary, verifies the container header, format version, payload checksum, index bounds, and decodes every package record. The command fails if the file is corrupt, uses a newer unsupported format, or if the fully decoded record count does not match the database provenance.

```text
raven packages validate-shipped-db names.db
```

Raven's release workflow runs this against the current `names-db` Release asset before building the release binaries: a **compatibility gate** confirming the version of Raven being shipped can open and validate the database users will download. It is not a bundling step: `names.db` is not shipped with the binary.

##### `raven packages build-embedded-base`

**Maintainer-only.** Regenerates the embedded base export/dataset table (`crates/raven/src/package_db/embedded_base_generated.rs`) from a reference R installation, covering all 14 base-priority packages. The generated file is compiled into the binary so base symbols are available without any database file or R installation.

```text
raven packages build-embedded-base --reference-lib DIR [--output PATH]
```

- `--reference-lib DIR`: path to the R library containing the base packages (e.g. the output of `Rscript -e 'cat(.Library)'`).
- `--output PATH`: where to write the generated file (default: `crates/raven/src/package_db/embedded_base_generated.rs`).

After running, verify with `cargo test -p raven embedded_base` and commit the result.

#### `targets::tar_source()` in `raven check` (internal mechanics)

User page now says this in user terms. The original internal wording:

> `raven check` supplements the ordinary URI-based dependency neighborhood with a bounded, context-sensitive provider traversal; providers outside the initial workspace scan are parsed and finalized into the same workspace index before diagnostics run. This affects scope only: navigation, missing-file checks, and dependency revalidation continue to use one URI-global graph edge per source entry.

#### Package warming

The user page calls it "loads export lists"; the original term was "warms the export cache" (before reporting, `raven check` warms the export cache for packages each reported file attaches). Keep the term in development.md if useful.

#### NSE footer design rationale

> The footer is framed carefully so it never reads as Raven asserting the call *is* NSE ... The snippet is enough to apply without understanding the syntax; the links explain it, mirroring how ShellCheck and Clippy attach a docs URL rather than explaining suppression inline. The footer carries no header or per-line prefix (it is `raven check`'s own output, so labeling it as such mid-stream would be redundant).

### From docs/package-database.md

#### Exports completeness internals

- Each cached `PackageInfo` records how complete its export set is; the `namespace-member-not-found` diagnostic uses it.
- The member authority (`namespace_member_status_sync`) is synchronous, never spawns R, and never touches disk: it consults the warmed cache, then the providers, and concludes `Absent` only from a `Complete` set. It deliberately does not parse the on-disk `NAMESPACE` synchronously, which would block the keystroke path and could not see datasets.
- Data objects (`lazy_data`, the per-file `data_aliases` object names, and base-package datasets via `base_exports`) are positive-only.
- The cache write path (`insert_package`) is monotonically authoritative: once a package is cached `Complete`, a later weaker (`Partial`/`Unknown`) load can never downgrade its exports or completeness; it only folds in additional positive-only data.

#### Provider architecture and rationale

- Tier 2 and Tier 3 share one in-memory model, one reader, and one writer.
- The embedded base table is a `// @generated` per-package record; the other 7 non-attached base packages sit in the per-package cache.
- `names.db`'s post-merge filter strips all 14 base-priority packages.
- "Bundling third-party data carries supply-chain responsibility, so provenance and a tamper check are part of the pipeline." (rationale for the blake3 checksum and header provenance)
- Non-base package datasets are captured as a `lazy_data` list in every tier's records and folded into the resolvable set when the package's exports are collected.

### From docs/linting.md

- The `commented_code` rule re-parses each candidate comment body via a thread-local parser pool; every other rule walks only the already-parsed tree. (User page keeps "re-parses each candidate comment".)
- Lint rules run against the tree-sitter AST; `commented_code` classification differs from `lintr` because Raven parses with tree-sitter and `lintr` with R. (User page says "Raven's own R parser".)

### From docs/configuration.md

- Package-affecting `raven.toml` changes reuse the same reconciliation path as `workspace/didChangeConfiguration`: the package library is rebuilt via R if needed, the libpath watcher is restarted, and any updated completion-trigger registration is re-applied, all asynchronously, off the LSP write lock.
- `[workspace].exclude`: Raven prunes directories during the serial workspace walk only when a positive directory glob proves every descendant is excluded; directory globs prune before the parallel parse/index phase (wording from cli.md).
- `raven.crossFile.maxChainDepth` also bounds the bidirectional neighborhood-walk depth.
- `maxTransitiveDependentsVisited` budget is consumed by dependent revalidation, package-scope snapshots, and open-neighborhood pinning (settings-reference wording).

### From docs/hover.md

- R hover resolution order is implemented in `crates/raven/src/handlers.rs::hover` (the user page used to say so). Keep `docs/hover.md` § Resolution order in sync with that function.
- Hover and the diagnostics pass share the structural-label predicate (`is_structural_non_reference`); hover layers its own "resolve-or-suppress, never resolve-or-attribute" carve-outs on top (named-argument → user formal, parameter → `@param`, local `$`/`@` member via the go-to-definition resolver). The rule exists to prevent the old misleading `from {base}` attribution on labels.
- JAGS signature help tracks call context lexically, uses UTF-16 cursor positions, and never consults the temporary R parse tree or starts R/JAGS subprocesses.

### From docs/syntax-highlighting.md

- R semantic tokens come from the tree-sitter parse; in `.Rmd`/`.qmd` the document is walked with the same chunk detector the outline uses, each R chunk body is parsed in isolation, and tokens are rebased onto document coordinates.
- Vendored grammars live in `editors/vscode/syntaxes/r.tmLanguage.json` and `editors/vscode/syntaxes/rmd.tmLanguage.json`; provenance and the sync procedure are in `editors/vscode/syntaxes/SOURCE.md`. Background: `vscode.r` and `REditorSupport.r-syntax` have no `main`, so VS Code defaults them to `extensionKind: "ui"`; the built-in is synced from REditorSupport via `vscode-grammar-updater`.
- `contributes.grammars` maps the `quarto` language ID to the vendored R Markdown grammar (`text.html.markdown.rmarkdown`). The old user page said "Raven does not ship a quarto grammar"; the rewritten page now says `.qmd` falls back to the R Markdown grammar.

### From docs/document-outline.md

- JAGS/Stan block detection is text-based pattern matching with brace-depth tracking (unclosed block extends to EOF).
- The old troubleshooting step "status bar shows Raven" had no backing code: the extension creates no status-bar item for the language server (only the debugger's breakpoint item). The user page now points at the **Raven** output channel.

### From docs/indentation.md

- Syntax-aware indentation is the LSP `textDocument/onTypeFormatting` handler (first trigger `\n`, more triggers `)`, `]`, `}`), sharing the indentation lint's structural analysis. It returns no edits when the client inserts tabs.

### Plot viewer internals

From docs/plot-viewer.md "Substrate (for the curious)" and "Color theme":

- httpgd leaves out every property that has the default value in the `<style>` it sends, which DOMPurify removes. `App.svelte` sets the same defaults on the `<svg>`, where shapes inherit them and their own attributes still win. `tests/bun/plot-default-paint.test.ts` compares the result with httpgd's own stylesheet on real httpgd 2 and 3 plots.
- The theme toggle renders the plot as inline SVG inside the webview document (not `<img src=>`) so CSS variables and selectors reach SVG nodes.
- DOMPurify strips script tags, event handlers, external references, and inline `style="..."` attributes. Before sanitizing, safe presentation properties (fill, stroke, font, etc.) are migrated from `style="..."` to SVG presentation attributes so plot colors survive.
- Large plots (`prepare-svg.ts`): DOMPurify takes about 9 µs per element, so 100,000 points took 0.9 s. In a document laid out as httpgd writes it, runs of plain data marks are taken out, only the rest is parsed, and the marks go back as the text DOMPurify would have produced. The doc comment on `prepare_dense_svg` says why the result is the same string for every input; anything in doubt takes the whole-document path. `tests/bun/plot-webview-dense-svg.test.ts` compares both paths on real, hostile, and randomly generated documents. After changing `prepare-svg.ts`, `sanitize.ts`, `tag-backgrounds.ts`, or the DOMPurify version, also run `bun tests/bun/bench/plot-svg-fuzz.ts` and open the page it writes in Chrome, since the test uses jsdom's HTML parser.
- Plots are fetched as `svgz` and unpacked in the webview (`fetch_svg_text` in `httpgd-client.ts`): a tenth of the bytes over a port forward. Compressing takes httpgd about 50 ms per 100,000 points, on R's main thread when the size changed. Copy, export, and Open in browser are unaffected.
- The overlay hides the canvas background with CSS; text uses `--vscode-editor-foreground` and `--vscode-editor-font-family`; non-text shape strokes use `stroke: var(--vscode-editor-foreground)`.
- httpgd redraws a new size on R's main thread, so a fetch at a new size takes as long as R is busy. `pick_current_svg` in `state.ts` therefore returns the cached copy of another size (`scaled`) or an earlier `upid` (`outdated`) along with that flag, and `App.svelte` marks it. `upid` counts changes to any plot in the session, so `outdated` means "may have changed". httpgd 2 stops sending the rest of its replies while one request waits for R, so a new plot can't appear before the redraw does.
- The panel keeps asking until it has the finished plot (`settle_fetch` in `App.svelte`): after a dropped connection, and after a reply drawn at the wrong size, which is what httpgd 3 sends while R is busy (`svg_size` in `state.ts`).
- httpgd 2 announces a state change for every redraw at a new size. The plot list then has the same ids and `upid` as before, and the reducer ignores it; moving to the newest plot would take you off the one you went back to.
- The toggle state persists globally via VS Code's `Memento`. The three right-side toolbar controls carry `aria-label`s; history/remove buttons use `title` text.
- Plot events come from a task callback in the bootstrap profile (`.raven_init_httpgd` in `editors/vscode/src/plot/r-bootstrap-profile.ts`) that runs after every top-level command. It reads the page and update counters in process with `unigd::ugd_id(state = TRUE)`, only while unigd's device is current, and POSTs `/plot-available` when they change. Its comments list the calls that must not come back: `hgd_url()` and `hgd_details()` crash R in httpgd 2.x when another device is current, `ugd_state()` can return freed memory before unigd 1.0, and an HTTP request to httpgd goes through `http_proxy`.
- A session can move to another httpgd device (`dev.off()` and then `hgd()`, or an R restarted in the same terminal), with its own port, token and plot numbering. The callback compares the device's address after every command and POSTs `/session-ready` again before the new device's first `/plot-available`. `PlotViewerPanel` then reloads its page, because the address is part of the page's CSP on remote hosts. `tests/bun/plot-panel-device.test.ts` covers the panel's side.
- httpgd 3 sends CORS headers only with `hgd(cors = TRUE)`, and the webview can't load plots without them. The profile passes it, and sets `options(httpgd.cors = TRUE)` for devices the user opens.
- `tests/bun/plot-bootstrap-r-integration.test.ts` runs the real profile in R: against httpgd when it is installed, and against stub httpgd and unigd packages wherever R is.
- All VS Code windows share one profile file, so it is checked at every R terminal launch: a window still running an older extension version may have put its own back.

### Data viewer internals

From docs/data-viewer.md "How it works":

1. The Raven bootstrap profile (loaded via `R_PROFILE_USER` when you start a Raven-managed R terminal) installs a custom `View()` in `globalenv()` before the plot bridge runs. A failure in the plot bridge does not affect `View()`.
2. On `View(df)`, R writes the data frame to an Apache Arrow IPC (Feather v2) file in `<extension globalStorage>/data-viewer/`. Per-column variable-label and value-label metadata is captured into a single schema-level JSON blob (R's `arrow` package doesn't expose per-field metadata writes through its public API).
3. R POSTs the path to the extension's loopback HTTP server (`POST /view-data` with `{ sessionId, panelName, expression, sourceKind, filePath, nrow }`; `expression` is the untruncated deparse, omitted past 64 KiB, and `sourceKind` is `data.frame`, `matrix`, `list`, or `vector`). The route validates that the canonical path is under the per-extension data-viewer directory, rejecting anything else.
4. The extension opens the file via `apache-arrow` (JS), takes batch starts from the writer's `raven.nrow` / `raven.chunk_rows` metadata (verified against the footer), and serves row windows on demand to the webview over postMessage. It reads only the requested columns' buffers, and gathers single elements for sorted or filtered windows; the module doc of `editors/vscode/src/data-viewer/arrow-reader.ts` has the details.

Workflow (Phase 5): Copy as R code is generated on the host from the committed sort and filter (`r-code.ts`, whose module doc lists the fidelity rules), never in the webview, so it costs the webview bundle nothing; `tests/bun/data-viewer-r-code-roundtrip.test.ts` evaluates every flavor in R against the engines' permutation (skipped without R, arrow, dplyr, data.table, stringr, stringi, haven, tibble); `data-viewer-r-code-hostile.test.ts` parses and runs the code for hostile names and values in R to check no data reaches code position, and `data-viewer-r-code-regex.test.ts` compares every regex `translateRegex` accepts against the JavaScript engine over a corpus that separates the two. Find runs in the scan worker (`find.ts`) and returns display positions for the transform generation the webview names; the host keeps the match list and answers next/previous by binary search, so only one position crosses postMessage per step. Go to row maps an R row number with one `indexOf` over the committed (or retained N−1) permutation (`TransformCoordinator.permFor`). Refresh re-runs `View(<expression>)` through `send_code` after a modal confirmation and carries the current sort and filter to the next paint when the schema hash matches (`refreshCarry`, consumed once, 10-minute lifetime). Pins live in `Layout.pinnedColumns` and only change the display mapping (`webview/display-columns.ts`).

Also: persisted layout/sort/filter state is keyed by panel name × schema hash; the user page now says "panel name and the data's column layout". Sort restore stores only keys plus a Labels-state snapshot; the permutation is always recomputed because schema-hash equality doesn't imply equal row values. The toolbar wrap decision uses a hysteresis band. Factor filter checklists depend on whether the column's value dictionary has been shipped to the webview; large or unshipped dictionaries fall back to a free-text list.

### Data viewer performance

The design and its budgets are in `docs/superpowers/specs/2026-10-29-data-viewer-redesign-design.md` (sections F0–F6). What is in place:

- **Writer** (`.raven_write_arrow` in `editors/vscode/src/plot/r-bootstrap-profile.ts`): batches of `max(1024, min(65536, 2^21 %/% w))` rows, where `w` is the estimated bytes per row ÷ 8, so a batch decodes to roughly 16 MB at any width. Schema metadata carries `raven.nrow`, `raven.chunk_rows`, `raven.session_tz`, and per-column `raven.type_tag` and `raven.subsecond_digits` inside `raven.fields` (a JSON map keyed by column name), or inside `raven.fields_by_position` (a JSON array, one object per column) when names repeat or are empty. The writer addresses columns by position throughout, so each column of a duplicate name gets its own conversion and metadata. `View()` never touches `.Random.seed`. Three things keep it quick, since R waits for it: columns are encoded in a plain list (assigning into a grouped tibble regroups every row, once per column), printable ASCII is quoted for JSON a vector at a time (`.raven_json_str`; a factor can have 100,000 levels), and a list cell that isn't one text shows its type and size (`.raven_list_cell`) without `format()`, which takes milliseconds per tibble.
- **Reader** (`arrow-reader.ts`, `arrow-ipc.ts`): open reads the footer, dictionaries, and at most one batch header. Unsorted windows and scans read only the requested columns; sorted or filtered windows gather single elements with coalesced `readSync` calls, one column at a time; a batch the window covers densely (a quarter of its rows or more, as in a large sorted copy) reads its fixed-width columns as chunks instead (strings always gather, capped at what a cell shows). Viewport chunks live in a 128 MB byte-bounded LRU, parsed headers in a 32 MB one; scans bypass both. `reader.nullCounts()` sums `FieldNode.null_count` from the batch headers and is never on the open path. `tests/bun/data-viewer-arrow-projected-spike.test.ts` pins the apache-arrow 21.2.0 API this relies on.
- **Threads (F4)** (`engine.ts`, `worker-engine.ts`, `threads/`): each panel reader gets a **reader thread** (viewport reads: chunk reads and the sorted/filtered element gather, `reader-core.ts`) and a **scan worker** (sort keys and permutations, filters, histograms, the header null-count scan, `scan-core.ts`). Both are `worker_threads` that open their own reader on the file; `scripts/build.js` bundles them to `dist/data-viewer-reader.js` and `dist/data-viewer-worker.js`, and the panel resolves them from `extensionUri` (falling back to the in-process `LocalEngine`, which drives the same cores, when they're missing, as in headless tests). The extension host only forwards requests. Starting an engine is awaited (in `DataViewerPanel.create` and `replace`); webview messages wait for it (`installEngine`), so the first paint always comes from the engine that serves the rows, and an engine that finishes starting after the tab closed is disposed instead of installed. The manager never registers, or reuses, a disposed panel.
- **Commit protocol** (`transform-coordinator.ts`, whose module doc is the reference): permutations are immutable `SharedArrayBuffer`s with host-side reference counts and a shared byte counter. The host is the commit authority: `prepare N` → wait for the webview's `adopted N−1` → `commit N` (the point of no return) or `abort N`. Every paint and every `sortApplied`/`filterApplied` is posted only after `committed`, so the reader's committed transform always matches what the webview was told to paint; restore is one composed transform; clears, reverts and rollbacks are installs too. Cancellation is a 4-byte shared flag per request, checked between batches and every 65,536 radix elements or collator comparisons; a regex filter or a task past its deadline is cancelled by terminating the scan worker, which is restarted and re-seeded from the host's committed record. A crashed reader thread is restarted, re-seeded with the committed generation, the N−1 it keeps during the adoption interval, and any candidate, and its in-flight requests are re-issued.
- **Filters** (`filter.ts`, `filter-scan.ts`, `filter-text.ts`): an entry reads its column once, a record batch at a time, from the batch's typed arrays, and keeps only its mask (one byte per row). `filter.ts` turns a predicate into a `ColumnTest`: the answer for one value as apache-arrow's `get` returns it, plus shortcuts that give the same answer from doubles or from a text's UTF-8 bytes. A factor is decided once per level, a regex once per distinct text. Text is joined into strings of at most 64 KB, because a batch of long texts can pass V8's longest string. `get` is only used for column types R never writes, and for the rows whose bytes can't decide (ignoring case outside ASCII, a byte order mark). `tests/bun/data-viewer-filter-equivalence.test.ts` compares every predicate on every column type with asking each cell, on seeded random data (`RAVEN_FILTER_SEED`, `RAVEN_FILTER_ROUNDS` for a longer run), and counts column reads and `get` calls.
- **Sort** (`sort.ts`, `radix.ts`): stable LSD radix over order-preserving key bits; NA and NaN are bucketed before encoding; strings sort by rank (distinct values ranked once with the Natural, Locale or C comparator, using the explicit `vscode.env.language`). Keys are cached per column over all rows, so a sort under a filter sorts only the survivors (#328) and flipping a direction or clearing the filter doesn't re-read the file.
- **Find** (`find.ts`, whose module doc is the reference): searches stored values, not formatted cells. A column whose type can't print the query isn't read; text is searched in blocks of up to 1,024 rows and 256 KB (`find-text.ts`); numbers by their rounded digits (`find-number.ts`); date-times by wall-clock day and second, with the zone's shift read from `formatTimestamp` every 12 hours of data (`find-time.ts`). Anything a scan isn't sure of is formatted with `formatCell`. These files restate what `display-format.ts` prints, so change them together: `tests/bun/data-viewer-find-equivalence.test.ts` compares Find with formatting every cell on seeded random data (`RAVEN_FIND_SEED`, `RAVEN_FIND_ROUNDS` for a longer run) and counts the formatting it does. The cancel flag is checked after each column of a batch, after each text block, and every 1,024 formatted cells.
- **Webview (F5)** (`webview/App.tsx`, `webview/tile-cache.ts`, `webview/status-line.tsx`): the visible range, row replies and hover live in refs, so scrolling never renders `App` (the status line subscribes to the range on its own); the message listener registers once; `vscode.setState` is debounced (250 ms) and dropped if the panel generation or schema changed. Cells live in a (row page, column page) tile cache: 256 × 32 unsorted, 64 × 32 under a sort or filter, row pages halved at 512+ visible columns and quartered at 2,048+, bounded by cells and bytes with the viewport pinned. Requests carry `columnRange` and the shown transform generation; replies for older generations, or for tiles no longer near the viewport, are dropped. Dictionaries go out once per webview and dataset.
- **Profiles (Phase 4)** (`profile-engine.ts`, `sketches.ts`, `profile-scheduler.ts`, `profile.ts`; webview `summary-model.ts`, `summary-band.ts`, `columns-sidebar.tsx`, `value-counts-popover.tsx`): a column profile is two projected passes in the scan worker (min/max/sum, sketches and the reservoir; then moments and the 20- and 50-bin histograms, which fill the popover histogram cache). Exact distinct and top-value counting stops at 100k distinct values (integer64 columns count on the exact `bigint`); the HyperLogLog and Space-Saving sketches are then seeded from the exact counts, which equals a row-0 run for HLL and keeps Space-Saving's bounds (the module docs say why). Profiles pause between batches while the shared `priority` cell is non-zero (viewport reads in flight, counted by both engines) or a sort, filter, histogram or null-count scan runs in the worker. The host's `ProfileScheduler` runs one at a time for the webview's interest (`setProfileInterest`: the band's visible columns plus the sidebar's rows, minus what it holds), cancels columns that leave it, idles while the panel is hidden, and caches ready and failed results per reader. A committed sort makes sampled quartiles exact: the panel's `applyCommitted` calls `ProfileScheduler.refresh` for each key column, which re-runs a cached profile whose quartiles are sampled and posts the result unprompted (the webview never asks again for a profile it holds), and `ScanCore.profile` swaps in the quartiles from the column's cached `:number` sort key (`quantilesFromKey`), whether the profile was cached before the sort or still scanning when it finished. Other key kinds (integer64, label order) and a gather past `SELECT_GATHER_CAP` keep the sample. Profile and value-count messages carry NaN and ±Inf statistics as `{ $nf }` sentinels (`encodeNonFinite` / `decodeNonFinite` in `wire-format.ts`), since `postMessage` is JSON and would turn them into `null`. Brushing filters with `numBetween.upperInclusive`; the bins are assigned by comparing against the same edges (`histograms.ts` `binIndex`), so the brushed total equals the filtered count (`tests/bun/data-viewer-summary-filters.test.ts`). Int64/UInt64 columns are compared as exact integers on both sides: numeric filters go through `int64Intervals` in `filter.ts` (a bound past 2^53 is decimal text, `NumBound`), `binIndex` takes the integer for the edge comparison, and Copy as R code emits integer64 literals from the same intervals (`tests/bun/data-viewer-int64-exact-filters.test.ts`).
- **Wire format (F6)**: tile replies stay JSON `Cell[][]`. `tests/bun/bench/data-viewer/f6-wire.ts` compares them with per-column typed arrays on fixture G (stringify/parse versus a structured-clone copy, each including the tile-cache insert). Typed arrays cut that slice by 64% for a 128 × 32 unsorted tile (0.18 → 0.07 ms) and 31% for a 32 × 32 sorted one (0.06 → 0.04 ms), but the gather that precedes it takes 1–1.7 ms, so the whole scroll path improves by about 10% and 1%: below the 20% bar. VS Code's own IPC can't be measured outside VS Code; re-run this if a profile there shows serialization dominating.
- **integer64 past 2^53**: one rule on every path, so the grid, filters, Value counts, Find, copy and Copy as R code agree on such a value. Cells: `encodeInt64` (`wire-format.ts`) sends a 64-bit integer a double can't hold exactly as `{ _: 'i64', v }` with its decimal text, from the reader's chunk decode and its fixed-width gather alike; `formatCell` prints that text and looks value labels up by it, so TSV copy, Find, hover and width measurement follow, and a profile's `min`/`max` are the exact `bigint` extremes. Counts: past the exact cap the Space-Saving and HyperLogLog sketches key a 64-bit integer by `int64Key` in `profile-engine.ts` (a number while a double holds it, else its decimal text), never by its double. Filters: a bound typed with a fraction or an exponent stays text (`parseBound`), and `boundFloorCeil` in `filter.ts` reads decimal text digit by digit; Copy as R code takes the same intervals. Still doubles: mean, sd, quartiles, histogram edges and the selection sum. A Uint64 column (R's writer never produces one) reaches the grid as text through the reader's fallback (`tests/bun/data-viewer-int64-cells.test.ts`, `data-viewer-int64-counts.test.ts`, `data-viewer-int64-exact-filters.test.ts`).

Budgets the benchmark tracks (reference: Apple M-series, 32 GB, warm page cache):

| Measure | Fixture | Budget |
|---|---|---|
| Open → first rows, viewer side | A | < 300 ms |
| `getRows` host time, sort + filter active | A | < 5 ms |
| Numeric sort | A | < 2 s, event loop never blocked > 50 ms |
| Header null-count scan, all columns | A | < 300 ms |
| Sorted 64 × 32 gather | A | < 15 ms |
| Profile, one numeric column | A | < 400 ms |

Before and after F4/F5 (M-series, bun, `--sort-samples 2`; "block" is the host event loop's longest stall). The `worker_*` and `reader_thread_*` rows are what the extension runs; the plain `numeric_sort` row is the engine in process:

| Measure | Before | After |
|---|---|---|
| A numeric sort, 10M rows | 4,837 ms, host blocked 5,132 ms | 420 ms in the scan worker, host blocked 0.9 ms |
| A string sort (100k distinct), Natural | 34,465 ms, host blocked 34,263 ms | 2,517 ms in the worker (C order 2,140 ms), host blocked 21 ms |
| A filter (`numBetween`) | on the host | 239 ms in the worker, host blocked 14 ms |
| A re-sort of filter survivors, keys cached (#328) | full re-read | 325 ms |
| A sorted 64 × 32 gather via the reader thread | 0.72 ms on the host | 0.93 ms (p95 2.3) |
| C numeric sort, 1M rows | 376 ms, host blocked 495 ms | 48 ms in the worker, host blocked 1.7 ms |
| C string sort (1M distinct), Natural / C | 2,042 ms on the host | 2,288 / 1,114 ms in the worker, host blocked 3–6 ms |
| G (20k × 2,000) numeric sort | 5.9 ms | 10.9 ms in the worker (thread round trip), host blocked 0.3 ms |
| Commit protocol round trip (prepare + commit) | n/a | 0.09–0.14 ms |

Profiles (M-series, bun, 10 samples): one numeric column of A (10M rows, ~7.7M distinct) takes 187 ms median in process (p95 402 ms, one GC outlier) and 221 ms through a fresh scan worker (p95 358 ms). With profiles of every column running in the scan worker, a 256 × 32 read through the reader thread takes 1.02 ms median (p95 3.3 ms) against 1.59 ms (p95 2.8 ms) without them, so profiles don't stall the viewport. `--metrics profile_numeric,worker_profile_numeric,worker_getrows_during_profile,reader_thread_unsorted_256x32` runs just these.

The 1M-distinct string sort on C sets the F4 spike's budget: Natural < 3 s, C < 1.5 s on the reference machine.

Run the benchmark (not part of `bun test`; fixtures are generated once into `$TMPDIR/raven-dv-bench`, outside the timed sections):

```bash
bun tests/bun/bench/data-viewer/bench.ts                      # A, C, D, G at full size
bun tests/bun/bench/data-viewer/bench.ts --fixtures A --out /tmp/a.json
bun tests/bun/bench/data-viewer/bench.ts --baseline /tmp/a.json --threshold 0.15
bun tests/bun/bench/data-viewer/bench.ts --fixtures R,D        # also time the real R View() writer (needs R + arrow)
```

Each measure reports the median and p95 of `--samples` runs (default 10; `--sort-samples`, default 3, for full sorts) after one discarded warm-up, plus the longest event-loop block from `perf_hooks.monitorEventLoopDelay`. With `--baseline`, a median more than `--threshold` slower is re-measured once and reported only if it repeats; `--fail-on-regression` turns that into exit code 1. To measure an older revision, copy its `editors/vscode/src/data-viewer/*.ts` into a directory inside `editors/vscode/` (so `apache-arrow` resolves) and pass it as `--src`.

CI runs the `data-viewer-bench` job in `integration.yml` with A and C at 10% of their rows. It doesn't block merges and uploads `data-viewer-bench.json`. Once a few runs have settled, check one in as `tests/bun/bench/data-viewer/baselines/ci-linux.json`; the job then compares against it.

### Knit internals

From docs/knit.md "What it does, step by step", "Fonts", and the preview-panel description:

- YAML front matter is parsed with js-yaml's `JSON_SCHEMA`, preserving YAML `null`, booleans, and numbers as their JS equivalents.
- The knit R process is spawned with `child_process.spawn` (never a shell), inheriting the environment.
- Post-knit, the in-memory Markdown (front matter stripped) is rendered with VS Code's `markdown.api.render` (KaTeX, image rewriting, scroll-sync metadata, registered `markdown-it` plugins), then `<pre><code class="language-X">` blocks are re-highlighted. R grammar priority: `REditorSupport.r-syntax` → `REditorSupport.r` → built-in `vscode.r` → Raven's vendored grammar. Raven's `function` LSP semantic-token overlay is layered on R blocks.
- The preview HTML loads in `<iframe srcdoc="..." sandbox="allow-same-origin">` (scripts, forms, popups, top-navigation blocked). HTML is inlined via `srcdoc` because a nested webview iframe cannot navigate to `webview.asWebviewUri(...)` URLs (Electron's resource handler does not intercept nested-frame navigations); an injected `<base href>` lets relative CSS and fonts resolve through the webview resource handler.
- Local `<img>` sources are read off disk and inlined as `data:` URLs before the HTML reaches the iframe, because a nested `<iframe srcdoc>` cannot fetch webview subresources. Containment uses `realpath`. Only the in-memory copy is rewritten; the on-disk `.html` keeps original paths.
- Every figure ends up in one string, and V8 caps a string at about 512 MB. `large-figures.ts` keeps documents far below that: an R script that the knit expression loads with `sys.source` redraws a default SVG figure over 5 MB (250 KB once a document passes 20 MB) as a 2x PNG, wrapped in an SVG of the same name and size. Its module doc explains why it wraps knitr's `sew` method, how it tells Raven's default device from the author's, and which figures it must not redraw: a noisy 100,000-point line takes R's PNG device most of a minute. The thresholds came from headless Chromium: one SVG of 5 MB shows in 143 ms against 126 ms for 1 MB, while 60 of 0.8 MB take 687 ms and 466 MB of memory. A lower limit per figure would cost more than it saves: 20 plots of 8,000 points (2.5 MB each) took R 1.8 s of CPU as SVG and 4.6 s as PNG. For six 54,000-point scatter plots, the panel went from 2.6 s and 1.3 GB to 0.1 s and 0.17 GB, and R's CPU time rose from 5.3 to 6.5 s. `updateContent` catches the `RangeError` that is left for documents that insist on SVG. The knits in `tests/bun/knit-large-figures.test.ts` need knitr and skip without it, which includes CI today.
- Copy, Select All, and the context menu are wired by hand on the iframe's same-origin `contentWindow`, because VS Code suppresses the default context menu and doesn't forward Cmd-C from a nested iframe.
- Theme toggle state is persisted in `globalState`; syntax colors come from the theme's TextMate `tokenColors` plus `semanticTokenColors` that map to a coarse role, plus `editor.tokenColorCustomizations`. The pressed state is exposed with `aria-pressed`.
- `<workspaceHash>` is SHA-256 of the first workspace folder URI (or the source's parent directory); `<sessionId>` is a UUID generated at extension activation; `<sourceHash>` is SHA-256 of the source's absolute path. Base is `<os.tmpdir()>/raven-knit-<uid>/` on POSIX (`raven-knit/` on Windows), resolved once per process by `ravenKnitRootResolution` in `editors/vscode/src/knit/raven-knit-paths.ts`. It is created 0700 and verified through an `O_NOFOLLOW | O_DIRECTORY` descriptor (real directory, owned by this uid, no group/other bits) before anything is created, read, or swept under it. A root that fails the check is never chmod-ed or swept; the process uses a fresh `mkdtemp` directory instead. `listSessionDirs` re-runs the check, so both reclaimers delete nothing under an unverified root. The rendered `.html` is written 0600 (`writePrivateFileAtomic`). The legacy shared `<tmp>/raven-knit/` is ignored: never read, swept, or deleted. Persisted panels that pointed into it show the knit-again placeholder once.
- Fonts: the panel recomputes the fallback chain on every `onDidChangeConfiguration` event and pushes it into the webview (`__ravenFontFamilies` postMessage). The Settings UI enforces character and length rules via a JSON schema `pattern`; balanced-paren and balanced-quote checks live only in the runtime sanitizer. Bare parens are rejected because they would open a CSS function token; empty comma entries would be dropped by the browser via IACVT.

### Quarto internals

From docs/quarto.md "Quarto Preview", "Apply VS Code theme", and "The preview panel is blank":

- Readiness: Raven reads both stdout and stderr and strips terminal control sequences; takes the server origin from Quarto's `Listening on` line and the document path from `Browse at` when both are present; validates the URL as loopback-only HTTP; and probes it from the extension host until it responds before installing it in the panel. Stopping Preview cancels any outstanding readiness probe.
- The theme bridge is injected into eligible HTML responses by the loopback proxy. Only the enabled state, colors, and sanitized font families cross the frame boundary; the bridge accepts an exact, parent-source-checked message. The blank-panel advisory fires when the bridge hasn't confirmed a responsive HTML page within eight seconds.
- Render runs one-at-a-time per Quarto project (standalone files have independent slots; symlink aliases are the same file). The guard is released when the Quarto process finishes, not when the outcome notification is dismissed.

## Coding conventions (repo-level)

- Avoid `bail!`; prefer explicit `return Err(anyhow!(...))`.
- Prefer `log::trace!` in hot/verbose paths.
- Avoid blocking filesystem I/O on request handlers; use async or `spawn_blocking`.
- Be careful with UTF-16 vs byte offsets: convert before constructing tree-sitter `Point`s.

## Testing notes

- Unit tests live alongside modules under `#[cfg(test)]`.
- Property-based tests use `proptest`.
- Integration tests live in `crates/raven/tests/` (performance budgets, libpath watching, indentation). These require `--features test-support`.
- Bun tests (`tests/bun/`) cover TypeScript extension logic: plot viewer, data viewer, help viewer, send-to-R, config validation.
- VS Code extension tests (`editors/vscode/src/test/`) use `@vscode/test-cli` with Mocha.

### Syntax diagnostic regression matrix

Run `cargo test -p raven --test syntax_matrix -- --nocapture` to see exact
changes in ranges and messages. The test writes the 318 sources in
`tests/fixtures/syntax_matrix.jsonl` under the crate to a temporary workspace
and runs one `raven check` with package discovery disabled. CI needs neither
R nor Python for this test. Each JSON line holds the exact source, the first
row rejected by R (`null` for valid files), the individual faults and the
severity-1 baseline from main at `78b63a4a` plus 14 recovered second faults
(seven LF/CRLF pairs), six pairs corrected by function header confirmation,
one pair corrected by loop header confirmation and twelve pairs corrected
by call and callback delimiter confirmation. Positions are one-based, columns
count UTF-16 units and the end is exclusive.

A fault is hit when a report starts in its inclusive edit window or on the
row where R stopped with just that edit. A valid line here means a row outside
every such set, including every row of a valid control. Count reports and
distinct rows separately. Losing a hit fails the test, even if another fault
gains one. Each new report on a valid line also fails, matching existing
reports by exact range, message and multiplicity. A hit alone cannot establish
that Raven pointed at the right token, so any difference from the baseline
also fails by default, including a column or message change within a window.
After reviewing the differences, set `RAVEN_SYNTAX_MATRIX_ACCEPT_CHANGES=1`
for a local run to allow exact differences. Lost hits and new valid-line
reports still fail. The switch leaves the baseline untouched.

For a larger local sweep, use Python 3.10+ and Rscript (the checked set used
R 4.6.2). Pass a **reference** binary built from the base revision and score
with the candidate checkout. The generator writes a new file and refuses to
overwrite an existing baseline.

```sh
sweep=$(mktemp -d)
python3 scripts/syntax-matrix.py /path/to/base/raven "$sweep/cases.jsonl" --count 1000
RAVEN_SYNTAX_MATRIX="$sweep/cases.jsonl" cargo test --release -p raven --test syntax_matrix -- --nocapture
```

Omit `--count` to reproduce the CI sample of 80 draws per seed (623713 and
920661). The generator pairs LF and CRLF, parses clean controls, isolated
edits and complete files with R's `parse()`, and never evaluates them. It
excludes duplicates, individually valid edits and combinations that cancel.
Both forms of an edit must span the same number of lines. For paired edits,
the two sets of accepted rows (each window plus its isolated R row) must be
disjoint so that a single report cannot satisfy both faults.
Compare the result with the checked file before updating it.

The portable recovery cases in `handlers/syntax_error_range_tests/recovery.rs`
and the assignment-target tests use `#[ignore]` for known
failures. Search for `Backport PR 12` through `Backport PR 16` to find each
stage's cases. Run a pending case with
`cargo test -p raven --lib TEST_NAME -- --ignored`. Remove its ignore when
the fix lands. For portable recovery cases, assert the rows of independent
faults and reject extra reports. Pin a column when R identifies the token
or compare with the diagnostic from the same fragment parsed alone. Avoid
requiring a particular parser version's wording or collateral reports.

### Async handler completion in backend tests

An LSP handler returning is not generally a completion boundary. Watched-file
finalization, `didClose` disk resync, and diagnostic workers can continue in
finite spawned tasks. Tests for those paths must arm the typed
`FinalHandoffCapture` immediately before the target handler, inspect its typed
handoff payload, release it, and await its causal completion receipt before
asserting durable state. The first finalizer to record owns the receipt.
Detached and recursive diagnostic spawn boundaries register a labeled token
before spawn; bounded-fanout workers instead inherit the causal context and
remain owned by the aggregate parent that joins them. The receipt completes
only after the root closes admission and all tokens and joined fanouts finish.
An abnormal token drop records cancellation/panic instead of silently looking
successful. A multi-root `didClose` owns one aggregate resync-phase root with
one pre-registered child per root; its typed payload still describes the first
final handoff, while completion spans every root. Quiescent didOpen/didChange
setup uses the same receipt around its exact analysis-revalidation tickets.
Diagnostic causal context crosses the bounded-fanout spawn boundary. When a
receipt-owned worker supersedes an older worker, it registers ownership of
that predecessor before cancellation; if the predecessor loses the
cancel-vs-gate-consume race, it transfers that ownership to the recursively
spawned `diagnostics-backstop-respawn` child before spawning. This accounting
is test-only and does not alter production scheduling or publication.

Watched-file retries and deferred routing share a last-owner claim lineage.
Ordinary finalization records a `Finalized` payload; if the entire lineage is
retired by shutdown, supersession, or a terminal veto before reaching that
handoff, its last owner records an empty `RetiredBeforeFinalHandoff` payload.
Tests expecting real diagnostic ownership must assert `Finalized`. Tests whose
subject is terminal retirement may assert the retired outcome, which closes
the receipt without treating it as a normal finalization. A panic during
last-owner retirement still records an abnormal causal-root exit.

Do not use `force_republish_count_for_test`, the pending-revalidation map, a
shared “latest” snapshot, or a sleep as a generic proxy for invocation
completion. Those are backend-wide bookkeeping surfaces: overlapping current
work may legitimately consume or leave one force marker. Tests whose explicit
subject is marker/prerequisite drainage may still poll that contract, but their
timeout is only a deadlock watchdog and must report the target lifecycle,
force/pending state, outstanding causal labels, and relevant permit state.

When a test intercepts consecutive attempts at the same one-shot pause seam,
it must arm the successor after observing arrival and before releasing the
predecessor. `DiagnosticsPublishPause::rearm_before_release` enforces that
ordering and rejects a handle from another registry or seam. Releasing one
pause and arming its successor separately leaves an uninstrumented scheduling
gap in which the worker can cross the seam.

Use `open_in_quiescent_workspace` when workspace scanning and package routing
are outside the test's subject. It disables those two startup authorities while
preserving on-demand cross-file indexing, and asserts that the fixture started
no host package initialization. Direct `LspService` fixtures that must preserve
their own workspace-index configuration still set `packages.enabled = false`
explicitly before their first `didOpen`; production-default package discovery
is not neutral test setup. Package-input tests use
`open_in_synthetic_package_workspace`: package mode remains enabled, but an
explicit empty ready build outcome is routed through the production package
commit before `didOpen` derives the document, so those tests cannot contend on
host R, provider loading, or library-path watchers. Tests
that assert a later operation's exact force-marker or pending-worker state must
also settle `didOpen` through its exact analysis-revalidation receipt before
arming the target operation. `open_in_settled_package_workspace` combines that
receipt with the synthetic package fixture. Actual R/provider behavior stays
in the package-library and R-subprocess suites; a backend ordering or rebuild
test may inject a one-shot synthetic build outcome only at the external
builder-result seam, leaving its coordinator, CAS, routing, and handoff
production-real.

Libpath prearm pause hooks are journal-scoped and return invocation-owned
arrival and worker-completion signals. A cancellation test must release and
await the exact blocking worker after the async owner retires. Do not infer
pause locality from a real watcher completing inside a fixed timeout:
FSEvents/thread startup is host-load-sensitive, while two journal-owned
arrival barriers prove that one invocation did not consume another's hook.

Close-resync concurrency is bounded by an `Arc<Semaphore>` owned by `Backend`.
Clones of one server share its four permits, while independent `LspService`
instances do not contend. Production keeps the `system.file()` derivation lane
process-wide because it bounds a physical CPU worker and its exact slot. Unit
test `WorldState`s instead own independent lanes: unrelated concurrent test
invocations cannot spend one another's fixed routing deadlines, while retries
within one invocation still serialize through one exact lane. Dedicated
physical-lifetime tests construct a lane explicitly and verify slot clearing
before permit release.

One nearby fail-closed behavior is deliberately not a completion-harness
mechanism. `close_resync_pre_commit_rejects_changed_disk_snapshot` pins
rejection of a stale disk parse without an in-invocation retry. Changes to
that retry policy belong in a separate correctness design and must preserve
reopen/disk snapshot vetoes. The close CAS itself no longer stops after two
attempts, because that left a closed document open (issue #897).
`did_close_survives_two_overtaken_attempts` and
`did_close_closes_under_the_state_lock_once_every_lock_free_attempt_is_overtaken`
pin its bounded retry and its locked attempt.

### Native lint parity audit

`crates/raven/src/linting/lintr_parity.rs` is the cross-rule compatibility
gate for every lintr equivalent Raven advertises. The matrix was derived from
r-lib/lintr's `tests/testthat/test-*_linter.R` files at commit
`603ab79e6db25d380c5ee96f35ffd6ba16d223aa` (3.3.0.9000, 2026-07-07) and
spot-checked against release 3.3.0.1. Its coverage assertion fails when a rule
is added to Raven without a matrix entry. Keep focused tests beside each rule
for exact messages/ranges, suppression behavior, parse-recovery cases, and
Raven-specific extensions; the matrix owns default clean-vs-violation behavior
across the full supported set.

The parity boundary is lintr's default, statically decidable behavior. It does
not imply support for every optional linter argument or analysis that depends
on an installed package namespace. Raven's `.lintr` loader warns and ignores
unsupported calls, and `docs/linting.md` documents the supported mapping.
During an audit, use a one-linter R oracle to disambiguate behavior before
translating a fixture, for example:

```r
lintr::lint(text = "x^2", linters = lintr::infix_spaces_linter())
```

Pin the upstream commit in the matrix comment when adopting changed upstream
behavior, and describe any intentional divergence in both the rule's module
docs and `docs/linting.md` rather than silently changing the fixture.

### AST inspection utility

For quickly validating tree-sitter node kinds, use the `inspect_ast()` helper (see `crates/raven/src/handlers.rs`). Run with `--nocapture` to print.

## Learnings

Canonical list: `AGENTS.md`. Prefer code comments over Learnings entries — see `AGENTS.md` header for the policy.
