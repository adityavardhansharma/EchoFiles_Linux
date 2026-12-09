#!/usr/bin/env python3
"""Time one operation done by Nautilus' own code, the way it runs for a user.

Run inside a private session bus with a scratch HOME and XDG dirs (bench/run_ops.py does):
    dbus-run-session -- python3 bench/nautilus_op.py OP ARGS…

- File operations go through org.gnome.Nautilus.FileOperations2 (the D-Bus API its windows,
  the desktop and other apps use). A fresh `nautilus --gapplication-service` per
  measurement. The calls return at once and the work runs in the background; it has
  finished when Nautilus registers the undo step (UndoStatus → 1), and an undo has finished
  when UndoStatus → 2 (redo available).
- Dialogs Nautilus raises (Merge/Replace conflicts, "Permanently delete?" on undoing a
  copy) are answered through the accessibility API (AT-SPI) on a private a11y bus, as a
  user would: tick "Apply this action to all", press Merge/Replace/Delete. `dialogs` and
  `dialog_ns` (first sight → press, summed) are reported.
- Search goes through Nautilus' GNOME Shell search provider (org.gnome.Shell.SearchProvider2,
  the same search engine as its window), which searches HOME.
- Indexing: Nautilus has no index of its own; GNOME's is localsearch (Tracker), timed from
  start until its miner reports Idle.

Times are nanoseconds (perf_counter_ns). `durable_ns` adds a syncfs of the affected
filesystem: Nautilus doesn't sync, EchoFiles does before it reports done.
"""
import ctypes, json, os, subprocess, sys, time

# A private accessibility bus and registry (the session's own need systemd).
a11y = subprocess.Popen(["dbus-daemon", "--config-file=/usr/share/defaults/at-spi2/accessibility.conf", "--nofork", "--print-address=1"], stdout=subprocess.PIPE, text=True)
os.environ["AT_SPI_BUS_ADDRESS"] = a11y.stdout.readline().strip()
registry = subprocess.Popen(["/usr/lib/at-spi2-registryd"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib

libc = ctypes.CDLL("libc.so.6", use_errno=True)
OP, ARGS = sys.argv[1], sys.argv[2:]
TIMEOUT_S = float(os.environ.get("EFBENCH_TIMEOUT", "3600"))
FOREVER = 0x7FFFFFFF  # D-Bus call timeout (ms)
children = [registry, a11y]


def syncfs(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        libc.syncfs(fd)
    finally:
        os.close(fd)


def entries(d):
    return sorted(os.path.join(d, n) for n in os.listdir(d))


def uris(paths):
    return [Gio.File.new_for_path(p).get_uri() for p in paths]


bus = Gio.bus_get_sync(Gio.BusType.SESSION)


def wait_name(name, limit=30):
    deadline = time.time() + limit
    while time.time() < deadline:
        if bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", GLib.Variant("(s)", (name,)), None, 0, -1, None).unpack()[0]:
            return
        time.sleep(0.02)
    raise TimeoutError(f"{name} did not appear")


def start_nautilus():
    p = subprocess.Popen(["nautilus", "--gapplication-service"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    children.insert(0, p)
    wait_name("org.gnome.Nautilus")
    return Gio.DBusProxy.new_sync(bus, 0, None, "org.gnome.Nautilus", "/org/gnome/Nautilus/FileOperations2", "org.gnome.Nautilus.FileOperations2")


# ------------------------------------------------------------------------- dialogs

dialog_stats = {"dialogs": 0, "dialog_ns": 0}
first_seen = {}   # dialog (AT-SPI object path) → when it was first seen
ticked = {}       # dialog → when "Apply to all" was requested
pressed = set()


def walk(o, depth=0):
    if o is None or depth > 30:
        return
    yield o
    for i in range(o.get_child_count()):
        yield from walk(o.get_child_at_index(i), depth + 1)


def tick_apply_to_all(title):
    """GTK 4 check boxes have no AT-SPI action: send the mnemonic (Alt+A) to that dialog
    through Hyprland, which delivers it to the window without focusing it."""
    clients = json.loads(subprocess.run(["hyprctl", "clients", "-j"], capture_output=True, text=True).stdout or "[]")
    for c in clients:
        if c["class"] == "org.gnome.Nautilus" and c["title"] == title:
            subprocess.run(["hyprctl", "dispatch", f'hl.dsp.send_shortcut({{ mods = "ALT", key = "a", window = "address:{c['address']}" }})'], capture_output=True)


def answer_dialogs():
    """Press through any dialog Nautilus shows, as a user would. Runs every 2 ms."""
    try:
        desk = Atspi.get_desktop(0)
        for a in range(desk.get_child_count()):
            app = desk.get_child_at_index(a)
            for w in range(app.get_child_count() if app else 0):
                win = app.get_child_at_index(w)
                key = getattr(win, "path", None) if win else None
                if key is None or key in pressed:
                    continue
                now = time.perf_counter_ns()
                first = first_seen.setdefault(key, now)
                buttons, unchecked = {}, False
                for node in walk(win):
                    role, name = node.get_role_name(), node.get_name() or ""
                    if role == "check box" and "Apply this action to all" in name:
                        unchecked = not node.get_state_set().contains(Atspi.StateType.CHECKED)
                    elif role == "button":
                        buttons[name] = node
                if unchecked:
                    if key not in ticked:
                        ticked[key] = now
                        tick_apply_to_all(win.get_name())
                    if now - ticked[key] < 1_000_000_000:
                        continue  # wait for the tick to land
                for want in ("Replace", "Merge", "Delete"):
                    if want in buttons:
                        buttons[want].get_action_iface().do_action(0)
                        pressed.add(key)
                        dialog_stats["dialogs"] += 1
                        dialog_stats["dialog_ns"] += time.perf_counter_ns() - first
                        break
    except GLib.Error:
        pass  # a dialog closed while being read
    return True


# ------------------------------------------------------------------- file operations

loop = GLib.MainLoop()
state = {"want": None, "at": None}


def run(proxy, method, sig, args, want):
    """Call and wait until UndoStatus becomes `want`. Returns ns from call to completion."""
    def on_props(_p, changed, _inv):
        if changed.unpack().get("UndoStatus") == want and state["at"] is None:
            state["at"] = time.perf_counter_ns()
            loop.quit()
    state["at"] = None
    handler = proxy.connect("g-properties-changed", on_props)
    tid = GLib.timeout_add(int(TIMEOUT_S * 1000), loop.quit)
    poll = GLib.timeout_add(2, answer_dialogs)
    t = time.perf_counter_ns()
    proxy.call_sync(method, GLib.Variant(sig, args), 0, FOREVER, None)
    loop.run()
    for s in (tid, poll):
        GLib.source_remove(s)
    proxy.disconnect(handler)
    if state["at"] is None:
        raise TimeoutError(f"{method} did not finish within {TIMEOUT_S}s")
    return state["at"] - t


def durable(out, path):
    t = time.perf_counter_ns()
    syncfs(path)
    out["durable_ns"] = out["ns"] + time.perf_counter_ns() - t


def copy_args(sources, dest):
    return (uris(sources), Gio.File.new_for_path(dest).get_uri(), {})


# --------------------------------------------------------------------- localsearch

def index_tree(tree):
    """Point localsearch at `tree` only and run it until Idle. Returns ns."""
    for key, value in (("index-recursive-directories", f"['{tree}']"), ("index-single-directories", "@as []"), ("index-on-battery", "true"), ("index-on-battery-first-time", "true"), ("index-removable-devices", "false"), ("throttle", "0"), ("initial-sleep", "0")):
        subprocess.run(["gsettings", "set", "org.freedesktop.Tracker3.Miner.Files", key, value], check=True)
    t = time.perf_counter_ns()
    p = subprocess.Popen(["/usr/lib/localsearch-3"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    children.insert(0, p)
    wait_name("org.freedesktop.Tracker3.Miner.Files")
    miner = Gio.DBusProxy.new_sync(bus, 0, None, "org.freedesktop.Tracker3.Miner.Files", "/org/freedesktop/Tracker3/Miner/Files", "org.freedesktop.Tracker3.Miner")
    deadline = time.time() + TIMEOUT_S
    busy_seen = False
    while time.time() < deadline:
        status = miner.call_sync("GetStatus", None, 0, FOREVER, None).unpack()[0]
        progress = miner.call_sync("GetProgress", None, 0, FOREVER, None).unpack()[0]
        if status != "Idle":
            busy_seen = True
        elif busy_seen or progress >= 1.0:
            # Idle after crawling: confirm it stays idle (extraction may follow).
            time.sleep(0.25)
            if miner.call_sync("GetStatus", None, 0, FOREVER, None).unpack()[0] == "Idle":
                return time.perf_counter_ns() - t - 250_000_000
        time.sleep(0.01)
    raise TimeoutError("localsearch did not finish")


def indexed_count():
    out = subprocess.run(["tinysparql", "query", "--dbus-service", "org.freedesktop.LocalSearch3", "SELECT (COUNT(?f) AS ?n) { ?f a nfo:FileDataObject }"], capture_output=True, text=True).stdout
    import re
    numbers = re.findall(r"\d+", out)
    return int(numbers[-1]) if numbers else None


# ------------------------------------------------------------------------------ main

out = {}
try:
    if OP in ("copy", "move", "copy1", "move1"):
        src, dest = ARGS
        proxy = start_nautilus()
        sources = entries(src) if OP in ("copy", "move") else [src]
        out["ns"] = run(proxy, "CopyURIs" if OP.startswith("copy") else "MoveURIs", "(assa{sv})", copy_args(sources, dest), 1)
        durable(out, dest)
    elif OP == "merge":
        # Copy folder SRC into DEST, which already has a folder of that name holding the
        # same N file names: Merge, Replace all.
        src, dest = ARGS
        proxy = start_nautilus()
        out["ns"] = run(proxy, "CopyURIs", "(assa{sv})", copy_args([src], dest), 1)
        durable(out, dest)
    elif OP == "undo_merge":
        src, dest = ARGS
        proxy = start_nautilus()
        run(proxy, "CopyURIs", "(assa{sv})", copy_args([src], dest), 1)
        os.sync()
        dialog_stats.update(dialogs=0, dialog_ns=0)
        out["ns"] = run(proxy, "Undo", "(a{sv})", ({},), 2)
        durable(out, dest)
    elif OP in ("undo_copy", "undo_move"):
        src, dest = ARGS
        proxy = start_nautilus()
        run(proxy, "CopyURIs" if OP == "undo_copy" else "MoveURIs", "(assa{sv})", copy_args(entries(src), dest), 1)
        os.sync()
        dialog_stats.update(dialogs=0, dialog_ns=0)
        out["ns"] = run(proxy, "Undo", "(a{sv})", ({},), 2)
        durable(out, src)
    elif OP in ("trash", "trash_samename"):
        (src,) = ARGS
        proxy = start_nautilus()
        sources = entries(src) if OP == "trash" else [os.path.join(d, "README.md") for d in entries(src)]
        out["ns"] = run(proxy, "TrashURIs", "(asa{sv})", (uris(sources), {}), 1)
        durable(out, src)
    elif OP == "restore":
        (src,) = ARGS
        proxy = start_nautilus()
        run(proxy, "TrashURIs", "(asa{sv})", (uris(entries(src)), {}), 1)
        os.sync()
        out["ns"] = run(proxy, "Undo", "(a{sv})", ({},), 2)
        durable(out, src)
    elif OP == "duplicate":
        (d,) = ARGS
        proxy = start_nautilus()
        before = set(os.listdir(d))
        out["ns"] = run(proxy, "CopyURIs", "(assa{sv})", copy_args([os.path.join(d, "photo.jpg")], d), 1)
        durable(out, d)
        out["made"] = next(iter(set(os.listdir(d)) - before), None)
    elif OP == "index":
        (tree,) = ARGS
        out["ns"] = index_tree(tree)
        out["entries"] = indexed_count()
    elif OP == "search":
        # QUERY through the shell search provider, REPS times after one warm-up, once
        # localsearch has indexed TREE (untimed): the provider answers only from GNOME's
        # index (it returns nothing for folders outside it).
        # The provider searches HOME, so the driver sets HOME to the folder holding TREE.
        query, reps, tree = ARGS[0], int(ARGS[1]), ARGS[2]
        index_tree(tree)
        start_nautilus()
        provider = Gio.DBusProxy.new_sync(bus, 0, None, "org.gnome.Nautilus", "/org/gnome/Nautilus/SearchProvider", "org.gnome.Shell.SearchProvider2")
        def once():
            t = time.perf_counter_ns()
            ids = provider.call_sync("GetInitialResultSet", GLib.Variant("(as)", ([query],)), 0, FOREVER, None).unpack()[0]
            return time.perf_counter_ns() - t, len(ids)
        _, shown = once()
        times = [once()[0] for _ in range(reps)]
        out.update(ns=sorted(times)[len(times) // 2], shown=shown, times_ns=times)
    else:
        raise SystemExit(f"unknown op {OP}")
    if dialog_stats["dialogs"]:
        out.update(dialog_stats)
except TimeoutError as e:
    out = {"timeout": True, "error": str(e)}
finally:
    for c in children:
        c.terminate()
    for c in children:
        try:
            c.wait(5)
        except subprocess.TimeoutExpired:
            c.kill()
print("\n" + json.dumps(out))
