#!/usr/bin/env python3
"""Build every fixture both apps are measured on, under $VS_BASE/fixtures.

- 1000/, 10000/, 100000/: Strata's own `scripts/generate-fixture.sh` (folder-open baseline).
- scroll/{mixed,images,folders}: Strata's own `benchmark-scroll.py` fixtures (its code, imported).
- media/*: folders like the ones on Strata's website thumbnail chart, made with ffmpeg and
  ImageMagick (no camera RAW: there is no way to make a real one here).
"""
import importlib.util, os, subprocess, sys, types
from pathlib import Path

sys.path.insert(0, os.path.dirname(__file__))
from harness import BASE, FIX

STRATA_SRC = f"{BASE}/src"


def run(*cmd, **kw):
    subprocess.run(cmd, check=True, **kw)


def baseline():
    if not os.path.isdir(f"{FIX}/100000"):
        run("bash", f"{STRATA_SRC}/scripts/generate-fixture.sh", FIX)


def scroll():
    # Import their script for ensure_fixtures without its X11 test-driver dependencies.
    for name in ("headless", "headless.display", "headless.environment", "headless.process", "headless.xtest"):
        m = types.ModuleType(name)
        for attr in ("HeadlessDisplay", "TestEnvironment", "process_environment", "ManagedProcess", "terminate", "XTestConnection"):
            setattr(m, attr, None)
        sys.modules[name] = m
    spec = importlib.util.spec_from_file_location("strata_scroll", f"{STRATA_SRC}/scripts/benchmark-scroll.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules["strata_scroll"] = mod
    spec.loader.exec_module(mod)
    mod.ensure_fixtures(Path(f"{FIX}/scroll"))


def ff(*args):
    run("ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *args)


def media():
    m = f"{FIX}/media"
    marker = f"{m}/.complete-v1"
    if os.path.exists(marker):
        return
    run("rm", "-rf", m)
    src = "testsrc2=size=1920x1080:rate=25"
    # 2,000 JPEGs (every frame differs, so no two thumbnails are alike).
    d = f"{m}/jpeg-2000"; os.makedirs(d)
    ff("-f", "lavfi", "-i", src, "-frames:v", "2000", "-q:v", "3", f"{d}/photo-%04d.jpg")
    # 100 JPEG + 100 PNG, larger camera-like frames.
    d = f"{m}/jpg-png"; os.makedirs(d)
    ff("-f", "lavfi", "-i", "mandelbrot=size=3000x2000:rate=25", "-frames:v", "100", "-q:v", "3", f"{d}/shot-%03d.jpg")
    ff("-f", "lavfi", "-i", "cellauto=size=3000x2000:rate=25,format=rgb24", "-frames:v", "100", f"{d}/scan-%03d.png")
    # 100 WebP + 100 TIFF.
    d = f"{m}/webp-tiff"; os.makedirs(d)
    ff("-f", "lavfi", "-i", src, "-frames:v", "100", "-c:v", "libwebp", "-quality", "80", f"{d}/web-%03d.webp")
    ff("-f", "lavfi", "-i", "testsrc=size=3000x2000:rate=25", "-frames:v", "100", f"{d}/print-%03d.tiff")
    # 4 MP4 + 4 WebM, 20 s 1080p with sound.
    d = f"{m}/mp4-webm"; os.makedirs(d)
    for i in range(4):
        ff("-f", "lavfi", "-i", f"testsrc2=size=1920x1080:rate=30:duration=20", "-f", "lavfi", "-i", f"sine=frequency={300 + 100 * i}:duration=20",
           "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", f"{d}/clip-{i}.mp4")
        ff("-f", "lavfi", "-i", f"testsrc=size=1920x1080:rate=30:duration=20", "-f", "lavfi", "-i", f"sine=frequency={350 + 100 * i}:duration=20",
           "-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8", "-b:v", "2M", "-c:a", "libopus", "-shortest", f"{d}/clip-{i}.webm")
    # 40 PDFs of 5 pages each.
    d = f"{m}/pdf"; os.makedirs(d)
    pages = f"{m}/.pages"; os.makedirs(pages)
    ff("-f", "lavfi", "-i", "testsrc2=size=1240x1754:rate=25", "-frames:v", "200", "-q:v", "4", f"{pages}/p-%03d.jpg")
    for i in range(40):
        run("magick", *[f"{pages}/p-{i * 5 + k + 1:03d}.jpg" for k in range(5)], f"{d}/document-{i:02d}.pdf")
    run("rm", "-rf", pages)
    # The website's mixed folder, minus RAW: 4 videos + 100 JPEGs.
    d = f"{m}/videos-jpegs"; os.makedirs(d)
    for i in range(4):
        os.link(f"{m}/mp4-webm/clip-{i}.mp4", f"{d}/clip-{i}.mp4")
    for i in range(100):
        ff("-f", "lavfi", "-i", f"mandelbrot=size=1920x1080:start_scale={0.5 + i * 0.05}", "-frames:v", "1", "-q:v", "3", f"{d}/photo-{i:03d}.jpg")
    open(marker, "w").close()


if __name__ == "__main__":
    baseline()
    scroll()
    media()
    print("fixtures ready under", FIX)
