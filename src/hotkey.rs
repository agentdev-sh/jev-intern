use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::executor::command_exists;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: String,
}

impl HotkeySpec {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.chars().any(char::is_control) {
            return None;
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut super_key = false;
        let mut key: Option<String> = None;

        for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match part.to_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "mod1" => alt = true,
                "shift" => shift = true,
                "super" | "mod" | "mod4" | "meta" | "win" | "logo" => super_key = true,
                other => {
                    if key.is_some() {
                        return None;
                    }
                    key = Some(normalize_key_name(other));
                }
            }
        }
        let key = key?;
        if key.is_empty()
            || key.len() > 32
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return None;
        }
        Some(Self {
            ctrl,
            alt,
            shift,
            super_key,
            key,
        })
    }

    /// Canonical display format, e.g. `Alt+Space`, `Super+Shift+K`.
    pub fn display(&self) -> String {
        let mut parts = Vec::new();
        if self.super_key {
            parts.push("Super");
        }
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        let mut out = parts.join("+");
        if !out.is_empty() {
            out.push('+');
        }
        out.push_str(&self.key);
        out
    }

    pub fn to_niri_chord(&self) -> String {
        let mut parts = Vec::new();
        if self.super_key {
            parts.push("Mod");
        }
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        let mut out = parts.join("+");
        if !out.is_empty() {
            out.push('+');
        }
        out.push_str(&self.key);
        out
    }

    pub fn to_hyprland_bind(&self) -> String {
        let mut mods = Vec::new();
        if self.super_key {
            mods.push("SUPER");
        }
        if self.ctrl {
            mods.push("CTRL");
        }
        if self.alt {
            mods.push("ALT");
        }
        if self.shift {
            mods.push("SHIFT");
        }
        format!(
            "bind = {}, {}, exec, intern toggle # intern-hotkey",
            mods.join(" "),
            self.key.to_uppercase()
        )
    }

    pub fn to_sway_bind(&self) -> String {
        let mut parts = Vec::new();
        if self.super_key {
            parts.push("Mod4");
        }
        if self.ctrl {
            parts.push("Control");
        }
        if self.alt {
            parts.push("Mod1");
        }
        if self.shift {
            parts.push("Shift");
        }
        let key_sym = if self.key.eq_ignore_ascii_case("space") {
            "space".to_string()
        } else {
            self.key.to_lowercase()
        };
        let chord = if parts.is_empty() {
            key_sym
        } else {
            format!("{}+{key_sym}", parts.join("+"))
        };
        format!("bindsym {chord} exec intern toggle # intern-hotkey")
    }
}

fn normalize_key_name(raw: &str) -> String {
    match raw.to_lowercase().as_str() {
        "space" | " " => "Space".to_string(),
        "return" | "enter" => "Return".to_string(),
        "tab" => "Tab".to_string(),
        "escape" | "esc" => "Escape".to_string(),
        "slash" | "/" => "Slash".to_string(),
        "semicolon" | ";" => "Semicolon".to_string(),
        "comma" | "," => "Comma".to_string(),
        "period" | "." => "Period".to_string(),
        other if other.len() == 1 => other.to_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compositor {
    Niri,
    Hyprland,
    Sway,
    Unknown,
}

pub fn detect_compositor() -> Compositor {
    if std::env::var_os("NIRI_SOCKET").is_some() {
        return Compositor::Niri;
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return Compositor::Hyprland;
    }
    if std::env::var_os("SWAYSOCK").is_some() {
        return Compositor::Sway;
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    if desktop.contains("niri") {
        Compositor::Niri
    } else if desktop.contains("hyprland") {
        Compositor::Hyprland
    } else if desktop.contains("sway") {
        Compositor::Sway
    } else {
        Compositor::Unknown
    }
}

/// Apply the configured hotkey to the active Wayland compositor's config file (using a managed
/// `intern-hotkey` marker so existing user bindings are untouched).
pub fn apply_compositor_hotkey(hotkey: &str) -> Result<String, String> {
    let spec = HotkeySpec::parse(hotkey)
        .ok_or_else(|| "Invalid keybinding (use e.g. Alt+Space or Super+Space).".to_string())?;
    let cfg_dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from("/tmp"));

    match detect_compositor() {
        Compositor::Niri => {
            let path = cfg_dir.join("niri/config.kdl");
            update_niri_config(&path, &spec)?;
            Ok(format!("Applied {} to Niri config", spec.display()))
        }
        Compositor::Hyprland => {
            let path = cfg_dir.join("hypr/hyprland.conf");
            update_line_config(&path, "# intern-hotkey", &spec.to_hyprland_bind())?;
            if command_exists("hyprctl") {
                let _ = Command::new("hyprctl")
                    .arg("reload")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            Ok(format!("Applied {} to Hyprland config", spec.display()))
        }
        Compositor::Sway => {
            let path = cfg_dir.join("sway/config");
            update_line_config(&path, "# intern-hotkey", &spec.to_sway_bind())?;
            if command_exists("swaymsg") {
                let _ = Command::new("swaymsg")
                    .arg("reload")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            Ok(format!("Applied {} to Sway config", spec.display()))
        }
        Compositor::Unknown => Ok(format!(
            "Saved {} (bind `intern toggle` in your compositor)",
            spec.display()
        )),
    }
}

pub fn update_niri_config(path: &Path, spec: &HotkeySpec) -> Result<(), String> {
    let bind_line = format!(
        "    {} {{ spawn \"intern\" \"toggle\"; }} // intern-hotkey",
        spec.to_niri_chord()
    );
    let content = fs::read_to_string(path).unwrap_or_default();
    let updated = patch_niri_kdl(&content, &bind_line);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create niri config dir: {e}"))?;
    }
    write_atomic_text(path, &updated).map_err(|e| format!("Could not update Niri config: {e}"))
}

pub fn patch_niri_kdl(content: &str, bind_line: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(ToString::to_string).collect();

    // 1. Replace existing managed line in place if present.
    if let Some(pos) = lines.iter().position(|l| l.contains("// intern-hotkey")) {
        lines[pos] = bind_line.to_string();
        let mut out = lines.join("\n");
        out.push('\n');
        return out;
    }

    // 2. Otherwise insert inside the existing `binds { ... }` block before its closing `}`.
    let mut in_binds = false;
    let mut brace_depth: i32 = 0;
    let mut insert_at: Option<usize> = None;

    for (idx, line) in lines.iter().enumerate() {
        let code = strip_kdl_comment(line);
        let trimmed = code.trim();
        if !in_binds {
            if (trimmed == "binds {" || trimmed.starts_with("binds ") || trimmed.starts_with("binds{"))
                && trimmed.contains('{')
            {
                in_binds = true;
                brace_depth = count_braces(code);
                if brace_depth <= 0 {
                    // Single-line `binds {}`
                    in_binds = false;
                }
            }
        } else {
            let next_depth = brace_depth + count_braces(code);
            if next_depth <= 0 {
                insert_at = Some(idx);
                break;
            }
            brace_depth = next_depth;
        }
    }

    if let Some(pos) = insert_at {
        lines.insert(pos, bind_line.to_string());
    } else {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.is_empty()) {
            lines.push(String::new());
        }
        lines.push("binds {".to_string());
        lines.push(bind_line.to_string());
        lines.push("}".to_string());
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn update_line_config(path: &Path, marker: &str, line: &str) -> Result<(), String> {
    let content = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = content.lines().map(ToString::to_string).collect();
    if let Some(pos) = lines.iter().position(|l| l.contains(marker)) {
        lines[pos] = line.to_string();
    } else {
        lines.push(line.to_string());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create config dir: {e}"))?;
    }
    let mut out = lines.join("\n");
    out.push('\n');
    write_atomic_text(path, &out).map_err(|e| format!("Could not write config: {e}"))
}

fn write_atomic_text(path: &Path, content: &str) -> std::io::Result<()> {
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, content)?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp, perms);
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn strip_kdl_comment(line: &str) -> &str {
    // Simple comment strip (ignoring `//` inside double-quoted strings)
    let mut in_quotes = false;
    let mut prev_slash = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                prev_slash = false;
            }
            '/' if !in_quotes => {
                if prev_slash {
                    return &line[..idx - 1];
                }
                prev_slash = true;
            }
            _ => prev_slash = false,
        }
    }
    line
}

fn count_braces(code: &str) -> i32 {
    let mut in_quotes = false;
    let mut delta = 0;
    for ch in code.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '{' if !in_quotes => delta += 1,
            '}' if !in_quotes => delta -= 1,
            _ => {}
        }
    }
    delta
}
