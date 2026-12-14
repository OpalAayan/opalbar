# =============================================================================
# Ironbar Dotfiles Installer & Build Makefile
# Supports both `make <target>` and `sudo make <target>` safely.
# =============================================================================

SHELL := /usr/bin/env bash

# Resolve the real desktop user even when invoked under `sudo`
TARGET_USER  := $(if $(SUDO_USER),$(SUDO_USER),$(shell id -un))
TARGET_GROUP := $(shell id -gn "$(TARGET_USER)")
TARGET_UID   := $(shell id -u "$(TARGET_USER)")
TARGET_HOME  := $(shell getent passwd "$(TARGET_USER)" | cut -d: -f6)

SRC_DIR      := $(CURDIR)
CONFIG_DIR   ?= $(TARGET_HOME)/.config/ironbar
BIN_DIR      ?= $(TARGET_HOME)/.local/bin

MUSIC_SRC    := $(SRC_DIR)/scripts/music_widget
MUSIC_BIN    := $(BIN_DIR)/music-widget

# Build outside the dotfiles repo so the tree stays clean & commit-ready
CARGO_TARGET_DIR ?= /tmp/ironbar-music-widget-target-$(TARGET_USER)
BUILT_BIN        := $(CARGO_TARGET_DIR)/release/music-widget

USER_PATH := $(TARGET_HOME)/.local/bin:$(TARGET_HOME)/.cargo/bin:/usr/lib/rustup/bin:/usr/local/bin:/usr/bin:/bin
ifeq ($(shell id -u),0)
  RUN_AS_USER = sudo -u "$(TARGET_USER)" env HOME="$(TARGET_HOME)" XDG_RUNTIME_DIR="/run/user/$(TARGET_UID)" PATH="$(USER_PATH)"
  FIX_OWNER   = chown -R "$(TARGET_USER):$(TARGET_GROUP)"
else
  RUN_AS_USER = env HOME="$(TARGET_HOME)" XDG_RUNTIME_DIR="/run/user/$(TARGET_UID)" PATH="$(USER_PATH)"
  FIX_OWNER   = :
endif

.PHONY: all help check-deps build install reload clean uninstall

all: help

help:
	@echo "Ironbar Dotfiles Installer"
	@echo ""
	@echo "Targets (work with or without sudo):"
	@echo "  make check-deps - Verify required build & runtime dependencies"
	@echo "  make build      - Compile music-widget release binary into $(CARGO_TARGET_DIR)"
	@echo "  make install    - Build & install music-widget to $(BIN_DIR), install dotfiles to $(CONFIG_DIR), and reload/start ironbar"
	@echo "  make reload     - Reload running ironbar (or start it if not running)"
	@echo "  make clean      - Remove build artifacts (target/, __pycache__, *.pyc) so repo is clean for git commit"
	@echo "  make uninstall  - Stop widget daemons and remove installed $(MUSIC_BIN) & temp build dir"

check-deps:
	@echo "==> Checking dependencies for $(TARGET_USER)..."
	@$(RUN_AS_USER) bash -c ' \
		missing=0; \
		for cmd in cargo rustc pkg-config python3 nmcli bluetoothctl pactl wpctl brightnessctl curl; do \
			if ! command -v "$$cmd" >/dev/null 2>&1; then \
				echo "  [MISSING] $$cmd"; \
				missing=1; \
			fi; \
		done; \
		for lib in gtk4 gtk4-layer-shell-0 cairo libpulse; do \
			if ! pkg-config --exists "$$lib" 2>/dev/null; then \
				echo "  [MISSING] pkg-config: $$lib"; \
				missing=1; \
			fi; \
		done; \
		if [ "$$missing" -eq 0 ]; then \
			echo "  All required dependencies are installed."; \
		else \
			exit 1; \
		fi'

build:
	@echo "==> Building music-widget (release) into $(CARGO_TARGET_DIR)..."
	@$(RUN_AS_USER) env CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" \
		cargo build --release --manifest-path "$(MUSIC_SRC)/Cargo.toml"

install: build
	@echo "==> Installing music-widget binary to $(MUSIC_BIN)..."
	@mkdir -p "$(BIN_DIR)"
	@$(FIX_OWNER) "$(BIN_DIR)"
	@$(RUN_AS_USER) "$(MUSIC_BIN)" --quit 2>/dev/null || true
	@install -Dm755 "$(BUILT_BIN)" "$(MUSIC_BIN)"
	@$(FIX_OWNER) "$(MUSIC_BIN)"

	@echo "==> Installing Ironbar dotfiles to $(CONFIG_DIR)..."
	@mkdir -p "$(CONFIG_DIR)/scripts/music_widget/src"
	@src_real="$$(realpath "$(SRC_DIR)")"; \
	 dst_real="$$(realpath "$(CONFIG_DIR)")"; \
	 if [ "$$src_real" != "$$dst_real" ]; then \
		install -Dm644 "$(SRC_DIR)/config.json" "$(CONFIG_DIR)/config.json"; \
		install -Dm644 "$(SRC_DIR)/style.css"   "$(CONFIG_DIR)/style.css"; \
		for f in "$(SRC_DIR)"/scripts/*.sh "$(SRC_DIR)"/scripts/*.py; do \
			[ -f "$$f" ] && install -Dm755 "$$f" "$(CONFIG_DIR)/scripts/$$(basename "$$f")"; \
		done; \
		for f in "$(SRC_DIR)"/scripts/*.css; do \
			[ -f "$$f" ] && install -Dm644 "$$f" "$(CONFIG_DIR)/scripts/$$(basename "$$f")"; \
		done; \
		install -Dm644 "$(MUSIC_SRC)/Cargo.toml"       "$(CONFIG_DIR)/scripts/music_widget/Cargo.toml"; \
		[ -f "$(MUSIC_SRC)/Cargo.lock" ] && install -Dm644 "$(MUSIC_SRC)/Cargo.lock" "$(CONFIG_DIR)/scripts/music_widget/Cargo.lock" || true; \
		install -Dm644 "$(MUSIC_SRC)/music_widget.css" "$(CONFIG_DIR)/scripts/music_widget/music_widget.css"; \
		for f in "$(MUSIC_SRC)"/src/*.rs; do \
			[ -f "$$f" ] && install -Dm644 "$$f" "$(CONFIG_DIR)/scripts/music_widget/src/$$(basename "$$f")"; \
		done; \
		$(FIX_OWNER) "$(CONFIG_DIR)"; \
	 else \
		echo "  Already running inside $(CONFIG_DIR); ensuring script permissions..."; \
		chmod +x "$(CONFIG_DIR)"/scripts/*.sh "$(CONFIG_DIR)"/scripts/*.py 2>/dev/null || true; \
		$(FIX_OWNER) "$(CONFIG_DIR)/config.json" "$(CONFIG_DIR)/style.css" "$(CONFIG_DIR)/scripts"; \
	 fi

	@echo "==> Validating config.json..."
	@python3 -m json.tool "$(CONFIG_DIR)/config.json" >/dev/null

	@$(MAKE) --no-print-directory reload
	@echo "==> Done! music-widget installed at $(MUSIC_BIN)."

reload:
	@echo "==> Reloading Ironbar..."
	@$(RUN_AS_USER) bash -c ' \
		for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
			[ -x "$(CONFIG_DIR)/scripts/$$w" ] && "$(CONFIG_DIR)/scripts/$$w" --quit 2>/dev/null || true; \
		done; \
		[ -x "$(MUSIC_BIN)" ] && "$(MUSIC_BIN)" --quit 2>/dev/null || true; \
		if command -v ironbar >/dev/null 2>&1; then \
			if ironbar ping >/dev/null 2>&1; then \
				ironbar reload >/dev/null && echo "  Ironbar reloaded."; \
			else \
				nohup ironbar >/dev/null 2>&1 & \
				disown || true; \
				echo "  Ironbar started."; \
			fi; \
		else \
			echo "  [NOTE] ironbar binary not found in PATH ($(USER_PATH)); skipped reload."; \
		fi'

clean:
	@echo "==> Cleaning build artifacts and caches from $(SRC_DIR)..."
	@rm -rf "$(MUSIC_SRC)/target"
	@rm -rf "$(CARGO_TARGET_DIR)"
	@find "$(SRC_DIR)" -type d -name "__pycache__" -exec rm -rf {} + 2>/dev/null || true
	@find "$(SRC_DIR)" -type f \( -name "*.pyc" -o -name "*.pyo" -o -name "*~" -o -name "*.bak" \) -delete 2>/dev/null || true
	@echo "==> Repo is clean and ready to commit."

uninstall:
	@echo "==> Stopping running widget daemons & watchers..."
	@$(RUN_AS_USER) bash -c ' \
		[ -x "$(MUSIC_BIN)" ] && "$(MUSIC_BIN)" --quit 2>/dev/null || true; \
		for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
			[ -x "$(CONFIG_DIR)/scripts/$$w" ] && "$(CONFIG_DIR)/scripts/$$w" --quit 2>/dev/null || true; \
		done; \
		pkill -u "$(TARGET_USER)" -f "[m]usic-widget watch" 2>/dev/null || true'
	@echo "==> Removing installed binary $(MUSIC_BIN) and temp build directory..."
	@rm -f "$(MUSIC_BIN)"
	@rm -rf "$(CARGO_TARGET_DIR)"
	@echo "==> Uninstalled $(MUSIC_BIN). (Config files in $(CONFIG_DIR) were left untouched.)"
