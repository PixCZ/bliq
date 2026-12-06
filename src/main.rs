//! CLI IPC client (`bliq toggle|show|hide|new-tab`) and `winit` + `wgpu` daemon entry point.

use std::process::ExitCode;

use bliq::app::{QuakeApp, UserEvent};
use bliq::config::Config;
use bliq::ipc::{self, IpcCommand};
use winit::event_loop::EventLoop;
#[cfg(target_os = "macos")]
use winit::platform::macos::EventLoopBuilderExtMacOS;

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
    bliq::macos::repair_applications_alias();

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    builder.with_default_menu(false);
    let event_loop = match builder.build() {
        Ok(el) => el,
        Err(err) => {
            eprintln!("bliq: failed to create event loop: {err}");
            return ExitCode::FAILURE;
        }
    };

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
