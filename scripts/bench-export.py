#!/usr/bin/env python3
"""Measures how long Cuecast takes to export a finished recording.

  scripts/bench-export.py [--seconds 60] [--runs 3] [--json results.json]

Makes synthetic Cuecast projects (1080p and 4K at 60 fps, with microphone and
system audio tracks), exports each one through the app's own export code and
prints a Markdown table. Uses a temporary folder: your recordings and settings
are never touched. Needs ffmpeg and the Rust toolchain. Close heavy apps and
plug in the power first, and don't record meanwhile.
"""
import argparse, json, os, re, shutil, statistics, subprocess, sys, tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "src-tauri"
# name, width, height, ffmpeg encoder, bit rate
SOURCES = [
    ("1080p60 H.264", 1920, 1080, ["h264_videotoolbox"], "16M"),
    ("4K60 HEVC", 3840, 2160, ["hevc_videotoolbox", "-tag:v", "hvc1"], "40M"),
]
# label, preset, hevc, new microphone volume ("" = unchanged), longest allowed height
CASES = [
    ("Original", "original", 0, "", None),
    ("Original, new volumes", "original", 0, "1.5", None),
    ("High, H.264", "high", 0, "", 1080),
    ("High, HEVC", "high", 1, "", 1080),
    ("High, H.264, new volumes", "high", 0, "1.5", 1080),
    ("Medium, H.264", "medium", 0, "", 720),
    ("Low, H.264", "low", 0, "", 540),
]


def out(*cmd):
    return subprocess.run([str(c) for c in cmd], check=True, capture_output=True, text=True).stdout.strip()


def make_project(work, name, w, h, encoder, rate, seconds):
    d = work / f"Bench {name}.cuecast"
    d.mkdir()
    ff = ["ffmpeg", "-v", "error", "-y"]
    tone = lambda hz: ["-f", "lavfi", "-i", f"sine=f={hz}:r=48000:d={seconds}"]
    aac = ["-ac", "2", "-c:a", "aac", "-b:a", "192k"]
    out(*ff, *tone(220), *aac, d / "microphone.m4a")
    out(*ff, *tone(440), *aac, d / "system-audio.m4a")
    out(*ff, "-f", "lavfi", "-i", f"testsrc2=s={w}x{h}:r=60:d={seconds}", *tone(220), *tone(440),
        "-filter_complex", "[1:a][2:a]amix=inputs=2:normalize=0[a]", "-map", "0:v", "-map", "[a]",
        "-c:v", *encoder, "-b:v", rate, "-pix_fmt", "yuv420p", *aac, "-movflags", "+faststart", d / "recording.mp4")
    (d / "project.json").write_text(json.dumps({
        "version": 1, "title": d.stem, "state": "ready", "video": "recording.mp4",
        "microphone": "microphone.m4a", "system_audio": "system-audio.m4a",
        "mic_volume": 1.0, "system_volume": 1.0, "volumes_adjustable": True,
        "duration": seconds, "width": w, "height": h}))
    return d / "recording.mp4"


def check(path, seconds, height, hevc):
    """A fast export only counts if the video is complete."""
    streams = json.loads(out("ffprobe", "-v", "error", "-count_packets", "-show_streams", "-of", "json", path))["streams"]
    v = next(s for s in streams if s["codec_type"] == "video")
    frames = int(v["nb_read_packets"])
    if abs(frames - seconds * 60) > 2:
        sys.exit(f"{path.name}: {frames} frames, expected {seconds * 60}")
    if not any(s["codec_type"] == "audio" for s in streams):
        sys.exit(f"{path.name}: no sound")
    if height and (v["height"] != height or v["codec_name"] != ("hevc" if hevc else "h264")):
        sys.exit(f"{path.name}: {v['codec_name']} {v['height']}p isn't what was asked for")


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--seconds", type=int, default=60, help="length of the test recordings")
    a.add_argument("--runs", type=int, default=3, help="exports per case; the median is reported")
    a.add_argument("--json", help="also save the results here")
    o = a.parse_args()
    if o.seconds < 1 or o.runs < 1:
        a.error("--seconds and --runs must be at least 1")
    if not (shutil.which("ffmpeg") and shutil.which("ffprobe")):
        sys.exit("Install ffmpeg first: brew install ffmpeg")

    print("Building (release optimization, test hooks on)…", file=sys.stderr)
    target = SRC / "target" / "bench"
    subprocess.run(["cargo", "build", "--release", "--quiet", "--target-dir", target], cwd=SRC, check=True,
                   env={**os.environ, "CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS": "true"})

    work = Path(tempfile.mkdtemp(prefix="cuecast-bench-"))
    try:
        print("Making test recordings…", file=sys.stderr)
        videos = [make_project(work, *s, o.seconds) for s in SOURCES]
        # Whole rounds, so a slow moment doesn't hit every run of one case.
        jobs = [(si, ci, work / "out" / f"{si}-{ci}-{r}.mp4")
                for r in range(o.runs) for si in range(len(SOURCES)) for ci in range(len(CASES))]
        spec = "\n".join(f"{videos[s]}|{CASES[c][1]}|{CASES[c][2]}|{CASES[c][3]}||{dest}" for s, c, dest in jobs)
        print(f"Exporting {len(jobs)} times…", file=sys.stderr)
        p = subprocess.run([target / "release" / "cuecast"], text=True, capture_output=True,
                           env={**os.environ, "CUECAST_SELFTEST_DIR": str(work), "CUECAST_DEBUG_EXPORT_RUN": spec,
                                "CUECAST_SELFTEST_NOPROMPTER": "1"})
        times = [float(x) for x in re.findall(r"\[exporttest\] seconds: ([\d.]+)", p.stderr)]
        if len(times) != len(jobs):
            sys.exit("Some exports failed:\n" + "\n".join(l for l in p.stderr.splitlines() if "[exporttest]" in l))
        got = {}
        for (s, c, dest), t in zip(jobs, times):
            if not dest.is_file():
                sys.exit(f"{CASES[c][0]} failed:\n{p.stderr[-2000:]}")
            check(dest, o.seconds, CASES[c][4], CASES[c][2])
            got.setdefault((s, c), []).append(t)
    finally:
        shutil.rmtree(work, ignore_errors=True)

    mac = f"{out('sysctl', '-n', 'machdep.cpu.brand_string')}, {int(out('sysctl', '-n', 'hw.memsize')) >> 30} GB, macOS {out('sw_vers', '-productVersion')}"
    print(f"{mac} · {o.seconds} s recordings · median of {o.runs}\n")
    print("| Export | " + " | ".join(f"{s[0]}" for s in SOURCES) + " |\n|---|" + "---|" * len(SOURCES))
    rows = []
    for c, case in enumerate(CASES):
        cells = []
        for s, src in enumerate(SOURCES):
            m = statistics.median(got[s, c])
            cells.append(f"{m:.2f} s ({o.seconds / m:.0f}×)" if m >= 0.05 else "instant")
            rows.append({"source": src[0], "export": case[0], "seconds": got[s, c], "median": m, "speed": o.seconds / m})
        print(f"| {case[0]} | " + " | ".join(cells) + " |")
    if o.json:
        Path(o.json).write_text(json.dumps({"machine": mac, "recording_seconds": o.seconds, "results": rows}, indent=2) + "\n")


if __name__ == "__main__":
    main()
