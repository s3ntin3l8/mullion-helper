# CLAUDE.md — tauri-app-template

Read `AGENTS.md` first — it's the short, load-bearing version of this repo's
workflow rules. This file has the fuller picture.

## Commands (Makefile)

Run `make help` for the full list. Key targets: `lint` (`cargo fmt --check` +
`cargo clippy`), `test` (`cargo test --all-features`), `build` (npm build,
then `cargo build --release`), `dev` (`cargo tauri dev`), `vulncheck` (`cargo
audit` + `npm audit --audit-level=high`).

## Layout

- `src-tauri/` — tray lifecycle, worker supervision, migration and updater.
- `src/` — React/Vite status/settings window and the private bridge worker.
  `npm run stage:sidecar` builds and stages the worker SEA.

## CI/CD — uses a centralized reusable workflow

`.github/workflows/ci-cd.yml` and `ci-macos.yml` call
`s3ntin3l8/.github/.github/workflows/ci-tauri.yml@main` — same "thin caller"
convention every other repo in this org uses for its reusable workflows. See
that workflow's own docs (`s3ntin3l8/.github`'s README) for its full input
surface. Two jobs: `lint-and-test` (fmt/clippy/test/audit, `ubuntu-latest`)
and `build` (a 3-OS compile-verification matrix — `ubuntu-latest`,
`windows-latest`, `macos-latest` — now two callers, see below — since Tauri, unlike Go, cannot
cross-compile a GUI app from one host; each target OS's webview linkage is
genuinely different). The `build` matrix is **not** a required branch
protection check yet — it needs a stretch of real runs to prove non-flaky
first, same reasoning `mullion-session-manager` applied to its own
`test-windows`/`test-macos` jobs.

macOS is split out of the Linux/Windows path because macOS runners are slow
to be assigned: `ci-tauri` (required `lint-and-test` + Windows build) and the
`frontend-and-worker` job (Linux) never wait on it, while `ci-tauri-macos`
(macOS build, via the reusable workflow's `run-lint-and-test: false` /
`matrix-os` inputs) and `worker-macos` live in their own workflow,
`ci-macos.yml`. A `changes` job (dorny/paths-filter) skips both macOS jobs on
PRs that touch none of the filtered paths; pushes to `main` always trigger
them. Keep that path list in `ci-macos.yml` in sync when adding top-level build
inputs.

On `main`, every push gets its own `ci-cd.yml` run. `ci-macos.yml` shares one
concurrency group there: the current run finishes and only the newest waiting
one is kept, so not every commit on `main` gets a macOS result.

`ci-cd.yml` also has its own `frontend-and-worker` job (`ubuntu-latest`):
`npm ci`, `npm audit --audit-level=high` (the npm counterpart of the
`cargo audit` above, dev deps included), `npm run lint`, `npm test`, then
stages and executes the worker SEA. `worker-macos` runs only the macOS-specific
part on `macos-15` (stage and execute the SEA, assert the JIT entitlement);
lint and test are not repeated there. `npm-audit-weekly.yml` runs
`npm audit --package-lock-only --audit-level=moderate` every Wednesday (and
on demand), so moderate advisories, which the per-PR gate deliberately
ignores, still surface without failing anyone's PR.

**No CodeQL.** CodeQL has no Rust language support at all (Go, Python,
JS/TS, C/C++, C#, Java/Kotlin, Swift — not Rust). `cargo audit` (dependency
vulnerability scanning, wired into `ci-tauri.yml`) is the closest available
substitute — it is not the same kind of coverage.

## Git workflow

Same as every other repo in this org: branch off `origin/main`, PR required,
Conventional Commits PR title (Release Please parses the title, this repo
squash-merges), full gate before pushing, Hermes review + reply/resolve
every thread before merge.

## Releases

Release Please treats the repository root as the package so it can update the
Node, Tauri, and Rust version files in one release PR. Its generic TOML updater
cannot filter Cargo's `[[package]]` array, so the `Cargo.lock` updater uses the
numeric package index. `npm run check:versions` recalculates that index and
reports the replacement JSONPath if dependency changes reorder the lockfile.

## Conventions

- Rust: `cargo fmt`/`cargo clippy -- -D warnings` are the formatting and lint
  gates — there's no separate typecheck step the way TypeScript has one.
- Keep credentials and process control outside the webview. React receives
  status metadata but never a persisted session token.
- `working-directory: src-tauri` is `ci-tauri.yml`'s default assumption for
  where `Cargo.toml` lives — keep it there rather than restructuring the repo
  layout, or override the input explicitly if you do.

## File size

No tracked source file (`.rs`, `.ts`, `.mjs`, ...; tests included, inline
`#[cfg(test)]` modules too) may exceed 1200 code lines (blank and comment-only
lines excluded). The shared [`filelength`](https://github.com/s3ntin3l8/filelength)
tool enforces it as a ratchet: files already over are recorded in
`.filelength-baseline.json` at their current size and may only shrink, so **new
code goes in a sibling module** (e.g. a new `src-tauri/src/<area>.rs`). A
baseline entry is never raised; after a split run `filelength -update` to lower
or drop it. It runs as the `filelength` pre-commit hook and the `File length` CI
job. Lockfiles, generated code and `.d.ts` files are not measured.
