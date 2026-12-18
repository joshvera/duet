# AGENTS.md

Engineering guidance for agents working in this repository. Read this alongside
`docs/design.md` and the code before making changes.

## Priorities

- Keep changes small, explicit, and focused on the root cause.
- Preserve user and other agents' changes. Never revert unrelated edits.
- Security first: this tool exposes live terminals. Default-deny writes, keep
  the human supervisor in the loop, and treat all terminal output and guest
  input as untrusted.
- Protect protocol compatibility and bounded resource use (scrollback, queues,
  connections, token lifetimes).
- Add regression tests for changed behavior and report what was actually verified.

## Architecture

`duet` runs an agent in a local PTY and shares it through a relay. Guests are
humans or agents; agents connect through a per-session MCP endpoint. See
`docs/design.md` for roles, flow, and milestones, and update it when the
design changes.

- Keep dependency direction from CLI to relay to protocol. `duet-protocol` holds
  wire types and access policy only: no I/O, no async runtime.
- Keep action policy in `duet_protocol::Mode::decide` / `decide_as` and tailnet
  admission in `duet_protocol::identity::admit_tailnet`. Gather facts in the CLI.
- **File size limit: 1,000 lines**, tests included. Split by responsibility.
- Keep `lib.rs` and `main.rs` for wiring; put logic in sibling modules.
- Keep APIs narrow: private by default, `pub(crate)` where needed.
- Define shared types once in the lowest layer. Match on types, never strings.
- Do not add a crate, runtime, or speculative abstraction without a concrete need.

## Rust

- Add dependencies to `[workspace.dependencies]` in the root `Cargo.toml` and
  reference them with `{ workspace = true }`. Use the latest crates.io version.
- `anyhow` for the binary, `thiserror` for libraries. Propagate with `?`.
- Never `.unwrap()` or `.expect()` in production; workspace lints deny them.
- Wrap tokens and secrets in `secrecy::SecretString` with a redacting `Debug`.
  Compare tokens in constant time and store only their hashes on the relay.
- Async all the way down; never `block_on` inside async code.
- Prefer crates over subprocesses, guard clauses over nesting, iterators over loops.
- Use `tracing` for logs: `debug!` for expected states, `warn!` only for the unexpected.

## Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Run quick, relevant checks (under ten seconds each). For docs, review commands
and paths and run `git diff --check`.

## Git And Handoff

Conventional commits: `feat|fix|docs|refactor|test|chore(scope): description`.
Commit subjects should describe the user-visible change; add a body for fixes
and non-obvious changes. If signing needs a hardware key, never disable it:
stop and wait for the maintainer.

Commit, push, or open a PR only when requested. Never commit credentials or
private terminal output. At handoff, report what changed, which checks ran,
and what remains unverified.
