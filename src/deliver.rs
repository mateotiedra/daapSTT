//! Text and native clipboard delivery via wtype.

use anyhow::{Context, Result};
use log::{debug, warn};
use tokio::process::Command;

use crate::clipboard::{self, PastePlan, PasteShortcut};
use crate::placeholder::TranscriptChunk;

fn wtype_command() -> Command {
    // wtype maps its first keysym to physical Escape. Native Wayland Chrome
    // drops spaces and § there; reserve it with a release, never an Escape press.
    let mut command = Command::new("wtype");
    command.args(["-p", "Escape"]);
    command
}

/// A keyboard shortcut combination injected via `wtype`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    pub key: &'static str,
}

/// Inject a keyboard shortcut into the active Wayland window.
pub async fn send_shortcut(shortcut: Shortcut) -> Result<()> {
    debug!("sending native shortcut: {}", shortcut.key);
    run_wtype(&shortcut_args(shortcut), "native shortcut").await
}

fn shortcut_args(shortcut: Shortcut) -> Vec<&'static str> {
    let modifiers = [
        ("ctrl", shortcut.ctrl),
        ("shift", shortcut.shift),
        ("alt", shortcut.alt),
        ("logo", shortcut.meta),
    ];
    let mut args = Vec::with_capacity(14);
    for (name, active) in modifiers {
        if active {
            args.push("-M");
            args.push(name);
        }
    }
    args.extend(["-s", "100", "-P", shortcut.key, "-p", shortcut.key, "-s", "100"]);
    for (name, active) in modifiers.into_iter().rev() {
        if active {
            args.push("-m");
            args.push(name);
        }
    }
    args
}

/// Type the marker character into the active window.
pub async fn type_marker(marker: &str) -> Result<()> {
    debug!("typing marker");
    let mut command = wtype_command();
    command.arg("-").stdin(std::process::Stdio::piped());
    run_command_with_text(command, marker, "marker").await
}

/// Backspace to remove the marker character.
pub async fn backspace_marker() -> Result<()> {
    debug!("backspacing marker");
    run_wtype(&backspace_args(1), "marker backspace").await
}

/// Apply one realtime-tail replacement edit.
///
/// Backspaces and replacement text are sent through one `wtype` invocation so
/// their order is preserved. `backspaces` must count visible graphemes.
pub async fn apply_realtime_edit(backspaces: usize, text: &str) -> Result<()> {
    if backspaces == 0 && text.is_empty() {
        return Ok(());
    }

    debug!("applying realtime edit: {backspaces} backspaces");
    let mut command = wtype_command();
    for arg in backspace_args(backspaces) {
        command.arg(arg);
    }
    if text.is_empty() {
        command.stdin(std::process::Stdio::null());
        run_command(command, "realtime edit").await
    } else {
        command.arg("-").stdin(std::process::Stdio::piped());
        run_command_with_text(command, text, "realtime edit").await
    }
}

/// Type plain transcript text into the active window.
pub async fn type_text(text: &str) -> Result<()> {
    type_text_with_delay(text, None).await
}

/// Type transcript text with a target-specific delay between key events.
pub async fn type_text_paced(text: &str, delay_ms: u64) -> Result<()> {
    type_text_with_delay(text, Some(delay_ms)).await
}

async fn type_text_with_delay(text: &str, delay_ms: Option<u64>) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    debug!("typing transcript");
    type_with_wtype_delay(text, "text", delay_ms).await
}

/// Delivers transcript chunks in order, pasting the native clipboard at each
/// placeholder without reading or logging its payload.
pub async fn deliver_chunks(chunks: &[TranscriptChunk<'_>]) -> Result<()> {
    deliver_chunks_with_delay(chunks, None, false).await
}

/// Delivers chunks after text that remains immediately before them.
pub async fn deliver_chunks_after_text(
    chunks: &[TranscriptChunk<'_>],
    has_space_before: bool,
) -> Result<()> {
    deliver_chunks_with_delay(chunks, None, has_space_before).await
}

pub async fn deliver_chunks_paced(chunks: &[TranscriptChunk<'_>], delay_ms: u64) -> Result<()> {
    deliver_chunks_with_delay(chunks, Some(delay_ms), false).await
}

async fn deliver_chunks_with_delay(
    chunks: &[TranscriptChunk<'_>],
    delay_ms: Option<u64>,
    initial_has_space_before: bool,
) -> Result<()> {
    for (index, chunk) in chunks.iter().enumerate() {
        match chunk {
            TranscriptChunk::Literal(text) => type_text_with_delay(text, delay_ms).await?,
            TranscriptChunk::ClipboardPlaceholder => {
                let has_space_before = chunks[..index].last().map_or(
                    initial_has_space_before,
                    |chunk| {
                        matches!(chunk, TranscriptChunk::Literal(text) if text.ends_with(char::is_whitespace))
                    },
                );
                let has_space_after = chunks[index + 1..].first().is_some_and(|chunk| {
                    matches!(chunk, TranscriptChunk::Literal(text) if text.starts_with(char::is_whitespace))
                });
                paste_clipboard(has_space_before, has_space_after, delay_ms).await?;
            }
        }
    }
    Ok(())
}

async fn paste_clipboard(
    has_space_before: bool,
    has_space_after: bool,
    delay_ms: Option<u64>,
) -> Result<()> {
    let plan = clipboard::paste_plan().await;
    let (before, after) = paste_delimiters(plan, has_space_before, has_space_after);
    type_text_with_delay(before, delay_ms).await?;
    run_wtype(paste_args(plan.shortcut), "native paste").await?;
    type_text_with_delay(after, delay_ms).await
}

fn paste_delimiters(
    plan: PastePlan,
    has_space_before: bool,
    has_space_after: bool,
) -> (&'static str, &'static str) {
    if plan.is_image {
        (
            if has_space_before { "" } else { " " },
            if has_space_after { "" } else { " " },
        )
    } else {
        ("\"", "\"")
    }
}

fn backspace_args(backspaces: usize) -> Vec<&'static str> {
    std::iter::repeat_n(["-k", "backspace"], backspaces)
        .flatten()
        .collect()
}

fn paste_args(shortcut: PasteShortcut) -> &'static [&'static str] {
    // Keep modifiers held long enough for the compositor and target client to
    // observe them before V, then release them only after the key-up event has
    // been dispatched. A single immediate `-k v` can exit successfully while
    // the application silently misses the shortcut.
    match shortcut {
        PasteShortcut::CtrlV => &[
            "-M", "ctrl", "-s", "100", "-P", "v", "-p", "v", "-s", "100", "-m", "ctrl",
        ],
        PasteShortcut::CtrlShiftV => &[
            "-M", "ctrl", "-M", "shift", "-s", "100", "-P", "v", "-p", "v", "-s", "100", "-m",
            "shift", "-m", "ctrl",
        ],
    }
}

async fn type_with_wtype_delay(text: &str, operation: &str, delay_ms: Option<u64>) -> Result<()> {
    let mut command = wtype_command();
    command
        .args(type_args(delay_ms))
        .stdin(std::process::Stdio::piped());
    run_command_with_text(command, text, operation).await
}

fn type_args(delay_ms: Option<u64>) -> Vec<String> {
    match delay_ms {
        Some(delay_ms) => vec!["-d".into(), delay_ms.to_string(), "-".into()],
        None => vec!["-".into()],
    }
}

async fn run_wtype(args: &[&str], operation: &str) -> Result<()> {
    let mut command = wtype_command();
    command.args(args).stdin(std::process::Stdio::null());
    run_command(command, operation).await
}

async fn run_command_with_text(mut command: Command, text: &str, operation: &str) -> Result<()> {
    let mut child = command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start wtype for {operation}"))?;
    use tokio::io::AsyncWriteExt;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .await
            .with_context(|| format!("failed to write wtype {operation}"))?;
    }
    wait_for_wtype(child, operation).await
}

async fn run_command(mut command: Command, operation: &str) -> Result<()> {
    let child = command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start wtype for {operation}"))?;
    wait_for_wtype(child, operation).await
}

async fn wait_for_wtype(mut child: tokio::process::Child, operation: &str) -> Result<()> {
    let status = child
        .wait()
        .await
        .with_context(|| format!("failed waiting for wtype {operation}"))?;
    if !status.success() {
        warn!("wtype {operation} failed");
        anyhow::bail!("wtype {operation} failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_shortcut_command_sequences_are_exact() {
        assert_eq!(
            shortcut_args(Shortcut {
                ctrl: true,
                shift: true,
                alt: false,
                meta: false,
                key: "d",
            }),
            [
                "-M", "ctrl", "-M", "shift", "-s", "100", "-P", "d", "-p", "d", "-s", "100", "-m",
                "shift", "-m", "ctrl"
            ]
        );
        assert_eq!(
            shortcut_args(Shortcut {
                ctrl: true,
                shift: false,
                alt: false,
                meta: false,
                key: "v",
            }),
            ["-M", "ctrl", "-s", "100", "-P", "v", "-p", "v", "-s", "100", "-m", "ctrl"]
        );
        assert_eq!(
            shortcut_args(Shortcut {
                ctrl: false,
                shift: false,
                alt: false,
                meta: false,
                key: "F5",
            }),
            ["-s", "100", "-P", "F5", "-p", "F5", "-s", "100"]
        );
    }

    #[test]
    fn native_paste_command_sequences_are_exact() {
        assert_eq!(
            paste_args(PasteShortcut::CtrlV),
            ["-M", "ctrl", "-s", "100", "-P", "v", "-p", "v", "-s", "100", "-m", "ctrl"]
        );
        assert_eq!(
            paste_args(PasteShortcut::CtrlShiftV),
            [
                "-M", "ctrl", "-M", "shift", "-s", "100", "-P", "v", "-p", "v", "-s", "100", "-m",
                "shift", "-m", "ctrl"
            ]
        );
    }

    #[test]
    fn image_spaces_are_added_only_when_missing() {
        let image_plan = PastePlan {
            shortcut: PasteShortcut::CtrlV,
            is_image: true,
        };
        assert_eq!(paste_delimiters(image_plan, false, false), (" ", " "));
        assert_eq!(paste_delimiters(image_plan, true, true), ("", ""));
        assert_eq!(paste_delimiters(image_plan, true, false), ("", " "));
        assert_eq!(paste_delimiters(image_plan, false, true), (" ", ""));
    }

    #[test]
    fn text_paste_always_uses_quotes() {
        assert_eq!(
            paste_delimiters(
                PastePlan {
                    shortcut: PasteShortcut::CtrlShiftV,
                    is_image: false,
                },
                true,
                true,
            ),
            ("\"", "\"")
        );
    }

    #[test]
    fn backspace_planner_repeats_one_key_per_grapheme() {
        assert_eq!(backspace_args(2), ["-k", "backspace", "-k", "backspace"]);
    }
}
