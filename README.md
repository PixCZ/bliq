# Bliq

A lightweight, Metal-accelerated Quake / Yakuake drop-down terminal for macOS written in Rust (`winit` + `wgpu` Metal + native CoreText glyph atlas, `alacritty_terminal`, `objc2-app-kit`).

## Why Bliq

Bliq was born out of the need of a Linux user who had to switch to macOS for work. It is deliberately a small app with minimal options and settings, built to be insanely fast — a tribute to and philosophical copy of **Yakuake**, which I happily used for years on Arch Linux. I also try to mirror Linux keybindings as closely as possible, so your muscle memory from Linux carries right over.

The name **Bliq** (pronounced like the Czech word ***blik***) comes from Czech for a *blink* or a quick *flash* — capturing how a drop-down terminal should feel: appearing and disappearing in the blink of an eye, with a subtle `q` nod to Quake and Yakuake.

## Features
- **Instant GPU rendering (1 draw call)**: custom instanced WGSL shader on `wgpu` Metal + native macOS CoreText/CoreGraphics glyph atlas — supports `Monaco`, system symbols (`⏺`, `●`, `❯`), and full-color `Apple Color Emoji` with zero CPU text-layout overhead.
- **Quake-style drop-down (`objc2-app-kit`)**: borderless full-width overlay on whichever display currently holds the cursor, works even over full-screen apps (`FullScreenAuxiliary | CanJoinAllSpaces`), stays out of the Dock (`Accessory`), and restores focus to the previous app when hidden.
- **macOS Secure Input workaround ("Safe Mode")**: the built-in live-configurable global hotkey (default `F12`) can run alongside a system-level trigger via the `bliq toggle` IPC command (`$TMPDIR/bliq-$USER.sock`, < 1 ms via the GCD main queue) with automatic double-trigger deduplication (450 ms window). In **Settings → Hotkey**, you can install a native macOS Quick Action in one click and verify each setup step live.
- **Lazy standalone Settings window (`Cmd+,`)**: the main terminal runs in pure `winit` + `wgpu` Metal with zero GUI overhead; opening Settings lazily spawns a separate GPU window using `egui` (`General` + `Hotkey`) and drops it from memory as soon as it is closed.
- **Session restore (`~/.config/bliq/session.toml`)**: persists open tabs (including 50/50 side-by-side splits via `Ctrl+Shift+E` / `Cmd+Shift+E`, switching panes with `Ctrl+Shift+Arrows` or mouse click), current working directories (`proc_pidinfo`), scrollback history, and active `ssh` sessions for automatic reconnection after restart.
- **Low RAM footprint**: keeps only the active screen and the last `2000` lines per tab in memory; older scrollback is compressed in 256-line chunks with **LZ4** into an immediately unlinked temporary file in `$TMPDIR` with a 4-chunk LRU cache. When hidden, the window generates zero GPU load.
- **Linux-friendly keyboard & mouse**: two selectable keyboard profiles (`keymap_profile = "macos"` by default, or `"linux_swapped"` for users with `Ctrl↔Cmd` swapped on an external/KVM keyboard, with one-time auto-detection on first launch): xterm CSI sequences (`Ctrl/Shift/Ctrl+Shift + Arrows/Home/End/F1..F12`), `Option+Arrows/BS/Del` or physical `Ctrl+Arrows/BS/Del` word navigation in `linux_swapped`, `Ctrl+D/C/W/R/L/Q` passed straight to the shell, Yakuake shortcuts (`Ctrl+Shift+T/W/C/V/K`, `Shift+Left/Right`, `Shift+Up/Down`, `Shift+PageUp/PageDown`), font zoom (`Cmd/Ctrl + =/-/0`), settings (`Cmd/Ctrl + ,`), full TUI mouse support (`mc`, `htop`, `nvim`, `tmux`, hold `Shift` to select), native right-click context menu, and full preservation of native Czech keyboard input (`@ # [ ] { } | \`).

## Installation (Homebrew)

```sh
brew install PixCZ/tap/bliq
```

Homebrew compiles Bliq from source directly on your machine (automatically installing `rust` as a build dependency), so the resulting app stays Gatekeeper-clean without quarantine warnings.

Optional post-install steps:

- Add `Bliq.app` to `/Applications` and Spotlight (Finder alias preserved across `brew upgrade`):
  ```sh
  osascript -e 'tell application "Finder" to make alias file to POSIX file "'"$(brew --prefix bliq)"'/Bliq.app" at POSIX file "/Applications"'
  ```
- Start hidden in the background automatically at login:
  ```sh
  brew services start bliq
  ```
- Upgrade later:
  ```sh
  brew upgrade bliq
  ```

To build from source or develop locally, see [BUILDING.md](BUILDING.md).

## CLI & IPC Control

```sh
bliq toggle
bliq new-tab
bliq show
bliq hide
bliq quit
bliq --hidden
bliq --version
```

## Binding `bliq toggle` to a System Shortcut (Bypasses Secure Input)
The fastest way is right inside the app: open **Settings (`Cmd+,`) → Hotkey**, where you can install the native **macOS Quick Action** (`~/Library/Services/Toggle Bliq.workflow`) in one click, assign your preferred shortcut (e.g. `F12`), and see live status for each step. Both triggers work side by side without conflicts.

Or manually:
1. Open the macOS **Shortcuts** app and create a new shortcut.
2. Add a **Run Shell Script** action with:
   ```sh
   /opt/homebrew/bin/bliq toggle
   ```
3. In the shortcut details (`i` icon), enable **Use as Quick Action** / **Services**, then assign a global keyboard shortcut in **System Settings → Keyboard → Keyboard Shortcuts → Services**.

## Configuration (`~/.config/bliq/config.toml`)

All fields are optional:

```toml
height_ratio = 1.0
opacity = 0.85
font_family = "Monaco"
font_size = 15.0
color_scheme = "macos_terminal"
keymap_profile = "macos" # or "linux_swapped" if Ctrl↔Cmd are swapped at the OS level
hot_scrollback_lines = 2000
hotkey = "F12"          # or "" to disable the built-in global hotkey
# shell = "/bin/zsh"
term_env = "xterm-256color"
cmd_c_sends_sigint_without_selection = true
hide_on_focus_loss = true
show_menu_bar_icon = false
restore_session = true
restore_ssh_sessions = true
```

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (`GPL-3.0-or-later`).
