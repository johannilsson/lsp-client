# lsp-client — notes for Claude (and humans)

A command line that asks language servers questions, through a daemon that keeps a server
running per workspace. `README.md` is the reference for the commands; keep it in step.

## Commands
- `cargo test` — everything. `tests/integration.rs` runs rust-analyzer, which comes with the
  pinned toolchain; `tests/generic_server.rs` needs python3; `tests/kotlin_lsp.rs` skips
  itself without `kotlin-lsp` on `PATH`.
- `cargo clippy --all-targets` — zero warnings; CI runs it with `-D warnings`.
- No `cargo fmt`: this code has never been run through rustfmt, which would rewrite most of
  it. Match the code around you.

## Rust style
`[lints]` in `Cargo.toml` checks the mechanical rules. These are the ones it cannot check.
Some older code predates them; new code, and code you change anyway, follows them:
- Types hold only what can be true. When some fields apply to only some kinds, use an enum
  with a variant per kind, not fields that other kinds leave empty or fill with a default.
- A flag with two meanings is a two-variant enum (`CallDirection::Incoming`), not a `bool`
  argument. A state is an enum, not a string or `0`/`1`/`2`.
- Name what a struct field, return value or type alias holds: use a small struct, not a
  positional tuple such as `(u32, usize)` or `Vec<(usize, String)>`.
- Write each rule once. Something that appears twice, such as reading a position out of an
  answer or framing a message, becomes a function both places call, tests included.
- Unwrap something the code guarantees with `expect("why it holds")`, never a bare
  `unwrap()` or a silent fallback. What a server, a file or a user sends is not guaranteed:
  handle its absence, and make a fallback there one the reader of the output can recognise.
- No pointer arithmetic to find offsets: keep track of them while splitting.
- A closure passed to `map` computes a value and does not change outer variables; use a loop
  or a fold for that.
- Identical impls that differ only in their type come from a `macro_rules!` or default
  methods (as in `ServerProfile`), not copies.
- To silence a lint on one item, use `#[expect(clippy::…, reason = "…")]`, not `#[allow]`.
  A lint allowed for the whole crate goes in `[lints]`, with a comment saying why.
