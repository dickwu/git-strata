# Vendored tgrep (microsoft/tgrep @ d25ade642cd0a34537cc0791a0abbac57ccbf6f9)

Why: `strata-search` needs `HybridIndex::from_reader(Arc<IndexReader>, &Path)`
(docs/modules/search.md §2 upstream request 1). At d25ade6 it is `pub(crate)`,
and tgrep-core is not on crates.io. design.md §5 says "tgrep-core 作为库依赖
[不可行则 vendor 所需模块]", so the needed crates are vendored here, unchanged
except for the patches below. Nothing in strata-search re-implements the merge.

Contents (from `git archive d25ade6`):

- `tgrep-core/src/` and `LICENSE` (MIT). Not vendored: `tgrep-core/tests/`,
  `tgrep-core/benches/`, `tgrep-cli/`.
- `vendor/ignore/` as is (tgrep's own vendored `ignore`, with its PATCHES.md),
  so tgrep-core's `ignore = { path = "../vendor/ignore" }` resolves unchanged.

Patches:

1. `tgrep-core/src/hybrid.rs`: `pub(crate) fn from_reader` -> `pub fn from_reader`.
   This is exactly the visibility change asked of upstream. Drop the vendor
   copy once upstream publishes it (or an equivalent `from_shared_reader`).
2. `tgrep-core/Cargo.toml`: workspace-inherited fields and dependency versions
   inlined from tgrep's root Cargo.toml at d25ade6; `[[bench]]` targets and the
   `criterion` dev-dependency dropped.

3. The optional `strata-fixture` feature in `tgrep-core/Cargo.toml` and
   `src/generations/{mod,git}.rs` passes a test worker's HOME to repository
   discovery and generation Git commands, including parallel blob readers.
   Fixture children use that HOME's XDG config and file-only Git transport.

4. `tgrep-core/src/generations/{git,mod}.rs`, `src/managed/process.rs`: batch
   readers are finished as a group (`git::finish_all`): every reader's stdin is
   closed before any is waited for, and a legacy reader still alive after
   `READER_EXIT_GRACE` (2 s) is killed and reaped (every response it gave was
   already read and checked in full). tgrep's own Git spawns (`LegacyBlobs::new`,
   `OwnedChild::spawn`, `git::output`) are serialized by one lock. Reason: on
   macOS std makes a child's pipes with `pipe()` + `FD_CLOEXEC`, so a spawn in
   another thread could inherit a sibling reader's stdin writer, and finishing
   readers one by one then waited forever (dsgnmac2, 2026-12-08: a `files`
   request stuck for 22 h, blocking every daemon drain). Tests in
   `generations/git.rs` reproduce the inherited writer with `dup`. Run the
   vendored tests with
   `CARGO_TARGET_DIR=target/vendor-tgrep cargo test --manifest-path vendor/tgrep/tgrep-core/Cargo.toml --features strata-fixture --lib`
   after copying the root `Cargo.lock` beside that manifest (it is ignored).

5. `tgrep-core/src/output.rs`, `src/generations/mod.rs`: a legacy build can be
   stopped. `Output::Legacy` carries an optional stop flag that `check()` turns
   into a `Cancelled` error at the build's existing check points, and the new
   `GenerationManager::ensure_cancellable` polls the publication lock (20 ms)
   instead of blocking on it. `ensure` is unchanged. A stopped build drops its
   stage directory. git-strata uses it to stop a search request whose client
   is gone when a drain needs the daemon idle.

The root git-strata workspace lists `vendor` in `exclude`, so these crates are
path dependencies only: `cargo test --workspace` does not run their tests. CI
runs the vendored `generations::` tests (patches 3 to 5) in a separate step.
