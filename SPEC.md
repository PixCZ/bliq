# bliq — Zadání a architektura (macOS Yakuake náhrada v Rustu)

## 1. Cíl
Lehký, Metalem akcelerovaný drop-down („Quake / Yakuake“) terminál pro macOS napsaný v Rustu (`winit` + `wgpu` Metal + nativní CoreText glyph atlas), s nízkou spotřebou paměti, podporou více tabů, obnovou relace, linuxovým chováním klávesnice a odkládáním scrollback historie na disk.

## 2. Quake chování a obejití macOS Secure Input
- **Primární spouštění přes IPC (`bliq toggle`)**:
  - Běžící daemon poslouchá na Unix domain socketu (`$TMPDIR/bliq-$USER.sock`) příkazy `toggle`, `show`, `hide`, `new-tab`.
  - Spuštění `bliq toggle` z terminálu nebo macOS Zkratky (Quick Action / Services) přepne viditelnost okna během < 1 ms přes `dispatch_async_f` na hlavní frontu AppKit, a to i ve chvíli, kdy má jiná aplikace zapnutý **Secure Keyboard Entry (Safe Mode)**; vestavěný Carbon hotkey + `bliq toggle` mají automatickou deduplikaci (450 ms okno), takže mohou být aktivní současně bez dvojitého přepnutí.
- **Volitelná vestavěná zkratka + System Hotkey průvodce**: Carbon hotkey (výchozí `F12`) přes `global-hotkey` (živě přenastavitelný v Settings bez restartu) a průvodce **System Hotkey** v samostatném okně Settings pro instalaci macOS Quick Action včetně kontroly hotových kroků.
- **Chování okna (`objc2-app-kit`)**:
  - `NSApplicationActivationPolicy::Accessory` — aplikace nezabírá místo v Docku; ovládání i přes menu-bar ikonu (`tray-icon`).
  - Bezrámečkové okno přes obrazovku (výchozí výška 100 % obrazovky, šířka 100 % `visibleFrame`), otevírá se na monitoru, kde je aktuálně kurzor (`NSEvent::mouseLocation()`).
  - `collectionBehavior = CanJoinAllSpaces | IgnoresCycle | FullScreenAuxiliary | Stationary` a vyšší `windowLevel` (`NSFloatingWindowLevel` / `NSPopUpMenuWindowLevel`) — vysune se i nad full-screen aplikace bez přepínání Spaces.
  - Při zobrazení si uloží předchozí aktivní aplikaci (`NSWorkspace::frontmostApplication`), při skrytí jí vrátí focus.

## 3. GPU renderování, nativní fonty a nízká paměť
- **Instanced Metal renderer (`wgpu 30` + WGSL) + CoreText glyph atlas**:
  - Nativní CoreText + CoreGraphics rasterizují `Monaco` i automatický macOS fallback řetězec (včetně `⏺`, symbolů a plnobarevných `Apple Color Emoji`) do 2048×2048 RGBA8 atlasu na GPU.
  - Celé okno terminálu (buňky, kurzor, výběr i tab bar) se kreslí jedním instanced draw callem; okno **Settings** (`Cmd+,`) se vytváří líně na vyžádání jako samostatné `winit` okno (`egui-winit` + `egui-wgpu` sdílející stejný GPU `Device`/`Queue`) a po zavření se okamžitě uvolní.
  - Při skrytí okna (`orderOut`) se nevykresluje (0 % CPU/GPU).
- **Dvouvrstvý scrollback (`ColdScrollback`) + obnova relace**:
  - V RAM drží každý tab pouze aktivní mřížku + „hot“ historii (výchozí `2000` řádků).
  - Starší řádky se komprimují po 256řádkových blocích přes `lz4_flex` do okamžitě odlinkovaného dočasného souboru v `$TMPDIR` s 4chunkovou LRU cache.
  - Při skrytí (asynchronně) a ukončení se taby, CWD (`proc_pidinfo`), aktivní SSH (`tcgetpgrp` + `sysctl KERN_PROCARGS2`) i poslední scrollback ukládají do `~/.config/bliq/session.toml`.

## 4. Linuxová klávesnice a myš
- `Ctrl/Shift/Ctrl+Shift + Šipky`, `Home/End`, `Shift/Ctrl + F1..F12` → standardní xterm CSI sekvence.
- `Option + Šipky/Backspace/Delete` → skok a mazání po slovech; `Cmd + Backspace/Delete` → smazání řádku; české znaky a `Option` symboly (`@ # [ ] { } | \`) zachovány.
- `Cmd + C` (kopírování nebo `SIGINT`), `Cmd + V` / `Ctrl+Shift+V` (bracketed paste), `Cmd + T/W/1..9` / `Ctrl+Tab` (taby), `Cmd + =/-/0` (zoom), `Cmd + ,` (Settings).
- Plné předávání myši v TUI (`mc`, `htop`, `nvim`, `tmux`; s `Shift` pro výběr textu), alternate-scroll v `less`/`man`, `Option+tažení` blokový výběr a nativní macOS kontextové menu na pravé tlačítko.

## 5. Struktura projektu
- `src/config.rs` — TOML konfigurace (`~/.config/bliq/config.toml`) a seznam shellů z `/etc/shells`
- `src/ipc.rs` — Unix socket server + klient (`bliq toggle|show|hide|new-tab`)
- `src/scrollback.rs` — LZ4 disk-backed `ColdScrollback` + LRU cache
- `src/session.rs` — ukládání a obnova relace (`~/.config/bliq/session.toml`)
- `src/keymap.rs` — linuxové mapování kláves, myši a xterm sekvencí
- `src/macos.rs` — `NSWindow` Quake vlastnosti, schránka, kontextové menu, `proc_pidinfo` CWD / SSH
- `src/glyphs.rs` — macOS CoreText + CoreGraphics glyph atlas (včetně barevných emoji)
- `src/gpu.rs` — `wgpu 30` Metal pipeline a instanced quad renderer
- `src/terminal.rs` — `TerminalTab`, vlastní PTY smyčka, `TabManager`
- `src/app.rs` — `winit` event loop, vstup, tab bar a správa oken
- `src/settings_ui.rs` — líně vytvářené `egui-winit` + `egui-wgpu` okno Settings a System Hotkey průvodce
- `src/main.rs` — CLI (`toggle`/`show`/`hide`/`new-tab`/`--hidden`/`--version`) a spuštění `winit` smyčky
