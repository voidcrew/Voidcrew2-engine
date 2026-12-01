"""Read the wire scene's cell IDs after a same-step grow and turf replacement.

Compile journal_resize.dme first. Run this script with --runtime to compare builds.
The small loopback server shuts itself down after the second flush.
"""
import argparse
import os
from pathlib import Path
import re
import sys

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools" / "scripts"))
import winproc


def check(log):
    writes = {0: [], 2: []}
    for match in re.finditer(r"\[map\] turf=\d+ appid=(\d+) cell=(\d+) previous=(\d+)", log):
        appid, cell, previous = map(int, match.groups())
        if cell in writes:
            writes[cell].append((previous, appid))
    assert len(writes[0]) == 2, f"control needs both paints: {writes}"
    expected, repaint = writes[0][0][1], writes[0][1][1]
    assert expected != 0 and expected != repaint, f"control looks must be distinct: {writes}"
    assert writes[0][1][0] == expected, f"control cell lost its first paint: {writes}"
    assert writes[2] and writes[2][-1] == (expected, repaint), (
        f"new level cell 2 should retain appearance {expected} before repaint; "
        f"observed (previous, new) by cell: {writes}"
    )
    # The grow journals the new turf before the replacement changes it again.
    # Keep those two events across the resize barrier; the third is our repaint.
    target = re.search(r"\[map\] turf=(\d+) appid=\d+ cell=2 previous=\d+", log)[1]
    events = re.findall(r"^\[journal\] (.+)$", log, re.MULTILINE)
    visual = f"Visual({target})"
    assert events.index("WorldResized") < events.index(visual), events
    assert events.count(visual) == 3, f"new turf lost its resize boundary: {events}"
    print(f"PASS: cells 0 and 2 both retained appearance {expected} and changed to {repaint}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=REPO / "target/release/byond-dmb.exe")
    parser.add_argument("--port", type=int, default=0, help="loopback port (default: OS-assigned)")
    args = parser.parse_args()
    dmb = Path(__file__).with_name("journal_resize.dmb")
    result = winproc.run(
        [str(args.runtime.resolve()), dmb.name, "--auto", "--quiet", "--boot",
         "--listen", f"127.0.0.1:{args.port}", "--boot-max-rss-mib", "512", "--boot-wall-limit", "20"],
        cwd=dmb.parent, env=dict(os.environ, RUSTYOND_WIRE_LOG="map"),
        capture_output=True, text=True, timeout=25, check=True,
    )
    check(result.stderr)


if __name__ == "__main__":
    main()
