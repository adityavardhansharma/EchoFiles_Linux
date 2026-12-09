"""Shared harness: launch EchoFiles or Strata the same way on this Hyprland session and
measure them from outside (window map, screenshots, /proc).

Both apps:
- get a fresh scratch HOME/XDG tree under $VS_BASE/run (nothing touches real settings),
- open as a 1520x820 floating, opaque window with no open animation (Hyprland exec rules),
- are measured over their whole process tree (helpers, thumbnailers, sandboxes included).

Keystrokes go through wtype only after Hyprland confirms the app's window is focused.
"""
import hashlib, json, os, shlex, signal, subprocess, time

HOME = os.path.expanduser("~")
BASE = os.environ.get("VS_BASE", "/media/data106/Projects/strata-bench")
FIX = f"{BASE}/fixtures"
RUN = f"{BASE}/run"
REAL_RUNTIME = os.environ["XDG_RUNTIME_DIR"]
WAYLAND = os.path.join(REAL_RUNTIME, os.environ.get("WAYLAND_DISPLAY", "wayland-1"))
TICK_MS = 1000 / os.sysconf("SC_CLK_TCK")
W, H = 1520, 820

APPS = {
    "EchoFiles": {
        "bin": f"{HOME}/.local/bin/echofiles",
        "cls": "echofiles-bench",
        "env": {"ECHOFILES_APP_ID": "echofiles-bench", "ECHOFILES_TIMING": "1"},
    },
    "Strata": {
        "bin": f"{BASE}/strata-1.1.0-x86_64-unknown-linux-gnu/strata",
        "cls": "io.github.lgse.Strata",
        "env": {"RUST_LOG": "strata=debug"},
    },
}


def sh(*cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


# ---------- scratch environments ----------

def scratch(app, tag, view=None):
    """A fresh HOME for one run. `view`: None (app default), "grid" or "list"."""
    root = f"{RUN}/{app}-{tag}"
    sh("rm", "-rf", "--one-file-system", root)
    home = f"{root}/home"
    for d in (".config", ".cache", ".local/share", ".local/state", "Downloads"):
        os.makedirs(f"{home}/{d}", exist_ok=True)
    run = f"{root}/run"
    os.makedirs(run, mode=0o700)
    # Same GTK settings for both (EchoFiles ignores them): no caret blink in screenshots.
    os.makedirs(f"{home}/.config/gtk-4.0")
    open(f"{home}/.config/gtk-4.0/settings.ini", "w").write("[Settings]\ngtk-cursor-blink=false\n")
    if app == "EchoFiles":
        os.makedirs(f"{home}/.config/echofiles")
        s = '[search]\nindex_drives = false\nroots = ["~"]\n'
        if view:
            s += f'[appearance]\nview = "{view.capitalize()}"\n'
        open(f"{home}/.config/echofiles/settings.toml", "w").write(s)
    else:
        os.makedirs(f"{home}/.config/strata")
        if view:
            mode = {"grid": "icons", "list": "list"}[view]
            open(f"{home}/.config/strata/settings.toml", "w").write(f'browser_mode = "{mode}"\n')
    env = {
        "HOME": home, "XDG_CONFIG_HOME": f"{home}/.config", "XDG_CACHE_HOME": f"{home}/.cache",
        "XDG_DATA_HOME": f"{home}/.local/share", "XDG_STATE_HOME": f"{home}/.local/state",
        "XDG_RUNTIME_DIR": run, "WAYLAND_DISPLAY": WAYLAND,
    }
    env.update(APPS[app]["env"])
    return {"root": root, "home": home, "env": env, "log": f"{root}/log"}


# ---------- Hyprland ----------

def clients():
    try:
        return json.loads(sh("hyprctl", "clients", "-j").stdout)
    except json.JSONDecodeError:
        return []


def active_pid():
    try:
        return json.loads(sh("hyprctl", "activewindow", "-j").stdout).get("pid")
    except json.JSONDecodeError:
        return None


def dispatch(lua):
    r = sh("hyprctl", "dispatch", lua)
    if r.stdout.strip() != "ok":
        raise RuntimeError(f"hyprctl dispatch failed: {lua!r}: {r.stdout} {r.stderr}")


class Window:
    def __init__(self, app, pid, address, at, size, t_launch, t_window):
        self.app, self.pid, self.address = app, pid, address
        self.geom = f"{at[0]},{at[1]} {size[0]}x{size[1]}"
        self.t_launch, self.t_window = t_launch, t_window

    def since(self):
        return (time.perf_counter() - self.t_launch) * 1000


def launch(app, sc, args, timeout=60):
    """Start `app` with `args`, return its Window once Hyprland maps it."""
    cls = APPS[app]["cls"]
    known = {c["address"] for c in clients()}
    envs = " ".join(f"{k}={shlex.quote(v)}" for k, v in sc["env"].items())
    cmd = f"exec env {envs} {shlex.quote(APPS[app]['bin'])} {' '.join(shlex.quote(a) for a in args)} > {shlex.quote(sc['log'])} 2>&1"
    rules = f'{{ float = true, size = "{W} {H}", center = true, no_anim = true, opaque = true, no_blur = true }}'
    dispatch("hl.dsp.cursor.move({ x = 1595, y = 895 })")  # park the pointer off the window
    t0 = time.perf_counter()
    dispatch(f"hl.dsp.exec_cmd([[{cmd}]], {rules})")
    while time.perf_counter() - t0 < timeout:
        for c in clients():
            if c["address"] not in known and c["class"] == cls and c["size"][0] > 0 and c["mapped"]:
                t_win = time.perf_counter()
                time.sleep(0.03)  # let the floating geometry settle
                c = next((d for d in clients() if d["address"] == c["address"]), c)
                return Window(app, c["pid"], c["address"], c["at"], c["size"], t0, (t_win - t0) * 1000)
        time.sleep(0.004)
    raise TimeoutError(f"{app}: no window within {timeout}s")


def focus(win):
    dispatch(f'hl.dsp.focus({{ window = "pid:{win.pid}" }})')
    time.sleep(0.1)


class NotFocused(RuntimeError):
    pass


def keys(win, *args):
    """wtype into the app — only if its window is the focused one."""
    if active_pid() != win.pid:
        focus(win)
        if active_pid() != win.pid:
            raise NotFocused(f"{win.app} window is not focused; refusing to type")
    subprocess.run(["wtype", *args], check=True)


_ydotoold = None
YDO_SOCK = f"{RUN}/ydotool.sock"


def hover(win, rx, ry):
    """Put the pointer at (rx, ry) logical px inside the window (start a private ydotoold on
    its own socket for press(), stopped at exit)."""
    global _ydotoold
    if _ydotoold is None:
        import atexit
        os.makedirs(RUN, exist_ok=True)
        _ydotoold = subprocess.Popen(["ydotoold", f"--socket-path={YDO_SOCK}", "--socket-perm=0600"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        atexit.register(_ydotoold.terminate)
        time.sleep(0.5)
    if active_pid() != win.pid:
        focus(win)
        if active_pid() != win.pid:
            raise NotFocused(f"{win.app} window is not focused; refusing to click")
    x, y = map(int, win.geom.split()[0].split(","))
    dispatch(f"hl.dsp.cursor.move({{ x = {x + rx}, y = {y + ry} }})")
    time.sleep(0.15)


def press(win):
    """Left-click where hover() put the pointer — only if the window is focused."""
    if active_pid() != win.pid:
        raise NotFocused(f"{win.app} window is not focused; refusing to click")
    subprocess.run(["ydotool", "click", "0xC0"], env=dict(os.environ, YDOTOOL_SOCKET=YDO_SOCK), check=True, capture_output=True)


def close(win):
    pids = tree_pids(win.pid)
    for p in pids:
        try:
            os.kill(p, signal.SIGTERM)
        except ProcessLookupError:
            pass
    end = time.time() + 5
    while time.time() < end and any(os.path.exists(f"/proc/{p}") and not zombie(p) for p in pids):
        time.sleep(0.05)
    for p in pids:
        try:
            os.kill(p, signal.SIGKILL)
        except ProcessLookupError:
            pass
    # Wait for Hyprland to drop the window, so the next launch starts clean.
    end = time.time() + 5
    while time.time() < end and any(c["address"] == win.address for c in clients()):
        time.sleep(0.05)
    time.sleep(0.5)


def zombie(p):
    try:
        return open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()[0] == "Z"
    except OSError:
        return True


# ---------- /proc meters ----------

def tree_pids(pid):
    pids, frontier = [pid], [pid]
    while frontier:
        p = frontier.pop()
        try:
            for t in os.listdir(f"/proc/{p}/task"):
                for c in open(f"/proc/{p}/task/{t}/children").read().split():
                    pids.append(int(c)); frontier.append(int(c))
        except OSError:
            pass
    return pids


def _stat(path):
    f = open(path).read().rsplit(")", 1)[1].split()
    return f


class Meter:
    """CPU (ms) of a process tree, counting exited children that were reaped (cutime) and
    helpers seen while alive; RSS/PSS peaks; context switches (wake-ups) of all threads."""

    def __init__(self, pid):
        self.pid = pid
        self.seen = {}      # pid -> last own cpu ms (utime+stime+cutime+cstime)
        self.ctx = {}
        self.peak_rss = self.peak_pss = 0

    def sample(self, memory=False):
        rss = pss = 0
        for p in tree_pids(self.pid):
            try:
                f = _stat(f"/proc/{p}/stat")
                own = (int(f[11]) + int(f[12]) + int(f[13]) + int(f[14])) * TICK_MS
                self.seen[p] = max(self.seen.get(p, 0), own)
                sw = 0
                for t in os.listdir(f"/proc/{p}/task"):
                    for line in open(f"/proc/{p}/task/{t}/status"):
                        if line.startswith(("voluntary_ctxt", "nonvoluntary_ctxt")):
                            sw += int(line.split()[1])
                self.ctx[p] = max(self.ctx.get(p, 0), sw)
                if memory:
                    for line in open(f"/proc/{p}/status"):
                        if line.startswith("VmRSS:"):
                            rss += int(line.split()[1])
                    for line in open(f"/proc/{p}/smaps_rollup"):
                        if line.startswith("Pss:"):
                            pss += int(line.split()[1])
            except (OSError, ValueError, IndexError):
                pass
        if memory:
            self.peak_rss = max(self.peak_rss, rss)
            self.peak_pss = max(self.peak_pss, pss)
        return rss, pss

    def cpu_ms(self):
        # A reaped child's time is in its parent's cutime and also in `seen` for the child:
        # count the main process (whose cutime covers reaped helpers) plus helpers still alive.
        alive = set(tree_pids(self.pid))
        total = self.seen.get(self.pid, 0)
        for p, v in self.seen.items():
            if p != self.pid and p in alive:
                total += v
        return total

    def wakeups(self):
        return sum(self.ctx.values())


def main_thread_ms(pid):
    f = _stat(f"/proc/{pid}/task/{pid}/stat")
    return (int(f[11]) + int(f[12])) * TICK_MS


def process_ms(pid):
    f = _stat(f"/proc/{pid}/stat")
    return (int(f[11]) + int(f[12])) * TICK_MS


def main_thread_wakeups(pid):
    n = 0
    for line in open(f"/proc/{pid}/task/{pid}/status"):
        if line.startswith(("voluntary_ctxt", "nonvoluntary_ctxt")):
            n += int(line.split()[1])
    return n


def all_wakeups(pid):
    """Context switches per thread of the tree: {(pid, tid): n}. Diff two with wake_delta."""
    out = {}
    for p in tree_pids(pid):
        try:
            for t in os.listdir(f"/proc/{p}/task"):
                n = 0
                for line in open(f"/proc/{p}/task/{t}/status"):
                    if line.startswith(("voluntary_ctxt", "nonvoluntary_ctxt")):
                        n += int(line.split()[1])
                out[(p, t)] = n
        except OSError:
            pass
    return out


def wake_delta(a, b):
    """Switches between snapshots a and b; threads born in between count from zero
    (threads that exited in between are lost, so this is a lower bound)."""
    return sum(n - a.get(k, 0) for k, n in b.items() if n >= a.get(k, 0))


# ---------- waits ----------

def shot(win, crop=None):
    geom = win.geom
    if crop:
        x, y = map(int, geom.split()[0].split(","))
        cx, cy, cw, ch = crop
        geom = f"{x + cx},{y + cy} {cw}x{ch}"
    r = subprocess.run(["grim", "-g", geom, "-t", "ppm", "-"], capture_output=True)
    return hashlib.blake2b(r.stdout, digest_size=16).digest()


def save_shot(win, path):
    subprocess.run(["grim", "-g", win.geom, path], capture_output=True)


def wait_stable(win, meter=None, timeout=120, crop=None, start=None):
    """ms (since launch, or since `start`) when the window's pixels stopped changing:
    the first of three identical consecutive captures."""
    t_ref = start if start is not None else win.t_launch
    last, same, first_same = None, 0, None
    end = time.perf_counter() + timeout
    while time.perf_counter() < end:
        t = (time.perf_counter() - t_ref) * 1000
        h = shot(win, crop)
        if meter:
            meter.sample(memory=True)
        if h == last:
            same += 1
            if same >= 2:
                return first_same
        else:
            last, same, first_same = h, 0, t
    return None


def wait_settled(win, meter, quiet_ms=30, window_s=1.0, timeout=180, start=None):
    """ms (since launch, or `start`) when the tree's CPU went quiet: less than `quiet_ms`
    of CPU over the following `window_s` seconds (Strata's own scripts use 30 ms / 1 s)."""
    t_ref = start if start is not None else win.t_launch
    hist = []  # (t, cpu)
    end = time.perf_counter() + timeout
    while time.perf_counter() < end:
        meter.sample(memory=True)
        now = time.perf_counter()
        hist.append((now, meter.cpu_ms()))
        # oldest sample at least window_s before now
        old = [h for h in hist if now - h[0] >= window_s]
        if old:
            t_a, c_a = old[-1]
            if hist[-1][1] - c_a < quiet_ms:
                return (t_a - t_ref) * 1000
        time.sleep(0.05)
    return None


def count(path):
    try:
        with os.scandir(path) as it:
            return sum(1 for _ in it)
    except FileNotFoundError:
        return 0


def strip_ansi(s):
    import re
    return re.sub(r"\x1b\[[0-9;]*m", "", s)


def read_log(sc):
    try:
        return strip_ansi(open(sc["log"], errors="replace").read())
    except OSError:
        return ""
