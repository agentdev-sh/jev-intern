use std::sync::Arc;

use calloop::channel;
use clap::{Parser, Subcommand};

use intern::config::Settings;
use intern::index_store::IndexStore;
use intern::ipc::{self, IpcCommand};
use intern::model::{InternModel, TokioBackend};
use intern::personal_library::PersonalLibrary;
use intern::tray;
use intern::ui::wayland::{run_wayland_app, AppMessage};

#[derive(Parser, Debug)]
#[command(
    name = "intern",
    version,
    about = "Native Linux/Wayland semantic launcher powered by local search and TypeSafe Jev"
)]
struct Cli {
    /// Open the launcher HUD immediately on start
    #[arg(long)]
    show: bool,

    /// Start in background daemon mode without showing the panel
    #[arg(long)]
    daemon: bool,

    /// Open Settings directly
    #[arg(long)]
    settings: bool,

    /// Force local-only search (disable online TypeSafe Jev requests for this run)
    #[arg(long)]
    local_only: bool,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Subcommand, Debug)]
enum CliCommand {
    /// Toggle the running Intern HUD (or start it if not running)
    Toggle,
    /// Show the Intern HUD
    Show,
    /// Hide the Intern HUD
    Hide,
    /// Open Intern Settings
    Settings,
    /// Quit the running Intern daemon
    Quit,
}

fn main() {
    let cli = Cli::parse();

    // Handle subcommands via IPC to an existing daemon first
    if let Some(cmd) = cli.command {
        let ipc_cmd = match cmd {
            CliCommand::Toggle => IpcCommand::Toggle,
            CliCommand::Show => IpcCommand::Show,
            CliCommand::Hide => IpcCommand::Hide,
            CliCommand::Settings => IpcCommand::Settings,
            CliCommand::Quit => IpcCommand::Quit,
        };
        if ipc::send_command(ipc_cmd).is_ok() {
            return;
        }
        // If no daemon is running yet:
        match ipc_cmd {
            IpcCommand::Hide | IpcCommand::Quit => return,
            IpcCommand::Toggle | IpcCommand::Show => {
                start_daemon(true, false, cli.local_only);
                return;
            }
            IpcCommand::Settings => {
                start_daemon(true, true, cli.local_only);
                return;
            }
        }
    }

    // If `--show` or `--settings` or default invocation and a daemon is already running, forward IPC!
    if !cli.daemon {
        let target = if cli.settings {
            IpcCommand::Settings
        } else if cli.show {
            IpcCommand::Show
        } else {
            IpcCommand::Toggle
        };
        if ipc::send_command(target).is_ok() {
            return;
        }
    }

    let initial_show = !cli.daemon && (cli.show || cli.settings || !cli.daemon);
    start_daemon(initial_show, cli.settings, cli.local_only);
}

fn start_daemon(initial_show: bool, initial_settings: bool, local_only_override: bool) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .expect("Failed to start Tokio runtime");

    let (tx, rx) = channel::channel::<AppMessage>();

    let tx_model = tx.clone();
    let backend = Arc::new(TokioBackend::new(rt.handle().clone(), move |ev| {
        let _ = tx_model.send(AppMessage::Model(ev));
    }));

    let settings_path = Settings::standard_path();
    let mut settings = Settings::load(&settings_path);
    if local_only_override {
        settings.local_only = true;
    }
    let library = PersonalLibrary::load_default();
    let index_store = IndexStore::standard();

    let model = InternModel::new(
        settings,
        Some(settings_path),
        library,
        Some(index_store),
        backend,
    );

    let ipc_listener = match ipc::bind_listener() {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("intern: another instance is already running or IPC socket could not be bound: {err}");
            std::process::exit(1);
        }
    };

    let tx_tray = tx.clone();
    tray::spawn_tray(rt.handle(), move |cmd| {
        let _ = tx_tray.send(AppMessage::Ipc(cmd));
    });

    let run_result = run_wayland_app(
        model,
        initial_show,
        initial_settings,
        rx,
        Some(ipc_listener),
    );

    // Clean up our own socket on exit
    let _ = std::fs::remove_file(ipc::socket_path());

    if let Err(err) = run_result {
        eprintln!("intern: {err}");
        std::process::exit(1);
    }
}
