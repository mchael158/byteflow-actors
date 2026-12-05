# Contributing to Byteflow

Thanks for taking the time. Bug reports, examples, docs fixes and code are
all welcome.

## 60-second setup

```console
git clone https://github.com/mchael158/byteflow-actors
cd byteflow-actors
cargo test                                  # about a minute on a laptop
cargo run --example ping_pong
cargo run --bin byteflow -- demo ping-pong
```

`rust-toolchain.toml` pins the toolchain CI uses for development. The
library itself builds on Rust 1.88 or newer with default features.

> **Windows + Git Bash:** if linking fails with `link: missing operand`,
> Git's coreutils `link` is shadowing MSVC's `link.exe`. Run cargo from
> PowerShell or `cmd`, or put the MSVC tools first on `PATH`.

## What CI checks

Run these before opening a pull request. They are the same commands as
[`.github/workflows/ci.yml`](.github/workflows/ci.yml):

```console
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
cargo deny check                      # cargo install cargo-deny
```

CI also runs these jobs; run the ones that match what you touched:

| Job | When it matters | Command |
|-----|-----------------|---------|
| loom | `scheduler/runqueue/` | `RUSTFLAGS="--cfg loom" cargo test -p byteflow-actors --lib --release loom_` |
| Miri | `scheduler/runqueue/` | `cargo +nightly-2026-12-04 miri test -p byteflow-actors --lib scheduler::runqueue` |
| fuzz | decoder, verifier, assembler, transport, VM | see [`byteflow/fuzz/README.md`](byteflow/fuzz/README.md) |
| public API | any `pub` change | see [Public API](#public-api) below |
| semver | any `pub` change | `cargo semver-checks -p byteflow-actors` |
| coverage | — | `cargo llvm-cov --workspace --all-features` |

Use a separate `CARGO_TARGET_DIR` for loom and Miri (for example
`target/loom`), or they rebuild everything each time you switch.

## House rules

- **No `unwrap` / `expect` in library code.** Clippy denies them. Return a
  `Result`, or fail closed with a `Trap` / `Fault`. Tests may opt out with
  `#![allow(clippy::unwrap_used, clippy::expect_used)]`.
- **`unsafe` is confined** to the Cranelift backend (`feature = "jit"`) and
  the Chase-Lev run queue (`scheduler/runqueue/chase_lev.rs`). Every
  `unsafe` block carries a `// SAFETY:` comment saying why it is sound;
  Clippy enforces that. A change to the run queue must pass loom and Miri.
- **Document public items.** `missing_docs` is on for the workspace. Files
  that predate it carry an explicit `#![allow(missing_docs)]` ("docs
  ratchet"); when you finish documenting one, delete its allow. New files
  never get one.
- **No new runtime dependencies** without discussing it in an issue first.
  Default builds depend on `getrandom` only.
- **Opcodes and std native indices are append-only.** Compiled `.bf` modules
  embed them, so renumbering one breaks every module in the wild.
- **Security-relevant changes** (verifier, capabilities, quotas, mailbox
  bounds) need a test in `tests/` that fails without the change.
- **README:** keep the top-level `README.md` and `byteflow/README.md` in
  agreement when a user-facing sentence changes.
- **README code is tested.** Every `rust` block in the README runs as a
  doctest (`cargo test --doc`), so keep each one a complete program.

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/):
`type(scope): summary`, where `type` is one of `feat`, `fix`, `perf`,
`refactor`, `docs`, `test`, `ci`, `build`, `chore` or `revert`, and `!`
after the scope marks a breaking change. Pull requests are squash-merged
with the PR title as the commit subject, and CI checks the title.

Say what changed and why, in the imperative mood, so the history explains
itself:

```text
fix(mailbox): park every sender instead of failing past capacity

A fan-in with more than 2 × capacity senders in flight finalized the
extras with `waiting senders full`, and the collector hung. Parked
senders are existing flows whose hops are charged to their own quota,
so max_flows already bounds the waiter list.
```

Use the area as the scope (`vm`, `scheduler`, `jit`, `cli`, `transport`).
Please avoid ticket-only messages such as `FIX:1234`. Put the ticket in the
body instead.

## Public API

[`byteflow/public-api.txt`](byteflow/public-api.txt) lists every public
item. CI regenerates it and fails on any difference, so API changes are
visible in review. After an intended change, regenerate it and commit the
result with a CHANGELOG line:

```console
cargo install cargo-public-api
cargo +nightly-2026-12-04 public-api -p byteflow-actors --all-features -sss > byteflow/public-api.txt
```

## Releasing

1. Move the `[Unreleased]` notes in `byteflow/CHANGELOG.md` under
   `## [X.Y.Z] — date` and bump `version` in the root `Cargo.toml`.
2. Merge that, then tag the merge commit: `git tag vX.Y.Z && git push origin vX.Y.Z`.
3. [`release.yml`](.github/workflows/release.yml) checks that the tag, the
   version and the CHANGELOG agree, runs the tests, publishes to crates.io
   through Trusted Publishing, and creates the GitHub release from the
   CHANGELOG section.

## Changelog

User-visible changes get a line under `## [Unreleased]` in
[`byteflow/CHANGELOG.md`](byteflow/CHANGELOG.md), in the matching
`Added` / `Changed` / `Fixed` / `Breaking` section.

## Reporting a security issue

Please do not open a public issue for a sandbox escape, verifier bypass or
capability leak. Use GitHub's private vulnerability reporting on this
repository instead
(**Security → Report a vulnerability**).
