# =============================================================================
# Opalbar Installer, Checker & Build Makefile
# Run as your regular user (never with sudo/root).
# =============================================================================

SHELL := /usr/bin/env bash
export PATH := $(HOME)/.local/bin:$(HOME)/.cargo/bin:$(PATH)

SRC_DIR          := $(CURDIR)
CONFIG_DIR       ?= $(or $(XDG_CONFIG_HOME),$(HOME)/.config)/ironbar
BIN_DIR          ?= $(HOME)/.local/bin

MUSIC_SRC        := $(SRC_DIR)/scripts/music_widget
MUSIC_BIN        := $(BIN_DIR)/music-widget

# Build outside the repo so the git working tree stays clean
CARGO_TARGET_DIR ?= $(or $(XDG_CACHE_HOME),$(HOME)/.cache)/opalbar/target
BUILT_BIN        := $(CARGO_TARGET_DIR)/release/music-widget

REQ_BINS := ironbar cargo rustc pkg-config python3 nmcli bluetoothctl pactl wpctl brightnessctl curl jq busctl ip
REQ_LIBS := gtk4 gtk4-layer-shell-0 cairo libpulse
OPT_BINS := rofi baobab btop kitty nmtui blueberry pavucontrol upower powerprofilesctl wl-copy hyprctl hyprpicker hyprlock wattage missioncenter wl-gammarelay-rs

.PHONY: all help check-not-root check-deps check build install reload clean uninstall

all: help

help:
	@echo "Opalbar — Ironbar Dotfiles & Widget Manager"
	@echo ""
	@echo "Targets (run as regular user, without sudo):"
	@echo "  make check-deps - Verify ironbar, build tools, pkg-config libs, Python GI, and helpers"
	@echo "  make check      - Validate config.json, bash/python syntax, rustfmt, clippy, and tests"
	@echo "  make build      - Compile music-widget release binary into $(CARGO_TARGET_DIR)"
	@echo "  make install    - Check deps, build music-widget, and install clean dotfiles to $(CONFIG_DIR)"
	@echo "  make reload     - Reload an already-running ironbar instance"
	@echo "  make clean      - Remove build artifacts and Python caches from repo and cache dir"
	@echo "  make uninstall  - Stop widget daemons and remove $(MUSIC_BIN) and build cache"

check-not-root:
	@if [ "$$(id -u)" -eq 0 ]; then \
		echo "Error: Do not run make as root/sudo. Run as your regular user to install cleanly into ~/.config/ironbar and ~/.local/bin." >&2; \
		exit 1; \
	fi

check-deps:
	@echo "==> Checking required dependencies..."
	@missing=0; \
	for cmd in $(REQ_BINS); do \
		if command -v "$$cmd" >/dev/null 2>&1; then \
			echo "  [OK]      command: $$cmd"; \
		else \
			echo "  [MISSING] command: $$cmd"; \
			missing=1; \
		fi; \
	done; \
	for lib in $(REQ_LIBS); do \
		if pkg-config --exists "$$lib" 2>/dev/null; then \
			echo "  [OK]      pkg-config: $$lib"; \
		else \
			echo "  [MISSING] pkg-config: $$lib"; \
			missing=1; \
		fi; \
	done; \
	if command -v python3 >/dev/null 2>&1; then \
		if gi_err="$$(printf '%s\n' \
			'import ctypes, gi' \
			'for lib in ("libgtk4-layer-shell.so", "libgtk4-layer-shell.so.0"):' \
			'    try:' \
			'        ctypes.CDLL(lib)' \
			'        break' \
			'    except OSError:' \
			'        pass' \
			'else:' \
			'    raise OSError("Could not load libgtk4-layer-shell.so or libgtk4-layer-shell.so.0")' \
			'for mod, ver in [("Gtk","4.0"),("Gdk","4.0"),("Pango","1.0"),("Graphene","1.0"),("Gtk4LayerShell","1.0"),("Gio","2.0"),("GLib","2.0")]:' \
			'    gi.require_version(mod, ver)' \
			'from gi.repository import Gtk, Gdk, Pango, Graphene, Gtk4LayerShell, Gio, GLib' \
			| python3 -B - 2>&1)"; then \
			echo "  [OK]      Python GI runtime (PyGObject GTK4 + gtk4-layer-shell + GLib/Gio/Pango/Graphene)"; \
		else \
			echo "  [MISSING] Python GI runtime (PyGObject GTK4 + gtk4-layer-shell + GLib/Gio/Pango/Graphene)"; \
			printf '            Reason: %s\n' "$$gi_err"; \
			missing=1; \
		fi; \
	fi; \
	echo "==> Checking optional helper tools..."; \
	if command -v dunstify >/dev/null 2>&1 || command -v notify-send >/dev/null 2>&1; then \
		echo "  [OK]   notifications (dunstify/notify-send)"; \
	else \
		echo "  [WARN] notifications missing (install dunst or libnotify)"; \
	fi; \
	for cmd in $(OPT_BINS); do \
		if command -v "$$cmd" >/dev/null 2>&1; then \
			echo "  [OK]   $$cmd"; \
		else \
			echo "  [WARN] $$cmd not found (optional helper)"; \
		fi; \
	done; \
	if command -v protonvpn >/dev/null 2>&1 || command -v protonvpn-cli >/dev/null 2>&1; then \
		echo "  [OK]   protonvpn CLI"; \
	else \
		echo "  [WARN] protonvpn CLI not found (optional VPN toggle)"; \
	fi; \
	if command -v magick >/dev/null 2>&1 || command -v convert >/dev/null 2>&1; then \
		echo "  [OK]   ImageMagick (magick/convert)"; \
	else \
		echo "  [WARN] ImageMagick not found (optional color-picker notification swatch)"; \
	fi; \
	if [ "$$missing" -eq 0 ]; then \
		echo "==> All required dependencies are installed."; \
	else \
		echo "==> Dependency check failed. See README.md for Arch Linux installation commands." >&2; \
		exit 1; \
	fi

check:
	@echo "==> Validating config.json..."
	@python3 -B -m json.tool "$(SRC_DIR)/config.json" >/dev/null
	@echo "==> Checking shell script syntax (sh -n / bash -n)..."
	@for f in "$(SRC_DIR)"/scripts/*.sh; do \
		if head -n1 "$$f" | grep -q '/sh$$'; then \
			sh -n "$$f"; \
		else \
			bash -n "$$f"; \
		fi; \
	done
	@echo "==> Checking Python scripts (ast.parse)..."
	@python3 -B -c 'import ast, glob, sys; [ast.parse(open(p, encoding="utf-8").read(), p) for p in sorted(glob.glob(sys.argv[1]))]' "$(SRC_DIR)/scripts/*.py"
	@echo "==> Checking Rust formatting (cargo fmt)..."
	@cargo fmt --manifest-path "$(MUSIC_SRC)/Cargo.toml" -- --check
	@echo "==> Running Rust clippy (-D warnings)..."
	@CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" cargo clippy --manifest-path "$(MUSIC_SRC)/Cargo.toml" --all-targets -- -D warnings
	@echo "==> Running Rust unit tests..."
	@CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" cargo test --manifest-path "$(MUSIC_SRC)/Cargo.toml"
	@echo "==> All checks passed."

build: check-not-root
	@echo "==> Building music-widget (release) into $(CARGO_TARGET_DIR)..."
	@CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" cargo build --release --manifest-path "$(MUSIC_SRC)/Cargo.toml"

install: check-not-root check-deps build
	@set -euo pipefail; \
	src_dir="$$(realpath -m "$(SRC_DIR)")"; \
	cfg_dir="$$(realpath -m "$(CONFIG_DIR)")"; \
	home_dir="$$(realpath -m "$(HOME)")"; \
	if [ -z "$$cfg_dir" ] || [ "$$cfg_dir" = "/" ] || [ "$$cfg_dir" = "$$home_dir" ] || [ "$$cfg_dir" = "$$src_dir" ]; then \
		echo "Error: Unsafe or invalid CONFIG_DIR ('$$cfg_dir')." >&2; \
		exit 1; \
	fi; \
	echo "==> Stopping running widget daemons..."; \
	[ -x "$(MUSIC_BIN)" ] && "$(MUSIC_BIN)" --quit 2>/dev/null || true; \
	for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
		[ -x "$$cfg_dir/scripts/$$w" ] && "$$cfg_dir/scripts/$$w" --quit 2>/dev/null || true; \
	done; \
	echo "==> Installing music-widget binary to $(MUSIC_BIN)..."; \
	install -Dm755 "$(BUILT_BIN)" "$(MUSIC_BIN)"; \
	echo "==> Staging clean runtime dotfiles for $$cfg_dir..."; \
	mkdir -p "$$(dirname "$$cfg_dir")"; \
	staging="$$(mktemp -d "$${cfg_dir}.staging.XXXXXX")"; \
	trap 'rm -rf "$$staging"' EXIT; \
	install -Dm644 "$$src_dir/config.json" "$$staging/config.json"; \
	install -Dm644 "$$src_dir/style.css"   "$$staging/style.css"; \
	for f in "$$src_dir"/scripts/*.sh; do \
		[ -f "$$f" ] && install -Dm755 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
	done; \
	for f in "$$src_dir"/scripts/*.py; do \
		if [ -f "$$f" ]; then \
			if head -n1 "$$f" | grep -q '^#!'; then \
				install -Dm755 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
			else \
				install -Dm644 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
			fi; \
		fi; \
	done; \
	for f in "$$src_dir"/scripts/*.css; do \
		[ -f "$$f" ] && install -Dm644 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
	done; \
	install -Dm644 "$(MUSIC_SRC)/music_widget.css" "$$staging/scripts/music_widget/music_widget.css"; \
	echo "==> Validating staged config.json..."; \
	python3 -B -m json.tool "$$staging/config.json" >/dev/null; \
	echo "==> Writing clean dotfiles to $$cfg_dir..."; \
	backup=""; \
	if [ -e "$$cfg_dir" ]; then \
		backup="$$(mktemp -u "$${cfg_dir}.backup.XXXXXX")"; \
		mv "$$cfg_dir" "$$backup"; \
	fi; \
	if mv "$$staging" "$$cfg_dir"; then \
		trap - EXIT; \
		[ -n "$$backup" ] && rm -rf "$$backup"; \
	else \
		[ -n "$$backup" ] && [ ! -e "$$cfg_dir" ] && mv "$$backup" "$$cfg_dir" || true; \
		exit 1; \
	fi
	@echo "==> Done! music-widget installed at $(MUSIC_BIN) and dotfiles written to $(CONFIG_DIR)."
	@echo "    Run 'make reload' if ironbar is already running, or start 'ironbar' yourself."

reload: check-not-root
	@echo "==> Reloading Ironbar..."
	@for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
		[ -x "$(CONFIG_DIR)/scripts/$$w" ] && "$(CONFIG_DIR)/scripts/$$w" --quit 2>/dev/null || true; \
	done
	@[ -x "$(MUSIC_BIN)" ] && "$(MUSIC_BIN)" --quit 2>/dev/null || true
	@if ironbar ping >/dev/null 2>&1; then \
		ironbar reload >/dev/null && echo "  Ironbar reloaded."; \
	else \
		echo "  Ironbar is not running; nothing to reload. Start 'ironbar' when ready."; \
	fi

clean:
	@echo "==> Cleaning build artifacts and caches..."
	@rm -rf "$(MUSIC_SRC)/target"
	@rm -rf "$(CARGO_TARGET_DIR)"
	@find "$(SRC_DIR)" -type d -name "__pycache__" -exec rm -rf {} + 2>/dev/null || true
	@find "$(SRC_DIR)" -type f \( -name "*.pyc" -o -name "*.pyo" -o -name "*~" -o -name "*.bak" \) -delete 2>/dev/null || true
	@echo "==> Repo is clean and ready to commit."

uninstall: check-not-root
	@echo "==> Stopping running widget daemons & watchers..."
	@[ -x "$(MUSIC_BIN)" ] && "$(MUSIC_BIN)" --quit 2>/dev/null || true
	@for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
		[ -x "$(CONFIG_DIR)/scripts/$$w" ] && "$(CONFIG_DIR)/scripts/$$w" --quit 2>/dev/null || true; \
	done
	@pkill -u "$$(id -u)" -f "[m]usic-widget watch" 2>/dev/null || true
	@echo "==> Removing $(MUSIC_BIN) and build cache $(CARGO_TARGET_DIR)..."
	@rm -f "$(MUSIC_BIN)"
	@rm -rf "$(CARGO_TARGET_DIR)"
	@echo "==> Uninstalled $(MUSIC_BIN). (Config files in $(CONFIG_DIR) were left untouched.)"
