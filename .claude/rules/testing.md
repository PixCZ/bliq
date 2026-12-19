# Testing

## Verification Gate

- Run `./scripts/check.sh` after code changes:
  1. `cargo fmt -- --check`
  2. `cargo clippy --all-targets -- -D warnings`
  3. `cargo test`
- Run `cargo build --release` when verifying optimized binary output or binary size.
- Before every release, check dependency updates (`cargo update --dry-run --verbose` +
  `cargo info` for direct crates in `Cargo.toml`), update `Cargo.lock`/`Cargo.toml` where
  compatible, and verify with `./scripts/check.sh` and `cargo build --release --locked`.
- Do not run the live interactive GUI binary from terminal automation; unit-test logic directly and
  report clearly what ran vs. what requires manual GUI testing.

## What to Test

- Config and session TOML parsing, clamping, missing/corrupt fallback, and round-trips (`src/config.rs`, `src/session.rs`).
- Keymap and mouse SGR/legacy encoding edge cases (`src/keymap.rs`) and hotkey spec formatting (`src/app.rs`).
- Cold scrollback LZ4 block compression, readback stitching, and LRU eviction (`src/scrollback.rs`, `src/terminal.rs`).
- CoreText glyph rasterization across ASCII, box/symbol glyphs, emoji, and atlas reset (`src/glyphs/`).
- macOS plist/JSON/shell escaping and `defaults read pbs NSServicesStatus` parsing (`src/platform/macos.rs`).
- IPC round-trip and command parsing (`src/ipc.rs`), GPU struct alignment/quad layout (`src/gpu.rs`).
- Bug fixes: include a unit test covering the regression whenever practical.

## Rules & Isolation

- Never delete, weaken, or `#[ignore]` existing tests just to pass a check.
- Use `std::env::temp_dir()` with cleanup in tests; never read or mutate real user files in
  `~/.config/bliq` or `~/Library/Services`.
- Do not unit-test trivial getters or mock-nothing assertions.
