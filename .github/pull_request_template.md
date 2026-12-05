<!-- Title: Conventional Commits, e.g. `fix(scheduler): park senders on a full inbox`. -->

## What and why

<!-- One or two sentences. Link the issue if there is one. -->

## Checklist

- [ ] `cargo fmt`, `cargo clippy -- -D warnings` and `cargo test` pass
- [ ] A test covers the change (security-relevant changes: a test that fails without it)
- [ ] `unsafe` changes: every block has a `// SAFETY:` comment; run-queue changes pass loom and Miri
- [ ] Public API changes: `byteflow/public-api.txt` regenerated (see CONTRIBUTING.md)
- [ ] `byteflow/CHANGELOG.md` has a line under `[Unreleased]` if users will notice
- [ ] `README.md` and `byteflow/README.md` agree when a user-facing sentence changes
