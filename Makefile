# Voice Input Daemon — Build & Install
#
# Usage:
#   make build        Build the release binary
#   make install      Build and install binary + systemd service
#   make uninstall    Remove binary and systemd service
#   make run          Run in debug mode (foreground)
#   make clean        Remove build artifacts

.PHONY: build install install-ime install-browser-bridge uninstall run clean check test

BIN_NAME := daapstt
BIN_DIR := $(HOME)/.local/bin
SERVICE_DIR := $(HOME)/.config/systemd/user
CONFIG_DIR := $(HOME)/.config/voice-daemon
IME_LIB_DIR := $(HOME)/.local/lib/daapstt

CARGO := cargo

build:
	$(CARGO) build --release
	@echo "Binary: target/release/$(BIN_NAME)"

check:
	$(CARGO) check

test:
	$(CARGO) test

run:
	RUST_LOG=debug $(CARGO) run

install: build
	@echo "Installing $(BIN_NAME)..."
	@mkdir -p $(BIN_DIR)
	install -m 755 target/release/$(BIN_NAME) $(BIN_DIR)/.$(BIN_NAME).new
	mv -f $(BIN_DIR)/.$(BIN_NAME).new $(BIN_DIR)/$(BIN_NAME)
	@echo "  → $(BIN_DIR)/$(BIN_NAME)"
	@mkdir -p $(SERVICE_DIR)
	cp contrib/voice-daemon.service $(SERVICE_DIR)/voice-daemon.service
	@echo "  → $(SERVICE_DIR)/voice-daemon.service"
	@mkdir -p $(CONFIG_DIR)
	@test -f $(CONFIG_DIR)/env || echo "# ElevenLabs API key — get one at https://elevenlabs.io/app/settings/api-keys\nELEVENLABS_API_KEY=" > $(CONFIG_DIR)/env
	@echo "  → $(CONFIG_DIR)/env (created if missing — fill in your ElevenLabs API key)"
	@echo ""
	@echo "Run the following to start the daemon:"
	@echo "  systemctl --user daemon-reload"
	@echo "  systemctl --user enable --now voice-daemon"
	@echo ""
	@echo "Check logs:"
	@echo "  journalctl --user -u voice-daemon -f"

install-ime:
	/usr/bin/python3 contrib/ibus/build-wayland-frontend.py --work-dir target/ibus-wayland
	install -d -m 700 $(IME_LIB_DIR)
	install -m 755 contrib/ibus/engine.py $(IME_LIB_DIR)/ibus_engine.py
	install -m 755 target/ibus-wayland/ibus-wayland $(IME_LIB_DIR)/.ibus-wayland.new
	mv -f $(IME_LIB_DIR)/.ibus-wayland.new $(IME_LIB_DIR)/ibus-wayland
	install -d $(BIN_DIR) $(SERVICE_DIR)
	install -m 755 contrib/ibus/daapstt-ime-run $(BIN_DIR)/daapstt-ime-run
	install -m 644 contrib/ibus/daapstt-ibus.service $(SERVICE_DIR)/daapstt-ibus.service
	install -m 644 contrib/ibus/daapstt-ime.service $(SERVICE_DIR)/daapstt-ime.service
	install -m 644 contrib/ibus/daapstt-ibus-wayland.service $(SERVICE_DIR)/daapstt-ibus-wayland.service
	systemctl --user daemon-reload

install-browser-bridge:
	@echo "Installing Chrome Native Messaging host for browser STT passthrough..."
	@mkdir -p $(BIN_DIR)
	install -m 755 contrib/chrome-extension/daapstt-browser-bridge $(BIN_DIR)/daapstt-browser-bridge
	@echo "  → $(BIN_DIR)/daapstt-browser-bridge"
	@mkdir -p $(HOME)/.config/google-chrome/NativeMessagingHosts $(HOME)/.config/chromium/NativeMessagingHosts
	sed 's|@BRIDGE_PATH@|$(BIN_DIR)/daapstt-browser-bridge|g' contrib/chrome-extension/com.daapstt.bridge.json.in > $(HOME)/.config/google-chrome/NativeMessagingHosts/com.daapstt.bridge.json
	cp $(HOME)/.config/google-chrome/NativeMessagingHosts/com.daapstt.bridge.json $(HOME)/.config/chromium/NativeMessagingHosts/com.daapstt.bridge.json
	@echo "  → $(HOME)/.config/google-chrome/NativeMessagingHosts/com.daapstt.bridge.json"
	@echo "  → $(HOME)/.config/chromium/NativeMessagingHosts/com.daapstt.bridge.json"
	@echo ""
	@echo "Next, load the Chrome extension manually:"
	@echo "  1. Open chrome://extensions and enable Developer mode"
	@echo "  2. Click 'Load unpacked' and select: $(CURDIR)/contrib/chrome-extension"
	@echo "  3. Refresh any open Gemini tab"

uninstall:
	@echo "Uninstalling $(BIN_NAME)..."
	-systemctl --user stop voice-daemon 2>/dev/null || true
	-systemctl --user disable voice-daemon 2>/dev/null || true
	-rm -f $(BIN_DIR)/$(BIN_NAME)
	-rm -f $(SERVICE_DIR)/voice-daemon.service
	-systemctl --user daemon-reload 2>/dev/null || true
	@echo "Done. Config preserved at $(CONFIG_DIR)/env"

clean:
	$(CARGO) clean
