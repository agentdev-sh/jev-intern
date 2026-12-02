use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcCommand {
    Toggle,
    Show,
    Hide,
    Settings,
    Quit,
}

impl IpcCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            IpcCommand::Toggle => "toggle",
            IpcCommand::Show => "show",
            IpcCommand::Hide => "hide",
            IpcCommand::Settings => "settings",
            IpcCommand::Quit => "quit",
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "toggle" => Some(IpcCommand::Toggle),
            "show" => Some(IpcCommand::Show),
            "hide" => Some(IpcCommand::Hide),
            "settings" => Some(IpcCommand::Settings),
            "quit" => Some(IpcCommand::Quit),
            _ => None,
        }
    }
}

pub fn socket_path() -> PathBuf {
    let base = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
    base.join("intern.sock")
}

/// Try sending an IPC command to an already-running Intern daemon.
/// Returns `Ok(())` if a running daemon received and acknowledged the command.
pub fn send_command(cmd: IpcCommand) -> std::io::Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    writeln!(stream, "{}", cmd.as_str())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    let n = reader.read_line(&mut reply)?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "Intern daemon closed connection without acknowledging command",
        ));
    }
    if reply.trim() != "ok" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Unexpected daemon response: {}", reply.trim()),
        ));
    }
    Ok(())
}

/// Bind the Unix socket listener for the daemon. Cleans up stale socket files if no daemon is live.
pub fn bind_listener() -> std::io::Result<UnixListener> {
    let path = socket_path();
    if path.exists() {
        // Only remove if stale (connection refused)
        if UnixStream::connect(&path).is_err() {
            let _ = fs::remove_file(&path);
        }
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let listener = UnixListener::bind(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub fn accept_command(listener: &UnixListener) -> Option<IpcCommand> {
    let (mut stream, _) = listener.accept().ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        let _ = reader.read_line(&mut line);
    }
    let cmd = IpcCommand::parse(&line);
    let _ = writeln!(stream, "ok");
    cmd
}
