#!/usr/bin/env python3
"""Package the Tide browser extension for Chromium and Firefox.

The extension itself has no build step: the JavaScript and HTML in this
directory are shipped verbatim.  Browsers, however, insist on a file named
``manifest.json`` inside the extension root, while this repository keeps two
browser-specific manifests under explicit names.  This script copies the
runtime files into ``dist/chrome`` / ``dist/firefox`` with the correct
``manifest.json`` and writes store/signing-ready zips.

The ``dist/`` directory is a build artifact and is intentionally left out of
source control. The extension is published to browser add-on stores (Chrome
Web Store, Edge Add-ons, Firefox AMO, etc.) from the zips produced here; the
stores handle signing and extension-ID assignment themselves.

Usage:
    python3 package.py
"""

from __future__ import annotations

import json
import shutil
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
DIST = ROOT / "dist"

# Files copied into the packaged extension (generate.py / README stay behind).
RUNTIME_FILES = (
    "background.js",
    "content.js",
    "popup.html",
    "popup.js",
    "popup.css",
)
ICON_FILES = ("icon16.png", "icon32.png", "icon48.png", "icon128.png")

TARGETS = (
    ("chrome", "manifest.chrome.json"),
    ("firefox", "manifest.firefox.json"),
)


def load_manifest(path: Path) -> dict:
    with path.open("r", encoding="utf-8") as handle:
        data = json.load(handle)
    if not isinstance(data, dict):
        raise SystemExit(f"{path.name}: manifest must be a JSON object")
    return data


def validate(manifest: dict, name: str) -> None:
    if manifest.get("manifest_version") != 3:
        raise SystemExit(f"{name}: expected manifest_version 3")
    for key in ("name", "version"):
        if not isinstance(manifest.get(key), str) or not manifest[key]:
            raise SystemExit(f"{name}: missing {key}")
    background = manifest.get("background") or {}
    if "service_worker" in background:
        entry = background["service_worker"]
    elif isinstance(background.get("scripts"), list) and background["scripts"]:
        entry = background["scripts"][0]
    else:
        raise SystemExit(f"{name}: no background entry point")
    if not (ROOT / entry).is_file():
        raise SystemExit(f"{name}: background entry {entry} is missing")
    for script in manifest.get("content_scripts", []):
        for js in script.get("js", []):
            if not (ROOT / js).is_file():
                raise SystemExit(f"{name}: content script {js} is missing")
    popup = (manifest.get("action") or {}).get("default_popup")
    if popup and not (ROOT / popup).is_file():
        raise SystemExit(f"{name}: popup {popup} is missing")
    for section in ("icons", "action"):
        value = manifest.get(section) or {}
        icons = value.get("default_icon") if section == "action" else value
        if isinstance(icons, dict):
            for icon_path in icons.values():
                if not (ROOT / icon_path).is_file():
                    raise SystemExit(f"{name}: icon {icon_path} is missing")


def copy_extension(target: Path, manifest: dict) -> None:
    if target.exists():
        shutil.rmtree(target)
    target.mkdir(parents=True)
    for filename in RUNTIME_FILES:
        shutil.copy2(ROOT / filename, target / filename)
    icons_dir = target / "icons"
    icons_dir.mkdir()
    for filename in ICON_FILES:
        shutil.copy2(ROOT / "icons" / filename, icons_dir / filename)
    (target / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )


def zip_extension(target: Path, archive: Path) -> None:
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as bundle:
        for path in sorted(target.rglob("*")):
            if path.is_file():
                bundle.write(path, path.relative_to(target).as_posix())


def main() -> int:
    DIST.mkdir(exist_ok=True)

    for browser, manifest_name in TARGETS:
        manifest_path = ROOT / manifest_name
        if not manifest_path.is_file():
            raise SystemExit(f"missing {manifest_name}")
        manifest = load_manifest(manifest_path)
        validate(manifest, manifest_name)
        if browser == "firefox":
            gecko = (manifest.get("browser_specific_settings") or {}).get("gecko")
            if not gecko or not gecko.get("id"):
                raise SystemExit("manifest.firefox.json: missing gecko id")
        target = DIST / browser
        copy_extension(target, manifest)
        archive = DIST / f"tide-{browser}.zip"
        zip_extension(target, archive)
        print(
            f"{browser}: {target.relative_to(ROOT)}  "
            f"({len(list(target.rglob('*')))} entries), "
            f"zip {archive.name} {archive.stat().st_size} bytes"
        )

    print(
        "done: submit dist/tide-chrome.zip / dist/tide-firefox.zip to the "
        "browser add-on stores (Chrome Web Store, Edge Add-ons, Firefox AMO)."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
