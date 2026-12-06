//! Session persistence (`~/.config/bliq/session.toml`) for restoring tabs, CWD, scrollback, and SSH.
//! Each pane's scrollback is a compressed file in `~/.config/bliq/scrollback/` named by its tab.

use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::scrollback::{MAX_SAVED_BYTES, ScrollbackSnapshot};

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
    /// File name in `SavedSession::scrollback_dir`.
    pub scrollback_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_pane: Option<Box<SavedTab>>,
    #[serde(skip_serializing_if = "is_false")]
    pub right_focused: bool,
}

/// One pane's changed scrollback to write with the session. `written` records the content
/// generation once the file is on disk, so later saves skip the pane until it changes again.
pub struct PaneScrollback {
    pub file: String,
    pub generation: u64,
    pub written: Arc<AtomicU64>,
    pub snapshot: ScrollbackSnapshot,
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

    pub fn scrollback_dir() -> Option<PathBuf> {
        Some(Self::default_path()?.parent()?.join("scrollback"))
    }

    /// Path of a saved scrollback file; `None` unless `name` is a plain file name, so a hand-edited
    /// session cannot point outside the scrollback directory.
    pub fn scrollback_path(name: &str) -> Option<PathBuf> {
        let plain = !name.starts_with('.') && Path::new(name).file_name() == Some(name.as_ref());
        plain.then(|| Self::scrollback_dir().map(|dir| dir.join(name)))?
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

    /// Writes the panes' scrollback files, then the session (`None` removes it), then deletes
    /// scrollback files the session no longer names.
    pub fn persist(session: Option<&Self>, panes: Vec<PaneScrollback>) -> io::Result<()> {
        let (Some(path), Some(dir)) = (Self::default_path(), Self::scrollback_dir()) else {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "HOME environment variable is not set",
            ));
        };
        Self::persist_at(session, panes, &path, &dir)
    }

    fn persist_at(
        session: Option<&Self>,
        panes: Vec<PaneScrollback>,
        path: &Path,
        dir: &Path,
    ) -> io::Result<()> {
        for pane in panes {
            match pane
                .snapshot
                .write_to(&dir.join(&pane.file), MAX_SAVED_BYTES)
            {
                Ok(()) => pane.written.store(pane.generation, Ordering::Release),
                Err(err) => log::warn!("Failed to save scrollback {}: {err}", pane.file),
            }
        }
        match session {
            Some(session) => session.save_to(path)?,
            None => Self::clear_at(path)?,
        }

        let keep: HashSet<&str> = session
            .into_iter()
            .flat_map(|s| &s.tabs)
            .flat_map(|tab| std::iter::once(tab).chain(tab.right_pane.as_deref()))
            .filter_map(|tab| tab.scrollback_file.as_deref())
            .collect();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_str().is_none_or(|name| !keep.contains(name)) {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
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
                    scrollback_file: Some("a-1.lz4".to_owned()),
                    ..SavedTab::default()
                },
                SavedTab {
                    title: "prod".to_owned(),
                    cwd: Some(PathBuf::from("/Users/test")),
                    ssh_command: Some(vec!["ssh".to_owned(), "user@example.com".to_owned()]),
                    scrollback_file: Some("a-2.lz4".to_owned()),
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
                    scrollback_file: Some("l.lz4".to_owned()),
                    right_pane: Some(Box::new(SavedTab {
                        title: "right".to_owned(),
                        cwd: Some(PathBuf::from("/var")),
                        ssh_command: Some(vec!["ssh".to_owned(), "host".to_owned()]),
                        scrollback_file: Some("r.lz4".to_owned()),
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
    fn persist_writes_named_scrollback_and_prunes_the_rest() {
        let root = std::env::temp_dir().join(format!("bliq-persist-{}", std::process::id()));
        let path = root.join("session.toml");
        let dir = root.join("scrollback");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stale.lz4"), b"old").unwrap();

        let mut cold = crate::scrollback::ColdScrollback::new().unwrap();
        cold.push_line(crate::scrollback::StoredLine {
            text: "hello".to_owned(),
            runs: Vec::new(),
            wrapped: false,
        })
        .unwrap();
        let written = Arc::new(AtomicU64::new(u64::MAX));
        let pane = PaneScrollback {
            file: "pane.lz4".to_owned(),
            generation: 7,
            written: Arc::clone(&written),
            snapshot: cold.snapshot(Vec::new()).unwrap(),
        };
        let session = SavedSession {
            active_tab: 0,
            tabs: vec![SavedTab {
                scrollback_file: Some("pane.lz4".to_owned()),
                ..SavedTab::default()
            }],
        };

        SavedSession::persist_at(Some(&session), vec![pane], &path, &dir).unwrap();
        assert_eq!(written.load(Ordering::Acquire), 7);
        assert!(dir.join("pane.lz4").exists());
        assert!(
            !dir.join("stale.lz4").exists(),
            "unreferenced files are pruned"
        );
        assert_eq!(SavedSession::load_from(&path), Some(session));

        SavedSession::persist_at(None, Vec::new(), &path, &dir).unwrap();
        assert!(!path.exists());
        assert!(!dir.join("pane.lz4").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scrollback_path_rejects_anything_but_a_plain_name() {
        for bad in [
            "../session.toml",
            "a/b.lz4",
            "/etc/passwd",
            ".hidden",
            "",
            "..",
        ] {
            assert_eq!(SavedSession::scrollback_path(bad), None, "{bad:?}");
        }
        if let Some(path) = SavedSession::scrollback_path("123-4.lz4") {
            assert!(path.ends_with("scrollback/123-4.lz4"));
        }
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
