# bliq

A lightweight, Metal-accelerated Quake / Yakuake drop-down terminal for macOS that tries to behave like a Linux terminal: shortcuts, clipboard and mouse work the way they do on Linux. Written in Rust (`winit` + `wgpu` Metal + native CoreText glyph atlas, `alacritty_terminal`, `objc2-app-kit`).

## Installation (Homebrew)

```sh
brew tap PixCZ/tap
brew trust --formula pixcz/tap/bliq
brew install PixCZ/tap/bliq
```

Homebrew 7 and newer loads formulae from third-party taps only after you trust them, hence the `brew trust` step; it trusts just the `bliq` formula, not the whole tap.

On Apple Silicon, Homebrew installs a prebuilt bottle (a few MB, no Rust toolchain needed). Intel Macs build from source, which pulls in Homebrew's `rust` as a build dependency. Either way Homebrew does not quarantine formulae, so macOS shows no "downloaded from the internet" warning.

Optional post-install steps:

- Add `bliq.app` to `/Applications` and Spotlight (after a `brew upgrade`, bliq repoints this Finder
  alias at the new version when it starts):
  ```sh
  osascript -e 'tell application "Finder" to make alias file to POSIX file "'"$(brew --prefix bliq)"'/bliq.app" at POSIX file "/Applications"'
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

### Why only Homebrew

I chose Homebrew on purpose, and there is no DMG. A downloadable app has to be signed and notarized by Apple, otherwise macOS Gatekeeper blocks it, and that requires a paid Apple Developer Program membership. For a project this small I am not going to pay Apple for that. Homebrew installs formulae without the quarantine flag that triggers that check, whether it downloads a prebuilt bottle or builds bliq from source on your Mac, so nothing needs Apple's signature. That makes it the only practical way to distribute the app.

## Linux Habits That Keep Working

- **Yakuake-style drop-down**: `F12` drops the terminal down over everything and hides it again; by default it also hides when it loses focus.
- **Linux terminal shortcuts**: `Ctrl+Shift+T/W` for tabs, `Ctrl+Shift+C/V` to copy and paste, `Ctrl+Shift+K` to clear scrollback, `Shift+PageUp/PageDown` to scroll. Plain `Ctrl` keys (`Ctrl+D/R/L/W/Z`…, and `Ctrl+C` when nothing is selected) go straight to the shell.
- **Swapped `Ctrl↔Cmd` keyboards**: the `linux_swapped` profile (bliq detects the swap and offers to switch) puts shortcuts back on the physical keys you know from Linux, including `Ctrl+←/→` word jumps and `Shift+←/→` tab switching.
- **Selection is separate from the clipboard**: selecting text does not overwrite the clipboard. Middle-click (or **Paste Selection** in the right-click menu, for trackpads) pastes the last text selected in bliq, as with the X11 primary selection, or the clipboard if you copied something newer.
- **Mouse like xterm**: double-click selects a word, triple-click a line, `Option+drag` a block. In mouse-aware TUI apps (`mc`, `htop`, `nvim`, `tmux`), clicks go to the app; hold `Shift` to select or to open the right-click menu.
- **xterm key sequences** for `Ctrl/Shift/Alt` + arrows, `Home/End`, `PageUp/PageDown` and `F1–F12`, so shell and editor bindings from Linux keep working. Native Czech keyboard input (`@ # [ ] { } | \`) is preserved.

The full list is in [Keyboard Shortcuts](#keyboard-shortcuts).

## Why bliq

bliq was born out of the need of a Linux user who had to switch to macOS for work. It is deliberately a small app with minimal options and settings, built to be insanely fast — a tribute to and philosophical copy of **Yakuake**, which I happily used for years on Arch Linux. I also try to mirror Linux keybindings as closely as possible, so your muscle memory from Linux carries right over.

The name **bliq** (pronounced like the Czech word ***blik***) comes from Czech for a *blink* or a quick *flash* — capturing how a drop-down terminal should feel: appearing and disappearing in the blink of an eye, with a subtle `q` nod to Quake and Yakuake.

## Features
- **Instant GPU rendering (1 draw call)**: custom instanced WGSL shader on `wgpu` Metal + native macOS CoreText/CoreGraphics glyph atlas — supports `Monaco`, system symbols (`⏺`, `●`, `❯`), and full-color `Apple Color Emoji` with zero CPU text-layout overhead.
- **Quake-style drop-down (`objc2-app-kit`)**: borderless full-width overlay on whichever display currently holds the cursor, works even over full-screen apps (`FullScreenAuxiliary | CanJoinAllSpaces`), stays out of the Dock (`Accessory`), and restores focus to the previous app when hidden.
- **Window mode for screen sharing**: right-click → **Show as Window** turns the drop-down, tabs and all, into an ordinary resizable window that stays open, appears in the Dock and `Cmd+Tab` — meant for sharing a single window in Teams or Zoom. Press `F12` again to turn it back into the drop-down.
- **macOS Secure Input workaround ("Safe Mode")**: the built-in live-configurable global hotkey (default `F12`) can run alongside a system-level trigger via the `bliq toggle` IPC command (`$TMPDIR/bliq-$USER.sock`, < 1 ms via the GCD main queue) with automatic double-trigger deduplication (450 ms window). In **Settings → Hotkey**, you can install a native macOS Quick Action in one click and verify each setup step live.
- **Lazy standalone Settings window (`Cmd+,`)**: the main terminal runs in pure `winit` + `wgpu` Metal with zero GUI overhead; opening Settings lazily spawns a separate GPU window using `egui` (`General` + `Hotkey`) and drops it from memory as soon as it is closed.
- **Session restore (`~/.config/bliq/session.toml`)**: persists open tabs (including 50/50 side-by-side splits via `Ctrl+Shift+E` / `Cmd+Shift+E`, switching panes with `Ctrl+Shift+Arrows` or mouse click), current working directories (`proc_pidinfo`), full scrollback history with colors (LZ4 files in `~/.config/bliq/scrollback/`, newest 10 MiB per pane, saved on quit, logout, shutdown and `SIGTERM`), and active `ssh` sessions for automatic reconnection after restart.
- **Low RAM footprint**: keeps only the active screen and the last `2000` lines per tab in memory; older scrollback is compressed in 256-line chunks with **LZ4** into an immediately unlinked temporary file in `$TMPDIR` with a 4-chunk LRU cache. When hidden, the window generates zero GPU load.

## Keyboard Shortcuts

Choose the keyboard profile in **Settings (`Cmd+,`) → General**. With `linux_swapped`, the keys
are the physical keys on a keyboard whose `Ctrl` and `Cmd` are swapped in macOS, so `Super` is the
Windows/Cmd key.

| Action                  | `macos` (default)                   | `linux_swapped`                         |
| ----------------------- | ----------------------------------- | --------------------------------------- |
| Show / hide bliq        | `F12` (set in Settings → Hotkey)    | `F12` (set in Settings → Hotkey)        |
| New tab                 | `Cmd+T`, `Ctrl+Shift+T`             | `Ctrl+Shift+T`                          |
| Close tab               | `Cmd+W`, `Ctrl+Shift+W`             | `Ctrl+Shift+W`                          |
| Next / previous tab     | `Cmd+Shift+→/←`, `Ctrl+(Shift+)Tab` | `Shift+→/←`, `Ctrl+(Shift+)Tab`         |
| Go to tab 1–9           | `Cmd+1…9`                           | `Super+1…9`                             |
| Split side by side      | `Cmd+Shift+E`, `Ctrl+Shift+E`       | `Ctrl+Shift+E`                          |
| Focus left / right pane | `Ctrl+Shift+←/→`, mouse click       | `Ctrl+Shift+←/→`, mouse click           |
| Copy                    | `Cmd+C`¹, `Ctrl+Shift+C`            | `Ctrl+Shift+C`, `Ctrl+C` with selection |
| Paste                   | `Cmd+V`, `Ctrl+Shift+V`             | `Ctrl+V`, `Ctrl+Shift+V`                |
| Paste last selection    | middle-click, menu: Paste Selection | middle-click, menu: Paste Selection     |
| Clear scrollback        | `Cmd+K`, `Ctrl+Shift+K`             | `Ctrl+Shift+K`                          |
| Scroll by page          | `Shift+PageUp/PageDown`             | `Shift+PageUp/PageDown`                 |
| Scroll by line          | mouse wheel                         | `Shift+↑/↓`, mouse wheel                |
| Font size + / − / reset | `Cmd+=` / `Cmd+-` / `Cmd+0`         | `Ctrl+=` / `Ctrl+-` / `Ctrl+0`          |
| Settings                | `Cmd+,`                             | `Ctrl+,`                                |
| Word left / right       | `Option+←/→`                        | `Ctrl+←/→`, `Alt+←/→`                   |
| Delete word back / fwd  | `Option+Backspace/Delete`           | `Ctrl+Backspace/Delete`                 |
| Line start / end        | `Cmd+←/→`                           | `Home` / `End`                          |

¹ Without a selection, `Cmd+C` sends `Ctrl+C` (SIGINT) to the shell.

Other `Ctrl` combinations (`Ctrl+C/D/R/L/W/Q` …) go straight to the shell. In TUI apps with
mouse support (`mc`, `htop`, `nvim`, `tmux`), clicks go to the app as in xterm: hold `Shift` to
select text, and use `Shift`+right-click (or right-click the tab bar) for the context menu.

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (`GPL-3.0-or-later`).
