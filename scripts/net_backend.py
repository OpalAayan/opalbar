#!/usr/bin/env python3
"""
D-Bus-first NetworkManager + /proc/net + sysfs backend for Ironbar and net_widget.py.
Supports smart Ethernet/Wi-Fi/VPN detection, live bit-rate monitoring, Wi-Fi scanning,
D-Bus password/hidden connections, saved profile management, and zero-CPU D-Bus watchers.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import time
from typing import Any, Optional

import gi

gi.require_version("Gio", "2.0")
gi.require_version("GLib", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

import widget_common  # noqa: E402

NM_SERVICE = "org.freedesktop.NetworkManager"
NM_PATH = "/org/freedesktop/NetworkManager"
NM_IFACE = "org.freedesktop.NetworkManager"
NM_SETTINGS_PATH = "/org/freedesktop/NetworkManager/Settings"
NM_SETTINGS_IFACE = "org.freedesktop.NetworkManager.Settings"
NM_CONN_IFACE = "org.freedesktop.NetworkManager.Settings.Connection"
NM_ACTIVE_IFACE = "org.freedesktop.NetworkManager.Connection.Active"
NM_DEV_IFACE = "org.freedesktop.NetworkManager.Device"
NM_WIRED_IFACE = "org.freedesktop.NetworkManager.Device.Wired"
NM_WIRELESS_IFACE = "org.freedesktop.NetworkManager.Device.Wireless"
NM_AP_IFACE = "org.freedesktop.NetworkManager.AccessPoint"
NM_IP4_IFACE = "org.freedesktop.NetworkManager.IP4Config"
DBUS_PROPS_IFACE = "org.freedesktop.DBus.Properties"

VPN_SCRIPT = os.path.join(SCRIPT_DIR, "vpn_control.sh")

# Filtered subscriptions so AccessPoint RSSI ticks do not wake bar watchers / hidden widgets
NM_WATCH_SUBSCRIPTIONS: list[tuple[Optional[str], Optional[str], Optional[str]]] = [
    (NM_IFACE, "StateChanged", NM_PATH),
    (DBUS_PROPS_IFACE, "PropertiesChanged", NM_PATH),
    (NM_DEV_IFACE, "StateChanged", None),
    (NM_ACTIVE_IFACE, "StateChanged", None),
]

_NM_STATE_NAMES = {
    0: "unknown",
    10: "unmanaged",
    20: "unavailable",
    30: "disconnected",
    40: "prepare",
    50: "config",
    60: "need-auth",
    70: "ip-config",
    80: "ip-check",
    90: "secondaries",
    100: "connected",
    110: "deactivating",
    120: "failed",
}


def split_nmcli_line(line: str) -> list[str]:
    """Split an `nmcli -t` line on unescaped colons and unescape `\\:` / `\\\\`."""
    fields: list[str] = []
    buf: list[str] = []
    escaped = False
    for ch in line.rstrip("\r\n"):
        if escaped:
            buf.append(ch)
            escaped = False
        elif ch == "\\":
            escaped = True
        elif ch == ":":
            fields.append("".join(buf))
            buf.clear()
        else:
            buf.append(ch)
    if escaped:
        buf.append("\\")
    fields.append("".join(buf))
    return fields


def wifi_signal_glyph(sig: int) -> str:
    if sig >= 80:
        return "󰤨"
    if sig >= 60:
        return "󰤥"
    if sig >= 40:
        return "󰤢"
    if sig >= 20:
        return "󰤟"
    return "󰤯"


def signal_quality(sig: int) -> str:
    if sig >= 80:
        return "Excellent"
    if sig >= 60:
        return "Good"
    if sig >= 40:
        return "Fair"
    if sig >= 20:
        return "Weak"
    return "Very Weak"


def parse_band(freq_str: str) -> str:
    m = re.search(r"(\d+)", str(freq_str or ""))
    if not m:
        return ""
    mhz = int(m.group(1))
    if mhz >= 5900:
        return "6 GHz"
    if mhz >= 4900:
        return "5 GHz"
    if mhz > 0:
        return "2.4 GHz"
    return ""


def format_bits(bps: float) -> str:
    """Format bit/s cleanly using SI bit units (bps, Kbps, Mbps, Gbps)."""
    bps = max(0.0, float(bps))
    if bps < 1000.0:
        return f"{int(round(bps))} bps"
    if bps < 1_000_000.0:
        kbps = bps / 1000.0
        return f"{kbps:.0f} Kbps" if kbps >= 100.0 else f"{kbps:.1f} Kbps"
    if bps < 1_000_000_000.0:
        mbps = bps / 1_000_000.0
        return f"{mbps:.2f} Mbps" if mbps < 10.0 else f"{mbps:.1f} Mbps"
    return f"{bps / 1_000_000_000.0:.2f} Gbps"


def _decode_ssid(raw: Any) -> str:
    if isinstance(raw, (bytes, bytearray)):
        return bytes(raw).decode("utf-8", errors="replace").strip()
    if isinstance(raw, (list, tuple)):
        return bytes(int(b) & 0xFF for b in raw).decode("utf-8", errors="replace").strip()
    return str(raw or "").strip()


def _ap_security_label(flags: int, wpa_flags: int, rsn_flags: int) -> str:
    parts: list[str] = []
    if wpa_flags:
        parts.append("WPA1")
    if rsn_flags:
        # 0x400 == NM_802_11_AP_SEC_KEY_MGMT_SAE
        parts.append("WPA3" if (rsn_flags & 0x400 and not (rsn_flags & 0x100)) else "WPA2")
        if (rsn_flags & 0x400) and (rsn_flags & 0x100):
            parts[-1] = "WPA2 WPA3"
    if not parts and (flags & 0x1):
        parts.append("WEP")
    return " ".join(parts)


class SpeedMonitor:
    """Computes live interface RX/TX speeds in bits/sec from `/proc/net/dev`."""

    def __init__(self) -> None:
        self._last_iface: Optional[str] = None
        self._last_rx: int = 0
        self._last_tx: int = 0
        self._last_ts: float = 0.0

    def _read_iface_bytes(self, iface: str) -> Optional[tuple[int, int]]:
        try:
            with open("/proc/net/dev", "r", encoding="utf-8") as f:
                lines = f.readlines()[2:]
            for line in lines:
                if ":" not in line:
                    continue
                name, rest = line.split(":", 1)
                if name.strip() == iface:
                    cols = rest.split()
                    if len(cols) >= 9:
                        return (int(cols[0]), int(cols[8]))
        except Exception:
            pass
        return None

    def reset(self) -> None:
        self._last_iface = None
        self._last_ts = 0.0

    def sample(self, iface: Optional[str]) -> tuple[float, float]:
        if not iface:
            self.reset()
            return (0.0, 0.0)
        counts = self._read_iface_bytes(iface)
        now = time.monotonic()
        if counts is None:
            self.reset()
            return (0.0, 0.0)
        rx, tx = counts
        if self._last_iface != iface or self._last_ts <= 0.0:
            self._last_iface = iface
            self._last_rx = rx
            self._last_tx = tx
            self._last_ts = now
            return (0.0, 0.0)
        dt = now - self._last_ts
        if dt <= 0.05:
            return (0.0, 0.0)
        rx_bps = max(0, rx - self._last_rx) * 8.0 / dt
        tx_bps = max(0, tx - self._last_tx) * 8.0 / dt
        self._last_rx = rx
        self._last_tx = tx
        self._last_ts = now
        return (rx_bps, tx_bps)


def _run_cmd(args: list[str], timeout: float = 5.0) -> tuple[int, str, str]:
    try:
        res = subprocess.run(
            args,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout,
            check=False,
        )
        return (res.returncode, res.stdout.strip(), res.stderr.strip())
    except subprocess.TimeoutExpired:
        return (-1, "", "Command timed out")
    except Exception as exc:
        return (-1, "", str(exc))


class NetworkManagerBackend:
    """Thread-safe NetworkManager D-Bus + /proc/net + nmcli fallback backend."""

    def __init__(self, bus: Optional[Gio.DBusConnection] = None) -> None:
        self._bus: Optional[Gio.DBusConnection] = bus

    @property
    def bus(self) -> Gio.DBusConnection:
        if self._bus is None:
            self._bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
        return self._bus

    # ── Low-level D-Bus Helpers ──────────────────────────────────────────────

    def _dbus_call(
        self,
        path: str,
        iface: str,
        method: str,
        params: Optional[GLib.Variant] = None,
        timeout_ms: int = 2000,
    ) -> GLib.Variant:
        return self.bus.call_sync(
            NM_SERVICE,
            path,
            iface,
            method,
            params,
            None,
            Gio.DBusCallFlags.NONE,
            timeout_ms,
            None,
        )

    def _dbus_get_all(self, path: str, iface: str, timeout_ms: int = 1500) -> dict[str, Any]:
        res = self._dbus_call(
            path,
            DBUS_PROPS_IFACE,
            "GetAll",
            GLib.Variant("(s)", (iface,)),
            timeout_ms=timeout_ms,
        )
        return res.unpack()[0]

    def _get_ip4_info_dbus(self, ip4_path: str) -> dict[str, Any]:
        info: dict[str, Any] = {"ip4": "", "gateway": "", "dns": []}
        if not ip4_path or ip4_path == "/":
            return info
        try:
            props = self._dbus_get_all(ip4_path, NM_IP4_IFACE, timeout_ms=1000)
            addr_data = props.get("AddressData") or []
            if addr_data and isinstance(addr_data[0], dict):
                info["ip4"] = str(addr_data[0].get("address") or "")
            info["gateway"] = str(props.get("Gateway") or "")
            ns_data = props.get("NameserverData") or []
            info["dns"] = [
                str(ns.get("address"))
                for ns in ns_data
                if isinstance(ns, dict) and ns.get("address")
            ]
        except Exception:
            pass
        return info

    # ── Fast Kernel / Procfs / Sysfs Helpers ─────────────────────────────────

    def _get_default_route_iface(self) -> Optional[str]:
        try:
            best_iface: Optional[str] = None
            best_metric = 1 << 30
            with open("/proc/net/route", "r", encoding="utf-8") as f:
                lines = f.readlines()[1:]
            for line in lines:
                cols = line.split()
                if len(cols) < 8:
                    continue
                # Destination == 0.0.0.0 ("00000000") and RTF_UP (0x1) set
                if cols[1] != "00000000":
                    continue
                flags = int(cols[3], 16)
                if (flags & 0x1) == 0:
                    continue
                metric = int(cols[6])
                if metric < best_metric:
                    best_metric = metric
                    best_iface = cols[0]
            if best_iface is not None:
                return best_iface
        except Exception:
            pass

        rc, out, _ = _run_cmd(["ip", "-4", "route", "show", "default"], timeout=2.0)
        if rc != 0 or not out:
            return None
        best_iface = None
        best_metric = 1 << 30
        for line in out.splitlines():
            m_dev = re.search(r"\bdev\s+(\S+)", line)
            if not m_dev:
                continue
            dev = m_dev.group(1)
            m_met = re.search(r"\bmetric\s+(\d+)", line)
            metric = int(m_met.group(1)) if m_met else 0
            if metric < best_metric:
                best_metric = metric
                best_iface = dev
        return best_iface

    def _iface_is_up(self, ifname: str) -> bool:
        try:
            with open(f"/sys/class/net/{ifname}/flags", "r", encoding="utf-8") as f:
                flags = int(f.read().strip(), 16)
            if (flags & 0x1) == 0:
                return False
            with open(f"/sys/class/net/{ifname}/operstate", "r", encoding="utf-8") as f:
                state = f.read().strip().lower()
            return state in ("up", "unknown")
        except Exception:
            return False

    def _detect_vpn(
        self, active_conns: list[dict[str, str]], fetch_ip: bool = True
    ) -> dict[str, Any]:
        busy_msg = widget_common.read_vpn_busy_status()

        proton_cli = any(
            shutil.which(cmd) is not None for cmd in ("protonvpn", "protonvpn-cli")
        )

        active_vpn_conn: Optional[dict[str, str]] = None
        for c in active_conns:
            ctype = c["type"].lower()
            cname = c["name"].lower()
            if ctype in ("vpn", "wireguard", "tun") or "proton" in cname or "pvpn" in cname:
                active_vpn_conn = c
                break

        vpn_iface = ""
        try:
            for ifname in sorted(os.listdir("/sys/class/net")):
                if re.search(r"proton|pvpn|protun|wg-proton|^tun\d*$|^wg\d*$", ifname, re.I):
                    if self._iface_is_up(ifname):
                        vpn_iface = ifname
                        break
        except Exception:
            pass

        connected = bool(active_vpn_conn or vpn_iface)
        raw_name = ""
        label = ""
        vpn_uuid = ""
        if active_vpn_conn:
            raw_name = active_vpn_conn["name"]
            label = raw_name
            vpn_uuid = active_vpn_conn["uuid"]
            if not vpn_iface:
                vpn_iface = active_vpn_conn.get("device", "")
            for prefix in ("ProtonVPN ", "Proton VPN ", "pvpn-"):
                if label.startswith(prefix):
                    label = label[len(prefix) :]
        elif vpn_iface:
            label = vpn_iface

        is_proton = bool(
            "proton" in raw_name.lower()
            or "pvpn" in raw_name.lower()
            or re.search(r"proton|pvpn|protun|wg-proton", vpn_iface, re.I)
        )

        vpn_ip = ""
        if fetch_ip and vpn_iface:
            rc_ip, out_ip, _ = _run_cmd(
                ["ip", "-4", "-o", "addr", "show", "dev", vpn_iface], timeout=1.5
            )
            if rc_ip == 0 and out_ip:
                m = re.search(r"\binet\s+(\d+\.\d+\.\d+\.\d+)", out_ip)
                if m:
                    vpn_ip = m.group(1)

        return {
            "connected": connected,
            "busy": bool(busy_msg),
            "busy_text": busy_msg,
            "name": label or ("Proton VPN" if proton_cli else "VPN"),
            "iface": vpn_iface,
            "ip4": vpn_ip,
            "uuid": vpn_uuid,
            "has_proton_cli": proton_cli,
            "is_proton": is_proton,
        }

    # ── Summary Formatting Helper ────────────────────────────────────────────

    def _build_summary(
        self,
        wifi_enabled: bool,
        ethernet_devices: list[dict[str, Any]],
        wifi_devices: list[dict[str, Any]],
        wifi_networks: list[dict[str, Any]],
        vpn_info: dict[str, Any],
        primary_route_iface: Optional[str],
    ) -> dict[str, Any]:
        connected_eth = [d for d in ethernet_devices if d.get("connected")]
        connected_wifi = [d for d in wifi_devices if d.get("connected")]
        active_wifi_net = next((n for n in wifi_networks if n.get("in_use")), None)

        primary_transport = "offline"
        primary_iface: Optional[str] = None
        if primary_route_iface and any(d["device"] == primary_route_iface for d in connected_eth):
            primary_transport = "ethernet"
            primary_iface = primary_route_iface
        elif primary_route_iface and any(d["device"] == primary_route_iface for d in connected_wifi):
            primary_transport = "wifi"
            primary_iface = primary_route_iface
        elif connected_eth:
            primary_transport = "ethernet"
            primary_iface = connected_eth[0]["device"]
        elif connected_wifi:
            primary_transport = "wifi"
            primary_iface = connected_wifi[0]["device"]
        elif vpn_info["connected"] and vpn_info["iface"]:
            primary_iface = vpn_info["iface"]

        primary_eth = next(
            (d for d in connected_eth if d["device"] == primary_iface),
            connected_eth[0] if connected_eth else None,
        )
        primary_wifi = next(
            (d for d in connected_wifi if d["device"] == primary_iface),
            connected_wifi[0] if connected_wifi else None,
        )

        if vpn_info["connected"]:
            mode = f"{primary_transport}+vpn" if primary_transport != "offline" else "vpn"
        else:
            mode = primary_transport

        if mode == "ethernet+vpn":
            eth_name = primary_eth["connection"] if primary_eth else "Ethernet"
            title = "Ethernet + VPN"
            subtitle = f"{eth_name} • VPN: {vpn_info['name']}"
            bar_icon = "<span color='#cba6f7'>󰖂</span>"
            bar_tooltip = f"Network: Ethernet ({eth_name}) • VPN: {vpn_info['name']}"
        elif mode == "wifi+vpn":
            ssid_name = (
                active_wifi_net["ssid"]
                if active_wifi_net
                else (primary_wifi["connection"] if primary_wifi else "Wi-Fi")
            )
            title = "Wi-Fi + VPN"
            subtitle = f"{ssid_name} • VPN: {vpn_info['name']}"
            bar_icon = "<span color='#cba6f7'>󰖂</span>"
            bar_tooltip = f"Network: {ssid_name} • VPN: {vpn_info['name']}"
        elif mode == "vpn":
            title = "VPN Connected"
            subtitle = vpn_info["name"]
            bar_icon = "<span color='#cba6f7'>󰖂</span>"
            bar_tooltip = f"Network: VPN ({vpn_info['name']})"
        elif mode == "ethernet" and primary_eth:
            title = "Ethernet"
            subtitle = f"{primary_eth['connection']} • {primary_eth['ip4'] or primary_eth['device']}"
            bar_icon = "<span color='#94e2d5'>󰈀</span>"
            bar_tooltip = (
                f"Ethernet: {primary_eth['connection']} ({primary_eth['ip4'] or primary_eth['device']})"
            )
        elif mode == "wifi" and primary_wifi:
            sig = active_wifi_net["signal"] if active_wifi_net else int(primary_wifi.get("signal", 75))
            glyph = active_wifi_net["glyph"] if active_wifi_net else wifi_signal_glyph(sig)
            ssid_name = active_wifi_net["ssid"] if active_wifi_net else primary_wifi["connection"]
            title = "Wi-Fi"
            subtitle = f"{ssid_name} • {sig}%"
            bar_icon = f"<span color='#94e2d5'>{glyph}</span>"
            bar_tooltip = f"Wi-Fi: {ssid_name} ({sig}%)"
        else:
            title = "Offline"
            subtitle = "Wi-Fi off" if not wifi_enabled else "Not connected"
            bar_icon = "<span color='#6c7086'>󰖪</span>"
            bar_tooltip = "Network: Disconnected"

        return {
            "mode": mode,
            "primary_transport": primary_transport,
            "primary_iface": primary_iface or "",
            "title": title,
            "subtitle": subtitle,
            "bar_icon": bar_icon,
            "bar_tooltip": bar_tooltip,
        }

    # ── Zero-Subprocess Bar / CC Summary ─────────────────────────────────────

    def get_bar_summary(self) -> dict[str, Any]:
        """Fast, zero-subprocess NM D-Bus + procfs summary for bar watchers and CC."""
        try:
            nm_props = self._dbus_get_all(NM_PATH, NM_IFACE, timeout_ms=1500)
            wifi_enabled = bool(nm_props.get("WirelessEnabled", False))
            ac_paths = nm_props.get("ActiveConnections") or []

            active_conns: list[dict[str, str]] = []
            ethernet_devices: list[dict[str, Any]] = []
            wifi_devices: list[dict[str, Any]] = []
            wifi_networks: list[dict[str, Any]] = []

            for ac_path in ac_paths:
                try:
                    ac = self._dbus_get_all(ac_path, NM_ACTIVE_IFACE, timeout_ms=1200)
                except Exception:
                    continue
                # State == 2 means NM_ACTIVE_CONNECTION_STATE_ACTIVATED
                if int(ac.get("State", 0)) != 2:
                    continue
                cname = str(ac.get("Id") or "")
                cuuid = str(ac.get("Uuid") or "")
                ctype = str(ac.get("Type") or "")
                devs = ac.get("Devices") or []
                iface = ""
                ip4 = ""
                if devs:
                    try:
                        dprops = self._dbus_get_all(devs[0], NM_DEV_IFACE, timeout_ms=1000)
                        iface = str(dprops.get("Interface") or "")
                        ip4_path = str(dprops.get("Ip4Config") or "")
                        ip4 = self._get_ip4_info_dbus(ip4_path)["ip4"]
                    except Exception:
                        pass

                active_conns.append(
                    {"name": cname, "uuid": cuuid, "type": ctype, "device": iface}
                )
                if ctype == "802-3-ethernet" and iface:
                    ethernet_devices.append(
                        {
                            "device": iface,
                            "type": "ethernet",
                            "connected": True,
                            "connection": cname or iface,
                            "ip4": ip4,
                        }
                    )
                elif ctype == "802-11-wireless" and iface:
                    sig = 75
                    ssid_name = cname
                    spec_obj = str(ac.get("SpecificObject") or "")
                    if spec_obj and spec_obj != "/":
                        try:
                            ap = self._dbus_get_all(spec_obj, NM_AP_IFACE, timeout_ms=1000)
                            sig = int(ap.get("Strength", 75))
                            dec = _decode_ssid(ap.get("Ssid"))
                            if dec:
                                ssid_name = dec
                        except Exception:
                            pass
                    wifi_devices.append(
                        {
                            "device": iface,
                            "type": "wifi",
                            "connected": True,
                            "connection": ssid_name or iface,
                            "ip4": ip4,
                            "signal": sig,
                        }
                    )
                    wifi_networks.append(
                        {
                            "ssid": ssid_name,
                            "signal": sig,
                            "glyph": wifi_signal_glyph(sig),
                            "in_use": True,
                        }
                    )

            primary_route_iface = self._get_default_route_iface()
            vpn_info = self._detect_vpn(active_conns, fetch_ip=False)
            summary = self._build_summary(
                wifi_enabled=wifi_enabled,
                ethernet_devices=ethernet_devices,
                wifi_devices=wifi_devices,
                wifi_networks=wifi_networks,
                vpn_info=vpn_info,
                primary_route_iface=primary_route_iface,
            )
            return {
                "wifi_enabled": wifi_enabled,
                "vpn": vpn_info,
                "summary": summary,
            }
        except Exception:
            snap = self.get_snapshot()
            return {
                "wifi_enabled": snap["wifi_enabled"],
                "vpn": snap["vpn"],
                "summary": snap["summary"],
            }

    # ── Full Snapshot (D-Bus Primary + nmcli Fallback) ───────────────────────

    def _get_device_details_nmcli(self, device: str) -> dict[str, Any]:
        rc, out, _ = _run_cmd(
            [
                "nmcli",
                "-t",
                "-f",
                "GENERAL.DEVICE,GENERAL.HWADDR,IP4.ADDRESS,IP4.GATEWAY,IP4.DNS,CAPABILITIES.SPEED",
                "device",
                "show",
                device,
            ],
            timeout=2.5,
        )
        info: dict[str, Any] = {
            "hwaddr": "",
            "ip4": "",
            "gateway": "",
            "dns": [],
            "link_speed": "",
        }
        if rc == 0 and out:
            for line in out.splitlines():
                parts = split_nmcli_line(line)
                if len(parts) < 2:
                    continue
                key = re.sub(r"\[\d+\]$", "", parts[0].strip())
                val = ":".join(parts[1:]).strip()
                if not val or val == "--":
                    continue
                if key == "GENERAL.HWADDR":
                    info["hwaddr"] = val
                elif key == "IP4.ADDRESS" and not info["ip4"]:
                    info["ip4"] = val.split("/", 1)[0]
                elif key == "IP4.GATEWAY" and not info["gateway"]:
                    info["gateway"] = val
                elif key == "IP4.DNS":
                    info["dns"].append(val)
                elif key == "CAPABILITIES.SPEED":
                    info["link_speed"] = val

        if not info["ip4"]:
            rc_ip, out_ip, _ = _run_cmd(
                ["ip", "-4", "-o", "addr", "show", "dev", device], timeout=1.5
            )
            if rc_ip == 0 and out_ip:
                m = re.search(r"\binet\s+(\d+\.\d+\.\d+\.\d+)", out_ip)
                if m:
                    info["ip4"] = m.group(1)

        if not info["link_speed"]:
            speed_path = f"/sys/class/net/{device}/speed"
            if os.path.exists(speed_path):
                try:
                    with open(speed_path, "r", encoding="utf-8") as f:
                        spd = int(f.read().strip())
                    if spd > 0:
                        info["link_speed"] = f"{spd} Mb/s"
                except Exception:
                    pass
        return info

    def _read_saved_connections(
        self, active_uuids: set[str]
    ) -> tuple[dict[str, dict[str, Any]], list[dict[str, Any]], list[dict[str, Any]]]:
        saved_wifi: dict[str, dict[str, Any]] = {}
        saved_eth: list[dict[str, Any]] = []
        saved_vpns: list[dict[str, Any]] = []

        try:
            paths = self._dbus_call(
                NM_SETTINGS_PATH, NM_SETTINGS_IFACE, "ListConnections", timeout_ms=2000
            ).unpack()[0]
            for cpath in paths:
                try:
                    settings = self._dbus_call(
                        cpath, NM_CONN_IFACE, "GetSettings", timeout_ms=1500
                    ).unpack()[0]
                except Exception:
                    continue
                conn = settings.get("connection", {})
                cname = str(conn.get("id") or "")
                cuuid = str(conn.get("uuid") or "")
                ctype = str(conn.get("type") or "")
                autoc = bool(conn.get("autoconnect", True))
                iface_name = str(conn.get("interface-name") or "")
                entry: dict[str, Any] = {
                    "name": cname,
                    "uuid": cuuid,
                    "type": ctype,
                    "autoconnect": autoc,
                    "interface_name": iface_name,
                }
                if ctype == "802-11-wireless":
                    w_sec = settings.get("802-11-wireless", {})
                    ssid = _decode_ssid(w_sec.get("ssid")) or cname
                    entry["ssid"] = ssid
                    prev = saved_wifi.get(ssid)
                    if prev is None or (cuuid in active_uuids and prev["uuid"] not in active_uuids):
                        saved_wifi[ssid] = entry
                elif ctype == "802-3-ethernet":
                    saved_eth.append(entry)
                elif ctype in ("vpn", "wireguard", "tun"):
                    saved_vpns.append({**entry, "connected": cuuid in active_uuids})
            return saved_wifi, saved_eth, saved_vpns
        except Exception:
            pass

        # Fallback to nmcli if Settings D-Bus call failed
        rc_sav, out_sav, _ = _run_cmd(
            ["nmcli", "-t", "-f", "NAME,UUID,TYPE,AUTOCONNECT", "connection", "show"],
            timeout=2.5,
        )
        if rc_sav == 0 and out_sav:
            for line in out_sav.splitlines():
                p = split_nmcli_line(line)
                if len(p) < 4:
                    continue
                cname, cuuid, ctype, autoc = p[0], p[1], p[2], p[3].lower() == "yes"
                entry = {
                    "name": cname,
                    "uuid": cuuid,
                    "type": ctype,
                    "autoconnect": autoc,
                    "interface_name": "",
                }
                if ctype == "802-11-wireless":
                    entry["ssid"] = cname
                    if cname not in saved_wifi:
                        saved_wifi[cname] = entry
                elif ctype == "802-3-ethernet":
                    saved_eth.append(entry)
                elif ctype in ("vpn", "wireguard", "tun"):
                    saved_vpns.append({**entry, "connected": cuuid in active_uuids})
        return saved_wifi, saved_eth, saved_vpns

    def get_snapshot(self) -> dict[str, Any]:
        """Collect complete NetworkManager, Ethernet, Wi-Fi, and VPN state (D-Bus-first)."""
        primary_route_iface = self._get_default_route_iface()

        wifi_enabled = False
        active_conns: list[dict[str, str]] = []
        active_by_path: dict[str, dict[str, str]] = {}
        active_by_device: dict[str, dict[str, str]] = {}
        dbus_ok = False
        nm_props: dict[str, Any] = {}

        try:
            nm_props = self._dbus_get_all(NM_PATH, NM_IFACE, timeout_ms=2000)
            wifi_enabled = bool(nm_props.get("WirelessEnabled", False))
            for ac_path in nm_props.get("ActiveConnections") or []:
                try:
                    ac = self._dbus_get_all(ac_path, NM_ACTIVE_IFACE, timeout_ms=1200)
                except Exception:
                    continue
                if int(ac.get("State", 0)) != 2:
                    continue
                entry = {
                    "name": str(ac.get("Id") or ""),
                    "uuid": str(ac.get("Uuid") or ""),
                    "type": str(ac.get("Type") or ""),
                    "device": "",
                    "specific_object": str(ac.get("SpecificObject") or ""),
                    "devices": list(ac.get("Devices") or []),
                }
                active_conns.append(entry)
                active_by_path[ac_path] = entry
            dbus_ok = True
        except Exception:
            _, radio_out, _ = _run_cmd(["nmcli", "radio", "wifi"], timeout=2.0)
            wifi_enabled = radio_out.strip().lower() == "enabled"
            rc_act, out_act, _ = _run_cmd(
                ["nmcli", "-t", "-f", "NAME,UUID,TYPE,DEVICE", "connection", "show", "--active"],
                timeout=2.5,
            )
            if rc_act == 0 and out_act:
                for line in out_act.splitlines():
                    p = split_nmcli_line(line)
                    if len(p) >= 4:
                        c = {"name": p[0], "uuid": p[1], "type": p[2], "device": p[3]}
                        active_conns.append(c)
                        if c["device"]:
                            active_by_device[c["device"]] = c

        active_uuids = {c["uuid"] for c in active_conns if c.get("uuid")}
        saved_wifi, saved_eth, saved_vpns = self._read_saved_connections(active_uuids)

        ethernet_devices: list[dict[str, Any]] = []
        wifi_devices: list[dict[str, Any]] = []
        wireless_dev_paths: list[tuple[str, str, str]] = []  # (dev_path, iface, active_ap_path)

        if dbus_ok:
            try:
                dev_paths = nm_props.get("Devices") or self._dbus_call(
                    NM_PATH, NM_IFACE, "GetDevices", timeout_ms=2000
                ).unpack()[0]
                for dpath in dev_paths:
                    try:
                        dprops = self._dbus_get_all(dpath, NM_DEV_IFACE, timeout_ms=1500)
                    except Exception:
                        continue
                    dtype_num = int(dprops.get("DeviceType", 0))
                    if dtype_num == 1:
                        dtype = "ethernet"
                    elif dtype_num == 2:
                        dtype = "wifi"
                    else:
                        continue

                    dev = str(dprops.get("Interface") or "")
                    state_num = int(dprops.get("State", 0))
                    state = _NM_STATE_NAMES.get(state_num, "unknown")
                    connected = state_num == 100
                    ac_path = str(dprops.get("ActiveConnection") or "")
                    act = active_by_path.get(ac_path, {})
                    if act and dev:
                        act["device"] = dev
                        active_by_device[dev] = act

                    details: dict[str, Any] = {
                        "hwaddr": "",
                        "ip4": "",
                        "gateway": "",
                        "dns": [],
                        "link_speed": "",
                    }
                    if connected:
                        details.update(self._get_ip4_info_dbus(str(dprops.get("Ip4Config") or "")))

                    if dtype == "ethernet":
                        try:
                            wprops = self._dbus_get_all(dpath, NM_WIRED_IFACE, timeout_ms=1000)
                            details["hwaddr"] = str(wprops.get("HwAddress") or "")
                            spd = int(wprops.get("Speed", 0))
                            if spd > 0 and connected:
                                details["link_speed"] = f"{spd} Mb/s"
                        except Exception:
                            pass
                    else:
                        try:
                            wlprops = self._dbus_get_all(dpath, NM_WIRELESS_IFACE, timeout_ms=1000)
                            details["hwaddr"] = str(wlprops.get("HwAddress") or "")
                            active_ap = str(wlprops.get("ActiveAccessPoint") or "")
                            wireless_dev_paths.append((dpath, dev, active_ap))
                        except Exception:
                            wireless_dev_paths.append((dpath, dev, ""))

                    if not details["hwaddr"] and os.path.exists(f"/sys/class/net/{dev}/address"):
                        try:
                            with open(f"/sys/class/net/{dev}/address", "r", encoding="utf-8") as f:
                                details["hwaddr"] = f.read().strip().upper()
                        except Exception:
                            pass

                    eth_prof: Optional[dict[str, Any]] = None
                    if dtype == "ethernet":
                        act_uuid = act.get("uuid")
                        if act_uuid:
                            eth_prof = next((p for p in saved_eth if p["uuid"] == act_uuid), None)
                        if eth_prof is None:
                            eth_prof = next(
                                (p for p in saved_eth if p.get("interface_name") == dev), None
                            )
                        if eth_prof is None:
                            eth_prof = next(
                                (p for p in saved_eth if not p.get("interface_name")),
                                saved_eth[0] if len(saved_eth) == 1 else None,
                            )

                    conn_name = act.get("name") or (eth_prof["name"] if eth_prof else dev)
                    conn_uuid = act.get("uuid") or (eth_prof["uuid"] if eth_prof else "")
                    conn_autoc = eth_prof["autoconnect"] if eth_prof else True

                    dev_obj: dict[str, Any] = {
                        "device": dev,
                        "type": dtype,
                        "state": state,
                        "connected": connected,
                        "connection": conn_name,
                        "uuid": conn_uuid,
                        "autoconnect": conn_autoc,
                        **details,
                    }
                    if dtype == "ethernet":
                        ethernet_devices.append(dev_obj)
                    else:
                        wifi_devices.append(dev_obj)
            except Exception:
                dbus_ok = False
                ethernet_devices.clear()
                wifi_devices.clear()
                wireless_dev_paths.clear()

        if not dbus_ok:
            rc_dev, out_dev, _ = _run_cmd(
                ["nmcli", "-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device", "status"],
                timeout=2.5,
            )
            if rc_dev == 0 and out_dev:
                for line in out_dev.splitlines():
                    p = split_nmcli_line(line)
                    if len(p) < 4:
                        continue
                    dev, dtype, state, conn = p[0], p[1], p[2], p[3]
                    if dtype not in ("ethernet", "wifi"):
                        continue
                    connected = state == "connected"
                    act = active_by_device.get(dev, {})
                    details = (
                        self._get_device_details_nmcli(dev)
                        if connected
                        else {
                            "hwaddr": "",
                            "ip4": "",
                            "gateway": "",
                            "dns": [],
                            "link_speed": "",
                        }
                    )
                    if not details["hwaddr"] and os.path.exists(f"/sys/class/net/{dev}/address"):
                        try:
                            with open(f"/sys/class/net/{dev}/address", "r", encoding="utf-8") as f:
                                details["hwaddr"] = f.read().strip().upper()
                        except Exception:
                            pass

                    eth_prof = None
                    if dtype == "ethernet":
                        act_uuid = act.get("uuid")
                        if act_uuid:
                            eth_prof = next((e for e in saved_eth if e["uuid"] == act_uuid), None)
                        if eth_prof is None:
                            eth_prof = next(
                                (e for e in saved_eth if e.get("interface_name") == dev), None
                            )
                        if eth_prof is None and len(saved_eth) == 1:
                            eth_prof = saved_eth[0]

                    dev_obj = {
                        "device": dev,
                        "type": dtype,
                        "state": state,
                        "connected": connected,
                        "connection": conn or (eth_prof["name"] if eth_prof else dev),
                        "uuid": act.get("uuid") or (eth_prof["uuid"] if eth_prof else ""),
                        "autoconnect": eth_prof["autoconnect"] if eth_prof else True,
                        **details,
                    }
                    if dtype == "ethernet":
                        ethernet_devices.append(dev_obj)
                    else:
                        wifi_devices.append(dev_obj)

        active_wifi_dev = next((d for d in wifi_devices if d["connected"]), None)
        primary_wifi_dev = active_wifi_dev or (wifi_devices[0] if wifi_devices else None)

        # Wi-Fi networks (D-Bus AccessPoints primary, nmcli fallback)
        wifi_networks: list[dict[str, Any]] = []
        if wifi_enabled and wifi_devices:
            by_ssid: dict[str, dict[str, Any]] = {}
            got_ap_dbus = False
            if dbus_ok and wireless_dev_paths:
                try:
                    for _dpath, _iface, active_ap in wireless_dev_paths:
                        ap_paths = self._dbus_call(
                            _dpath, NM_WIRELESS_IFACE, "GetAllAccessPoints", timeout_ms=2000
                        ).unpack()[0]
                        for ap_path in ap_paths:
                            try:
                                ap = self._dbus_get_all(ap_path, NM_AP_IFACE, timeout_ms=800)
                            except Exception:
                                continue
                            ssid = _decode_ssid(ap.get("Ssid"))
                            if not ssid:
                                continue
                            sig = int(ap.get("Strength", 0))
                            freq_mhz = int(ap.get("Frequency", 0))
                            max_br = int(ap.get("MaxBitrate", 0))
                            sec_clean = _ap_security_label(
                                int(ap.get("Flags", 0)),
                                int(ap.get("WpaFlags", 0)),
                                int(ap.get("RsnFlags", 0)),
                            )
                            in_use = bool(active_ap and ap_path == active_ap)
                            rate_str = f"{round(max_br / 1000)} Mbit/s" if max_br > 0 else ""
                            cand = {
                                "ssid": ssid,
                                "bssid": str(ap.get("HwAddress") or ""),
                                "signal": sig,
                                "glyph": wifi_signal_glyph(sig),
                                "quality": signal_quality(sig),
                                "security": sec_clean or "Open",
                                "secured": bool(sec_clean),
                                "freq": f"{freq_mhz} MHz" if freq_mhz > 0 else "",
                                "band": parse_band(str(freq_mhz)),
                                "rate": rate_str,
                                "in_use": in_use,
                            }
                            prev = by_ssid.get(ssid)
                            if prev is None:
                                by_ssid[ssid] = cand
                            elif cand["in_use"] and not prev["in_use"]:
                                by_ssid[ssid] = cand
                            elif not prev["in_use"] and cand["signal"] > prev["signal"]:
                                by_ssid[ssid] = cand
                    got_ap_dbus = True
                except Exception:
                    by_ssid.clear()
                    got_ap_dbus = False

            if not got_ap_dbus:
                rc_w, out_w, _ = _run_cmd(
                    [
                        "nmcli",
                        "-t",
                        "-f",
                        "IN-USE,SSID,BSSID,SIGNAL,SECURITY,FREQ,RATE",
                        "device",
                        "wifi",
                        "list",
                        "--rescan",
                        "no",
                    ],
                    timeout=3.0,
                )
                if rc_w == 0 and out_w:
                    for line in out_w.splitlines():
                        p = split_nmcli_line(line)
                        if len(p) < 7:
                            continue
                        in_use_raw, ssid, bssid, sig_s, sec, freq, rate = p[:7]
                        ssid = ssid.strip()
                        if not ssid:
                            continue
                        in_use = in_use_raw.strip() == "*"
                        try:
                            sig = int(sig_s.strip())
                        except ValueError:
                            sig = 0
                        sec_clean = "" if sec.strip() in ("", "--") else sec.strip()
                        cand = {
                            "ssid": ssid,
                            "bssid": bssid.strip(),
                            "signal": sig,
                            "glyph": wifi_signal_glyph(sig),
                            "quality": signal_quality(sig),
                            "security": sec_clean or "Open",
                            "secured": bool(sec_clean),
                            "freq": freq.strip(),
                            "band": parse_band(freq),
                            "rate": rate.strip(),
                            "in_use": in_use,
                        }
                        prev = by_ssid.get(ssid)
                        if prev is None:
                            by_ssid[ssid] = cand
                        elif cand["in_use"] and not prev["in_use"]:
                            by_ssid[ssid] = cand
                        elif not prev["in_use"] and cand["signal"] > prev["signal"]:
                            by_ssid[ssid] = cand

            for ssid, net in by_ssid.items():
                sav = saved_wifi.get(ssid)
                net["saved"] = sav is not None
                net["saved_uuid"] = sav["uuid"] if sav else ""
                net["autoconnect"] = sav["autoconnect"] if sav else False
                if net["in_use"] and active_wifi_dev:
                    net["device"] = active_wifi_dev["device"]
                    net["ip4"] = active_wifi_dev["ip4"]
                    net["gateway"] = active_wifi_dev["gateway"]
                    net["dns"] = active_wifi_dev["dns"]
                    net["hwaddr"] = active_wifi_dev["hwaddr"]
                    net["uuid"] = active_wifi_dev["uuid"] or net["saved_uuid"]
                else:
                    net["device"] = primary_wifi_dev["device"] if primary_wifi_dev else ""
                    net["ip4"] = ""
                    net["gateway"] = ""
                    net["dns"] = []
                    net["hwaddr"] = primary_wifi_dev["hwaddr"] if primary_wifi_dev else ""
                    net["uuid"] = net["saved_uuid"]
                wifi_networks.append(net)

            wifi_networks.sort(
                key=lambda n: (
                    not n["in_use"],
                    not n["saved"],
                    -n["signal"],
                    n["ssid"].lower(),
                )
            )

        visible_ssids = {n["ssid"] for n in wifi_networks}
        saved_out_of_range = sorted(
            [v for ssid, v in saved_wifi.items() if ssid not in visible_ssids],
            key=lambda v: v["name"].lower(),
        )

        vpn_info = self._detect_vpn(active_conns, fetch_ip=True)
        summary = self._build_summary(
            wifi_enabled=wifi_enabled,
            ethernet_devices=ethernet_devices,
            wifi_devices=wifi_devices,
            wifi_networks=wifi_networks,
            vpn_info=vpn_info,
            primary_route_iface=primary_route_iface,
        )

        return {
            "wifi_enabled": wifi_enabled,
            "ethernet_devices": ethernet_devices,
            "wifi_devices": wifi_devices,
            "wifi_networks": wifi_networks,
            "saved_out_of_range": saved_out_of_range,
            "vpn": vpn_info,
            "nm_vpns": saved_vpns,
            "summary": summary,
        }

    # ── Network Actions ──────────────────────────────────────────────────────

    def rescan_wifi(self, wifi_dev: Optional[str] = None) -> tuple[bool, str]:
        args = ["nmcli", "device", "wifi", "rescan"]
        if wifi_dev:
            args.extend(["ifname", wifi_dev])
        rc, _, err = _run_cmd(args, timeout=8.0)
        if rc == 0 or "immediately following" in err.lower():
            return (True, "Wi-Fi scan completed")
        return (False, err or "Failed to scan Wi-Fi")

    def set_wifi_radio(self, on: bool) -> tuple[bool, str]:
        if on:
            _run_cmd(["rfkill", "unblock", "wifi"], timeout=2.0)
        rc, _, err = _run_cmd(["nmcli", "radio", "wifi", "on" if on else "off"], timeout=5.0)
        if rc == 0:
            return (True, "Wi-Fi enabled" if on else "Wi-Fi disabled")
        return (False, err or "Failed to toggle Wi-Fi radio")

    def toggle_wifi_radio(self) -> tuple[bool, str]:
        try:
            nm_props = self._dbus_get_all(NM_PATH, NM_IFACE, timeout_ms=1500)
            return self.set_wifi_radio(not bool(nm_props.get("WirelessEnabled", False)))
        except Exception:
            _, out, _ = _run_cmd(["nmcli", "radio", "wifi"], timeout=2.0)
            return self.set_wifi_radio(out.strip().lower() != "enabled")

    def _friendly_nm_error(self, err: str) -> str:
        low = (err or "").lower()
        if any(
            k in low
            for k in (
                "secrets were required",
                "no suitable secrets",
                "bad password",
                "802-11-wireless-security",
                "no secrets",
                "supplicant",
            )
        ):
            return "Incorrect password or authentication failed"
        if "no network with ssid" in low or "cannot find" in low or "ssid-not-found" in low:
            return "Network not found in range"
        if "timeout" in low or "timed out" in low:
            return "Connection timed out"
        return (err or "Connection failed").splitlines()[-1]

    def _find_wifi_dev_and_ap_dbus(
        self, ssid: str, wifi_dev: Optional[str]
    ) -> tuple[Optional[str], str]:
        """Locate Wi-Fi device D-Bus path and matching AP path for AddAndActivateConnection."""
        dev_paths = self._dbus_call(NM_PATH, NM_IFACE, "GetDevices", timeout_ms=2000).unpack()[0]
        chosen_dev: Optional[str] = None
        for dpath in dev_paths:
            try:
                dprops = self._dbus_get_all(dpath, NM_DEV_IFACE, timeout_ms=1000)
            except Exception:
                continue
            if int(dprops.get("DeviceType", 0)) != 2:
                continue
            iface = str(dprops.get("Interface") or "")
            if wifi_dev and iface == wifi_dev:
                chosen_dev = dpath
                break
            if chosen_dev is None:
                chosen_dev = dpath

        if not chosen_dev:
            return (None, "/")

        ap_path = "/"
        best_sig = -1
        try:
            aps = self._dbus_call(
                chosen_dev, NM_WIRELESS_IFACE, "GetAllAccessPoints", timeout_ms=1500
            ).unpack()[0]
            for cand in aps:
                try:
                    ap = self._dbus_get_all(cand, NM_AP_IFACE, timeout_ms=600)
                except Exception:
                    continue
                if _decode_ssid(ap.get("Ssid")) == ssid:
                    sig = int(ap.get("Strength", 0))
                    if sig > best_sig:
                        best_sig = sig
                        ap_path = cand
        except Exception:
            pass
        return (chosen_dev, ap_path)

    def _update_saved_wifi_psk_dbus(
        self, saved_uuid: str, password: str
    ) -> tuple[bool, Optional[str], Optional[GLib.Variant]]:
        """Update PSK on an existing NM profile in-place without deleting it or leaking CLI argv."""
        try:
            conn_path = self._dbus_call(
                NM_SETTINGS_PATH,
                NM_SETTINGS_IFACE,
                "GetConnectionByUuid",
                GLib.Variant("(s)", (saved_uuid,)),
                timeout_ms=2000,
            ).unpack()[0]
            raw_res = self._dbus_call(
                conn_path, NM_CONN_IFACE, "GetSettings", timeout_ms=2000
            )
            orig_inner = raw_res.get_child_value(0)  # a{sa{sv}}
            builder = GLib.VariantBuilder.new(GLib.VariantType.new("a{sa{sv}}"))
            saw_sec = False
            for i in range(orig_inner.n_children()):
                entry = orig_inner.get_child_value(i)
                sec_name = entry.get_child_value(0).get_string()
                sec_val = entry.get_child_value(1)
                if sec_name == "802-11-wireless-security":
                    if not password:
                        continue
                    saw_sec = True
                    sd = GLib.VariantDict.new(sec_val)
                    if not sd.contains("key-mgmt"):
                        sd.insert_value("key-mgmt", GLib.Variant("s", "wpa-psk"))
                    sd.insert_value("psk", GLib.Variant("s", password))
                    sd.remove("psk-flags")
                    sec_val = sd.end()
                builder.add_value(
                    GLib.Variant.new_dict_entry(GLib.Variant.new_string(sec_name), sec_val)
                )
            if password and not saw_sec:
                sd = GLib.VariantDict.new(None)
                sd.insert_value("key-mgmt", GLib.Variant("s", "wpa-psk"))
                sd.insert_value("psk", GLib.Variant("s", password))
                builder.add_value(
                    GLib.Variant.new_dict_entry(
                        GLib.Variant.new_string("802-11-wireless-security"), sd.end()
                    )
                )
            new_settings = builder.end()
            self._dbus_call(
                conn_path,
                NM_CONN_IFACE,
                "Update",
                GLib.Variant.new_tuple(new_settings),
                timeout_ms=3000,
            )
            return (True, conn_path, orig_inner)
        except Exception:
            return (False, None, None)

    def _connect_new_wifi_dbus(
        self,
        ssid: str,
        password: Optional[str],
        hidden: bool,
        wifi_dev: Optional[str],
    ) -> dict[str, Any]:
        """Create and activate a new Wi-Fi profile over NM D-Bus (never exposes PSK in argv)."""
        dev_path, ap_path = self._find_wifi_dev_and_ap_dbus(ssid, wifi_dev)
        if not dev_path:
            return {"ok": False, "message": "No Wi-Fi device available", "needs_password": False}

        key_mgmt = "wpa-psk"
        if password and ap_path != "/":
            try:
                ap = self._dbus_get_all(ap_path, NM_AP_IFACE, timeout_ms=800)
                rsn = int(ap.get("RsnFlags", 0))
                wpa = int(ap.get("WpaFlags", 0))
                if (rsn & 0x400) and not (rsn & 0x100) and not wpa:
                    key_mgmt = "sae"
            except Exception:
                pass

        builder = GLib.VariantBuilder.new(GLib.VariantType.new("a{sa{sv}}"))

        conn_dict = GLib.VariantDict.new(None)
        conn_dict.insert_value("id", GLib.Variant("s", ssid))
        conn_dict.insert_value("type", GLib.Variant("s", "802-11-wireless"))
        if wifi_dev:
            conn_dict.insert_value("interface-name", GLib.Variant("s", wifi_dev))
        builder.add_value(
            GLib.Variant.new_dict_entry(GLib.Variant.new_string("connection"), conn_dict.end())
        )

        wifi_dict = GLib.VariantDict.new(None)
        wifi_dict.insert_value(
            "ssid", GLib.Variant.new_from_bytes(GLib.VariantType.new("ay"), GLib.Bytes.new(ssid.encode("utf-8")), True)
        )
        wifi_dict.insert_value("mode", GLib.Variant("s", "infrastructure"))
        if hidden:
            wifi_dict.insert_value("hidden", GLib.Variant("b", True))
        builder.add_value(
            GLib.Variant.new_dict_entry(
                GLib.Variant.new_string("802-11-wireless"), wifi_dict.end()
            )
        )

        if password:
            sec_dict = GLib.VariantDict.new(None)
            sec_dict.insert_value("key-mgmt", GLib.Variant("s", key_mgmt))
            sec_dict.insert_value("psk", GLib.Variant("s", password))
            builder.add_value(
                GLib.Variant.new_dict_entry(
                    GLib.Variant.new_string("802-11-wireless-security"), sec_dict.end()
                )
            )

        settings_var = builder.end()
        try:
            res = self._dbus_call(
                NM_PATH,
                NM_IFACE,
                "AddAndActivateConnection",
                GLib.Variant.new_tuple(
                    settings_var,
                    GLib.Variant.new_object_path(dev_path),
                    GLib.Variant.new_object_path(ap_path),
                ),
                timeout_ms=8000,
            )
            conn_path, active_path = res.unpack()
        except Exception as exc:
            msg = str(exc)
            low = msg.lower()
            needs_pw = any(k in low for k in ("secrets", "psk", "password", "802-11-wireless-security"))
            return {
                "ok": False,
                "message": self._friendly_nm_error(msg),
                "needs_password": needs_pw,
            }

        deadline = time.monotonic() + 20.0
        last_reason = 0
        while time.monotonic() < deadline:
            try:
                ac = self._dbus_get_all(active_path, NM_ACTIVE_IFACE, timeout_ms=1000)
                st = int(ac.get("State", 0))
                if st == 2:
                    return {"ok": True, "message": f"Connected to {ssid}", "needs_password": False}
                if st in (3, 4):
                    break
            except Exception:
                break
            try:
                dprops = self._dbus_get_all(dev_path, NM_DEV_IFACE, timeout_ms=800)
                sr = dprops.get("StateReason")
                if isinstance(sr, (list, tuple)) and len(sr) >= 2:
                    last_reason = int(sr[1])
            except Exception:
                pass
            time.sleep(0.25)

        try:
            dprops = self._dbus_get_all(dev_path, NM_DEV_IFACE, timeout_ms=800)
            sr = dprops.get("StateReason")
            if isinstance(sr, (list, tuple)) and len(sr) >= 2:
                last_reason = int(sr[1])
        except Exception:
            pass

        # Clean up newly created profile on failed initial activation
        try:
            self._dbus_call(conn_path, NM_CONN_IFACE, "Delete", timeout_ms=2000)
        except Exception:
            pass

        # NM_DEVICE_STATE_REASON_NO_SECRETS=7, SUPPLICANT_DISCONNECT=8,
        # SUPPLICANT_CONFIG_FAILED=9, SUPPLICANT_FAILED=10, SUPPLICANT_TIMEOUT=11
        auth_reasons = {7, 8, 9, 10, 11}
        ssid_not_found_reasons = {5, 53}
        if last_reason in auth_reasons:
            return {
                "ok": False,
                "message": "Incorrect password or authentication failed",
                "needs_password": True,
            }
        if last_reason in ssid_not_found_reasons:
            return {
                "ok": False,
                "message": "Network not found in range",
                "needs_password": False,
            }
        return {
            "ok": False,
            "message": "Connection failed or timed out",
            "needs_password": bool(password),
        }

    def connect_wifi(
        self,
        ssid: str,
        password: Optional[str] = None,
        hidden: bool = False,
        saved_uuid: Optional[str] = None,
        wifi_dev: Optional[str] = None,
    ) -> dict[str, Any]:
        ssid = (ssid or "").strip()
        if not ssid:
            return {"ok": False, "message": "Network SSID cannot be empty", "needs_password": False}

        # Saved network quick connect when no explicit password given
        if saved_uuid and password is None and not hidden:
            rc, _, err = _run_cmd(
                ["nmcli", "--wait", "18", "connection", "up", "uuid", saved_uuid], timeout=20.0
            )
            if rc == 0:
                return {"ok": True, "message": f"Connected to {ssid}", "needs_password": False}
            low = err.lower()
            if any(k in low for k in ("secrets were required", "no suitable secrets", "psk", "password")):
                return {"ok": False, "message": "Password required", "needs_password": True}
            return {"ok": False, "message": self._friendly_nm_error(err), "needs_password": False}

        # Update an existing saved profile in-place via D-Bus (never destroy profile before verifying)
        if saved_uuid and password is not None:
            updated, conn_path, orig_inner = self._update_saved_wifi_psk_dbus(saved_uuid, password)
            if updated:
                rc, _, err = _run_cmd(
                    ["nmcli", "--wait", "20", "connection", "up", "uuid", saved_uuid], timeout=22.0
                )
                if rc == 0:
                    return {"ok": True, "message": f"Connected to {ssid}", "needs_password": False}
                # Restore original profile settings if activation failed
                if conn_path and orig_inner is not None:
                    try:
                        self._dbus_call(
                            conn_path,
                            NM_CONN_IFACE,
                            "Update",
                            GLib.Variant.new_tuple(orig_inner),
                            timeout_ms=2000,
                        )
                    except Exception:
                        pass
                low = err.lower()
                needs_pw = any(
                    k in low
                    for k in ("secrets were required", "no suitable secrets", "psk", "password")
                )
                return {
                    "ok": False,
                    "message": self._friendly_nm_error(err),
                    "needs_password": needs_pw,
                }

        # New connection over D-Bus (keeps password out of /proc/*/cmdline)
        return self._connect_new_wifi_dbus(ssid, password, hidden, wifi_dev)

    def disconnect_connection(
        self, uuid: Optional[str] = None, device: Optional[str] = None
    ) -> tuple[bool, str]:
        if uuid:
            rc, _, err = _run_cmd(["nmcli", "connection", "down", "uuid", uuid], timeout=8.0)
            if rc == 0:
                return (True, "Disconnected")
        if device:
            rc, _, err = _run_cmd(["nmcli", "device", "disconnect", device], timeout=8.0)
            if rc == 0:
                return (True, f"Disconnected {device}")
            return (False, err or f"Failed to disconnect {device}")
        return (False, "No connection or device specified")

    def connect_ethernet(self, device: str, conn_uuid: Optional[str] = None) -> tuple[bool, str]:
        if conn_uuid:
            rc, _, err = _run_cmd(
                ["nmcli", "--wait", "12", "connection", "up", "uuid", conn_uuid], timeout=14.0
            )
            if rc == 0:
                return (True, f"Connected {device}")
        rc, _, err = _run_cmd(["nmcli", "--wait", "12", "device", "connect", device], timeout=14.0)
        if rc == 0:
            return (True, f"Connected {device}")
        return (False, err or f"Failed to connect {device}")

    def reconnect_connection(self, uuid: str, device: Optional[str] = None) -> tuple[bool, str]:
        if uuid:
            _run_cmd(["nmcli", "connection", "down", "uuid", uuid], timeout=6.0)
            time.sleep(0.4)
            rc, _, err = _run_cmd(
                ["nmcli", "--wait", "18", "connection", "up", "uuid", uuid], timeout=20.0
            )
            if rc == 0:
                return (True, "Reconnected")
            return (False, self._friendly_nm_error(err))
        if device:
            _run_cmd(["nmcli", "device", "disconnect", device], timeout=6.0)
            time.sleep(0.4)
            return self.connect_ethernet(device)
        return (False, "No connection specified")

    def forget_connection(self, uuid: str) -> tuple[bool, str]:
        if not uuid:
            return (False, "No saved profile UUID")
        rc, _, err = _run_cmd(["nmcli", "connection", "delete", "uuid", uuid], timeout=6.0)
        if rc == 0:
            return (True, "Forgot saved network")
        return (False, err or "Failed to forget network")

    def set_autoconnect(self, uuid: str, enabled: bool) -> tuple[bool, str]:
        if not uuid:
            return (False, "No saved profile UUID")
        rc, _, err = _run_cmd(
            [
                "nmcli",
                "connection",
                "modify",
                "uuid",
                uuid,
                "connection.autoconnect",
                "yes" if enabled else "no",
            ],
            timeout=5.0,
        )
        if rc == 0:
            return (True, "Auto-connect updated")
        return (False, err or "Failed to update auto-connect")

    def get_wifi_password(self, uuid: str) -> Optional[str]:
        if not uuid:
            return None
        try:
            conn_path = self._dbus_call(
                NM_SETTINGS_PATH,
                NM_SETTINGS_IFACE,
                "GetConnectionByUuid",
                GLib.Variant("(s)", (uuid,)),
                timeout_ms=1500,
            ).unpack()[0]
            secrets = self._dbus_call(
                conn_path,
                NM_CONN_IFACE,
                "GetSecrets",
                GLib.Variant("(s)", ("802-11-wireless-security",)),
                timeout_ms=2000,
            ).unpack()[0]
            psk = secrets.get("802-11-wireless-security", {}).get("psk")
            if psk:
                return str(psk)
        except Exception:
            pass
        rc, out, _ = _run_cmd(
            ["nmcli", "-s", "-g", "802-11-wireless-security.psk", "connection", "show", "uuid", uuid],
            timeout=3.0,
        )
        if rc == 0 and out:
            return out
        return None

    def toggle_vpn(
        self,
        nm_vpn_uuid: Optional[str] = None,
        active: bool = False,
        is_proton: Optional[bool] = None,
    ) -> tuple[bool, str]:
        if nm_vpn_uuid and not is_proton:
            cmd = [
                "nmcli",
                "--wait",
                "20",
                "connection",
                "down" if active else "up",
                "uuid",
                nm_vpn_uuid,
            ]
            rc, _, err = _run_cmd(cmd, timeout=22.0)
            if rc == 0:
                return (True, "VPN disconnected" if active else "VPN connected")
            return (False, err or "VPN operation failed")
        if os.path.exists(VPN_SCRIPT):
            rc, _, err = _run_cmd([VPN_SCRIPT, "toggle"], timeout=35.0)
            if rc == 0:
                return (True, "VPN toggled")
            return (False, err or "VPN toggle failed")
        if nm_vpn_uuid:
            cmd = [
                "nmcli",
                "--wait",
                "20",
                "connection",
                "down" if active else "up",
                "uuid",
                nm_vpn_uuid,
            ]
            rc, _, err = _run_cmd(cmd, timeout=22.0)
            if rc == 0:
                return (True, "VPN disconnected" if active else "VPN connected")
            return (False, err or "VPN operation failed")
        return (False, "VPN control script not found")


def run_watch(mode: str) -> int:
    """Zero-CPU NetworkManager D-Bus watcher for Ironbar `watch:` scripts."""
    backend = NetworkManagerBackend()

    def _emit() -> str:
        bar = backend.get_bar_summary()
        return bar["summary"]["bar_icon"] if mode == "icon" else bar["summary"]["bar_tooltip"]

    return widget_common.run_dbus_watch(
        bus=backend.bus,
        service_name=NM_SERVICE,
        subscriptions=NM_WATCH_SUBSCRIPTIONS,
        emit_fn=_emit,
        debounce_ms=150,
        script_name=os.path.basename(__file__),
        mode=mode,
    )


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Ironbar NetworkManager Backend")
    sub = parser.add_subparsers(dest="cmd", required=True)

    sub.add_parser("icon")
    sub.add_parser("tooltip")
    sub.add_parser("status-json")

    p_watch = sub.add_parser("watch")
    p_watch.add_argument("mode", choices=["icon", "tooltip"])

    sub.add_parser("toggle-wifi")
    sub.add_parser("rescan")

    p_conn = sub.add_parser("connect-wifi")
    p_conn.add_argument("ssid")
    p_conn.add_argument("--password", default=None)
    p_conn.add_argument("--hidden", action="store_true")

    p_disc = sub.add_parser("disconnect")
    p_disc.add_argument("device")

    p_forget = sub.add_parser("forget")
    p_forget.add_argument("uuid")

    args = parser.parse_args(argv)
    if args.cmd == "watch":
        return run_watch(args.mode)

    backend = NetworkManagerBackend()
    if args.cmd == "status-json":
        import json

        print(json.dumps(backend.get_snapshot(), indent=2))
        return 0
    if args.cmd == "icon":
        print(backend.get_bar_summary()["summary"]["bar_icon"])
        return 0
    if args.cmd == "tooltip":
        print(backend.get_bar_summary()["summary"]["bar_tooltip"])
        return 0
    if args.cmd == "toggle-wifi":
        ok, msg = backend.toggle_wifi_radio()
        print(msg)
        return 0 if ok else 1
    if args.cmd == "rescan":
        ok, msg = backend.rescan_wifi()
        print(msg)
        return 0 if ok else 1
    if args.cmd == "connect-wifi":
        res = backend.connect_wifi(args.ssid, password=args.password, hidden=args.hidden)
        print(res["message"])
        return 0 if res["ok"] else 1
    if args.cmd == "disconnect":
        ok, msg = backend.disconnect_connection(device=args.device)
        print(msg)
        return 0 if ok else 1
    if args.cmd == "forget":
        ok, msg = backend.forget_connection(args.uuid)
        print(msg)
        return 0 if ok else 1
    return 1


if __name__ == "__main__":
    sys.exit(main())
