use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
#[cfg(unix)]
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static PRIVATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColorScheme {
    #[default]
    MacosTerminal,
    Iterm2,
    YakuakeBreeze,
}

#[derive(Debug, Clone, Copy)]
pub struct ColorPalette {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub tab_bar_bg: [u8; 3],
    pub tab_active_bg: [u8; 3],
    pub tab_inactive_bg: [u8; 3],
    pub selection_bg: [u8; 3],
    pub cursor: [u8; 3],
    pub cursor_block: [u8; 3],
    pub ansi_16: [[u8; 3]; 16],
}

impl ColorPalette {
    /// Returns whether the background color is perceptually dark (ITU-R BT.601 luma < 128).
    pub const fn is_dark(&self) -> bool {
        let [r, g, b] = self.bg;
        (299u32 * (r as u32) + 587u32 * (g as u32) + 114u32 * (b as u32)) < 128_000
    }
}

const MACOS_TERMINAL_PALETTE: ColorPalette = ColorPalette {
    fg: [244, 244, 244],
    bg: [0, 0, 0],
    tab_bar_bg: [28, 28, 30],
    tab_active_bg: [58, 58, 62],
    tab_inactive_bg: [38, 38, 42],
    selection_bg: [82, 130, 200],
    cursor: [244, 244, 244],
    cursor_block: [120, 120, 126],
    ansi_16: [
        [0, 0, 0],
        [153, 0, 0],
        [0, 166, 0],
        [153, 153, 0],
        [0, 0, 178],
        [178, 0, 178],
        [0, 166, 178],
        [191, 191, 191],
        [102, 102, 102],
        [230, 0, 0],
        [0, 217, 0],
        [230, 230, 0],
        [0, 0, 255],
        [230, 0, 230],
        [0, 230, 230],
        [230, 230, 230],
    ],
};

// ColorSync sRGB equivalents of iTerm2 Default's macOS Calibrated (Generic RGB) colors,
// since wgpu renders directly to sRGB `Bgra8Unorm`.
const ITERM2_PALETTE: ColorPalette = ColorPalette {
    fg: [199, 199, 199],
    bg: [0, 0, 0],
    tab_bar_bg: [24, 24, 26],
    tab_active_bg: [54, 54, 60],
    tab_inactive_bg: [34, 34, 38],
    selection_bg: [193, 222, 255],
    cursor: [199, 199, 199],
    cursor_block: [199, 199, 199],
    ansi_16: [
        [0, 0, 0],
        [201, 27, 0],
        [0, 194, 0],
        [199, 196, 0],
        [2, 37, 199],
        [202, 48, 199],
        [0, 197, 199],
        [199, 199, 199],
        [104, 104, 104],
        [255, 110, 103],
        [95, 250, 104],
        [255, 252, 103],
        [104, 113, 255],
        [255, 119, 255],
        [96, 253, 255],
        [255, 255, 255],
    ],
};

const YAKUAKE_BREEZE_PALETTE: ColorPalette = ColorPalette {
    fg: [252, 252, 252],
    bg: [35, 38, 39],
    tab_bar_bg: [49, 54, 59],
    tab_active_bg: [61, 68, 75],
    tab_inactive_bg: [39, 43, 47],
    selection_bg: [61, 174, 233],
    cursor: [252, 252, 252],
    cursor_block: [61, 174, 233],
    ansi_16: [
        [35, 38, 39],
        [237, 21, 21],
        [17, 209, 22],
        [246, 116, 0],
        [29, 153, 243],
        [155, 89, 182],
        [26, 188, 156],
        [252, 252, 252],
        [127, 140, 141],
        [192, 57, 43],
        [28, 220, 154],
        [253, 188, 75],
        [59, 166, 244],
        [155, 89, 182],
        [22, 160, 133],
        [255, 255, 255],
    ],
};

impl ColorScheme {
    pub const ALL: [Self; 3] = [Self::MacosTerminal, Self::Iterm2, Self::YakuakeBreeze];

    pub const fn label(self) -> &'static str {
        match self {
            Self::MacosTerminal => "macOS Terminal",
            Self::Iterm2 => "iTerm2 Default",
            Self::YakuakeBreeze => "Yakuake Breeze",
        }
    }

    pub const fn palette(self) -> &'static ColorPalette {
        match self {
            Self::MacosTerminal => &MACOS_TERMINAL_PALETTE,
            Self::Iterm2 => &ITERM2_PALETTE,
            Self::YakuakeBreeze => &YAKUAKE_BREEZE_PALETTE,
        }
    }

    pub const fn to_u8(self) -> u8 {
        match self {
            Self::MacosTerminal => 0,
            Self::Iterm2 => 1,
            Self::YakuakeBreeze => 2,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Iterm2,
            2 => Self::YakuakeBreeze,
            _ => Self::MacosTerminal,
        }
    }

    pub const fn is_dark(self) -> bool {
        self.palette().is_dark()
    }

    /// DSR response payload for `CSI ? 996 n` and `CSI ? 2031 h` dark/light mode reporting.
    pub const fn color_scheme_report_bytes(self) -> &'static [u8] {
        if self.is_dark() {
            b"\x1b[?997;1n"
        } else {
            b"\x1b[?997;2n"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeymapProfile {
    #[default]
    Macos,
    Linux,
    LinuxSwapped,
}

impl KeymapProfile {
    pub const ALL: [Self; 3] = [Self::Macos, Self::Linux, Self::LinuxSwapped];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Macos => "macOS (Apple native)",
            Self::Linux => "Linux (Standard Mac keyboard)",
            Self::LinuxSwapped => "Linux / Yakuake (Ctrl/Cmd swapped)",
        }
    }

    /// One-line summary shown in the setup wizard and Settings; the full list is in README.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Macos => {
                "Terminal.app / iTerm2 conventions: Cmd+C only copies, Cmd+D splits, Cmd+H hides."
            }
            Self::Linux => {
                "Linux habits on an Apple keyboard: Ctrl+Shift+T/W/C/V, Cmd+C without a selection sends Ctrl+C, Cmd+D sends Ctrl+D, middle-click pastes."
            }
            Self::LinuxSwapped => {
                "PC keyboard with Ctrl↔Cmd swapped in macOS: Linux keys on their physical places (Ctrl+C/V, Ctrl+Shift+T/W, Shift+←/→ tabs, Ctrl+←/→ words)."
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub height_ratio: f32,
    pub opacity: f32,
    pub font_family: String,
    pub font_size: f32,
    pub color_scheme: ColorScheme,
    pub keymap_profile: KeymapProfile,
    pub ctrl_cmd_swap_prompt_dismissed: bool,
    pub hot_scrollback_lines: usize,
    pub hotkey: Option<String>,
    pub shell: Option<String>,
    pub term_env: String,
    pub cmd_c_sends_sigint_without_selection: bool,
    pub middle_click_paste: bool,
    pub hide_on_focus_loss: bool,
    pub show_menu_bar_icon: bool,
    pub restore_session: bool,
    pub restore_ssh_sessions: bool,
    pub notifications: bool,
    pub onboarding_completed: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            height_ratio: 1.0,
            opacity: 0.85,
            font_family: "SF Mono".to_owned(),
            font_size: 14.0,
            color_scheme: ColorScheme::default(),
            keymap_profile: KeymapProfile::default(),
            ctrl_cmd_swap_prompt_dismissed: false,
            hot_scrollback_lines: 2000,
            hotkey: Some("F12".to_owned()),
            shell: None,
            term_env: "xterm-256color".to_owned(),
            cmd_c_sends_sigint_without_selection: false,
            middle_click_paste: false,
            hide_on_focus_loss: true,
            show_menu_bar_icon: false,
            restore_session: true,
            restore_ssh_sessions: true,
            notifications: true,
            onboarding_completed: false,
        }
    }
}

/// Lists valid login shells from `/etc/shells` (deduplicated, existing binaries only).
pub fn available_shells() -> Vec<String> {
    let mut shells = Vec::new();
    let Ok(contents) = fs::read_to_string("/etc/shells") else {
        return shells;
    };
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if Path::new(trimmed).exists() && !shells.iter().any(|s| s == trimmed) {
            shells.push(trimmed.to_owned());
        }
    }
    shells
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".config")
                    .join("bliq")
                    .join("config.toml")
            })
    }

    pub fn load() -> Self {
        Self::default_path().map_or_else(Self::default, |path| Self::load_from(&path))
    }

    pub fn load_from(path: &Path) -> Self {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                log::warn!("Failed to read config {}: {err}", path.display());
                return Self::default();
            }
        };

        match toml::from_str::<Self>(&contents) {
            Ok(cfg) => cfg.clamped(),
            Err(err) => {
                log::warn!("Failed to parse config {}: {err}", path.display());
                Self::default()
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::default_path() else {
            return Err(std::io::Error::new(
                ErrorKind::NotFound,
                "HOME environment variable is not set",
            ));
        };
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let body = toml::to_string_pretty(&self.clone().clamped())
            .map_err(|err| io::Error::other(err.to_string()))?;
        write_private_file(path, &body)
    }

    pub fn apply_keymap_profile(&mut self, profile: KeymapProfile) {
        self.keymap_profile = profile;
        let linux_style = !matches!(profile, KeymapProfile::Macos);
        self.cmd_c_sends_sigint_without_selection = linux_style;
        self.middle_click_paste = linux_style;
    }

    pub fn clamped(mut self) -> Self {
        let defaults = Self::default();
        self.height_ratio = clamp_finite(self.height_ratio, 0.15, 1.0, defaults.height_ratio);
        self.opacity = clamp_finite(self.opacity, 0.2, 1.0, defaults.opacity);
        if self.font_family.trim().is_empty() {
            self.font_family = defaults.font_family;
        }
        self.font_size = clamp_finite(self.font_size, 8.0, 36.0, defaults.font_size);
        self
    }
}

fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_nan() {
        fallback
    } else {
        value.clamp(min, max)
    }
}

/// Atomically writes `body` to `path` via a sibling `0600` temp file, ensuring `0700` on private parent dirs.
pub(crate) fn write_private_file(path: &Path, body: impl AsRef<[u8]>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    if parent != std::env::temp_dir() {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("bliq");
    let pid = std::process::id();

    let (mut file, tmp_path) = loop {
        let seq = PRIVATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&tmp_path) {
            Ok(file) => break (file, tmp_path),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    // fsync before the rename so a crash right after cannot leave an empty file in place.
    if let Err(err) = file.write_all(body.as_ref()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp_config(name: &str, body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bliq-config-test-{}-{name}.toml",
            std::process::id()
        ));
        fs::write(&path, body).expect("write temp config");
        path
    }

    #[test]
    fn defaults_match_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.height_ratio, 1.0);
        assert_eq!(cfg.font_family, "SF Mono");
        assert_eq!(cfg.opacity, 0.85);
        assert_eq!(cfg.font_size, 14.0);
        assert_eq!(cfg.keymap_profile, KeymapProfile::Macos);
        assert!(!cfg.ctrl_cmd_swap_prompt_dismissed);
        assert_eq!(cfg.hot_scrollback_lines, 2000);
        assert_eq!(cfg.hotkey.as_deref(), Some("F12"));
        assert_eq!(cfg.shell, None);
        assert_eq!(cfg.term_env, "xterm-256color");
        assert!(!cfg.cmd_c_sends_sigint_without_selection);
        assert!(!cfg.middle_click_paste);
        assert!(cfg.hide_on_focus_loss);
        assert!(!cfg.show_menu_bar_icon);
        assert!(cfg.restore_session);
        assert!(cfg.restore_ssh_sessions);
    }

    #[test]
    fn partial_toml_override_preserves_defaults() {
        let path = write_temp_config(
            "partial",
            r#"
height_ratio = 0.6
shell = "/bin/bash"
hide_on_focus_loss = false
"#,
        );
        let cfg = Config::load_from(&path);
        assert_eq!(cfg.height_ratio, 0.6);
        assert_eq!(cfg.shell.as_deref(), Some("/bin/bash"));
        assert!(!cfg.hide_on_focus_loss);
        assert_eq!(cfg.opacity, 0.85);
        assert_eq!(cfg.font_size, 14.0);
        assert_eq!(cfg.keymap_profile, KeymapProfile::Macos);
        assert!(!cfg.ctrl_cmd_swap_prompt_dismissed);
        assert_eq!(cfg.hot_scrollback_lines, 2000);
        assert_eq!(cfg.hotkey.as_deref(), Some("F12"));
        assert_eq!(cfg.term_env, "xterm-256color");
        assert!(!cfg.cmd_c_sends_sigint_without_selection);
        assert!(!cfg.show_menu_bar_icon);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn invalid_toml_falls_back_to_default() {
        let path = write_temp_config("invalid", "height_ratio = [not valid toml");
        let cfg = Config::load_from(&path);
        assert_eq!(cfg, Config::default());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_file_falls_back_to_default() {
        let path = std::env::temp_dir().join("bliq-nonexistent-config-12345.toml");
        assert_eq!(Config::load_from(&path), Config::default());
    }

    #[test]
    fn clamping_enforces_bounds() {
        let low = write_temp_config(
            "low",
            "height_ratio = 0.01\nopacity = 0.0\nfont_size = 2.0\n",
        );
        let cfg_low = Config::load_from(&low);
        assert_eq!(cfg_low.height_ratio, 0.15);
        assert_eq!(cfg_low.opacity, 0.2);
        assert_eq!(cfg_low.font_size, 8.0);
        let _ = fs::remove_file(&low);

        let high = write_temp_config(
            "high",
            "height_ratio = 5.0\nopacity = 2.5\nfont_size = 100.0\n",
        );
        let cfg_high = Config::load_from(&high);
        assert_eq!(cfg_high.height_ratio, 1.0);
        assert_eq!(cfg_high.opacity, 1.0);
        assert_eq!(cfg_high.font_size, 36.0);
        let _ = fs::remove_file(&high);

        let nan = write_temp_config("nan", "height_ratio = nan\n");
        let cfg_nan = Config::load_from(&nan);
        assert_eq!(cfg_nan.height_ratio, Config::default().height_ratio);
        let _ = fs::remove_file(&nan);
    }

    #[test]
    fn save_and_reload_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bliq-cfg-save-{}", std::process::id()));
        let path = dir.join("nested").join("config.toml");
        let cfg = Config {
            height_ratio: 0.8,
            opacity: 0.78,
            font_family: "Menlo".to_owned(),
            font_size: 16.5,
            color_scheme: ColorScheme::Iterm2,
            keymap_profile: KeymapProfile::LinuxSwapped,
            ctrl_cmd_swap_prompt_dismissed: true,
            hot_scrollback_lines: 3500,
            hotkey: Some("F11".to_owned()),
            shell: Some("/bin/zsh".to_owned()),
            term_env: "xterm-256color".to_owned(),
            cmd_c_sends_sigint_without_selection: false,
            middle_click_paste: false,
            hide_on_focus_loss: false,
            show_menu_bar_icon: true,
            restore_session: false,
            restore_ssh_sessions: false,
            notifications: false,
            onboarding_completed: true,
        };
        cfg.save_to(&path).expect("save config");
        #[cfg(unix)]
        {
            let file_mode = fs::metadata(&path).expect("file meta").permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(path.parent().expect("parent"))
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        let loaded = Config::load_from(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_keymap_profile_and_linux_roundtrip() {
        let mut cfg = Config::default();
        assert!(!cfg.cmd_c_sends_sigint_without_selection);
        assert!(!cfg.middle_click_paste);

        cfg.apply_keymap_profile(KeymapProfile::Linux);
        assert_eq!(cfg.keymap_profile, KeymapProfile::Linux);
        assert!(cfg.cmd_c_sends_sigint_without_selection);
        assert!(cfg.middle_click_paste);

        let dir = std::env::temp_dir().join(format!("bliq-cfg-linux-{}", std::process::id()));
        let path = dir.join("config.toml");
        cfg.save_to(&path).expect("save linux config");
        let raw = fs::read_to_string(&path).expect("read linux config");
        assert!(raw.contains("keymap_profile = \"linux\""));
        assert_eq!(Config::load_from(&path), cfg);
        let _ = fs::remove_dir_all(&dir);

        cfg.apply_keymap_profile(KeymapProfile::Macos);
        assert_eq!(cfg.keymap_profile, KeymapProfile::Macos);
        assert!(!cfg.cmd_c_sends_sigint_without_selection);
        assert!(!cfg.middle_click_paste);

        cfg.apply_keymap_profile(KeymapProfile::LinuxSwapped);
        assert_eq!(cfg.keymap_profile, KeymapProfile::LinuxSwapped);
        assert!(cfg.cmd_c_sends_sigint_without_selection);
        assert!(cfg.middle_click_paste);
    }

    #[test]
    fn color_scheme_dark_detection_and_dsr_report() {
        for scheme in ColorScheme::ALL {
            assert!(scheme.is_dark());
            assert_eq!(scheme.color_scheme_report_bytes(), b"\x1b[?997;1n");
        }
        let mut light = *ColorScheme::MacosTerminal.palette();
        light.bg = [250, 250, 250];
        assert!(!light.is_dark());
    }
}
