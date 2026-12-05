//! Session persistence (`~/.config/bliq/session.toml`) for restoring tabs, CWD, scrollback, and SSH.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct SavedSession {
    pub active_tab: usize,
    pub tabs: Vec<SavedTab>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct SavedTab {
    pub title: String,
    pub cwd: Option<PathBuf>,
    pub ssh_command: Option<Vec<String>>,
    pub scrollback_lines: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_pane: Option<Box<SavedTab>>,
    #[serde(skip_serializing_if = "is_false")]
    pub right_focused: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl SavedSession {
    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| {
                PathBuf::from(home)
                    .join(".config")
                    .join("bliq")
                    .join("session.toml")
            })
    }

    pub fn load() -> Option<Self> {
        Self::default_path().and_then(|path| Self::load_from(&path))
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let contents = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(err) if err.kind() == ErrorKind::NotFound => return None,
            Err(err) => {
                log::warn!("Failed to read session {}: {err}", path.display());
                return None;
            }
        };
        match toml::from_str::<Self>(&contents) {
            Ok(session) if !session.tabs.is_empty() => Some(session),
            Ok(_) => None,
            Err(err) => {
                log::warn!("Failed to parse session {}: {err}", path.display());
                None
            }
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(path) = Self::default_path() else {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "HOME environment variable is not set",
            ));
        };
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let body = toml::to_string_pretty(self).map_err(|err| io::Error::other(err.to_string()))?;
        crate::config::write_private_file(path, &body)
    }

    pub fn clear() -> io::Result<()> {
        let Some(path) = Self::default_path() else {
            return Ok(());
        };
        Self::clear_at(&path)
    }

    pub fn clear_at(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Returns `true` if `s` contains any ASCII control byte (`< 0x20` or `0x7f`).
pub fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Formats an `argv` vector into a POSIX-safe shell command line, rejecting control characters.
pub fn format_shell_command(argv: &[String]) -> Option<String> {
    if argv.is_empty() || argv.iter().any(|arg| has_control_chars(arg)) {
        return None;
    }
    Some(
        argv.iter()
            .map(|arg| posix_quote(arg))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn posix_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'@' | b'=')
        })
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bliq-session-{}", std::process::id()));
        let path = dir.join("session.toml");

        let session = SavedSession {
            active_tab: 1,
            tabs: vec![
                SavedTab {
                    title: "zsh".to_owned(),
                    cwd: Some(PathBuf::from("/tmp")),
                    ssh_command: None,
                    scrollback_lines: vec!["line 1".to_owned(), "line 2".to_owned()],
                    ..SavedTab::default()
                },
                SavedTab {
                    title: "prod".to_owned(),
                    cwd: Some(PathBuf::from("/Users/test")),
                    ssh_command: Some(vec!["ssh".to_owned(), "user@example.com".to_owned()]),
                    scrollback_lines: vec!["connected".to_owned()],
                    ..SavedTab::default()
                },
            ],
        };

        session.save_to(&path).expect("save session");
        let loaded = SavedSession::load_from(&path).expect("load session");
        assert_eq!(loaded, session);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_pane_roundtrip_and_legacy_deserialization() {
        let dir = std::env::temp_dir().join(format!("bliq-session-split-{}", std::process::id()));
        let path = dir.join("session.toml");

        let session = SavedSession {
            active_tab: 0,
            tabs: vec![
                SavedTab {
                    title: "left".to_owned(),
                    cwd: Some(PathBuf::from("/tmp")),
                    ssh_command: None,
                    scrollback_lines: vec!["l1".to_owned()],
                    right_pane: Some(Box::new(SavedTab {
                        title: "right".to_owned(),
                        cwd: Some(PathBuf::from("/var")),
                        ssh_command: Some(vec!["ssh".to_owned(), "host".to_owned()]),
                        scrollback_lines: vec!["r1".to_owned()],
                        ..SavedTab::default()
                    })),
                    right_focused: true,
                },
                SavedTab {
                    title: "single".to_owned(),
                    cwd: Some(PathBuf::from("/Users")),
                    ..SavedTab::default()
                },
            ],
        };

        session.save_to(&path).expect("save split session");
        let raw = fs::read_to_string(&path).expect("read saved toml");
        assert!(raw.contains("right_focused = true"));
        assert!(raw.contains("right_pane"));
        // Unsplit tab omits right_pane/right_focused.
        assert_eq!(raw.matches("right_focused").count(), 1);

        let loaded = SavedSession::load_from(&path).expect("load split session");
        assert_eq!(loaded, session);

        // Legacy TOML without right_pane / right_focused deserializes cleanly.
        let legacy_path = dir.join("legacy.toml");
        fs::write(
            &legacy_path,
            r#"
active_tab = 0
[[tabs]]
title = "zsh"
cwd = "/tmp"
scrollback_lines = ["hello"]
"#,
        )
        .expect("write legacy toml");
        let legacy = SavedSession::load_from(&legacy_path).expect("load legacy session");
        assert_eq!(legacy.tabs.len(), 1);
        assert_eq!(legacy.tabs[0].right_pane, None);
        assert!(!legacy.tabs[0].right_focused);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn posix_shell_escaping_handles_spaces_and_quotes() {
        let cmd = format_shell_command(&[
            "ssh".to_owned(),
            "-i".to_owned(),
            "/Users/a b/id'key".to_owned(),
            "user@host".to_owned(),
        ]);
        assert_eq!(
            cmd.as_deref(),
            Some("ssh -i '/Users/a b/id'\\''key' user@host")
        );
    }

    #[test]
    fn format_shell_command_rejects_empty_and_control_chars() {
        assert_eq!(format_shell_command(&[]), None);
        for bad in [
            "host\x03rm",
            "host\nrm",
            "host\rrm",
            "host\x1b[2J",
            "host\x00",
            "host\x7f",
        ] {
            assert_eq!(
                format_shell_command(&["ssh".to_owned(), bad.to_owned()]),
                None,
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn save_permissions_and_clear_at() {
        let dir = std::env::temp_dir().join(format!("bliq-session-perm-{}", std::process::id()));
        let path = dir.join("session.toml");
        let session = SavedSession {
            active_tab: 0,
            tabs: vec![SavedTab {
                title: "zsh".to_owned(),
                ..SavedTab::default()
            }],
        };

        session.save_to(&path).expect("save session");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).expect("file meta").permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(&dir).expect("dir meta").permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        SavedSession::clear_at(&path).expect("clear existing");
        assert!(!path.exists());
        SavedSession::clear_at(&path).expect("clear missing succeeds");

        let _ = fs::remove_dir_all(&dir);
    }
}
