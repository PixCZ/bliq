#[cfg(unix)]
use std::fs;
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::thread::{self, JoinHandle};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
const IPC_READ_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const IPC_MAX_BYTES: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcCommand {
    Toggle,
    Show,
    Hide,
    NewTab,
    Quit,
}

impl IpcCommand {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Show => "show",
            Self::Hide => "hide",
            Self::NewTab => "new-tab",
            Self::Quit => "quit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "toggle" => Some(Self::Toggle),
            "show" => Some(Self::Show),
            "hide" => Some(Self::Hide),
            "new-tab" => Some(Self::NewTab),
            "quit" => Some(Self::Quit),
            _ => None,
        }
    }
}

pub fn default_socket_path() -> PathBuf {
    let user = std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .map(|u| {
            u.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        })
        .unwrap_or_else(|| "default".to_owned());

    std::env::temp_dir().join(format!("bliq-{user}.sock"))
}

#[cfg(unix)]
pub fn send_command(path: &Path, cmd: IpcCommand) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    writeln!(stream, "{}", cmd.as_str())?;
    stream.flush()
}

#[cfg(unix)]
/// Returns `true` when an active daemon is accepting connections on `path`.
pub fn is_daemon_running(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

#[cfg(unix)]
pub struct IpcListenerGuard {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for IpcListenerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Self-connect wakes the blocking accept loop so the thread exits immediately.
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
pub fn spawn_listener(
    path: PathBuf,
    on_cmd: impl Fn(IpcCommand) + Send + 'static,
) -> io::Result<IpcListenerGuard> {
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            match stream {
                Ok(stream) => handle_client(stream, &on_cmd),
                Err(err) => log::warn!("IPC accept failed: {err}"),
            }
        }
    });

    Ok(IpcListenerGuard {
        path,
        stop,
        handle: Some(handle),
    })
}

#[cfg(target_os = "macos")]
fn peer_matches_current_uid(stream: &UnixStream) -> bool {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `stream.as_raw_fd()` is a valid connected Unix domain socket FD and
    // `euid`/`egid` point to stack-allocated `uid_t`/`gid_t` values.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut euid, &raw mut egid) } != 0 {
        return false;
    }
    // SAFETY: `geteuid` takes no pointers and always succeeds on POSIX/macOS.
    euid == unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn handle_client(stream: UnixStream, on_cmd: &impl Fn(IpcCommand)) {
    #[cfg(target_os = "macos")]
    if !peer_matches_current_uid(&stream) {
        log::warn!("Rejected IPC client with mismatched UID");
        return;
    }

    let _ = stream.set_read_timeout(Some(IPC_READ_TIMEOUT));
    let reader = BufReader::new(stream.take(IPC_MAX_BYTES));
    for line in reader.lines() {
        match line {
            Ok(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match IpcCommand::parse(trimmed) {
                    Some(cmd) => on_cmd(cmd),
                    None => log::warn!("Unknown IPC command: {trimmed}"),
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                break;
            }
            Err(err) => {
                log::warn!("IPC read failed: {err}");
                break;
            }
        }
    }
}

// shortcut: no IPC off Unix yet, so `bliq toggle` reports Unsupported and every launch starts a
// new daemon; the Windows port replaces this with a named pipe.
#[cfg(not(unix))]
pub struct IpcListenerGuard;

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "IPC is not implemented on this platform yet",
    )
}

#[cfg(not(unix))]
pub fn send_command(_path: &Path, _cmd: IpcCommand) -> io::Result<()> {
    Err(unsupported())
}

/// Returns `true` when an active daemon is accepting connections on `path`.
#[cfg(not(unix))]
pub fn is_daemon_running(_path: &Path) -> bool {
    false
}

#[cfg(not(unix))]
pub fn spawn_listener(
    _path: PathBuf,
    _on_cmd: impl Fn(IpcCommand) + Send + 'static,
) -> io::Result<IpcListenerGuard> {
    Err(unsupported())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::time::Duration;

    use super::*;

    #[test]
    fn command_roundtrip() {
        for cmd in [
            IpcCommand::Toggle,
            IpcCommand::Show,
            IpcCommand::Hide,
            IpcCommand::NewTab,
            IpcCommand::Quit,
        ] {
            let s = cmd.as_str();
            assert_eq!(IpcCommand::parse(s), Some(cmd));
        }
        assert_eq!(IpcCommand::parse("unknown"), None);
        assert_eq!(IpcCommand::parse(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn client_server_roundtrip() {
        let socket_path = std::env::temp_dir().join(format!(
            "bliq-ipc-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));

        let (tx, rx) = mpsc::channel();
        let guard = spawn_listener(socket_path.clone(), move |cmd| {
            let _ = tx.send(cmd);
        })
        .expect("spawn listener");

        assert!(is_daemon_running(&socket_path));

        let expected = [
            IpcCommand::Toggle,
            IpcCommand::Show,
            IpcCommand::Hide,
            IpcCommand::NewTab,
            IpcCommand::Quit,
        ];
        for &cmd in &expected {
            send_command(&socket_path, cmd).expect("send command");
        }

        for &cmd in &expected {
            let received = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("receive command");
            assert_eq!(received, cmd);
        }

        drop(guard);
        assert!(!socket_path.exists());
        assert!(!is_daemon_running(&socket_path));
    }

    #[cfg(unix)]
    #[test]
    fn stalled_or_oversized_client_does_not_block_subsequent_commands() {
        let socket_path = std::env::temp_dir().join(format!(
            "bliq-ipc-timeout-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));

        let (tx, rx) = mpsc::channel();
        let guard = spawn_listener(socket_path.clone(), move |cmd| {
            let _ = tx.send(cmd);
        })
        .expect("spawn listener");

        // 1. Stalled client connects and never writes or closes immediately.
        let _stalled = UnixStream::connect(&socket_path).expect("connect stalled");
        send_command(&socket_path, IpcCommand::Show).expect("send after stalled");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("receive after stalled"),
            IpcCommand::Show
        );

        // 2. Oversized client sends > 2 KiB without newline while keeping stream open.
        let mut oversized = UnixStream::connect(&socket_path).expect("connect oversized");
        let _ = oversized.write_all(&vec![b'x'; 2048]);
        send_command(&socket_path, IpcCommand::Hide).expect("send after oversized");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2))
                .expect("receive after oversized"),
            IpcCommand::Hide
        );

        drop(guard);
    }
}
