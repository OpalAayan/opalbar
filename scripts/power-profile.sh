#!/usr/bin/env bash

set -uo pipefail

ZEN_SCRIPT="$HOME/.config/hypr/scripts/zen-mode.sh"
ZEN_CONFIG="$HOME/.config/hypr/zen-mode.json"
ZEN_STATE="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/zen-mode.state.json"
HELPER_BIN="/usr/local/libexec/a16-zen-helper"

get_zen_icon() {
    local ic=""
    if [[ -r "$ZEN_CONFIG" ]]; then
        ic=$(jq -r '.icon // empty' "$ZEN_CONFIG" 2>/dev/null || true)
    fi
    printf '%s' "${ic:-}"
}

send_notification() {
    local new_profile=$1
    local system_icon="" nerd_icon="" text_body=""

    case "$new_profile" in
        "zen")
            system_icon="power-profile-power-saver-symbolic"
            nerd_icon="$(get_zen_icon)"
            text_body="Zen Mode"
            ;;
        "power-saver")
            system_icon="power-profile-power-saver-symbolic"
            nerd_icon="󰌪"
            text_body="Power Saver"
            ;;
        "balanced")
            system_icon="power-profile-balanced-symbolic"
            nerd_icon=""
            text_body="Balanced"
            ;;
        "performance")
            system_icon="power-profile-performance-symbolic"
            nerd_icon="󰓅"
            text_body="Performance"
            ;;
    esac

    if command -v notify-send >/dev/null 2>&1; then
        notify-send -t 2000 -h string:x-canonical-private-synchronous:powerprofile \
            -i "$system_icon" -- "${nerd_icon} ${text_body}" 2>/dev/null || true
    fi
}

get_profile() {
    if [[ -r "$ZEN_STATE" ]] && jq -e '.active == true' "$ZEN_STATE" >/dev/null 2>&1; then
        echo "zen"
        return 0
    fi
    if command -v powerprofilesctl >/dev/null 2>&1; then
        powerprofilesctl get 2>/dev/null || echo "balanced"
    else
        echo "balanced"
    fi
}

apply_profile() {
    local target="$1"
    local quiet="${2:-false}"
    local current
    current=$(get_profile)

    case "$target" in
        "zen")
            if [[ "$current" != "zen" ]]; then
                if [[ ! -x "$ZEN_SCRIPT" ]]; then
                    echo "Zen mode script not found: $ZEN_SCRIPT" >&2
                    return 1
                fi
                "$ZEN_SCRIPT" on --quiet || return 1
            fi
            ;;
        "power-saver"|"balanced"|"performance")
            if [[ "$current" == "zen" && -x "$ZEN_SCRIPT" ]]; then
                "$ZEN_SCRIPT" off --keep-profile --quiet || return 1
            fi
            if command -v powerprofilesctl >/dev/null 2>&1; then
                powerprofilesctl set "$target" 2>/dev/null || return 1
            else
                return 1
            fi
            if [[ "$target" == "performance" && -x "$HELPER_BIN" ]]; then
                sudo -n "$HELPER_BIN" perf >/dev/null 2>&1 || true
            fi
            ;;
        *)
            echo "Invalid profile: $target" >&2
            return 1
            ;;
    esac

    if [[ "$quiet" != "true" ]]; then
        send_notification "$target"
    fi
}

action="${1:-label}"
case "$action" in
    "get")
        CURRENT_PROFILE=$(get_profile)
        icon="" text=""
        case "$CURRENT_PROFILE" in
            "zen")         icon="$(get_zen_icon)"; text="Zen Mode" ;;
            "power-saver") icon="󰌪"; text="Power Saver" ;;
            "performance") icon="󰓅"; text="Performance" ;;
            *)             icon=""; text="Balanced"; CURRENT_PROFILE="balanced" ;;
        esac
        jq -cn --arg text "$icon" --arg tooltip "$text" --arg class "$CURRENT_PROFILE" \
            '{text:$text, tooltip:$tooltip, class:$class}'
        ;;

    "icon")
        case "$(get_profile)" in
            "zen") get_zen_icon; printf '\n' ;;
            "power-saver") echo "󰌪" ;;
            "performance") echo "󰓅" ;;
            *) echo "" ;;
        esac
        ;;

    "subtitle")
        case "$(get_profile)" in
            "zen") echo "Zen Mode" ;;
            "power-saver") echo "Power Saver" ;;
            "performance") echo "Performance" ;;
            *) echo "Balanced" ;;
        esac
        ;;

    "label"|"")
        case "$(get_profile)" in
            "zen") echo "$(get_zen_icon)  Zen Mode" ;;
            "power-saver") echo "󰌪  Power Saver" ;;
            "performance") echo "󰓅  Performance" ;;
            *) echo "  Balanced" ;;
        esac
        ;;

    "set")
        shift
        quiet=false
        [[ "${2:-}" == "--quiet" ]] && quiet=true
        apply_profile "${1:-balanced}" "$quiet"
        ;;

    "cycle")
        CURRENT_PROFILE=$(get_profile)
        case "$CURRENT_PROFILE" in
            "performance") next_profile="balanced" ;;
            "balanced")    next_profile="power-saver" ;;
            "power-saver")
                if [[ -x "$ZEN_SCRIPT" ]]; then
                    next_profile="zen"
                else
                    next_profile="performance"
                fi
                ;;
            "zen")         next_profile="performance" ;;
            *)             next_profile="balanced" ;;
        esac
        apply_profile "$next_profile" false
        ;;
esac
