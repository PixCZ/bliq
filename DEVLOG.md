# bliq Developer Log (DEVLOG)

The project was initially prototyped under the working name QuakeTerm and renamed to **bliq**.

## Architecture Evolution

### 1. Native Metal Drop-Down Core (`winit 0.30` + `wgpu 30` + CoreText)
- **Why**: Early `eframe` rendering felt heavier and slower to resize/open than native GPU
  terminals. Switching the terminal window to pure `winit` + `wgpu` (Metal backend) with a custom
  WGSL shader renders all terminal cells, cursor, selection, and tab bar in **1 instanced draw call**
  and skips rendering when hidden (`orderOut`).
- **Typography & Symbols**: Added native macOS CoreText + CoreGraphics rasterization into a
  2048×2048 RGBA8 texture atlas (`src/glyphs.rs`) with automatic `CTFontCreateForString` fallback so
  box symbols, prompt markers (`●`, `⏺`, `❯`), Czech diacritics, and color `Apple Color Emoji`
  render cleanly.

### 2. Re-entrancy & Zero-Panic Discipline
- **Issue**: A recursive `RefCell::borrow_mut` in AppKit `show`/`hide` state triggered a runtime
  panic.
- **Fix**: Replaced state `RefCell`s with `Cell` / `OnceCell` and banned `RefCell::borrow` and
  `RefCell::borrow_mut` project-wide via `clippy.toml` alongside strict `unwrap_used`/`panic` lints
  in `Cargo.toml`.

### 3. Cold Scrollback & Session Persistence
- **Memory & Disk**: Active screen + hot history (`hot_scrollback_lines`) stay in RAM; older lines
  compress in 256-row LZ4 chunks into an immediately unlinked temporary file in `$TMPDIR` with a
  4-chunk LRU cache (`src/scrollback.rs`).
- **Restore**: On hide (async) and exit, open tabs, shell CWD (`proc_pidinfo`), active `ssh`
  commands (`tcgetpgrp` + `sysctl KERN_PROCARGS2`), and recent scrollback lines save to
  `~/.config/bliq/session.toml` (`src/session.rs`).

### 4. Lazy `egui` Settings Window, System Hotkey & Native Font Picker
- **Design**: Kept the terminal window free of GUI toolkit overhead while rendering **Settings**
  (`Cmd+,`) in a dedicated lazy `winit` window using `egui-winit` + `egui-wgpu` sharing `GpuState`'s
  `Device`/`Queue` (`src/settings_ui.rs`). Closing Settings drops the window and its GPU surface.
- **Z-order & Positioning**: Elevated Settings (`NSFloatingWindowLevel + 1`, centered on cursor
  screen) above the bliq window (`NSFloatingWindowLevel`) and prevented focus-loss auto-hide while
  Settings is open.
- **Secure Input Bypass**: Added the **System Hotkey** tab guiding built-in macOS Quick Action setup
  with live step completion (`defaults read pbs NSServicesStatus`) and 450 ms deduplication between
  Carbon `global-hotkey` and Unix socket `bliq toggle` IPC.
- **Full Font Chooser**: Added configurable `font_family` (`Config`) and native macOS
  `NSFontPanel` integration (`src/macos.rs`, `NSFloatingWindowLevel + 2`) for live selection of any
  installed font family, weight, and point size.

### 5. Keyboard Profiles & One-Time Ctrl/Cmd Swap Detection
- **Design**: Kept macOS shortcuts (`KeymapProfile::Macos`) as the default while adding full
  Linux / Yakuake emulation (`KeymapProfile::LinuxSwapped`, `src/keymap.rs`, `src/config.rs`) for
  users who swap `Ctrl`/`Cmd` in macOS System Settings (e.g. shared KVM keyboards).
- **One-Time Detection**: Added `macos::has_ctrl_cmd_modifier_swap` /
  `parse_ctrl_cmd_modifier_swap` (`src/macos.rs`) reading `defaults -currentHost read -g` once on
  startup to detect non-identity `Ctrl -> Cmd` HID mappings and show a single dismissible banner in
  `SettingsWindow` (`ctrl_cmd_swap_prompt_dismissed`).
- **Full Terminal Control**: Un-swaps `cmd`/`ctrl` back to physical Linux modifiers in
  `LinuxSwapped` mode (mapping `Ctrl+Arrows/BS/Del` to `ESC b/f/DEL/d` outside `alt_screen` for
  out-of-the-box macOS `zsh`/SSH compatibility, and `Shift+Left/Right` to Yakuake tab switching),
  disabled `winit`'s default macOS menu (`with_default_menu(false)` in `src/main.rs`) so
  `Cmd+Q`/`Cmd+H` (physical `Ctrl+Q`/`Ctrl+H`) reach the PTY, fixed `Cmd+Shift+=` zoom and
  `Ctrl+Shift+C` no longer falling back to `SIGINT`, and replaced Unicode `↔` with ASCII
  `Ctrl/Cmd` for `egui`'s built-in font.

### 6. Rendering Precision, Profiles, Color Schemes, Onboarding & PTY Isolation
- **Integer-Snapped Baseline & Glyph Bounds** (`src/glyphs.rs`): Fixed vertical 1–2 px baseline
  jitter (`u`, `b`, `o`, `k`) caused by fractional `bbox.origin.y` mixing with `.ceil()` bitmap
  height and `FilterMode::Nearest`. Glyphs now snap bitmap bounds (`floor`/`ceil`) and compute exact
  integer top-down `baseline_in_bitmap` offsets (`glyph_baselines_align_consistently` regression
  test).
- **Monospace Filter & Built-in SF Mono** (`src/macos.rs`, `src/glyphs.rs`, `src/settings_ui.rs`):
  Added `available_monospace_fonts()` (`NSFontTraitMask::FixedPitchFontMask`, non-italic) plus
  explicit `SF Mono` alias resolution (`resolve_coretext_font_name` →
  `.AppleSystemUIFontMonospaced-*`) since macOS hides SF Mono from `NSFontPanel`, alongside the
  **All Fonts...** native dialog.
- **Color Scheme Profiles** (`src/config.rs`, `src/terminal.rs`, `src/app.rs`, `src/settings_ui.rs`):
  Replaced static ANSI colors with switchable `ColorScheme` presets (`macOS Terminal` default,
  `iTerm2 Default` extracted from plist, `Yakuake Breeze`) supporting live switching in Settings.
- **Zero-Gap Box Drawing Quads** (`src/gpu.rs`, `src/app.rs`): Added `GpuState::push_box_drawing`
  rendering Unicode Box Drawing (`U+2500..=U+257F`, including single, heavy, double, and mixed `mc`
  junctions) and Block Elements (`█ ▀ ▄ ▌ ▐`) as exact pixel-snapped cell-edge quads instead of font
  glyphs so `mc`, `htop`, `tmux`, and `nvim` borders connect seamlessly across rows.
- **Initial Startup Focus** (`src/app.rs`): Called `macos::show()` on initial visible launch so the
  `Accessory`-policy app immediately claims key focus instead of typing into the previous app.
- **Unified Hotkey Tab, Onboarding & System Settings Z-Order** (`src/settings_ui.rs`, `src/config.rs`,
  `src/macos.rs`, `src/app.rs`): Consolidated hotkey recording and Quick Action setup into one
  **Hotkey** tab; added `onboarding_completed` first-launch prompt and kept Settings defaulting to
  **Hotkey** while Quick Action setup is incomplete; hid the floating terminal and lowered Settings
  to `NSNormalWindowLevel` when launching System Settings so Keyboard Shortcuts pops cleanly in
  front.
- **PTY Environment Isolation** (`src/terminal.rs`): Explicitly set `TERM_PROGRAM=bliq`,
  `TERM_PROGRAM_VERSION`, and cleared inherited `TERM_SESSION_ID` in child PTYs so launching from
  `Terminal.app` no longer triggers `/etc/zshrc_Apple_Terminal` session-restore errors.

### 7. Naming (`bliq`) & Homebrew Distribution Strategy
- **Naming (`QuakeTerm` → `bliq`)**: Dropped *Quake* (trademark & GitHub collisions), *Yaku*
  (conflicts with `yakulang.com` CLI translator and `Yaak`), and *Blik* (Polish BLIK payment
  system). Chose **`bliq`** (lowercase crate, binary, CLI, config/socket paths, and GitHub repos
  `bliq` + `homebrew-tap`; **`bliq`** in macOS UI and `Toggle bliq.workflow`) — a 4-letter,
  single-syllable blend of Czech *blik* and `q` (Quake/Yakuake tribute), verified collision-free
  on `formulae.brew.sh`, `crates.io`, and macOS terminals. Kept internal drop-down pattern names
  (`QuakeApp`, `MacQuakeWindow`) untouched.
- **Why Source-Built Personal Homebrew Tap**: Avoids the $99/year Apple Developer Program fee
  while staying Gatekeeper-clean — binaries compiled locally by `brew` receive no
  `com.apple.quarantine` attribute and are ad-hoc signed automatically on Apple Silicon (unlike
  unsigned pre-built Casks/releases). Two lowercase public repos (`<owner>/bliq` and
  `<owner>/homebrew-tap`) work immediately without `homebrew-core` notability requirements.
- **Homebrew-Readiness Plumbing** (`.gitignore`, `src/main.rs`, `src/settings_ui.rs`): Removed
  `Cargo.lock` from `.gitignore` so `cargo build --release --locked` succeeds reproducibly; added
  `--version`/`-V` for CLI ergonomics and Homebrew `test do`; added `homebrew_linked_candidate`
  / `stable_exe_path` so Quick Action rewrites versioned Cellar paths (`.../Cellar/bliq/<ver>/...`)
  to `<prefix>/bin/bliq` and survives `brew upgrade`.

### 8. macOS App Bundle, Source-Build Homebrew Distribution & Tray-Free Mode
- **App Bundle & Icon** (`assets/AppIcon.png`, `assets/AppIcon.icns`, `scripts/bundle-app.sh`):
  Added a 1024×1024 macOS squircle icon and a single reusable bundler script producing `bliq.app`
  with `LSUIElement = true` (no Dock bounce), `NSHighResolutionCapable`, and ad-hoc `codesign`,
  supporting local `/Applications` installs (`--install`) as well as Homebrew prefix builds.
- **Source-Build Homebrew Formula** (`packaging/homebrew/bliq.rb`): Chose user-side compilation
  via Homebrew Formula (`depends_on "rust" => :build`) rather than signed/notarized binary Cask
  distribution; builds `prefix/"bliq.app"` using `scripts/bundle-app.sh`, symlinks `bin/bliq`
  (which `stable_exe_path` already preserves across `brew upgrade` for Quick Action), provides
  `brew services start bliq` (`process_type :interactive`, `--hidden`) for automatic login startup,
  and recommends a Finder alias to `#{opt_prefix}/bliq.app` in `/Applications` for Spotlight
  indexing that survives upgrades.
- **Opt-In Menu Bar Icon & Single-Instance Daemon** (`src/config.rs`, `src/app.rs`,
  `src/settings_ui.rs`, `src/ipc.rs`, `src/main.rs`): Changed the menu bar tray icon to opt-in
  (`show_menu_bar_icon = false` default, live-toggleable in Settings) to avoid crowding the macOS
  menu bar; added single-instance socket detection on startup so opening `bliq.app` from
  Spotlight/Applications reveals the running daemon instead of spawning a duplicate; added
  `Quit bliq` to the right-click context menu and `bliq quit` IPC command so the daemon can be
  cleanly exited without a tray icon.
