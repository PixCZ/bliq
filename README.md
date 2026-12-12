# bliq

bliq is a drop-down terminal emulator for macOS. Press `F12` and it slides down over whatever you are doing; press it again and it is gone.

It is inspired by Quake and Yakuake, written in Rust and rendered on the GPU with Metal. You can use it with the usual macOS shortcuts or with the Linux habits you already have.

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

## Keyboard Profiles & Habits

On first launch, a short setup wizard asks which keyboard profile you want and which key should show and hide bliq. You can change both later in **Settings (`Cmd+,`)**.

- **`macos` (default)**: the usual Terminal.app / iTerm2 shortcuts. `Cmd+C` only copies, `Cmd+D` splits the tab, `Cmd+H` hides bliq.
- **`linux`**: Linux habits on a normal Apple keyboard. `Ctrl+Shift+T/W/C/V` work, `Cmd+C` without a selection sends `Ctrl+C`, `Cmd+D` sends `Ctrl+D`, and middle-click pastes.
- **`linux_swapped`**: for PC keyboards with `Ctrl` and `Cmd` swapped in macOS. bliq detects the swap and puts the shortcuts back on the physical keys you know from Linux and Yakuake.
- **Hides on its own**: by default bliq also hides when it loses focus.
- **Selection & mouse**: in `linux` and `linux_swapped`, selecting text does not touch the clipboard, and middle-click (or **Paste Selection** in the right-click menu) pastes the last selection. Double-click selects a word, triple-click a line, `Option+drag` a block. In mouse-aware TUI apps (`mc`, `htop`, `nvim`, `tmux`), clicks go to the app; hold `Shift` to select or open the right-click menu.
- **xterm key sequences** for `Ctrl/Shift/Alt` + arrows, `Home/End`, `PageUp/PageDown` and `F1–F12`, with native Czech keyboard input (`@ # [ ] { } | \`) preserved.

The full list is in [Keyboard Shortcuts](#keyboard-shortcuts).

## Why bliq

bliq was born out of the need of a Linux user who had to switch to macOS for work. It is deliberately a small app with minimal options and settings, built to be insanely fast — a tribute to and philosophical copy of **Yakuake**, which I happily used for years on Arch Linux. I also try to mirror Linux keybindings as closely as possible, so your muscle memory from Linux carries right over.

The name **bliq** (pronounced /blɪk/, like *blick*, rhyming with *click*) comes from the Czech word ***blik***, meaning a *blink* or a quick *flash* — capturing how a drop-down terminal should feel: appearing and disappearing in the blink of an eye, with a subtle `q` nod to Quake and Yakuake.

## Features
- **Instant GPU rendering (1 draw call)**: custom instanced WGSL shader on `wgpu` Metal + native macOS CoreText/CoreGraphics glyph atlas — supports `SF Mono` (the default, as in Terminal.app), system symbols (`⏺`, `●`, `❯`), and full-color `Apple Color Emoji` with zero CPU text-layout overhead.
- **Quake-style drop-down (`objc2-app-kit`)**: borderless full-width overlay on whichever display currently holds the cursor, works even over full-screen apps (`FullScreenAuxiliary | CanJoinAllSpaces`), stays out of the Dock (`Accessory`), and restores focus to the previous app when hidden.
- **Window mode for screen sharing**: right-click → **Show as Window** turns the drop-down, tabs and all, into an ordinary resizable window that stays open, appears in the Dock and `Cmd+Tab` — meant for sharing a single window in Teams or Zoom. Press `F12` again to turn it back into the drop-down.
- **macOS Secure Input workaround ("Safe Mode")**: the built-in live-configurable global hotkey (default `F12`) can run alongside a system-level trigger via the `bliq toggle` IPC command (`$TMPDIR/bliq-$USER.sock`, < 1 ms via the GCD main queue) with automatic double-trigger deduplication (450 ms window). In **Settings → Hotkey**, you can install a native macOS Quick Action in one click and verify each setup step live.
- **Lazy standalone Settings window (`Cmd+,`)**: the main terminal runs in pure `winit` + `wgpu` Metal with zero GUI overhead; opening Settings lazily spawns a separate GPU window using `egui` (`General` + `Hotkey`) and drops it from memory as soon as it is closed.
- **Session restore (`~/.config/bliq/session.toml`)**: persists open tabs (including 50/50 side-by-side splits), current working directories (`proc_pidinfo`), full scrollback history with colors (LZ4 files in `~/.config/bliq/scrollback/`, newest 10 MiB per pane, saved on quit, logout, shutdown and `SIGTERM`), and active `ssh` sessions for automatic reconnection after restart.
- **Scrollback search & clickable links**: case-insensitive search (`Cmd+F` / `Ctrl+Shift+F`) across both active screen, in-memory history, and LZ4 cold scrollback on disk; `Cmd+click` (or `Ctrl+click` in `linux_swapped`) highlights and opens plain-text URLs and OSC 8 hyperlinks in the default browser.
- **Bell & OSC 9 / OSC 777 notifications**: background tabs show a `🔔` badge when a bell or notification fires; when bliq is hidden or unfocused (and the Mac is unlocked), macOS notifications are delivered respectfully honoring Focus / Do Not Disturb.
- **Close confirmation & IME input**: asks before closing a tab or pane with a running foreground process (`ssh`, `vim`, builds), and supports macOS dead-key composition and system IMEs.
- **Low RAM footprint**: keeps only the active screen and the last `2000` lines per tab in memory; older scrollback is compressed in 256-line chunks with **LZ4** into an immediately unlinked temporary file in `$TMPDIR` with a 4-chunk LRU cache. When hidden, the window generates zero GPU load.

## Keyboard Shortcuts

Choose the keyboard profile in **Settings (`Cmd+,`) → General** (or during the first-launch wizard). With `linux_swapped`, the keys
are the physical keys on a keyboard whose `Ctrl` and `Cmd` are swapped in macOS, so `Super` is the
Windows/Cmd key.

| Action                  | `macos` (default)                                    | `linux`                                          | `linux_swapped`                         |
| ----------------------- | ---------------------------------------------------- | ------------------------------------------------ | --------------------------------------- |
| Show / hide bliq        | `F12` (Settings → Hotkey), `Cmd+H` (hide)            | `F12` (set in Settings → Hotkey)                 | `F12` (set in Settings → Hotkey)        |
| New tab                 | `Cmd+T`                                              | `Cmd+T`, `Ctrl+Shift+T`                          | `Ctrl+Shift+T`                          |
| Close tab / pane        | `Cmd+W`                                              | `Cmd+W`, `Ctrl+Shift+W`                          | `Ctrl+Shift+W`                          |
| Next / previous tab     | `Cmd+Shift+]/[`, `Cmd+Shift+→/←`, `Ctrl+(Shift+)Tab` | `Shift+→/←`, `Cmd+Shift+→/←`, `Ctrl+(Shift+)Tab` | `Shift+→/←`, `Ctrl+(Shift+)Tab`         |
| Go to tab 1–9           | `Cmd+1…9`                                            | `Cmd+1…9`                                        | `Super+1…9`                             |
| Split side by side      | `Cmd+D`, `Cmd+Shift+E`                               | `Cmd+Shift+E`, `Ctrl+Shift+E`                    | `Ctrl+Shift+E`                          |
| Focus left / right pane | `Cmd+Option+←/→`, `Cmd+[/]`, mouse click             | `Ctrl+Shift+←/→`, mouse click                    | `Ctrl+Shift+←/→`, mouse click           |
| Copy                    | `Cmd+C` (with selection)                             | `Cmd+C`¹, `Ctrl+Shift+C`                         | `Ctrl+Shift+C`, `Ctrl+C` with selection |
| Paste                   | `Cmd+V`                                              | `Cmd+V`, `Ctrl+Shift+V`                          | `Ctrl+V`, `Ctrl+Shift+V`                |
| Paste last selection    | menu: Paste Selection (middle-click optional)        | middle-click, menu: Paste Selection              | middle-click, menu: Paste Selection     |
| Clear scrollback        | `Cmd+K`                                              | `Cmd+K`, `Ctrl+Shift+K`                          | `Ctrl+Shift+K`                          |
| Find in scrollback      | `Cmd+F`                                              | `Cmd+F`, `Ctrl+Shift+F`                          | `Ctrl+F`, `Ctrl+Shift+F`                |
| Open URL / link         | `Cmd+click`                                          | `Cmd+click`                                      | `Ctrl+click`                            |
| Scroll by page          | `Cmd+PageUp/PageDown`, `Shift+PageUp/PageDown`       | `Shift+PageUp/PageDown`                          | `Shift+PageUp/PageDown`                 |
| Scroll by line          | `Cmd+↑/↓`, mouse wheel                               | `Shift+↑/↓`, mouse wheel                         | `Shift+↑/↓`, mouse wheel                |
| Font size + / − / reset | `Cmd+=` / `Cmd+-` / `Cmd+0`                          | `Cmd+=` / `Cmd+-` / `Cmd+0`                      | `Ctrl+=` / `Ctrl+-` / `Ctrl+0`          |
| Settings                | `Cmd+,`                                              | `Cmd+,`                                          | `Ctrl+,`                                |
| Word left / right       | `Option+←/→`                                         | `Option+←/→`                                     | `Ctrl+←/→`, `Alt+←/→`                   |
| Delete word back / fwd  | `Option+Backspace/Delete`                            | `Option+Backspace/Delete`                        | `Ctrl+Backspace/Delete`                 |
| Line start / end        | `Cmd+←/→`                                            | `Cmd+←/→`                                        | `Home` / `End`                          |
| Delete to start / end   | `Cmd+Backspace/Delete`                               | `Cmd+Backspace/Delete`                           | `Ctrl+U` / `Ctrl+K` (shell)             |

¹ In `linux`, `Cmd+C` without a selection sends `Ctrl+C` (SIGINT) to the shell. **Settings → General** turns
this on or off in both `linux` and `macos`, where it is off by default.

Other `Ctrl` combinations (`Ctrl+C/D/R/L/W/Q` …) go straight to the shell. In TUI apps with
mouse support (`mc`, `htop`, `nvim`, `tmux`), clicks go to the app as in xterm: hold `Shift` to
select text, and use `Shift`+right-click (or right-click the tab bar) for the context menu.

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (`GPL-3.0-or-later`).
