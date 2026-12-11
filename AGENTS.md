# baton

baton records every coding-agent turn as a git commit and syncs it live between a developer's machines through a server they host. Rust workspace (edition 2024, toolchain pinned to 1.99.0 in `rust-toolchain.toml`). `docs/design.md` is the contract the code is built against; `docs/protocol.md` is the `baton.v1` wire. Where code and design disagree, one is wrong: fix it in the same change.

## Layout

- `crates/baton-core`: library. Turn capture, side-repo store (`store.rs`, `turndoc.rs`), apply/ingest/rewind, redaction (`redact.rs`, `secret_names.rs`, `ignore.rs`), config, wire (`wire.rs`), plugins, history, reports.
- `crates/baton-server`: sync server library (`auth.rs`, `db.rs`, `project.rs`, `session.rs`, `tls.rs`, `admin.rs`).
- `crates/baton-cli`: the `baton` binary. Hook, daemon (`src/daemon/`, including `link/`), `serve`, `pull`, `blame`, `bisect`, `report`.
- `tools/bench`: `baton-bench`, a workspace member for timing the capture path.
- `e2e/`: bash suites (`local`, `sync`, `plugins`, `enroll`, `history`, `report`, `unix`) that drive the real release binary. `contrib/`: example plugins and configs.

## Verify

Run what the flow gate runs (`flows/baton.toml` in roster):

- `cargo fmt --all -- --check`
- `cargo clippy --locked --workspace --all-targets -- -D warnings`
- For code a suite covers: `cargo build --release --locked -p baton-cli`, then `BATON_BIN="$PWD/target/release/baton" bash e2e/<suite>.sh` (`baton.exe` on Windows; the suites `cd` into throwaway repos, so a relative path fails most checks). `sync.sh` opens ports from 28880 up. `unix.sh` checks nothing on Windows.

Write no unit or feature tests. The e2e suites are the real-binary checks.

## Rules

- baton is open source (MIT or Apache-2.0, public repo). Put no private hostnames, addresses, tailnet names, paths, tokens or machine inventory in code, docs, examples or commit messages; the owner's deployment lives outside this repo.
- The agent hook always exits 0, prints nothing and never waits on the network or the daemon.
- baton never writes a user's index, `HEAD`, refs, object store or working tree, except for `rewind --apply`, `pull`, `follow --into` and `bisect`.
- Secrets are redacted before any object is written. A repo's own config can never name a command.
- The server and daemons must speak the same `baton.v1`, and daemons can lag the server. Changes to `wire.rs`, stored formats (`store.rs`, `turndoc.rs`, `db.rs`, `project.rs`), auth, redaction or the toolchain are flow doors: a revert cannot undo them.
- History keeps merge commits; do not squash or linearize it.

## Landing

Continuous flow: land with `ship`. Open no PR and never hand-run `git push`.
