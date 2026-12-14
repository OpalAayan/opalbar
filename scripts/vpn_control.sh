#!/usr/bin/env bash
# Usage: vpn_control.sh [status|is-active|is-inactive|toggle]
# Fast status checks via nmcli / ip link; flock-serialized toggle with robust edge-case handling.

set -uo pipefail

RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
LOCK_FILE="$RUNTIME_DIR/ironbar-vpn.lock"
NOTIF_ID=9995
APPNAME="Proton VPN"

notify_vpn() {
    local urgency="${1:-normal}"
    local title="$2"
    local body="$3"
    if command -v dunstify >/dev/null 2>&1; then
        dunstify -a "$APPNAME" -u "$urgency" -r "$NOTIF_ID" -- "$title" "$body" 2>/dev/null || true
    elif command -v notify-send >/dev/null 2>&1; then
        notify-send -a "$APPNAME" -u "$urgency" -t 3500 -- "$title" "$body" 2>/dev/null || true
    fi
}

is_locked() {
    [[ -e "$LOCK_FILE" ]] && ! (flock -n 9) 9<"$LOCK_FILE" 2>/dev/null
}

is_connected() {
    nmcli -t -f NAME,TYPE connection show --active 2>/dev/null | grep -qiE 'proton|pvpn|:(vpn|wireguard|tun)$' && return 0
    ip -br link 2>/dev/null | awk 'tolower($2) ~ /^(up|unknown)$/ && tolower($1) ~ /(proton|pvpn|protun|wg-proton)/ { found=1; exit } END { exit !found }' && return 0
    return 1
}

get_vpn_server() {
    local conn
    conn=$(nmcli -t -f NAME connection show --active 2>/dev/null | grep -iE 'proton|pvpn' | head -n1 || true)
    if [[ -n "$conn" ]]; then
        conn="${conn#ProtonVPN }"
        conn="${conn#Proton VPN }"
        conn="${conn#pvpn-}"
        echo "$conn"
        return 0
    fi
    return 1
}

run_vpn_cli() {
    if command -v timeout >/dev/null 2>&1; then
        timeout 30 "$VPN_BIN" "$@" 2>&1
    else
        "$VPN_BIN" "$@" 2>&1
    fi
}

case "${1:-status}" in
is-active)
    is_connected
    exit $?
    ;;
is-inactive)
    ! is_connected
    exit $?
    ;;
status)
    if is_locked; then
        status_txt=$(cat "$LOCK_FILE" 2>/dev/null || true)
        echo "${status_txt:-Working...}"
        exit 0
    fi
    if is_connected; then
        srv=$(get_vpn_server || true)
        if [[ -n "$srv" && "${#srv}" -le 18 ]]; then
            echo "Connected • $srv"
        else
            echo "Connected"
        fi
    else
        echo "Disconnected"
    fi
    ;;
toggle)
    mkdir -p "$RUNTIME_DIR"
    exec 9>>"$LOCK_FILE"
    if ! flock -n 9; then
        notify_vpn low "󰦝  Proton VPN" "Operation already in progress..."
        exit 0
    fi
    trap ': >"$LOCK_FILE"' EXIT INT TERM
    printf '%s\n' "Working..." >"$LOCK_FILE"

    # Determine CLI binary (Proton VPN v4 CLI is `protonvpn`, legacy is `protonvpn-cli`)
    if command -v protonvpn >/dev/null 2>&1; then
        VPN_BIN="protonvpn"
    elif command -v protonvpn-cli >/dev/null 2>&1; then
        VPN_BIN="protonvpn-cli"
    else
        notify_vpn critical "󰦝  Proton VPN Error" "protonvpn CLI is not installed."
        exit 1
    fi

    if is_connected; then
        printf '%s\n' "Disconnecting..." >"$LOCK_FILE"
        notify_vpn low "󰦝  Proton VPN" "Disconnecting..."
        out=$(run_vpn_cli disconnect)
        rc=$?
        if [[ $rc -eq 0 ]] || ! is_connected; then
            notify_vpn low "󰦝  Proton VPN" "Disconnected."
        else
            err_msg=$(echo "$out" | grep -v '^$' | tail -n1 || true)
            notify_vpn critical "󰦝  Disconnect Failed" "${err_msg:-Unable to disconnect VPN.}"
        fi
        exit 0
    fi

    # Check account sign-in status via `protonvpn info`
    if [[ "$VPN_BIN" == "protonvpn" ]]; then
        info_out=$(run_vpn_cli info || true)
        if echo "$info_out" | grep -qi "desktop app is currently running"; then
            notify_vpn critical "󰦝  Proton VPN" "Desktop GUI app is running. Close it to use CLI toggle."
            exit 1
        fi
        # `protonvpn info` prints `Account: 'username'` when signed in, or `Account: 'None'` / empty when signed out
        acct=$(echo "$info_out" | sed -n "s/.*Account: '\([^']*\)'.*/\1/p")
        if [[ -z "$acct" || "$acct" == "None" || "$acct" == "null" ]] || echo "$info_out" | grep -qiE "not signed in|authentication required|please sign in"; then
            notify_vpn critical "󰦝  Proton VPN" "Not signed in! Run 'protonvpn signin' in terminal first."
            exit 1
        fi
    fi

    printf '%s\n' "Connecting..." >"$LOCK_FILE"
    notify_vpn low "󰖂  Proton VPN" "Connecting to fastest server..."

    if [[ "$VPN_BIN" == "protonvpn" ]]; then
        out=$(run_vpn_cli connect)
        rc=$?
    else
        out=$(run_vpn_cli connect -f)
        rc=$?
    fi

    if [[ $rc -eq 0 ]] && is_connected; then
        summary=$(echo "$out" | grep -i "Connected to" | head -n1 || true)
        ip_line=$(echo "$out" | grep -i "Your new IP" | head -n1 || true)
        notify_vpn normal "󰖂  Proton VPN Connected" "${summary:-Connected}${ip_line:+$'\n'$ip_line}"
    else
        if echo "$out" | grep -qiE "Authentication required|please sign in"; then
            notify_vpn critical "󰦝  Proton VPN" "Authentication required. Run 'protonvpn signin' in terminal."
        elif echo "$out" | grep -qi "desktop app is currently running"; then
            notify_vpn critical "󰦝  Proton VPN" "Desktop GUI app is running. Please close it first."
        elif echo "$out" | grep -qi "Network connectivity issues"; then
            notify_vpn critical "󰦝  Proton VPN" "Network error. Check your internet connection."
        else
            err_msg=$(echo "$out" | grep -v '^$' | tail -n1 || true)
            notify_vpn critical "󰦝  Proton VPN Failed" "${err_msg:-Connection failed.}"
        fi
        exit 1
    fi
    ;;
*)
    echo "Usage: $0 [status|is-active|is-inactive|toggle]" >&2
    exit 1
    ;;
esac
