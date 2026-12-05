# Code Style

## General

- Formatting is handled by `rustfmt` (`rustfmt.toml`: 100 columns, Unix LF, 2024 edition). Do not
  hand-format against `rustfmt`.
- Prefer `use` imports over repeated inline module paths; alias name collisions cleanly.
- Comments explain **why** (invariants, AppKit/CoreText subtleties, safety), not **what**.
- Keep names aligned with current design; when replacing an implementation, remove stale fields,
  constants, and comments too.

## Rust & Lints

- Logging only via `log` macros (`error!`, `warn!`, `info!`, `debug!`). Reserve `println!` /
  `eprintln!` for CLI subcommand output or pre-logger startup errors.
- Avoid panics outside tests. `[lints.clippy]` in `Cargo.toml` denies `unwrap_used`, `expect_used`,
  `panic`, `todo`, `unimplemented`, `indexing_slicing`, `await_holding_lock`,
  `let_underscore_future`, `clone_on_copy`, `needless_return`, `redundant_field_names`,
  `undocumented_unsafe_blocks`, and `disallowed_methods`.
- `clippy.toml` forbids `RefCell::borrow` and `RefCell::borrow_mut`; use `try_borrow` /
  `try_borrow_mut`, `Cell`, or `OnceCell` so AppKit delegate callbacks cannot panic on re-entrancy.
- Prefer fixing lints directly. If an exception is truly required, use
  `#[expect(..., reason = "...")]` (or `#[allow]` only for `cfg`-specific cases with a comment).
- Every `unsafe` block requires a specific `// SAFETY:` comment documenting the upheld invariant.

## UI & Paint Paths

- Both the main terminal renderer (`src/gpu.rs`) and `SettingsWindow::render` (`src/settings_ui.rs`)
  draw on UI redraws: do not perform shell commands (`defaults`, `pbs`) or disk writes per frame.
  Query external state only on open, focus gain, or explicit button clicks and cache the result.
- Keep auxiliary macOS panels (`SettingsWindow`, `NSFontPanel`) properly layered above the floating
  Quake window without breaking focus restoration on close.

## File Layout

Read top to bottom:

1. Module doc (`//!`) and imports
2. Constants
3. Types (`struct` / `enum`)
4. Constructors and public API, then private helpers (grouped by responsibility)
5. `#[cfg(test)] mod tests` last
