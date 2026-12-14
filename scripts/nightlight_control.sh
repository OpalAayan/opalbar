#!/usr/bin/env bash

set -uo pipefail

# --- CONFIGURATION ---
STEP=100
MIN_TEMP=2500
MAX_TEMP=6500
DEFAULT_ON_TEMP=4500
# --- END CONFIGURATION ---

RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
STATE_FILE="$RUNTIME_DIR/gammarelay_last_temp"
APPNAME="nightlight_overlay"
NOTIF_ID=9992

get_current_temp() {
    local temp
    temp=$(busctl --user get-property rs.wl-gammarelay / rs.wl.gammarelay Temperature 2>/dev/null | awk '{print $2}' || true)
    if [[ "$temp" =~ ^[0-9]+$ ]]; then
        echo "$temp"
    else
        echo "$MAX_TEMP"
    fi
}

set_temp() {
    local target=${1%.*}
    [[ "$target" =~ ^[0-9]+$ ]] || return 1
    if [[ "$target" -lt "$MIN_TEMP" ]]; then target=$MIN_TEMP; fi
    if [[ "$target" -gt "$MAX_TEMP" ]]; then target=$MAX_TEMP; fi
    busctl --user set-property rs.wl-gammarelay / rs.wl.gammarelay Temperature q "$target" 2>/dev/null
}

write_state_atomic() {
    local val="$1" tmp
    mkdir -p "$RUNTIME_DIR"
    tmp=$(mktemp "$RUNTIME_DIR/.gammarelay.XXXXXX") || return 1
    printf '%s\n' "$val" >"$tmp" && mv -f "$tmp" "$STATE_FILE"
}

send_notification() {
    local temp=$1
    local title icon percent
    percent=$((((temp - MIN_TEMP) * 100) / (MAX_TEMP - MIN_TEMP)))

    if [ "$temp" -ge 5000 ]; then
        icon="󰖙"
    elif [ "$temp" -ge 4000 ]; then
        icon="󰖚"
    else
        icon="󰖔"
    fi

    if [ "$temp" -ge "$MAX_TEMP" ]; then
        title="󰖙 Off (6500K)"
        percent=100
    else
        title="$icon ${temp}K"
    fi

    if command -v dunstify >/dev/null 2>&1; then
        dunstify -a "$APPNAME" -u low -r "$NOTIF_ID" \
            -h int:value:"$percent" \
            -h string:x-dunst-stack-tag:"nightlight" \
            "$title" 2>/dev/null || true
    elif command -v notify-send >/dev/null 2>&1; then
        notify-send -a "$APPNAME" -u low -- "$title" 2>/dev/null || true
    fi
}

action="${1:-toggle}"
case "$action" in
is-active)
    current=$(get_current_temp)
    [ "$current" -lt "$MAX_TEMP" ]
    exit $?
    ;;

is-inactive)
    current=$(get_current_temp)
    [ "$current" -ge "$MAX_TEMP" ]
    exit $?
    ;;

status)
    current=$(get_current_temp)
    if [ "$current" -ge "$MAX_TEMP" ]; then
        echo "󰖔"
    else
        echo "󰖚 ${current}K"
    fi
    ;;

subtitle)
    current=$(get_current_temp)
    if [ "$current" -ge "$MAX_TEMP" ]; then
        echo "Off • 6500K"
    else
        echo "On • ${current}K"
    fi
    ;;

temp)
    get_current_temp
    ;;

tooltip)
    current=$(get_current_temp)
    if [ "$current" -ge "$MAX_TEMP" ]; then
        echo "Off (6500K)"
    else
        echo "Active (${current}K)"
    fi
    ;;

set)
    if [[ -n "${2:-}" ]]; then
        set_temp "$2"
    fi
    ;;

increase)
    current=$(get_current_temp)
    new=$((current + STEP))
    if [ "$new" -ge "$MAX_TEMP" ]; then new=$MAX_TEMP; fi
    if set_temp "$new"; then
        send_notification "$new"
    fi
    ;;

decrease)
    current=$(get_current_temp)
    new=$((current - STEP))
    if [ "$new" -lt "$MIN_TEMP" ]; then new=$MIN_TEMP; fi
    if set_temp "$new"; then
        send_notification "$new"
    fi
    ;;

toggle)
    current=$(get_current_temp)
    if [ "$current" -ge "$MAX_TEMP" ]; then
        target=""
        if [ -f "$STATE_FILE" ]; then
            target=$(tr -d '[:space:]' <"$STATE_FILE" 2>/dev/null || true)
        fi
        if [[ ! "$target" =~ ^[0-9]+$ ]] || [ "$target" -ge "$MAX_TEMP" ]; then
            target=$DEFAULT_ON_TEMP
        fi
        if set_temp "$target"; then
            send_notification "$target"
        fi
    else
        write_state_atomic "$current" || true
        if set_temp "$MAX_TEMP"; then
            send_notification "$MAX_TEMP"
        fi
    fi
    ;;

*)
    echo "Usage: $0 {is-active|is-inactive|status|subtitle|temp|tooltip|set <temp>|increase|decrease|toggle}" >&2
    exit 1
    ;;
esac
