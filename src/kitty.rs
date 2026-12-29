//! Kitty remote-control helpers for detecting and driving Antigravity CLI (`agy`).

use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use log::debug;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const QUERY_TIMEOUT: Duration = Duration::from_millis(500);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BELOW_PROMPT_BOXES: usize = 3;
const OVERLAY_MARKERS: &[&str] = &[
    "Switch Model",
    "Search:",
    "Set Effort",
    "esc Go Back",
    "Esc to cancel",
    "↑/↓ Navigate",
];

/// A resolved Kitty pane reachable over its remote-control Unix socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyPane {
    pub socket: String,
    pub window_id: u64,
}

/// Visibility and draft state of `agy`'s prompt box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyPromptState {
    Hidden,
    Empty,
    NonEmpty,
}

#[derive(Debug, Deserialize)]
struct KittyOsWindow {
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    tabs: Vec<KittyTab>,
}

#[derive(Debug, Deserialize)]
struct KittyTab {
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    windows: Vec<KittyWindow>,
}

#[derive(Debug, Deserialize)]
struct KittyWindow {
    id: u64,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    in_alternate_screen: bool,
    #[serde(default)]
    foreground_processes: Vec<KittyForegroundProcess>,
}

#[derive(Debug, Deserialize)]
struct KittyForegroundProcess {
    #[serde(default)]
    cmdline: Vec<String>,
}

/// Resolves the active Kitty pane running `agy` with an empty visible prompt box.
pub async fn resolve_empty_agy_prompt(kitty_pid: u32) -> Option<KittyPane> {
    let socket = kitty_socket_for_pid(kitty_pid).await?;
    let ls_json = run_kitten_output(&["--to", &socket, "ls"], QUERY_TIMEOUT).await?;
    let window_id = active_agy_window_id_from_ls(&ls_json)?;
    let match_arg = format!("id:{window_id}");
    let ansi_screen = run_kitten_output(
        &["--to", &socket, "get-text", "--match", &match_arg, "--ansi"],
        QUERY_TIMEOUT,
    )
    .await?;

    if parse_agy_prompt(&ansi_screen) == AgyPromptState::Empty {
        Some(KittyPane { socket, window_id })
    } else {
        debug!("skipping agy passthrough: prompt is not visible and empty");
        None
    }
}

/// Sends a text command to the Kitty pane followed by Enter.
pub async fn send_command(pane: &KittyPane, command: &str) -> Result<()> {
    let match_arg = format!("id:{}", pane.window_id);
    let mut cmd = Command::new("kitten");
    cmd.args([
        "@",
        "--to",
        &pane.socket,
        "send-text",
        "--match",
        &match_arg,
        "--stdin",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .context("failed to start kitten @ send-text")?;
    let mut stdin = child
        .stdin
        .take()
        .context("missing stdin for kitten @ send-text")?;
    let command_bytes = command.as_bytes().to_vec();

    let status = tokio::time::timeout(SEND_TIMEOUT, async move {
        stdin
            .write_all(&command_bytes)
            .await
            .context("failed writing to kitten @ send-text stdin")?;
        drop(stdin);
        child
            .wait()
            .await
            .context("failed waiting for kitten @ send-text")
    })
    .await
    .context("kitten @ send-text timed out")??;

    if !status.success() {
        anyhow::bail!("kitten @ send-text exited with {status}");
    }

    send_key(pane, "enter").await
}

/// Sends a single key press to the Kitty pane.
pub async fn send_key(pane: &KittyPane, key: &str) -> Result<()> {
    let match_arg = format!("id:{}", pane.window_id);
    let mut cmd = Command::new("kitten");
    cmd.args([
        "@",
        "--to",
        &pane.socket,
        "send-key",
        "--match",
        &match_arg,
        key,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start kitten @ send-key {key}"))?;
    let status = tokio::time::timeout(SEND_TIMEOUT, child.wait())
        .await
        .with_context(|| format!("kitten @ send-key {key} timed out"))?
        .with_context(|| format!("failed waiting for kitten @ send-key {key}"))?;

    if !status.success() {
        anyhow::bail!("kitten @ send-key {key} exited with {status}");
    }
    Ok(())
}

async fn kitty_socket_for_pid(pid: u32) -> Option<String> {
    let path = PathBuf::from(format!("/tmp/kitty-{pid}"));
    let meta = tokio::fs::symlink_metadata(&path).await.ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return None;
    }
    Some(format!("unix:{}", path.display()))
}

async fn run_kitten_output(args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new("kitten");
    cmd.arg("@")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let output = tokio::time::timeout(timeout, cmd.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn pick_active<'a, T>(
    items: &'a [T],
    is_focused: impl Fn(&T) -> bool,
    is_active: impl Fn(&T) -> bool,
) -> Option<&'a T> {
    items
        .iter()
        .find(|item| is_focused(item))
        .or_else(|| items.iter().find(|item| is_active(item)))
        .or_else(|| (items.len() == 1).then(|| &items[0]))
}

/// Extracts the active Kitty window ID if its foreground process is `agy`
/// and it is not in the alternate screen.
fn active_agy_window_id_from_ls(ls_json: &str) -> Option<u64> {
    let os_windows: Vec<KittyOsWindow> = serde_json::from_str(ls_json).ok()?;
    let os_window = pick_active(&os_windows, |w| w.is_focused, |w| w.is_active)?;
    let tab = pick_active(&os_window.tabs, |t| t.is_focused, |t| t.is_active)?;
    let window = pick_active(&tab.windows, |w| w.is_focused, |w| w.is_active)?;

    if window.in_alternate_screen {
        return None;
    }

    let has_agy = window.foreground_processes.iter().any(|proc| {
        proc.cmdline
            .first()
            .and_then(|arg0| Path::new(arg0).file_name())
            .and_then(|name| name.to_str())
            == Some("agy")
    });
    has_agy.then_some(window.id)
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn is_top_divider(line: &str) -> bool {
    line.chars().count() >= 10 && line.chars().all(|c| c == '─')
}

fn is_bottom_divider(line: &str) -> bool {
    line.chars().count() >= 10 && line.starts_with("────") && line.ends_with("──")
}

fn last_bottom_divider_index(lines: &[&str]) -> Option<usize> {
    lines.iter().rposition(|line| is_bottom_divider(line))
}

fn find_prompt_bounds(lines: &[String]) -> Option<(usize, usize)> {
    let last_non_empty = lines.iter().rposition(|line| !line.trim().is_empty())?;
    if last_non_empty < 2 {
        return None;
    }

    let search_floor = last_non_empty.saturating_sub(24);
    let bottom_idx = (search_floor..=last_non_empty)
        .rev()
        .find(|&i| is_bottom_divider(lines[i].trim_end()))?;
    if bottom_idx < 2 {
        return None;
    }

    let mut candidate_bottom = bottom_idx;
    for _ in 0..=MAX_BELOW_PROMPT_BOXES {
        let top_floor = candidate_bottom.saturating_sub(30);
        let top_idx = (top_floor..candidate_bottom)
            .rev()
            .find(|&i| is_top_divider(lines[i].trim_end()))?;
        if candidate_bottom - top_idx < 2 {
            return None;
        }

        let box_lines = &lines[top_idx + 1..candidate_bottom];
        if box_lines[0].trim_end().starts_with('>') {
            return Some((top_idx, candidate_bottom));
        }

        if box_lines
            .iter()
            .any(|ln| OVERLAY_MARKERS.iter().any(|marker| ln.contains(marker)))
        {
            return None;
        }

        if top_idx < 2 || top_idx < search_floor {
            return None;
        }
        candidate_bottom = top_idx;
    }

    None
}

fn has_bottom_overlay(lines: &[String], bottom_idx: usize) -> bool {
    let below: Vec<&str> = lines[bottom_idx + 1..]
        .iter()
        .map(|ln| ln.trim_end())
        .filter(|ln| !ln.is_empty())
        .collect();
    if below
        .iter()
        .any(|ln| OVERLAY_MARKERS.iter().any(|marker| ln.contains(marker)))
    {
        return true;
    }
    if let Some(last_div) = last_bottom_divider_index(&below) {
        let banner_lines = below[..last_div]
            .iter()
            .filter(|ln| !is_top_divider(ln))
            .count();
        let status_lines = below.len() - last_div - 1;
        banner_lines > 6 || status_lines > 5
    } else {
        below.len() > 5
    }
}

/// Returns true if the text after `>` begins with a dim (`2`) or bright-black
/// (`90`) ANSI SGR placeholder sequence (allowing leading SGR resets and spaces).
fn is_dim_placeholder(after_prompt: &str) -> bool {
    let mut rest = after_prompt;
    loop {
        if let Some(sgr) = rest.strip_prefix("\x1b[") {
            let Some(end) = sgr.find('m') else {
                return false;
            };
            let params = &sgr[..end];
            if params
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
            {
                if params
                    .split(';')
                    .any(|part| part == "2" || part == "90")
                {
                    return true;
                }
                rest = &sgr[end + 1..];
                continue;
            }
            return false;
        }
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if trimmed.len() == rest.len() {
            return false;
        }
        rest = trimmed;
    }
}

/// Parses `agy`'s prompt box from ANSI-formatted terminal screen text.
fn parse_agy_prompt(ansi_screen: &str) -> AgyPromptState {
    let ansi_lines: Vec<&str> = ansi_screen.lines().collect();
    let plain_lines: Vec<String> = ansi_lines.iter().map(|line| strip_ansi(line)).collect();

    let Some((top_idx, bottom_idx)) = find_prompt_bounds(&plain_lines) else {
        return AgyPromptState::Hidden;
    };
    if has_bottom_overlay(&plain_lines, bottom_idx) {
        return AgyPromptState::Hidden;
    }

    let prompt_lines = &plain_lines[top_idx + 1..bottom_idx];
    let first_raw = prompt_lines[0].trim_end();
    if !first_raw.starts_with('>') {
        return AgyPromptState::Hidden;
    }

    // Ignore dim/gray placeholder text on a single-line empty prompt.
    if prompt_lines.len() == 1 {
        if let Some(ansi_first) = ansi_lines.get(top_idx + 1) {
            if let Some((_, after_prompt)) = ansi_first.split_once('>') {
                if is_dim_placeholder(after_prompt) {
                    return AgyPromptState::Empty;
                }
            }
        }
    }

    let first_body = first_raw
        .strip_prefix("> ")
        .or_else(|| first_raw.strip_prefix('>'))
        .unwrap_or("");
    if !first_body.trim().is_empty() {
        return AgyPromptState::NonEmpty;
    }
    for line in &prompt_lines[1..] {
        let stripped = line.trim_end();
        let body = stripped.strip_prefix("  ").unwrap_or(stripped);
        if !body.trim().is_empty() {
            return AgyPromptState::NonEmpty;
        }
    }
    AgyPromptState::Empty
}

#[cfg(test)]
mod tests {
    use super::*;

    fn divider() -> &'static str {
        "────────────────────────────────────────────────────────────"
    }

    #[test]
    fn active_agy_window_matches_focused_or_active_agy_pane() {
        let ls = r#"[{
            "is_focused": false,
            "is_active": true,
            "tabs": [
                {
                    "is_focused": false,
                    "is_active": false,
                    "windows": [{
                        "id": 1,
                        "is_focused": false,
                        "is_active": true,
                        "foreground_processes": [{"cmdline": ["zsh"]}]
                    }]
                },
                {
                    "is_focused": false,
                    "is_active": true,
                    "windows": [
                        {
                            "id": 2,
                            "is_focused": false,
                            "is_active": false,
                            "foreground_processes": [{"cmdline": ["zsh"]}]
                        },
                        {
                            "id": 3,
                            "is_focused": false,
                            "is_active": true,
                            "foreground_processes": [{"cmdline": ["/usr/local/bin/agy", "--resume"]}]
                        }
                    ]
                }
            ]
        }]"#;
        assert_eq!(active_agy_window_id_from_ls(ls), Some(3));
    }

    #[test]
    fn active_agy_window_rejects_inactive_alt_screen_non_agy_and_invalid_json() {
        let inactive_agy = r#"[{
            "is_focused": true,
            "is_active": true,
            "tabs": [{
                "is_focused": true,
                "is_active": true,
                "windows": [
                    {
                        "id": 1,
                        "is_focused": false,
                        "is_active": false,
                        "foreground_processes": [{"cmdline": ["agy"]}]
                    },
                    {
                        "id": 2,
                        "is_focused": true,
                        "is_active": true,
                        "foreground_processes": [{"cmdline": ["python3", "overlay.py"]}]
                    }
                ]
            }]
        }]"#;
        assert_eq!(active_agy_window_id_from_ls(inactive_agy), None);

        let alt_screen = r#"[{
            "is_focused": true,
            "is_active": true,
            "tabs": [{
                "is_focused": true,
                "is_active": true,
                "windows": [{
                    "id": 5,
                    "is_focused": true,
                    "is_active": true,
                    "in_alternate_screen": true,
                    "foreground_processes": [{"cmdline": ["agy"]}]
                }]
            }]
        }]"#;
        assert_eq!(active_agy_window_id_from_ls(alt_screen), None);

        let copilot = r#"[{
            "is_focused": true,
            "is_active": true,
            "tabs": [{
                "is_focused": true,
                "is_active": true,
                "windows": [{
                    "id": 7,
                    "is_focused": true,
                    "is_active": true,
                    "foreground_processes": [{"cmdline": ["copilot"]}]
                }]
            }]
        }]"#;
        assert_eq!(active_agy_window_id_from_ls(copilot), None);
        assert_eq!(active_agy_window_id_from_ls("not json"), None);
    }

    #[test]
    fn parse_agy_prompt_detects_empty_and_ansi_colored_prompt() {
        let screen = format!(
            "output line\n\x1b[90m{}\n\x1b[m\x1b[94m>\n\x1b[m\x1b[90m{}\n[accept-edits]   Gemini Neon (high)\n",
            divider(),
            divider()
        );
        assert_eq!(parse_agy_prompt(&screen), AgyPromptState::Empty);
    }

    #[test]
    fn parse_agy_prompt_ignores_dim_and_gray_placeholders() {
        let dim = format!(
            "{}\n> \x1b[2mAsk anything...\x1b[m\n{}\n[default]\n",
            divider(),
            divider()
        );
        assert_eq!(parse_agy_prompt(&dim), AgyPromptState::Empty);

        let gray = format!(
            "{}\n\x1b[94m>\x1b[m \x1b[90mType a message\x1b[m\n{}\n[default]\n",
            divider(),
            divider()
        );
        assert_eq!(parse_agy_prompt(&gray), AgyPromptState::Empty);
    }

    #[test]
    fn parse_agy_prompt_detects_single_and_multiline_draft_text() {
        let single = format!(
            "{}\n> hello world\n{}\n[accept-edits]\n",
            divider(),
            divider()
        );
        assert_eq!(parse_agy_prompt(&single), AgyPromptState::NonEmpty);

        let multi = format!(
            "{}\n> \n  continuation line\n{}\n[accept-edits]\n",
            divider(),
            divider()
        );
        assert_eq!(parse_agy_prompt(&multi), AgyPromptState::NonEmpty);
    }

    #[test]
    fn parse_agy_prompt_hides_overlays_and_plain_shell() {
        for marker in ["Switch Model", "Search: neon", "Set Effort", "Esc to cancel"] {
            let overlay = format!(
                "{}\n> \n{}\n{}\n",
                divider(),
                divider(),
                marker
            );
            assert_eq!(parse_agy_prompt(&overlay), AgyPromptState::Hidden, "{marker}");
        }

        let shell = "daap@host ~/Codes % ls -la\nsrc  Cargo.toml\n";
        assert_eq!(parse_agy_prompt(shell), AgyPromptState::Hidden);
    }
}
