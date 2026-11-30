#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Alex Hurshman and the Newfoundsync contributors.
"""Fail if the release version disagrees between the files a release bumps by hand.

The crate version is the source of truth. The others are what users actually see:
  * Cargo.lock                      -- goes stale if the bump skipped a cargo run
  * the newest metainfo <release>   -- what `flatpak info` reports, not the crate version
  * AndroidManifest versionName     -- the TV app has tracked the release number since 0.1.5

Run from the repo root: python3 .github/scripts/check-versions.py
"""
import re
import sys
import tomllib
import xml.etree.ElementTree as ET

ANDROID = "{http://schemas.android.com/apk/res/android}"

with open("crates/desktop/Cargo.toml", "rb") as f:
    crate = tomllib.load(f)["package"]["version"]

with open("Cargo.lock", "rb") as f:
    lock = next(
        (p["version"] for p in tomllib.load(f)["package"] if p["name"] == "newfoundsync"), None
    )

releases = ET.parse("flatpak/ca.newfoundsync.Newfoundsync.metainfo.xml").getroot().find("releases")
# AppStream lists newest first; take the highest version anyway, so order is not load-bearing.
key = lambda v: tuple(int(n) for n in re.findall(r"\d+", v))
metainfo = max((r.get("version") for r in releases.findall("release")), key=key)

android = ET.parse("android/AndroidManifest.xml").getroot().get(ANDROID + "versionName")

found = {
    "crates/desktop/Cargo.toml version": crate,
    "Cargo.lock newfoundsync": lock,
    "metainfo.xml newest <release>": metainfo,
    "AndroidManifest.xml versionName": android,
}
width = max(map(len, found))
for name, v in found.items():
    print(f"{name:<{width}}  {v}")

bad = [name for name, v in found.items() if v != crate]
if bad:
    print(f"\nversion mismatch: {', '.join(bad)} != {crate}", file=sys.stderr)
    sys.exit(1)
