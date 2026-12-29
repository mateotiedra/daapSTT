//! Passthrough to built-in speech-to-text shortcuts in matching browser fields.

use std::future::Future;
use std::sync::Arc;

use log::{info, warn};
use tokio::sync::{mpsc, Notify};
use url::Url;

use crate::browser_bridge::{BrowserBridge, BrowserContext};
use crate::deliver::Shortcut;
use crate::hotkey::HotkeyEvent;
use crate::window::ActiveWindow;
use crate::{config, deliver, notify, RecordingState, ReleaseStart};

pub const CTRL_SHIFT_D: Shortcut = Shortcut {
    ctrl: true,
    shift: true,
    alt: false,
    meta: false,
    key: "d",
};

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

/// A matched native speech-to-text target for the current focused field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSttTarget {
    pub name: &'static str,
    pub toggle_shortcut: Shortcut,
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
            toggle_shortcut: rule.toggle_shortcut,
        })
}

/// Resolves whether the currently active window and focused field should pass
/// the hotkey through to a built-in speech-to-text shortcut.
pub async fn resolve_target(
    active_window: Option<&ActiveWindow>,
    bridge: &BrowserBridge,
) -> Option<NativeSttTarget> {
    let window = active_window?;
    if !crate::window::is_chrome_class(Some(&window.class)) {
        return None;
    }
    let context = bridge.query_target(window.title.as_deref()).await?;
    match_browser_target(&context)
}

/// Runs a native STT passthrough cycle: mute audio outputs (keeping other apps'
/// microphones unmuted), toggle built-in listening on press, wait for safe
/// hotkey release completion, toggle again, and restore audio outputs.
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

    let ok = run_passthrough_cycle(hotkey_rx, shutdown, target.toggle_shortcut, deliver::send_shortcut)
        .await;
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

/// Returns `false` only when the initial toggle shortcut failed to dispatch.
async fn run_passthrough_cycle<F, Fut>(
    hotkey_rx: &mut mpsc::Receiver<HotkeyEvent>,
    shutdown: &Arc<Notify>,
    shortcut: Shortcut,
    mut send_shortcut: F,
) -> bool
where
    F: FnMut(Shortcut) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    if let Err(e) = send_shortcut(shortcut).await {
        warn!("failed to send start shortcut for native STT passthrough: {e}");
        return false;
    }

    let release_started = tokio::select! {
        result = crate::wait_for_release_started(hotkey_rx) => matches!(result, ReleaseStart::Started),
        _ = shutdown.notified() => false,
    };
    if !release_started {
        warn!("native STT passthrough ended before release start; skipping stop shortcut");
        return true;
    }

    let release_completed = tokio::select! {
        completed = crate::wait_for_release_completion(hotkey_rx) => completed,
        _ = shutdown.notified() => false,
    };
    if !release_completed {
        warn!("native STT passthrough ended before safe release completion; skipping stop shortcut");
        return true;
    }

    if let Err(e) = send_shortcut(shortcut).await {
        warn!("failed to send stop shortcut for native STT passthrough: {e}");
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
                    toggle_shortcut: CTRL_SHIFT_D,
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
    async fn passthrough_sends_shortcut_on_press_and_only_after_release_completed() {
        let (tx, mut rx) = mpsc::channel(4);
        let shutdown = Arc::new(Notify::new());
        let sent = Arc::new(AtomicUsize::new(0));
        let sent_cb = sent.clone();

        let task = tokio::spawn(async move {
            run_passthrough_cycle(&mut rx, &shutdown, CTRL_SHIFT_D, move |shortcut| {
                assert_eq!(shortcut, CTRL_SHIFT_D);
                sent_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            })
            .await
        });

        for _ in 0..20 {
            if sent.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(sent.load(Ordering::SeqCst), 1);

        tx.send(HotkeyEvent::ReleaseStarted).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // Must wait until ReleaseCompleted so keyd cannot inject LeftAlt.
        assert_eq!(sent.load(Ordering::SeqCst), 1);

        tx.send(HotkeyEvent::ReleaseCompleted).await.unwrap();
        assert!(task.await.unwrap());
        assert_eq!(sent.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn passthrough_skips_stop_shortcut_when_channel_closes_before_completion() {
        let (tx, mut rx) = mpsc::channel(2);
        let shutdown = Arc::new(Notify::new());
        let sent = Arc::new(AtomicUsize::new(0));
        let sent_cb = sent.clone();

        tx.send(HotkeyEvent::ReleaseStarted).await.unwrap();
        drop(tx);

        let ok = run_passthrough_cycle(&mut rx, &shutdown, CTRL_SHIFT_D, move |_| {
            sent_cb.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .await;
        assert!(ok);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn passthrough_reports_start_shortcut_failure() {
        let (_tx, mut rx) = mpsc::channel(1);
        let shutdown = Arc::new(Notify::new());
        let ok = run_passthrough_cycle(&mut rx, &shutdown, CTRL_SHIFT_D, |_| async {
            Err(anyhow::anyhow!("wtype failed"))
        })
        .await;
        assert!(!ok);
    }
}
