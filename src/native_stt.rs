//! Passthrough to built-in speech-to-text shortcuts in matching browser fields
//! and terminal targets.

use std::future::Future;
use std::sync::Arc;

use log::{info, warn};
use tokio::sync::{mpsc, Notify};
use url::Url;

use crate::browser_bridge::{BrowserBridge, BrowserContext};
use crate::deliver::Shortcut;
use crate::hotkey::HotkeyEvent;
use crate::kitty::KittyPane;
use crate::window::ActiveWindow;
use crate::{config, deliver, kitty, notify, RecordingState, ReleaseStart};

pub const CTRL_SHIFT_D: Shortcut = Shortcut {
    ctrl: true,
    shift: true,
    alt: false,
    meta: false,
    key: "d",
};

pub const AGY_DICTATE_COMMAND: &str = "/voice dictate";
pub const AGY_STOP_KEY: &str = "enter";

struct BrowserRule {
    name: &'static str,
    host: &'static str,
    toggle_shortcut: Shortcut,
}

const BROWSER_RULES: &[BrowserRule] = &[BrowserRule {
    name: "Google Gemini",
    host: "gemini.google.com",
    toggle_shortcut: CTRL_SHIFT_D,
}];

/// Transport used to start and stop built-in speech-to-text for a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeSttBackend {
    WaylandShortcut(Shortcut),
    KittyCommand {
        pane: KittyPane,
        start_command: &'static str,
        stop_key: &'static str,
    },
}

/// A matched native speech-to-text target for the current focused field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSttTarget {
    pub name: &'static str,
    pub backend: NativeSttBackend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopTiming {
    AfterReleaseCompleted,
    OnReleaseStarted,
}

/// Matches a browser context against configured built-in STT site rules.
///
/// Requires both document focus and an editable input focus so shortcuts are
/// never hijacked when the address bar or non-editable page UI is focused.
pub fn match_browser_target(context: &BrowserContext) -> Option<NativeSttTarget> {
    if !context.document_focused || !context.editable_focused {
        return None;
    }
    let url = Url::parse(&context.url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    BROWSER_RULES
        .iter()
        .find(|rule| host.eq_ignore_ascii_case(rule.host))
        .map(|rule| NativeSttTarget {
            name: rule.name,
            backend: NativeSttBackend::WaylandShortcut(rule.toggle_shortcut),
        })
}

/// Resolves whether the currently active window and focused field should pass
/// the hotkey through to a built-in speech-to-text shortcut or command.
pub async fn resolve_target(
    active_window: Option<&ActiveWindow>,
    bridge: &BrowserBridge,
    gemini_native_stt: bool,
    agy_native_stt: bool,
) -> Option<NativeSttTarget> {
    let window = active_window?;
    if gemini_native_stt && crate::window::is_chrome_class(Some(&window.class)) {
        let context = bridge.query_target(window.title.as_deref()).await?;
        return match_browser_target(&context);
    }
    if agy_native_stt && crate::window::is_kitty_class(Some(&window.class)) {
        let pid = window.pid?;
        let pane = kitty::resolve_empty_agy_prompt(pid).await?;
        return Some(NativeSttTarget {
            name: "Antigravity CLI",
            backend: NativeSttBackend::KittyCommand {
                pane,
                start_command: AGY_DICTATE_COMMAND,
                stop_key: AGY_STOP_KEY,
            },
        });
    }
    None
}

/// Runs a native STT passthrough cycle: mute audio outputs (keeping other apps'
/// microphones unmuted), start built-in listening on press, stop on release
/// according to the backend timing, and restore audio outputs.
pub async fn handle_passthrough(
    config: &config::Config,
    state: &mut RecordingState,
    hotkey_rx: &mut mpsc::Receiver<HotkeyEvent>,
    shutdown: &Arc<Notify>,
    target: NativeSttTarget,
) {
    info!("native STT passthrough started for {}", target.name);
    if config.mute_audio_outputs {
        state.mute_audio_outputs().await;
    }

    let ok = match target.backend {
        NativeSttBackend::WaylandShortcut(shortcut) => {
            run_passthrough_cycle(
                hotkey_rx,
                shutdown,
                StopTiming::AfterReleaseCompleted,
                || deliver::send_shortcut(shortcut),
                || deliver::send_shortcut(shortcut),
            )
            .await
        }
        NativeSttBackend::KittyCommand {
            pane,
            start_command,
            stop_key,
        } => {
            run_passthrough_cycle(
                hotkey_rx,
                shutdown,
                StopTiming::OnReleaseStarted,
                || kitty::send_command(&pane, start_command),
                || kitty::send_key(&pane, stop_key),
            )
            .await
        }
    };
    state.restore_recording_audio().await;

    if !ok {
        let _ = notify::error(
            "Voice daemon",
            "Failed to toggle built-in speech-to-text",
        )
        .await;
    } else {
        info!("native STT passthrough finished for {}", target.name);
    }
}

/// Returns `false` only when the initial start action failed to dispatch.
async fn run_passthrough_cycle<StartF, StartFut, StopF, StopFut>(
    hotkey_rx: &mut mpsc::Receiver<HotkeyEvent>,
    shutdown: &Arc<Notify>,
    timing: StopTiming,
    start_action: StartF,
    stop_action: StopF,
) -> bool
where
    StartF: FnOnce() -> StartFut,
    StartFut: Future<Output = anyhow::Result<()>>,
    StopF: FnOnce() -> StopFut,
    StopFut: Future<Output = anyhow::Result<()>>,
{
    if let Err(e) = start_action().await {
        warn!("failed to start native STT passthrough: {e}");
        return false;
    }

    let release_started = tokio::select! {
        result = crate::wait_for_release_started(hotkey_rx) => matches!(result, ReleaseStart::Started),
        _ = shutdown.notified() => false,
    };
    if !release_started {
        warn!("native STT passthrough ended before release start; skipping stop action");
        return true;
    }

    match timing {
        StopTiming::AfterReleaseCompleted => {
            let release_completed = tokio::select! {
                completed = crate::wait_for_release_completion(hotkey_rx) => completed,
                _ = shutdown.notified() => false,
            };
            if !release_completed {
                warn!(
                    "native STT passthrough ended before safe release completion; skipping stop action"
                );
                return true;
            }
            if let Err(e) = stop_action().await {
                warn!("failed to stop native STT passthrough: {e}");
            }
        }
        StopTiming::OnReleaseStarted => {
            if let Err(e) = stop_action().await {
                warn!("failed to stop native STT passthrough: {e}");
            }
            let _ = tokio::select! {
                completed = crate::wait_for_release_completion(hotkey_rx) => completed,
                _ = shutdown.notified() => false,
            };
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ctx(url: &str, document_focused: bool, editable_focused: bool) -> BrowserContext {
        BrowserContext {
            url: url.to_owned(),
            document_focused,
            editable_focused,
            field_kind: editable_focused.then(|| "contenteditable".to_owned()),
            window_title: Some("Google Gemini".to_owned()),
        }
    }

    #[test]
    fn matches_gemini_https_urls_when_document_and_editable_are_focused() {
        for url in [
            "https://gemini.google.com/app/dc0fac38d900f526",
            "https://gemini.google.com/app",
            "https://gemini.google.com/u/0/app/xyz",
        ] {
            assert_eq!(
                match_browser_target(&ctx(url, true, true)),
                Some(NativeSttTarget {
                    name: "Google Gemini",
                    backend: NativeSttBackend::WaylandShortcut(CTRL_SHIFT_D),
                }),
                "{url}"
            );
        }
    }

    #[test]
    fn rejects_unfocused_non_editable_insecure_or_non_matching_urls() {
        assert_eq!(
            match_browser_target(&ctx("https://gemini.google.com/app/dc0fac38d900f526", false, true)),
            None
        );
        assert_eq!(
            match_browser_target(&ctx("https://gemini.google.com/app/dc0fac38d900f526", true, false)),
            None
        );
        for url in [
            "http://gemini.google.com/app/dc0fac38d900f526",
            "https://evil-gemini.google.com/app",
            "https://gemini.google.com.evil.com/app",
            "https://docs.google.com/document/d/123",
            "not a url",
        ] {
            assert_eq!(match_browser_target(&ctx(url, true, true)), None, "{url}");
        }
    }

    #[tokio::test]
    async fn resolve_target_returns_none_for_chrome_when_gemini_native_stt_is_disabled() {
        let window = ActiveWindow {
            class: "google-chrome".to_owned(),
            xwayland: false,
            title: Some("Google Gemini - Google Chrome".to_owned()),
            pid: None,
        };
        let bridge = BrowserBridge::empty();
        assert_eq!(resolve_target(Some(&window), &bridge, false, false).await, None);
    }

    #[tokio::test]
    async fn passthrough_sends_shortcut_on_press_and_only_after_release_completed() {
        let (tx, mut rx) = mpsc::channel(4);
        let shutdown = Arc::new(Notify::new());
        let starts = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let starts_cb = starts.clone();
        let stops_cb = stops.clone();

        let task = tokio::spawn(async move {
            run_passthrough_cycle(
                &mut rx,
                &shutdown,
                StopTiming::AfterReleaseCompleted,
                move || {
                    starts_cb.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
                move || {
                    stops_cb.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
            )
            .await
        });

        for _ in 0..20 {
            if starts.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 0);

        tx.send(HotkeyEvent::ReleaseStarted).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // Must wait until ReleaseCompleted so keyd cannot inject LeftAlt.
        assert_eq!(stops.load(Ordering::SeqCst), 0);

        tx.send(HotkeyEvent::ReleaseCompleted).await.unwrap();
        assert!(task.await.unwrap());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn passthrough_skips_stop_shortcut_when_channel_closes_before_completion() {
        let (tx, mut rx) = mpsc::channel(2);
        let shutdown = Arc::new(Notify::new());
        let starts = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let starts_cb = starts.clone();
        let stops_cb = stops.clone();

        tx.send(HotkeyEvent::ReleaseStarted).await.unwrap();
        drop(tx);

        let ok = run_passthrough_cycle(
            &mut rx,
            &shutdown,
            StopTiming::AfterReleaseCompleted,
            move || {
                starts_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            move || {
                stops_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert!(ok);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn on_release_started_sends_stop_before_release_completed_and_drains_completion() {
        let (tx, mut rx) = mpsc::channel(4);
        let shutdown = Arc::new(Notify::new());
        let starts = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let starts_cb = starts.clone();
        let stops_cb = stops.clone();

        let task = tokio::spawn(async move {
            run_passthrough_cycle(
                &mut rx,
                &shutdown,
                StopTiming::OnReleaseStarted,
                move || {
                    starts_cb.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
                move || {
                    stops_cb.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
            )
            .await
        });

        for _ in 0..20 {
            if starts.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 0);

        tx.send(HotkeyEvent::ReleaseStarted).await.unwrap();
        for _ in 0..20 {
            if stops.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        // Task must keep waiting to drain ReleaseCompleted before returning.
        assert!(!task.is_finished());

        tx.send(HotkeyEvent::ReleaseCompleted).await.unwrap();
        assert!(task.await.unwrap());
    }

    #[tokio::test]
    async fn on_release_started_skips_stop_when_channel_closes_before_release_start() {
        let (tx, mut rx) = mpsc::channel(1);
        let shutdown = Arc::new(Notify::new());
        let starts = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(AtomicUsize::new(0));
        let starts_cb = starts.clone();
        let stops_cb = stops.clone();

        drop(tx);

        let ok = run_passthrough_cycle(
            &mut rx,
            &shutdown,
            StopTiming::OnReleaseStarted,
            move || {
                starts_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            move || {
                stops_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert!(ok);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn passthrough_reports_start_shortcut_failure() {
        let (_tx, mut rx) = mpsc::channel(1);
        let shutdown = Arc::new(Notify::new());
        let ok = run_passthrough_cycle(
            &mut rx,
            &shutdown,
            StopTiming::AfterReleaseCompleted,
            || async { Err(anyhow::anyhow!("wtype failed")) },
            || async { Ok(()) },
        )
        .await;
        assert!(!ok);
    }
}
