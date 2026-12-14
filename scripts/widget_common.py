"""Shared runtime, D-Bus, signal, and GTK4 layer-shell helpers for Opalbar scripts."""

from __future__ import annotations

import ctypes
import fcntl
import os
import signal
import sys
import time
from typing import Any, Callable, Optional


def runtime_dir() -> str:
    """Return the per-user runtime directory without falling back to /tmp."""
    return os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}"


def vpn_lock_path() -> str:
    """Return the path to the VPN toggle flock file."""
    return os.path.join(runtime_dir(), "ironbar-vpn.lock")


def read_vpn_busy_status() -> str:
    """Return active VPN operation text only if vpn_control.sh holds the flock."""
    lock_path = vpn_lock_path()
    if not os.path.exists(lock_path):
        return ""
    try:
        with open(lock_path, "r", encoding="utf-8") as f:
            try:
                fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return f.read().strip() or "Working..."
            fcntl.flock(f.fileno(), fcntl.LOCK_UN)
    except OSError:
        pass
    return ""


def set_pdeathsig() -> None:
    """Ensure child watch processes exit immediately when parent Ironbar exits/reloads."""
    try:
        orig_ppid = os.getppid()
        libc = ctypes.CDLL("libc.so.6")
        libc.prctl(1, signal.SIGTERM)
        if os.getppid() != orig_ppid:
            os._exit(0)
    except Exception:
        pass


def reap_stale_watchers(script_name: str, mode: str) -> None:
    """Terminate older watch processes for the same mode spawned by an earlier bar reload."""
    my_pid = os.getpid()
    my_ppid = os.getppid()
    now = time.time()
    try:
        entries = os.listdir("/proc")
    except OSError:
        return
    for entry in entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid == my_pid:
            continue
        try:
            proc_dir = f"/proc/{pid}"
            if now - os.stat(proc_dir).st_mtime < 1.5:
                continue
            with open(f"{proc_dir}/stat", "r", encoding="utf-8", errors="ignore") as f:
                stat_txt = f.read()
            rparen = stat_txt.rfind(")")
            if rparen < 0 or rparen + 2 >= len(stat_txt):
                continue
            fields = stat_txt[rparen + 2 :].split()
            if len(fields) < 2:
                continue
            ppid = int(fields[1])
            if ppid != my_ppid:
                continue
            with open(f"{proc_dir}/cmdline", "rb") as f:
                parts = [
                    p.decode("utf-8", errors="ignore") for p in f.read().split(b"\x00") if p
                ]
            if any(p.endswith(script_name) for p in parts) and "watch" in parts and mode in parts:
                os.kill(pid, signal.SIGTERM)
        except Exception:
            continue


def load_layer_shell_cdll() -> None:
    """Preload libgtk4-layer-shell before importing gi/Gtk."""
    for name in ("libgtk4-layer-shell.so", "libgtk4-layer-shell.so.0"):
        try:
            ctypes.CDLL(name)
            return
        except OSError:
            continue


def add_unix_signal_handlers(callback: Callable[[], bool]) -> list[int]:
    """Attach SIGTERM and SIGINT handlers using GLibUnix (or GLib fallback)."""
    import gi

    gi.require_version("GLib", "2.0")
    from gi.repository import GLib

    glib_unix = None
    try:
        gi.require_version("GLibUnix", "2.0")
        from gi.repository import GLibUnix as _GLibUnix

        glib_unix = _GLibUnix
    except (ValueError, ImportError):
        glib_unix = None

    ids: list[int] = []
    for sig in (signal.SIGTERM, signal.SIGINT):
        if glib_unix is not None:
            ids.append(glib_unix.signal_add(GLib.PRIORITY_DEFAULT, sig, callback))
        else:
            ids.append(GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, sig, callback))
    return ids


def cancel_source(source_id: Optional[int]) -> None:
    """Safely remove a GLib main-loop source ID if still active."""
    if source_id is None:
        return
    import gi

    gi.require_version("GLib", "2.0")
    from gi.repository import GLib

    try:
        GLib.source_remove(source_id)
    except Exception:
        pass


def spawn_detached(cmd: list[str]) -> None:
    """Spawn a detached subprocess reaped automatically by GLib (no zombies)."""
    import gi

    gi.require_version("GLib", "2.0")
    from gi.repository import GLib

    ok, _pid, *_fds = GLib.spawn_async_with_pipes(
        None,
        cmd,
        None,
        GLib.SpawnFlags.SEARCH_PATH
        | GLib.SpawnFlags.STDIN_FROM_DEV_NULL
        | GLib.SpawnFlags.STDOUT_TO_DEV_NULL
        | GLib.SpawnFlags.STDERR_TO_DEV_NULL,
        None,
        None,
    )
    if not ok:
        raise RuntimeError(f"Failed to spawn detached command: {cmd!r}")


def is_dbus_name_owned(name: str, system: bool = False) -> bool:
    """Check whether a D-Bus well-known name is currently owned."""
    try:
        import gi

        gi.require_version("Gio", "2.0")
        gi.require_version("GLib", "2.0")
        from gi.repository import Gio, GLib

        bus_type = Gio.BusType.SYSTEM if system else Gio.BusType.SESSION
        bus = Gio.bus_get_sync(bus_type, None)
        res = bus.call_sync(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            GLib.Variant("(s)", (name,)),
            GLib.VariantType("(b)"),
            Gio.DBusCallFlags.NONE,
            500,
            None,
        )
        return bool(res.unpack()[0])
    except Exception:
        return False


def run_dbus_watch(
    bus: Any,
    service_name: str,
    subscriptions: list[tuple[Optional[str], Optional[str], Optional[str]]],
    emit_fn: Callable[[], str],
    debounce_ms: int,
    script_name: str,
    mode: str,
) -> int:
    """Run a debounced, zero-polling D-Bus watcher for Ironbar `watch:` scripts."""
    import gi

    gi.require_version("Gio", "2.0")
    gi.require_version("GLib", "2.0")
    from gi.repository import Gio, GLib

    set_pdeathsig()
    reap_stale_watchers(script_name, mode)
    signal.signal(signal.SIGPIPE, signal.SIG_DFL)

    loop = GLib.MainLoop()
    last_output: Optional[str] = None
    pending_timer: dict[str, Optional[int]] = {"id": None}

    def emit_now() -> bool:
        nonlocal last_output
        pending_timer["id"] = None
        try:
            text = emit_fn()
        except Exception:
            return GLib.SOURCE_REMOVE
        if text != last_output:
            last_output = text
            try:
                sys.stdout.write(text + "\n")
                sys.stdout.flush()
            except BrokenPipeError:
                loop.quit()
        return GLib.SOURCE_REMOVE

    def schedule_emit(*_args: Any) -> None:
        if pending_timer["id"] is not None:
            return
        pending_timer["id"] = GLib.timeout_add(debounce_ms, emit_now)

    emit_now()

    sub_ids: list[int] = []
    for iface, member, obj_path in subscriptions:
        sub_ids.append(
            bus.signal_subscribe(
                service_name,
                iface,
                member,
                obj_path,
                None,
                Gio.DBusSignalFlags.NONE,
                schedule_emit,
            )
        )
    sub_ids.append(
        bus.signal_subscribe(
            "org.freedesktop.DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            "/org/freedesktop/DBus",
            service_name,
            Gio.DBusSignalFlags.NONE,
            schedule_emit,
        )
    )

    pipe_watch_id: Optional[int] = None

    def _on_pipe_closed(_fd: int, _cond: GLib.IOCondition) -> bool:
        loop.quit()
        return GLib.SOURCE_REMOVE

    try:
        pipe_watch_id = GLib.io_add_watch(
            sys.stdout.fileno(),
            GLib.PRIORITY_DEFAULT,
            GLib.IOCondition.ERR | GLib.IOCondition.HUP | GLib.IOCondition.NVAL,
            _on_pipe_closed,
        )
    except Exception:
        pipe_watch_id = None

    def _on_sig() -> bool:
        loop.quit()
        return GLib.SOURCE_REMOVE

    unix_sig_ids = add_unix_signal_handlers(_on_sig)

    try:
        loop.run()
    except (KeyboardInterrupt, BrokenPipeError):
        pass
    finally:
        cancel_source(pending_timer["id"])
        pending_timer["id"] = None
        cancel_source(pipe_watch_id)
        for uid in unix_sig_ids:
            cancel_source(uid)
        for sid in sub_ids:
            try:
                bus.signal_unsubscribe(sid)
            except Exception:
                pass
    return 0
