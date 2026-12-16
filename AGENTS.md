# AGENTS.md

Guide for coding agents working in this repository (`bliq`).
`CLAUDE.md` imports this file; detailed rules live in `.claude/rules/code-style.md` and
`.claude/rules/testing.md`.

## Project

**bliq** is a lightweight, Metal-accelerated Quake-style drop-down terminal for macOS in pure Rust
(`winit` + `wgpu` Metal + native CoreText/CoreGraphics glyph atlas + `alacritty_terminal`).

What users see lives in `README.md` (source build steps in `BUILDING.md`); the original
specification is `SPEC.md` (where code differs, the code wins); architectural history and rationale
live in `DEVLOG.md`.

Core invariants:

- **No panics after bootstrap**: all runtime paths are crash-free; `clippy.toml` and `Cargo.toml`
  deny `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, and `RefCell::borrow`/`borrow_mut`.
- **Lean main terminal, lazy auxiliary UI**: the drop-down terminal renders in a single instanced
  `wgpu` Metal draw call (0 % CPU/GPU when hidden). The `egui` Settings window opens lazily on
  demand sharing `wgpu::Device`/`Queue` and is dropped on close.
- **Zero network/telemetry**: the bliq process itself uses only local PTY + Unix domain socket
  IPC (`$TMPDIR/bliq-$USER.sock`) with no outbound network calls (user programs run inside
  terminal tabs are unrestricted).
- **macOS Secure Input safe**: supports built-in `global-hotkey` alongside system Quick Action
  (`bliq toggle` IPC via GCD main queue) with 450 ms deduplication so both run without
  double-toggling.

## Structure

| Path                          | Purpose                                                                     |
| ----------------------------- | --------------------------------------------------------------------------- |
| `src/main.rs`                 | CLI dispatch (`toggle`, `show`, `hide`, `new-tab`, `--hidden`, `--version`) |
| `src/lib.rs`                  | Crate module exports                                                        |
| `src/app/`                    | `winit` event loop, input, mouse/URLs, search overlay, and GPU renderer     |
| `src/gpu.rs`                  | `wgpu 30` Metal pipeline, WGSL shader, and instanced quad renderer          |
| `src/glyphs.rs`               | Native CoreText + CoreGraphics rasterizer and 2048×2048 RGBA8 glyph atlas   |
| `src/macos.rs`                | AppKit `NSWindow`, Quake positioning, `NSFontPanel`, Quick Action, `proc`   |
| `src/settings_ui.rs`          | Lazy `egui-winit` + `egui-wgpu` Settings window and System Hotkey wizard    |
| `src/terminal.rs`             | `TerminalTab`, PTY I/O loop, `alacritty_terminal`, and `TabManager`         |
| `src/scrollback.rs`           | LZ4 disk-backed `ColdScrollback` with unlinked `$TMPDIR` file and LRU cache |
| `src/session.rs`              | Tab/CWD/SSH/scrollback persistence (`~/.config/bliq/session.toml`)          |
| `src/keymap.rs`               | Linux-style xterm CSI keymap, paste formatting, and mouse event encoding    |
| `src/config.rs`               | TOML config (`~/.config/bliq/config.toml`) and `/etc/shells` lookup         |
| `src/ipc.rs`                  | Unix domain socket IPC server and client                                    |
| `scripts/check.sh`            | Verification gate (`cargo fmt --check`, `clippy -D warnings`, `cargo test`) |
| `scripts/prune-target.sh`     | Prunes superseded `target/` artifacts while keeping active caches warm      |
| `scripts/bundle-app.sh`       | Builds signed `bliq.app` bundle + `.icns` icon and optional `/Applications` |
| `scripts/create-dev-cert.sh`  | One-time self-signed code signing certificate for release bottles           |
| `packaging/homebrew/bliq.rb`  | Source-build Homebrew formula (`bliq.app`, `bin/bliq`, `brew services`)     |
| `packaging/release-notes/`    | User-facing notes per tag (`vX.Y.Z.md`), placed on the GitHub Release       |
| `.github/workflows/`          | CI (`check.sh` + release build) and release (GitHub Release + SBOM)         |
| `.claude/rules/code-style.md` | Style, lint policy, UI paint-path, and file-layout conventions              |
| `.claude/rules/testing.md`    | Verification commands, test scope, and isolation rules                      |

## Working Mode: Write Less Code

Follow Ponytail minimalism and `storytold/artcraft` discipline:

- Map every call site before editing; choose the smallest complete solution using stdlib and
  existing dependencies first. Never add a crate without a clear gap stdlib cannot cover.
- Fix bugs once at the root in shared code rather than duplicating logic or adding special cases.
- Clean-room & honesty: never copy external licensed code incompatibly, never invent unverified
  behavior or numbers, and never report an unrun check as passing.
- `unsafe` belongs strictly in hardware/OS FFI boundaries (`src/macos.rs`, `src/glyphs.rs`,
  `src/terminal.rs`), and every `unsafe` block must carry an accurate `// SAFETY:` comment.
- Keep GUI render paths side-effect free: avoid spawning subprocesses or polling filesystem state
  every frame inside `SettingsWindow::render` or `QuakeApp::render_frame`.

## Dev Loop & Checks

- Quick compile check: `cargo check`
- Full verification gate: `./scripts/check.sh` (`cargo fmt -- --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test`)
- Release binary: `cargo build --release` (`target/release/bliq`)
- Never touch secrets or mutating user state (`~/Library/Services`, `~/.config/bliq`) in unit
  tests; use temp directories.
- Markdown tables: pad cells with spaces so columns align in plain text.

## Release & Distribution

- **GitHub repositories (owner `PixCZ`, license `GPL-3.0-or-later`)**:
  - Main app repo: `https://github.com/PixCZ/bliq` (`main` branch, annotated tags `vX.Y.Z`, GitHub
    Releases).
  - Homebrew tap repo: `https://github.com/PixCZ/homebrew-tap` (`Formula/bliq.rb`, installable via
    `brew install PixCZ/tap/bliq`).
- **Git & GitHub auth hygiene**: before committing or pushing in either `bliq` or `homebrew-tap`,
  verify `gh api user --jq '.login'` returns `PixCZ` and that repo-local git config (`user.name`,
  personal `user.email`, and repo-local `credential.helper` cleared then set to
  `!/opt/homebrew/bin/gh auth git-credential`) is active rather than inherited global config or
  keychain entries. Never embed email addresses in source, docs, or formulas.
- **Release checklist**:
  1. Check crate updates (`cargo update --dry-run --verbose` and direct deps in `Cargo.toml` via
     `cargo info`), apply compatible/supported updates, and bump `version` in `Cargo.toml`.
  2. Verify with `./scripts/check.sh` and `cargo build --release --locked`.
  3. Write `packaging/release-notes/vX.Y.Z.md` (exactly the tag's name; draft it as `next.md` while
     working). The workflow reads it from the tagged commit and puts it above the install section, so
     commit it before tagging. Written for people who use bliq, not developers;
     `packaging/release-notes/v0.1.5.md` is the model:
     - **One theme with a name** as the heading (`## Pick your keyboard`), then a short paragraph on
       what the release means for the user. Not a list of changes.
     - **Two to five bullets**, each a bold benefit plus one plain sentence on what the user notices.
     - **Small fixes in one "Also:" sentence.** Leave out what users cannot notice: refactoring,
       tests, CI, docs, dependency bumps.
     - Then `### Removed` (only when something went away, with what to do instead) and
       `### Updating` (`brew upgrade bliq`, plus anything the user must change by hand).
     - Fits on one screen. No internal names (`alacritty_terminal`, IPC, LZ4); say what it does.
  4. Commit on `main`, create annotated tag `vX.Y.Z`, and push `main` + `vX.Y.Z` to `PixCZ/bliq`.
     The tag triggers `.github/workflows/release.yml`, which creates the GitHub Release (if missing)
     and attaches the CycloneDX SBOM `bliq-X.Y.Z.sbom.json`. Release notes always say that
     installation is via Homebrew only (`brew tap PixCZ/tap`, `brew trust --formula
     pixcz/tap/bliq`, `brew install PixCZ/tap/bliq`; no DMG); keep that when
     editing notes or creating a release by hand.
  5. The same workflow builds the Apple Silicon bottle on `macos-15` from `packaging/homebrew/bliq.rb`
     (the formula's source of truth; edit it, never the tap directly), uploads it to the release,
     and pushes the formula with `url`, `sha256` and the `bottle do` block to `PixCZ/homebrew-tap`.
     That needs the `TAP_TOKEN` secret (fine-grained token, Contents read/write on
     `PixCZ/homebrew-tap` only). Before uploading, it re-signs `bliq.app` in the bottle with the
     self-signed "bliq Dev" certificate (secrets `SIGNING_CERT_P12` + `SIGNING_CERT_PASSWORD`,
     created once by `scripts/create-dev-cert.sh`; never replace it, a new certificate resets
     users' macOS privacy permissions). Re-run for an existing tag with
     `gh workflow run release.yml --repo PixCZ/bliq -f tag=vX.Y.Z`.
  6. The SBOM and the bottle get GitHub build provenance attestations; verify a downloaded file
     with `gh attestation verify <file> -R PixCZ/bliq`.
  7. Run `./scripts/prune-target.sh` after pushing the release to remove superseded build
     artifacts while keeping the active debug and release caches warm.
