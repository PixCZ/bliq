//! CLI IPC client (`bliq toggle|show|hide|new-tab`) and `winit` + `wgpu` daemon entry point.

use std::process::ExitCode;

use bliq::app::{QuakeApp, UserEvent};
use bliq::config::Config;
use bliq::ipc::{self, IpcCommand};
use winit::event_loop::{EventLoop, EventLoopProxy};
#[cfg(target_os = "macos")]
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut start_hidden = false;

    for arg in &args {
        if arg == "--help" || arg == "-h" {
            print_usage();
            return ExitCode::SUCCESS;
        }
        if arg == "--version" || arg == "-V" {
            println!("bliq {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        if arg == "--hidden" {
            start_hidden = true;
            continue;
        }
        if let Some(cmd) = IpcCommand::parse(arg) {
            let sock = ipc::default_socket_path();
            return match ipc::send_command(&sock, cmd) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!(
                        "bliq: failed to send '{}' to {}: {err}",
                        cmd.as_str(),
                        sock.display()
                    );
                    ExitCode::FAILURE
                }
            };
        }
        eprintln!("bliq: unknown argument '{arg}'");
        print_usage();
        return ExitCode::FAILURE;
    }

    let sock = ipc::default_socket_path();
    if !start_hidden && ipc::send_command(&sock, IpcCommand::Show).is_ok() {
        return ExitCode::SUCCESS;
    }
    if start_hidden && ipc::is_daemon_running(&sock) {
        return ExitCode::SUCCESS;
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let config = Config::load();
    #[cfg(target_os = "macos")]
    bliq::platform::repair_applications_alias();

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    builder.with_default_menu(false);
    // Start as an agent like the bundle's `LSUIElement`: a bare binary would otherwise launch as a
    // Regular app, and macOS then keeps its window off other apps' fullscreen Spaces.
    #[cfg(target_os = "macos")]
    builder.with_activation_policy(ActivationPolicy::Accessory);
    let event_loop = match builder.build() {
        Ok(el) => el,
        Err(err) => {
            eprintln!("bliq: failed to create event loop: {err}");
            return ExitCode::FAILURE;
        }
    };

    #[cfg(target_os = "macos")]
    forward_termination_signals(event_loop.create_proxy());
    let mut app = QuakeApp::new(event_loop.create_proxy(), config, start_hidden);
    match event_loop.run_app(&mut app) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bliq: fatal UI error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "bliq — macOS Quake-style drop-down terminal\n\
         \n\
         USAGE:\n\
         \tbliq              Start the background terminal daemon (visible)\n\
         \tbliq --hidden     Start daemon hidden in the background\n\
         \tbliq --version    Print version\n\
         \tbliq toggle       Toggle the Quake window via Unix socket IPC\n\
         \tbliq show         Show the Quake window\n\
         \tbliq hide         Hide the Quake window\n\
         \tbliq new-tab      Open a new tab and show the window\n\
         \tbliq quit         Save session and quit the running daemon"
    );
}

/// Turns SIGTERM/SIGINT/SIGHUP into a normal event-loop exit so `QuakeApp::exiting` saves the
/// session; the default action would kill the process mid-session. A second signal exits at once
/// in case the main thread is stuck. Signals inherited as ignored (`nohup`, background jobs) stay
/// ignored.
#[cfg(target_os = "macos")]
fn forward_termination_signals(proxy: EventLoopProxy<UserEvent>) {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let wanted = [SIGTERM, SIGINT, SIGHUP].into_iter().filter(|&sig| {
        let mut old = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
        // SAFETY: a null `act` only queries the current disposition into `old`, a valid,
        // zero-initialized `sigaction` that outlives the call.
        let rc = unsafe { libc::sigaction(sig, std::ptr::null(), old.as_mut_ptr()) };
        // SAFETY: zero-initialized `sigaction` is a valid value, filled in by the call on success.
        rc != 0 || unsafe { old.assume_init() }.sa_sigaction != libc::SIG_IGN
    });
    let mut signals = match signal_hook::iterator::Signals::new(wanted) {
        Ok(signals) => signals,
        Err(err) => {
            log::warn!("Failed to install signal handlers: {err}");
            return;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("bliq-signals".into())
        .spawn(move || {
            let mut forever = signals.forever();
            if forever.next().is_some() {
                let _ = proxy.send_event(UserEvent::Terminate);
            }
            if forever.next().is_some() {
                std::process::exit(1);
            }
        });
    if let Err(err) = spawned {
        log::warn!("Failed to spawn signal thread: {err}");
    }
}
