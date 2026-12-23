#!/usr/bin/env python3
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-only
"""Write THIRD-PARTY-NOTICES for the gyro Linux binary to stdout. Run from the repo: python3 packaging/third-party-notices.py

Adapted from Pineapple's packaging/third-party-notices.py: crate, version and licence from
`cargo tree`/`cargo metadata`, then each distinct licence text shipped in the crates' sources.
Crates without a licence file get the standard text from packaging/licenses with their authors.
Fails if any crate ends up without a text.
"""
import hashlib, json, pathlib, re, subprocess, sys

def run(*a):
    return subprocess.run(a, check=True, capture_output=True, text=True).stdout

tree = run("cargo", "tree", "--locked", "--offline", "-e", "normal,build",
           "--target", "x86_64-unknown-linux-gnu", "--prefix", "none", "-f", "{p}")
used = {tuple(l.split()[:2]) for l in tree.splitlines() if l.strip()}
# filtered like the tree: offline, cargo has only the crates a Linux build downloaded
meta = json.loads(run("cargo", "metadata", "--locked", "--offline", "--format-version", "1",
                      "--filter-platform", "x86_64-unknown-linux-gnu"))
pkgs = sorted((p for p in meta["packages"] if (p["name"], "v" + p["version"]) in used and p["source"]),
              key=lambda p: (p["name"], p["version"]))
assert len(pkgs) > 50, f"only {len(pkgs)} crates found"

STD = pathlib.Path(__file__).resolve().parent / "licenses"
texts = {}  # sha -> (text, [crates])
def add(t, who):
    t = t.strip()
    texts.setdefault(hashlib.sha256(t.encode()).hexdigest(), (t, []))[1].append(who)

LIC = r"(LICEN[CS]E|COPYING|NOTICE|UNLICENSE)"
for p in pkgs:
    root = pathlib.Path(p["manifest_path"]).parent
    files = [f for f in sorted(root.iterdir()) if f.is_file() and re.match(LIC, f.name, re.I)]
    if p["name"] == "epaint_default_fonts":
        files += sorted((root / "fonts").glob("*.txt"))  # the bundled fonts' licences
    for f in files:
        add(f.read_text(errors="replace"), f"{p['name']} {p['version']} ({f.relative_to(root)})")
    if p["name"] == "meshopt":  # the bundled meshoptimizer C++ library: its licence is the header's last comment
        h = (root / "vendor/src/meshoptimizer.h").read_text()
        block = h[h.rindex("/**"):]
        assert "Arseny Kapoulkine" in block and "Permission is hereby granted" in block
        add("\n".join(l.lstrip(" */").rstrip() for l in block.splitlines()),
            f"meshoptimizer (bundled in meshopt {p['version']}, vendor/src/meshoptimizer.h)")
    if not any(re.match(r"(LICEN[CS]E|COPYING|UNLICENSE)", f.name, re.I) for f in files):
        lic = p["license"] or ""
        spdx = next((i for i in ("MIT", "Apache-2.0") if re.search(rf"\b{re.escape(i)}\b", lic)), None)
        assert spdx, f"{p['name']} {p['version']}: no licence file and no standard text for {lic!r}"
        authors = ", ".join(p["authors"]) or f"the {p['name']} authors"
        t = (STD / f"{spdx}.txt").read_text()
        t = t.replace("{authors}", authors) if spdx == "MIT" else f"Copyright (c) {authors}\n\n{t}"
        add(t, f"{p['name']} {p['version']} ({spdx}, standard text; crate ships no licence file)")

out = sys.stdout
out.write("Gyro: third-party notices\n\nGyro is GPL-3.0-only. Its binary includes the following software.\n\n")
out.write("Bundled C++ library\n  meshoptimizer (built in, via meshopt)  MIT  https://github.com/zeux/meshoptimizer\n\n")
out.write("Fonts (built in, via epaint_default_fonts; licence texts below)\n"
          "  Noto Emoji (Google)  OFL-1.1\n"
          "  emoji-icon-font (John Slegers)  MIT; egui-icons is a subset of it\n"
          "  Hack (Source Foundry Authors)  MIT + Bitstream Vera Licence\n"
          "  Ubuntu Light (Canonical)  Ubuntu Font Licence 1.0\n\n")
out.write(f"Rust crates ({len(pkgs)})\n")
for p in pkgs:
    out.write(f"  {p['name']} {p['version']}  {p['license'] or 'see licence file'}\n")
out.write("\nLicence texts as shipped with the crates and bundled libraries\n")
for t, who in texts.values():
    out.write("\n" + "=" * 78 + "\n" + "\n".join(who) + "\n" + "-" * 78 + "\n" + t + "\n")
