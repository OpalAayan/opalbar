# =============================================================================
# Opalbar Installer Makefile
# Strict, deterministic, flag-driven installer for Ironbar dotfiles & opalbar.
#
# Allowed targets:
#   make check                       Check required/optional dotfiles dependencies
#   sudo make install [FLAGS]        Run check, build music-widget, and install
#   sudo make uninstall [PURGE=1]    Uninstall CLI, binary, and build cache
#   make clean                       Remove local build artifacts and caches
# =============================================================================

MAKEFLAGS += --no-builtin-rules --no-builtin-variables
.SUFFIXES:
SHELL := /usr/bin/env bash

ALLOWED_TARGETS := check install uninstall clean

ifneq ($(MAKECMDGOALS),)
INVALID_GOALS := $(filter-out $(ALLOWED_TARGETS),$(MAKECMDGOALS))
ifneq ($(INVALID_GOALS),)
$(info Error: unknown target(s): $(INVALID_GOALS))
$(info Allowed targets:)
$(info   make check                       Check required/optional dotfiles dependencies)
$(info   sudo make install [FLAGS]        Run check, build music-widget, and install)
$(info   sudo make uninstall [PURGE=1]    Uninstall CLI, binary, and build cache)
$(info   make clean                       Remove local build artifacts and caches)
$(info )
$(info Flags: STRICT=0|1 BACKUP=0|1 RELOAD=0|1 PURGE=0|1 DRY_RUN=0|1 QUIET=0|1 NO_COLOR=1)
$(info Paths: PREFIX=/usr/local CONFIG_DIR=... USER_BIN_DIR=... CARGO_TARGET_DIR=...)
$(info Run './opalbar --help' for CLI usage.)
$(error invalid make target)
endif
endif

# ── Flags (strictly validated) ────────────────────────────────────────────────
STRICT   ?= 0
BACKUP   ?= 0
RELOAD   ?= 0
PURGE    ?= 0
DRY_RUN  ?= 0
QUIET    ?= 0
NO_COLOR ?=

define validate_bool
ifeq ($$(filter $($(1)),0 1),)
$$(error Invalid value '$(1)=$($(1))' (expected 0 or 1))
endif
ifneq ($$(words $($(1))),1)
$$(error Invalid value '$(1)=$($(1))' (expected 0 or 1))
endif
endef
$(foreach f,STRICT BACKUP RELOAD PURGE DRY_RUN QUIET,$(eval $(call validate_bool,$(f))))

# ── Target user & path resolution (non-spoofable IS_ROOT) ─────────────────────
override IS_ROOT := $(shell [ "$$(id -u)" -eq 0 ] && echo 1 || echo 0)
ifneq ($(and $(filter 1,$(IS_ROOT)),$(SUDO_USER),$(filter-out root,$(SUDO_USER))),)
TARGET_USER      := $(SUDO_USER)
TARGET_GROUP     := $(shell id -gn "$(SUDO_USER)")
TARGET_UID       := $(shell id -u "$(SUDO_USER)")
TARGET_HOME      := $(shell getent passwd "$(SUDO_USER)" | cut -d: -f6)
RUN_AS_USER      := sudo -u "$(TARGET_USER)" env HOME="$(TARGET_HOME)" PATH="$(TARGET_HOME)/.local/bin:$(TARGET_HOME)/.cargo/bin:$(PATH)"
RUN_IN_SESSION   := sudo -u "$(TARGET_USER)" env HOME="$(TARGET_HOME)" XDG_RUNTIME_DIR="/run/user/$(TARGET_UID)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(TARGET_UID)/bus" PATH="$(TARGET_HOME)/.local/bin:$(TARGET_HOME)/.cargo/bin:$(PATH)"
CONFIG_DIR       ?= $(TARGET_HOME)/.config/ironbar
CARGO_TARGET_DIR ?= $(TARGET_HOME)/.cache/opalbar/target
else
TARGET_USER      := $(shell id -un)
TARGET_GROUP     := $(shell id -gn)
TARGET_UID       := $(shell id -u)
TARGET_HOME      := $(HOME)
RUN_AS_USER      :=
RUN_IN_SESSION   :=
CONFIG_DIR       ?= $(or $(XDG_CONFIG_HOME),$(TARGET_HOME)/.config)/ironbar
CARGO_TARGET_DIR ?= $(or $(XDG_CACHE_HOME),$(TARGET_HOME)/.cache)/opalbar/target
endif

export PATH := $(TARGET_HOME)/.local/bin:$(TARGET_HOME)/.cargo/bin:$(PATH)

SRC_DIR      := $(CURDIR)
PREFIX       ?= /usr/local
CLI_BIN      := $(PREFIX)/bin/opalbar
USER_BIN_DIR ?= $(TARGET_HOME)/.local/bin
MUSIC_SRC    := $(SRC_DIR)/scripts/music_widget
MUSIC_BIN    := $(USER_BIN_DIR)/music-widget
BUILT_BIN    := $(CARGO_TARGET_DIR)/release/music-widget

CHECK_FLAGS := $(if $(filter 1,$(STRICT)),--strict,) $(if $(filter 1,$(QUIET)),--quiet,) $(if $(NO_COLOR),--no-color,)

.DEFAULT_GOAL := _require_target
.PHONY: _require_target check install uninstall clean

_require_target:
	@printf 'Error: no target specified.\n' >&2
	@printf '\nAllowed targets:\n' >&2
	@printf '  make check                       Check required/optional dotfiles dependencies\n' >&2
	@printf '  sudo make install [FLAGS]        Run check, build music-widget, and install\n' >&2
	@printf '  sudo make uninstall [PURGE=1]    Uninstall CLI, binary, and build cache\n' >&2
	@printf '  make clean                       Remove local build artifacts and caches\n' >&2
	@printf '\nFlags: STRICT=0|1 BACKUP=0|1 RELOAD=0|1 PURGE=0|1 DRY_RUN=0|1 QUIET=0|1 NO_COLOR=1\n' >&2
	@printf 'Run '\''./opalbar --help'\'' for CLI usage.\n' >&2
	@exit 1

check:
	@NO_COLOR="$(NO_COLOR)" CONFIG_DIR="$(CONFIG_DIR)" USER_BIN_DIR="$(USER_BIN_DIR)" "$(SRC_DIR)/opalbar" check $(CHECK_FLAGS)

install:
	@set -euo pipefail; \
	if [ "$$(id -u)" -ne 0 ]; then \
		echo "Error: 'make install' requires sudo. Run: sudo make install" >&2; \
		exit 1; \
	fi; \
	src_dir="$$(realpath -m "$(SRC_DIR)")"; \
	cfg_dir="$$(realpath -m "$(CONFIG_DIR)")"; \
	home_dir="$$(realpath -m "$(TARGET_HOME)")"; \
	if [ -z "$$cfg_dir" ] || [ "$$cfg_dir" = "/" ] || [ "$$cfg_dir" = "$$home_dir" ] || [ "$$cfg_dir" = "$$src_dir" ]; then \
		echo "Error: Unsafe or invalid CONFIG_DIR ('$$cfg_dir')." >&2; \
		exit 1; \
	fi; \
	NO_COLOR="$(NO_COLOR)" CONFIG_DIR="$(CONFIG_DIR)" USER_BIN_DIR="$(USER_BIN_DIR)" "$(SRC_DIR)/opalbar" check $(CHECK_FLAGS); \
	if [ "$(DRY_RUN)" -eq 1 ]; then \
		echo "[DRY-RUN] Target user: $(TARGET_USER) ($(TARGET_HOME))"; \
		echo "[DRY-RUN] Would build: $(MUSIC_SRC) -> $(BUILT_BIN)"; \
		echo "[DRY-RUN] Would install CLI: $(SRC_DIR)/opalbar -> $(CLI_BIN)"; \
		echo "[DRY-RUN] Would install binary: $(BUILT_BIN) -> $(MUSIC_BIN)"; \
		echo "[DRY-RUN] Would deploy dotfiles: $(SRC_DIR) -> $$cfg_dir"; \
		if [ "$(BACKUP)" -eq 1 ]; then echo "[DRY-RUN] Would save backup of existing $$cfg_dir (if present)"; fi; \
		if [ "$(RELOAD)" -eq 1 ]; then echo "[DRY-RUN] Would run: $(CLI_BIN) reload"; fi; \
		exit 0; \
	fi; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Building music-widget (release) into $(CARGO_TARGET_DIR)..."; fi; \
	$(RUN_AS_USER) CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" cargo build --release $(if $(filter 1,$(QUIET)),--quiet,) --manifest-path "$(MUSIC_SRC)/Cargo.toml"; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Stopping running widget daemons..."; fi; \
	[ -x "$(MUSIC_BIN)" ] && $(RUN_IN_SESSION) "$(MUSIC_BIN)" --quit 2>/dev/null || true; \
	for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
		[ -x "$$cfg_dir/scripts/$$w" ] && $(RUN_IN_SESSION) "$$cfg_dir/scripts/$$w" --quit 2>/dev/null || true; \
	done; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Installing opalbar CLI to $(CLI_BIN)..."; fi; \
	install -Dm755 "$(SRC_DIR)/opalbar" "$(CLI_BIN)"; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Installing music-widget binary to $(MUSIC_BIN)..."; fi; \
	case "$$(realpath -m "$(USER_BIN_DIR)")" in \
		"$$home_dir"|"$$home_dir"/*) $(RUN_AS_USER) mkdir -p "$(USER_BIN_DIR)" ;; \
		*) mkdir -p "$(USER_BIN_DIR)" ;; \
	esac; \
	install -Dm755 "$(BUILT_BIN)" "$(MUSIC_BIN)"; \
	if [ "$(TARGET_USER)" != "root" ]; then \
		case "$$(realpath -m "$(MUSIC_BIN)")" in \
			"$$home_dir"|"$$home_dir"/*) chown "$(TARGET_USER):$(TARGET_GROUP)" "$(MUSIC_BIN)" ;; \
		esac; \
	fi; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Staging clean runtime dotfiles for $$cfg_dir..."; fi; \
	cfg_parent="$$(dirname "$$cfg_dir")"; \
	case "$$cfg_parent" in \
		"$$home_dir"|"$$home_dir"/*) $(RUN_AS_USER) mkdir -p "$$cfg_parent" ;; \
		*) mkdir -p "$$cfg_parent" ;; \
	esac; \
	staging="$$(mktemp -d "$${cfg_dir}.staging.XXXXXX")"; \
	trap 'rm -rf "$$staging"' EXIT; \
	install -Dm644 "$$src_dir/config.json" "$$staging/config.json"; \
	install -Dm644 "$$src_dir/style.css"   "$$staging/style.css"; \
	for f in "$$src_dir"/scripts/*.sh; do \
		if [ -f "$$f" ]; then \
			install -Dm755 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
		fi; \
	done; \
	for f in "$$src_dir"/scripts/*.py; do \
		if [ -f "$$f" ]; then \
			read -r first_line < "$$f" || true; \
			if [[ "$$first_line" == '#!'* ]]; then \
				install -Dm755 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
			else \
				install -Dm644 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
			fi; \
		fi; \
	done; \
	for f in "$$src_dir"/scripts/*.css; do \
		if [ -f "$$f" ]; then \
			install -Dm644 "$$f" "$$staging/scripts/$$(basename "$$f")"; \
		fi; \
	done; \
	install -Dm644 "$(MUSIC_SRC)/music_widget.css" "$$staging/scripts/music_widget/music_widget.css"; \
	chmod 755 "$$staging"; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Validating staged config.json..."; fi; \
	python3 -B -m json.tool "$$staging/config.json" >/dev/null; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Writing clean dotfiles to $$cfg_dir..."; fi; \
	backup=""; \
	if [ -e "$$cfg_dir" ] || [ -L "$$cfg_dir" ]; then \
		backup="$$(mktemp -u "$${cfg_dir}.backup.XXXXXX")"; \
		mv "$$cfg_dir" "$$backup"; \
	fi; \
	if mv "$$staging" "$$cfg_dir"; then \
		trap - EXIT; \
		if [ -n "$$backup" ]; then \
			if [ "$(BACKUP)" -eq 1 ]; then \
				saved_backup="$${cfg_dir}.bak.$$(date +%Y%m%d-%H%M%S)"; \
				mv "$$backup" "$$saved_backup"; \
				if [ "$(TARGET_USER)" != "root" ]; then \
					case "$$saved_backup" in "$$home_dir"|"$$home_dir"/*) chown -R "$(TARGET_USER):$(TARGET_GROUP)" "$$saved_backup" ;; esac; \
				fi; \
				if [ "$(QUIET)" -eq 0 ]; then echo "==> Saved previous config backup at $$saved_backup"; fi; \
			else \
				rm -rf "$$backup"; \
			fi; \
		fi; \
		if [ "$(TARGET_USER)" != "root" ]; then \
			case "$$cfg_dir" in "$$home_dir"|"$$home_dir"/*) chown -R "$(TARGET_USER):$(TARGET_GROUP)" "$$cfg_dir" ;; esac; \
		fi; \
	else \
		[ -n "$$backup" ] && [ ! -e "$$cfg_dir" ] && [ ! -L "$$cfg_dir" ] && mv "$$backup" "$$cfg_dir" || true; \
		exit 1; \
	fi; \
	if [ "$(RELOAD)" -eq 1 ]; then \
		$(RUN_IN_SESSION) env CONFIG_DIR="$(CONFIG_DIR)" USER_BIN_DIR="$(USER_BIN_DIR)" "$(CLI_BIN)" reload $(if $(filter 1,$(QUIET)),--quiet,) $(if $(NO_COLOR),--no-color,); \
	fi; \
	if [ "$(QUIET)" -eq 0 ]; then \
		echo "==> Done! CLI at $(CLI_BIN), binary at $(MUSIC_BIN), dotfiles at $$cfg_dir."; \
		if [ "$(RELOAD)" -eq 0 ]; then \
			echo "    Run 'opalbar reload' (or 'opalbar start') when ready."; \
		fi; \
	fi

uninstall:
	@set -euo pipefail; \
	if [ "$$(id -u)" -ne 0 ]; then \
		echo "Error: 'make uninstall' requires sudo. Run: sudo make uninstall" >&2; \
		exit 1; \
	fi; \
	src_dir="$$(realpath -m "$(SRC_DIR)")"; \
	cfg_dir="$$(realpath -m "$(CONFIG_DIR)")"; \
	home_dir="$$(realpath -m "$(TARGET_HOME)")"; \
	if [ "$(PURGE)" -eq 1 ]; then \
		if [ -z "$$cfg_dir" ] || [ "$$cfg_dir" = "/" ] || [ "$$cfg_dir" = "$$home_dir" ] || [ "$$cfg_dir" = "$$src_dir" ]; then \
			echo "Error: Unsafe or invalid CONFIG_DIR ('$$cfg_dir') for PURGE=1." >&2; \
			exit 1; \
		fi; \
	fi; \
	if [ "$(DRY_RUN)" -eq 1 ]; then \
		echo "[DRY-RUN] Would stop widget daemons & watchers for $(TARGET_USER)"; \
		echo "[DRY-RUN] Would remove: $(CLI_BIN)"; \
		echo "[DRY-RUN] Would remove: $(MUSIC_BIN)"; \
		echo "[DRY-RUN] Would remove: $(CARGO_TARGET_DIR)"; \
		if [ "$(PURGE)" -eq 1 ]; then \
			echo "[DRY-RUN] Would purge config dir: $$cfg_dir"; \
		else \
			echo "[DRY-RUN] Would keep config dir: $$cfg_dir"; \
		fi; \
		exit 0; \
	fi; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Stopping running widget daemons & watchers..."; fi; \
	[ -x "$(MUSIC_BIN)" ] && $(RUN_IN_SESSION) "$(MUSIC_BIN)" --quit 2>/dev/null || true; \
	for w in bt_widget.py net_widget.py vol_widget.py cc_widget.py; do \
		[ -x "$$cfg_dir/scripts/$$w" ] && $(RUN_IN_SESSION) "$$cfg_dir/scripts/$$w" --quit 2>/dev/null || true; \
	done; \
	pkill -u "$(TARGET_UID)" -f "[m]usic-widget watch" 2>/dev/null || true; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Removing $(CLI_BIN), $(MUSIC_BIN), and $(CARGO_TARGET_DIR)..."; fi; \
	rm -f "$(CLI_BIN)" "$(MUSIC_BIN)"; \
	rm -rf "$(CARGO_TARGET_DIR)"; \
	if [ "$(PURGE)" -eq 1 ]; then \
		if [ -e "$$cfg_dir" ] || [ -L "$$cfg_dir" ]; then \
			rm -rf "$$cfg_dir"; \
			if [ "$(QUIET)" -eq 0 ]; then echo "==> Purged $$cfg_dir."; fi; \
		fi; \
	else \
		if [ "$(QUIET)" -eq 0 ]; then echo "==> Uninstalled. Config files in $$cfg_dir were left untouched (pass PURGE=1 to remove)."; fi; \
	fi

clean:
	@set -euo pipefail; \
	if [ "$(DRY_RUN)" -eq 1 ]; then \
		echo "[DRY-RUN] Would remove: $(MUSIC_SRC)/target"; \
		echo "[DRY-RUN] Would remove: $(CARGO_TARGET_DIR)"; \
		echo "[DRY-RUN] Would remove Python caches & temp files under $(SRC_DIR)"; \
		exit 0; \
	fi; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Cleaning build artifacts and caches..."; fi; \
	rm -rf "$(MUSIC_SRC)/target" "$(CARGO_TARGET_DIR)"; \
	find "$(SRC_DIR)" -type d -name "__pycache__" -exec rm -rf {} + 2>/dev/null || true; \
	find "$(SRC_DIR)" -type f \( -name "*.pyc" -o -name "*.pyo" -o -name "*~" -o -name "*.bak" \) -delete 2>/dev/null || true; \
	if [ "$(QUIET)" -eq 0 ]; then echo "==> Repo is clean."; fi
