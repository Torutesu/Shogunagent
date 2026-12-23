"""docs/diagrams/demo.svg from the real output of `shogun demo` (never typed by hand).

    python3 scripts/gen-demo-svg.py        # needs the binaries of scripts/local_experience_e2e.py
"""
import html
import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
env = dict(os.environ, SHOGUN_API_BIN=os.environ.get("SHOGUN_API_BIN", str(TARGET / "fast/shogun-api")))
text = subprocess.run([os.environ.get("SHOGUN_BIN", str(TARGET / "debug/shogun")), "demo"], env=env,
                      capture_output=True, text=True, check=True, timeout=60).stdout
lines = ["$ shogun demo", ""] + text.split("\n\nThe throwaway")[0].splitlines()
WIDTH, LINE, TOP = 1120, 24, 62
out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {TOP + LINE * len(lines) + 16}" role="img" '
       'aria-label="shogun demo: three agents save notes about one project; the newest document says June 18, '
       'ShogunAgent answers June 24 and quotes the mail that changed it">',
       f'<rect width="{WIDTH}" height="100%" rx="12" fill="#12141a"/>',
       *(f'<circle cx="{24 + 22 * i}" cy="24" r="6" fill="{c}"/>' for i, c in enumerate(("#ff5f57", "#febc2e", "#28c840"))),
       '<g font-family="ui-monospace,SFMono-Regular,Menlo,Consolas,monospace" font-size="15" fill="#c9ced8">']
for index, line in enumerate(lines):
    line = html.escape(line, quote=False)
    if index in (0, 2):
        line = f'<tspan fill="#ffffff" font-weight="700">{line}</tspan>'
    elif index == 3:
        line = f'<tspan fill="#8a91a0">{line}</tspan>'
    line = re.sub(r"(Newest document says\s+)(June \d+)", r'\1<tspan fill="#ff7b72" font-weight="700">\2</tspan>', line)
    line = re.sub(r"(ShogunAgent answers\s+)(June \d+)", r'\1<tspan fill="#56d364" font-weight="700">\2</tspan>', line)
    # SVG collapses plain spaces; the columns need them.
    line = re.sub(r"^ +|(?<=\S) {2,}| +(?=<tspan)|(?<=</tspan>) +", lambda gap: "\u00a0" * len(gap[0]), line)
    out.append(f'<text x="24" y="{TOP + LINE * index}">{line}</text>')
out.append("</g></svg>\n")
(ROOT / "docs/diagrams/demo.svg").write_text("\n".join(out), encoding="utf-8")
