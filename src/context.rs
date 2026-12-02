use std::collections::HashSet;
use std::process::{Command, Stdio};

use chrono::{Datelike, Local, Timelike};

use crate::executor::command_exists;
use crate::jev_questions::LaunchContext;

/// Captures local desktop context (frontmost app, recent apps, clipboard kind, time of day,
/// weekday) on Linux/Wayland without reading window titles or clipboard contents.
pub fn capture_context() -> LaunchContext {
    let now = Local::now();
    let weekday = match now.weekday() {
        chrono::Weekday::Mon => "Monday",
        chrono::Weekday::Tue => "Tuesday",
        chrono::Weekday::Wed => "Wednesday",
        chrono::Weekday::Thu => "Thursday",
        chrono::Weekday::Fri => "Friday",
        chrono::Weekday::Sat => "Saturday",
        chrono::Weekday::Sun => "Sunday",
    };
    let (frontmost_app, recent_apps) = capture_wayland_apps();
    LaunchContext {
        frontmost_app,
        recent_apps,
        clipboard_kind: capture_clipboard_kind(),
        time_of_day: LaunchContext::time_of_day(now.hour()).to_string(),
        weekday: weekday.to_string(),
    }
}

fn capture_clipboard_kind() -> String {
    if !command_exists("wl-paste") {
        return "empty".to_string();
    }
    let Ok(output) = Command::new("wl-paste")
        .args(["--list-types"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return "empty".to_string();
    };
    if !output.status.success() {
        return "empty".to_string();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let types: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if types.is_empty() {
        return "empty".to_string();
    }
    if types.iter().any(|t| *t == "text/uri-list") {
        return "file".to_string();
    }
    if types.iter().any(|t| t.starts_with("image/")) {
        return "image".to_string();
    }
    if types
        .iter()
        .any(|t| t.starts_with("text/plain") || *t == "UTF8_STRING" || *t == "STRING")
    {
        return "text".to_string();
    }
    "other".to_string()
}

fn capture_wayland_apps() -> (String, Vec<String>) {
    // 1. Niri
    if std::env::var_os("NIRI_SOCKET").is_some() && command_exists("niri") {
        if let Some(res) = capture_niri_apps() {
            return res;
        }
    }
    // 2. Hyprland
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && command_exists("hyprctl") {
        if let Some(res) = capture_hyprland_apps() {
            return res;
        }
    }
    // 3. Sway
    if std::env::var_os("SWAYSOCK").is_some() && command_exists("swaymsg") {
        if let Some(res) = capture_sway_apps() {
            return res;
        }
    }
    (String::new(), Vec::new())
}

fn capture_niri_apps() -> Option<(String, Vec<String>)> {
    let focused_out = Command::new("niri")
        .args(["msg", "-j", "focused-window"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let frontmost = serde_json::from_slice::<serde_json::Value>(&focused_out.stdout)
        .ok()
        .and_then(|v| v.get("app_id").and_then(|a| a.as_str()).map(clean_app_id))
        .unwrap_or_default();

    let mut recent = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(win_out) = Command::new("niri")
        .args(["msg", "-j", "windows"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if let Ok(serde_json::Value::Array(arr)) = serde_json::from_slice(&win_out.stdout) {
            for w in arr {
                if let Some(app_id) = w.get("app_id").and_then(|a| a.as_str()) {
                    let name = clean_app_id(app_id);
                    if !name.is_empty() && name != "intern" && seen.insert(name.clone()) {
                        recent.push(name);
                        if recent.len() >= 8 {
                            break;
                        }
                    }
                }
            }
        }
    }
    Some((frontmost, recent))
}

fn capture_hyprland_apps() -> Option<(String, Vec<String>)> {
    let active_out = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let frontmost = serde_json::from_slice::<serde_json::Value>(&active_out.stdout)
        .ok()
        .and_then(|v| v.get("class").and_then(|a| a.as_str()).map(clean_app_id))
        .unwrap_or_default();

    let mut recent = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(clients_out) = Command::new("hyprctl")
        .args(["clients", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if let Ok(serde_json::Value::Array(arr)) = serde_json::from_slice(&clients_out.stdout) {
            for w in arr {
                if let Some(class) = w.get("class").and_then(|a| a.as_str()) {
                    let name = clean_app_id(class);
                    if !name.is_empty() && name != "intern" && seen.insert(name.clone()) {
                        recent.push(name);
                        if recent.len() >= 8 {
                            break;
                        }
                    }
                }
            }
        }
    }
    Some((frontmost, recent))
}

fn capture_sway_apps() -> Option<(String, Vec<String>)> {
    let out = Command::new("swaymsg")
        .args(["-t", "get_tree"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let tree: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let mut frontmost = String::new();
    let mut recent = Vec::new();
    let mut seen = HashSet::new();
    collect_sway_nodes(&tree, &mut frontmost, &mut recent, &mut seen);
    Some((frontmost, recent))
}

fn collect_sway_nodes(
    node: &serde_json::Value,
    frontmost: &mut String,
    recent: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    if let Some(app_id) = node.get("app_id").and_then(|v| v.as_str()) {
        let name = clean_app_id(app_id);
        if !name.is_empty() && name != "intern" {
            if node.get("focused").and_then(|v| v.as_bool()) == Some(true) {
                *frontmost = name.clone();
            }
            if recent.len() < 8 && seen.insert(name.clone()) {
                recent.push(name);
            }
        }
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(|v| v.as_array()) {
            for child in children {
                collect_sway_nodes(child, frontmost, recent, seen);
            }
        }
    }
}

fn clean_app_id(raw: &str) -> String {
    let trimmed = raw.trim();
    // Reverse-DNS app IDs like "org.mozilla.firefox" -> "firefox"
    let short = trimmed.rsplit('.').next().unwrap_or(trimmed);
    short.to_string()
}
