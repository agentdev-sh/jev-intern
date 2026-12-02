use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use url::Url;

use crate::candidate::{Candidate, Payload, SystemToggle};
use crate::ranker::Ranker;

/// Runs the chosen candidate on Linux/Wayland. All execution is code; Jev only picks.
pub struct Executor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub succeeded: bool,
    pub message: String,
}

impl Outcome {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            succeeded: true,
            message: message.into(),
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            succeeded: false,
            message: message.into(),
        }
    }
}

impl Executor {
    pub fn perform(candidate: &Candidate) -> Outcome {
        if let Some(problem) = Self::validation_error(candidate) {
            return Outcome::err(problem);
        }
        match &candidate.payload {
            Payload::App {
                path,
                exec,
                terminal,
            } => Self::launch_app(&candidate.title, path, exec.as_deref(), *terminal),
            Payload::File { path } => Self::open_target(&path.to_string_lossy(), &candidate.title),
            Payload::Url { url } => Self::open_target(url, &candidate.title),
            Payload::Group { members } => {
                let unique = Self::unique_members(members);
                let mut failures = Vec::new();
                for member in &unique {
                    let out = Self::perform(member);
                    if !out.succeeded {
                        failures.push(out.message);
                    }
                }
                if failures.is_empty() {
                    Outcome::ok(format!("Opened {} items", unique.len()))
                } else {
                    Outcome::err(failures.join("; "))
                }
            }
            Payload::WebSearch { query } => {
                let encoded =
                    percent_encoding::utf8_percent_encode(query, percent_encoding::NON_ALPHANUMERIC);
                let url = format!("https://www.google.com/search?q={encoded}");
                Self::open_target(&url, "Web search")
            }
            Payload::Calculation { result, .. } => {
                if Self::copy_to_clipboard(result) {
                    Outcome::ok(format!("Copied {result}"))
                } else {
                    Outcome::err("Could not copy result to clipboard.")
                }
            }
            Payload::Shortcut { name, path } => {
                let Some(script_path) = path else {
                    return Outcome::err("Script path is missing.");
                };
                Self::run_process(
                    &script_path.to_string_lossy(),
                    &[],
                    Duration::from_secs(30),
                    &format!("Ran script {name}"),
                )
            }
            Payload::Toggle { toggle } => Self::perform_toggle(*toggle),
        }
    }

    pub fn validation_error(candidate: &Candidate) -> Option<String> {
        match &candidate.payload {
            Payload::File { path } => {
                if !path.is_absolute() || !path.exists() {
                    return Some(format!(
                        "{} is no longer at its saved location.",
                        candidate.title
                    ));
                }
                None
            }
            Payload::App { path, exec, .. } => {
                if !path.is_absolute() || !path.exists() {
                    return Some(format!(
                        "{} is no longer at its saved location.",
                        candidate.title
                    ));
                }
                if exec.as_deref().is_none_or(|e| e.trim().is_empty())
                    && path.extension().and_then(|e| e.to_str()) != Some("desktop")
                {
                    return Some(format!("{} is not an application.", candidate.title));
                }
                None
            }
            Payload::Url { url } => {
                let valid = Url::parse(url).ok().is_some_and(|u| {
                    matches!(u.scheme(), "http" | "https")
                        && u.host_str().is_some_and(|h| !h.is_empty())
                        && u.port().is_none_or(|p| p > 0)
                });
                if valid {
                    None
                } else {
                    Some("Only HTTP and HTTPS links with a valid host can be opened.".to_string())
                }
            }
            Payload::Group { members } => {
                if let Some(err) = Self::group_validation_error(members) {
                    return Some(err);
                }
                members.iter().find_map(Self::validation_error)
            }
            Payload::Shortcut { name, path } => {
                if name.trim().is_empty() {
                    return Some("This script has no name.".to_string());
                }
                if let Some(p) = path {
                    if !p.exists() {
                        return Some(format!("{name} is no longer at its saved location."));
                    }
                }
                None
            }
            Payload::WebSearch { query } => {
                if query.trim().is_empty() {
                    Some("Enter a search query.".to_string())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn copy_text(candidate: &Candidate) -> Option<String> {
        match &candidate.payload {
            Payload::File { path } | Payload::App { path, .. } => {
                Some(path.to_string_lossy().into_owned())
            }
            Payload::Url { url } => Some(url.clone()),
            Payload::Calculation { result, .. } => Some(result.clone()),
            Payload::Group { members } => {
                if Self::group_validation_error(members).is_some() {
                    return None;
                }
                let lines: Vec<String> = Self::unique_members(members)
                    .iter()
                    .filter_map(Self::copy_text)
                    .collect();
                Some(lines.join("\n"))
            }
            _ => None,
        }
    }

    fn group_validation_error(members: &[Candidate]) -> Option<String> {
        if members.is_empty()
            || members.len() > Ranker::MAXIMUM_SET_SIZE
            || !members.iter().all(Candidate::is_openable)
        {
            return Some(
                "This group does not contain a valid set of files, apps or links.".to_string(),
            );
        }
        let mut identities: HashMap<&str, &Payload> = HashMap::new();
        for member in members {
            if let Some(existing) = identities.get(member.id.as_str()) {
                if *existing != &member.payload {
                    return Some("This group contains conflicting items.".to_string());
                }
            }
            identities.insert(member.id.as_str(), &member.payload);
        }
        None
    }

    pub fn unique_members(members: &[Candidate]) -> Vec<Candidate> {
        let mut seen = HashSet::new();
        members
            .iter()
            .filter(|m| {
                let key = match &m.payload {
                    Payload::App { path, .. } | Payload::File { path } => {
                        fs::canonicalize(path)
                            .unwrap_or_else(|_| path.clone())
                            .to_string_lossy()
                            .into_owned()
                    }
                    Payload::Url { url } => url.clone(),
                    _ => return false,
                };
                seen.insert(key)
            })
            .cloned()
            .collect()
    }

    /// Reveal a file in the user's file manager via `org.freedesktop.FileManager1` or fallback.
    pub fn reveal_file(path: &Path) -> Outcome {
        if !path.exists() {
            return Outcome::err("File no longer exists.");
        }
        let uri = format!(
            "file://{}",
            percent_encoding::utf8_percent_encode(
                &path.to_string_lossy(),
                percent_encoding::CONTROLS
            )
        );
        // Try Freedesktop FileManager1 D-Bus via gdbus (selects the actual file!)
        if command_exists("gdbus") {
            let arg = format!("['{}']", uri.replace('\'', "\\'"));
            let status = Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.FileManager1",
                    "--object-path",
                    "/org/freedesktop/FileManager1",
                    "--method",
                    "org.freedesktop.FileManager1.ShowItems",
                    &arg,
                    "",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                return Outcome::ok("Revealed in file manager");
            }
        }
        // Fallback: open parent directory with xdg-open
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        Self::open_target(&target.to_string_lossy(), "File manager")
    }

    /// Copy text to Wayland clipboard via `wl-copy` (or X11 `xclip`/`xsel` fallback).
    pub fn copy_to_clipboard(text: &str) -> bool {
        if command_exists("wl-copy") {
            if let Ok(mut child) = Command::new("wl-copy")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                return child.wait().is_ok_and(|s| s.success());
            }
        }
        if command_exists("xclip") {
            if let Ok(mut child) = Command::new("xclip")
                .args(["-selection", "clipboard"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                return child.wait().is_ok_and(|s| s.success());
            }
        }
        false
    }

    fn launch_app(title: &str, path: &Path, exec: Option<&str>, terminal: bool) -> Outcome {
        if let Some(exec_line) = exec {
            let args = parse_desktop_exec(exec_line);
            if let Some((program, rest)) = args.split_first() {
                if terminal {
                    if let Some(term) = find_terminal() {
                        let mut term_args = vec!["-e".to_string(), program.clone()];
                        term_args.extend(rest.iter().cloned());
                        return Self::spawn_detached(&term, &term_args, &format!("Opened {title}"));
                    }
                }
                return Self::spawn_detached(program, rest, &format!("Opened {title}"));
            }
        }
        if command_exists("gio") {
            return Self::spawn_detached(
                "gio",
                &["launch".to_string(), path.to_string_lossy().into_owned()],
                &format!("Opened {title}"),
            );
        }
        Outcome::err(format!("Could not launch {title}."))
    }

    fn open_target(target: &str, label: &str) -> Outcome {
        if command_exists("xdg-open") {
            return Self::spawn_detached(
                "xdg-open",
                &[target.to_string()],
                &format!("Opened {label}"),
            );
        }
        if command_exists("gio") {
            return Self::spawn_detached(
                "gio",
                &["open".to_string(), target.to_string()],
                &format!("Opened {label}"),
            );
        }
        Outcome::err("No application opener (xdg-open or gio) found.")
    }

    fn spawn_detached(program: &str, args: &[String], success: &str) -> Outcome {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(_) => Outcome::ok(success),
            Err(e) => Outcome::err(format!("Failed to launch {program}: {e}")),
        }
    }

    fn perform_toggle(toggle: SystemToggle) -> Outcome {
        match toggle {
            SystemToggle::ToggleDarkMode => {
                if !command_exists("gsettings") {
                    return Outcome::err("gsettings not found to toggle dark mode.");
                }
                let current = Command::new("gsettings")
                    .args(["get", "org.gnome.desktop.interface", "color-scheme"])
                    .output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                let next = if current.contains("prefer-dark") {
                    "default"
                } else {
                    "prefer-dark"
                };
                Self::run_process(
                    "gsettings",
                    &["set", "org.gnome.desktop.interface", "color-scheme", next],
                    Duration::from_secs(5),
                    if next == "prefer-dark" {
                        "Switched to Dark Mode"
                    } else {
                        "Switched to Light Mode"
                    },
                )
            }
            SystemToggle::WifiOn | SystemToggle::WifiOff => {
                let on = toggle == SystemToggle::WifiOn;
                if command_exists("nmcli") {
                    return Self::run_process(
                        "nmcli",
                        &["radio", "wifi", if on { "on" } else { "off" }],
                        Duration::from_secs(10),
                        if on { "Wi-Fi on" } else { "Wi-Fi off" },
                    );
                }
                if command_exists("rfkill") {
                    return Self::run_process(
                        "rfkill",
                        &[if on { "unblock" } else { "block" }, "wifi"],
                        Duration::from_secs(10),
                        if on { "Wi-Fi on" } else { "Wi-Fi off" },
                    );
                }
                Outcome::err("Neither nmcli nor rfkill is installed to control Wi-Fi.")
            }
            SystemToggle::DoNotDisturb => {
                if command_exists("makoctl") {
                    return Self::run_process(
                        "makoctl",
                        &["mode", "-t", "do-not-disturb"],
                        Duration::from_secs(5),
                        "Toggled Do Not Disturb",
                    );
                }
                if command_exists("swaync-client") {
                    return Self::run_process(
                        "swaync-client",
                        &["-d"],
                        Duration::from_secs(5),
                        "Toggled Do Not Disturb",
                    );
                }
                if command_exists("dunstctl") {
                    return Self::run_process(
                        "dunstctl",
                        &["set-paused", "toggle"],
                        Duration::from_secs(5),
                        "Toggled Do Not Disturb",
                    );
                }
                if command_exists("gsettings") {
                    let current = Command::new("gsettings")
                        .args(["get", "org.gnome.desktop.notifications", "show-banners"])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    let next = if current == "false" { "true" } else { "false" };
                    return Self::run_process(
                        "gsettings",
                        &["set", "org.gnome.desktop.notifications", "show-banners", next],
                        Duration::from_secs(5),
                        if next == "false" {
                            "Do Not Disturb enabled"
                        } else {
                            "Do Not Disturb disabled"
                        },
                    );
                }
                Outcome::err("No supported notification daemon found for Do Not Disturb.")
            }
            SystemToggle::Sleep => Self::run_process(
                "systemctl",
                &["suspend"],
                Duration::from_secs(10),
                "Sleeping",
            ),
            SystemToggle::LockScreen => {
                for locker in ["hyprlock", "swaylock", "gtklock"] {
                    if command_exists(locker) {
                        return Self::spawn_detached(locker, &[], "Locking screen");
                    }
                }
                Self::run_process(
                    "loginctl",
                    &["lock-session"],
                    Duration::from_secs(5),
                    "Locking screen",
                )
            }
            SystemToggle::EmptyTrash => Self::empty_trash(),
            SystemToggle::ShowHiddenFiles | SystemToggle::HideHiddenFiles => {
                if !command_exists("gsettings") {
                    return Outcome::err("gsettings not found.");
                }
                let val = if toggle == SystemToggle::ShowHiddenFiles {
                    "true"
                } else {
                    "false"
                };
                let _ = Command::new("gsettings")
                    .args(["set", "org.gtk.Settings.FileChooser", "show-hidden", val])
                    .status();
                let res = Self::run_process(
                    "gsettings",
                    &["set", "org.gtk.gtk4.Settings.FileChooser", "show-hidden", val],
                    Duration::from_secs(5),
                    if toggle == SystemToggle::ShowHiddenFiles {
                        "Showing hidden files"
                    } else {
                        "Hiding hidden files"
                    },
                );
                res
            }
        }
    }

    fn empty_trash() -> Outcome {
        if command_exists("gio") {
            let res = Self::run_process(
                "gio",
                &["trash", "--empty"],
                Duration::from_secs(30),
                "Emptied Trash",
            );
            if res.succeeded {
                return res;
            }
        }
        let Some(data_local) = dirs::data_local_dir() else {
            return Outcome::err("Could not locate Trash folder.");
        };
        let trash = data_local.join("Trash");
        for sub in ["files", "info"] {
            let dir = trash.join(sub);
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let _ = if p.is_dir() && !p.is_symlink() {
                        fs::remove_dir_all(&p)
                    } else {
                        fs::remove_file(&p)
                    };
                }
            }
        }
        Outcome::ok("Emptied Trash")
    }

    pub fn run_process(
        executable: &str,
        arguments: &[&str],
        timeout: Duration,
        success: &str,
    ) -> Outcome {
        let mut child = match Command::new(executable)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return Outcome::err(format!("{executable}: {e}")),
        };
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        return Outcome::ok(success);
                    }
                    let stderr = child
                        .wait_with_output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                        .unwrap_or_default();
                    let msg = if stderr.is_empty() {
                        format!(
                            "The action exited with status {}.",
                            status.code().unwrap_or(-1)
                        )
                    } else {
                        stderr.chars().take(256).collect()
                    };
                    return Outcome::err(msg);
                }
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Outcome::err("The action timed out.");
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Outcome::err(e.to_string()),
            }
        }
    }
}

/// Parses a Freedesktop `.desktop` `Exec=` command string, stripping `%u`, `%U`, `%f`, `%F`, `%i`,
/// `%c`, `%k` field codes and handling quotes.
pub fn parse_desktop_exec(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = exec.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    let mut out = Vec::new();
    for tok in tokens {
        if matches!(
            tok.as_str(),
            "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%i" | "%c" | "%k" | "%v" | "%m"
        ) {
            continue;
        }
        let cleaned = tok
            .replace("%%", "%")
            .replace("%u", "")
            .replace("%U", "")
            .replace("%f", "")
            .replace("%F", "");
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

pub fn command_exists(name: &str) -> bool {
    if name.contains('/') {
        return Path::new(name).is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let full = dir.join(name);
        full.is_file()
    })
}

fn find_terminal() -> Option<String> {
    if let Ok(term) = std::env::var("TERMINAL") {
        let t = term.trim();
        if !t.is_empty() && command_exists(t) {
            return Some(t.to_string());
        }
    }
    for candidate in [
        "xdg-terminal-exec",
        "ghostty",
        "alacritty",
        "kitty",
        "foot",
        "wezterm",
        "konsole",
        "gnome-terminal",
        "xterm",
    ] {
        if command_exists(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}
