# DaapSTT Browser Bridge (Chrome Extension)

Connects Google Chrome to the running `daapstt` daemon so pressing **Alt+Space** (or holding mouse **Forward**) inside a supported site's focused input field triggers the site's built-in speech-to-text shortcut instead of custom dictation.

Currently supported sites:

- **Google Gemini** (`https://gemini.google.com/*`): disabled by default; set `VOICE_GEMINI_NATIVE_STT=true` in `~/.config/voice-daemon/env` and restart `voice-daemon` to enable. Sends `Ctrl+Shift+D` on press and `Ctrl+Shift+D` again on safe hotkey release.

Audio outputs are still muted while the hotkey is held; other apps' microphone capture streams are left unmuted so Chrome can hear your voice. Outside matching URLs or focused editable fields (for example the address bar or non-matching tabs), daapSTT falls back to normal dictation.

## Installation

1. Build and install the daemon and Native Messaging host:

   ```bash
   make install
   make install-browser-bridge
   systemctl --user restart voice-daemon
   ```

2. Open `chrome://extensions` in Chrome.
3. Enable **Developer mode**.
4. Click **Load unpacked** and select this directory (`contrib/chrome-extension`).
5. Refresh any already-open Gemini tab so the content script loads.

## Privacy

The extension never reads or transmits text typed inside any field. It only reports the active tab URL, document focus boolean, editable element focus boolean, field kind (for example `contenteditable`), and tab title when queried by the local `daapstt` daemon.

## Troubleshooting

- Verify the daemon socket exists and is private (`srw-------`):

  ```bash
  ls -la "$XDG_RUNTIME_DIR/daapstt/browser.sock"
  ```

- Verify the Native Messaging manifest is installed:

  ```bash
  cat ~/.config/google-chrome/NativeMessagingHosts/com.daapstt.bridge.json
  ```

- Watch daemon logs while pressing Alt+Space on Gemini:

  ```bash
  journalctl --user -u voice-daemon -f
  ```
