#!/usr/bin/env python3
"""Build a native lampodesk app. Use --dmg to package the verified bundle as well."""
import argparse
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
from signing import APP_ID, sign, verify

ROOT = Path(__file__).resolve().parents[2]
OUTPUT = ROOT / "target" / "macos"
PROGRAMS = ("lampodesk", "lampodesk-agent", "lampodesk-viewer")
GUIDE = Path(__file__).with_name("install.html").resolve()
GUIDE_NAME = "설치와 데이터 관리.html"


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def bundle(work):
    release = ROOT / "target" / "release"
    cargo = ["cargo", "build", "--locked", "--release", "--target-dir", ROOT / "target"]
    run(*cargo, "-p", "lampodesk-app", "-p", "lampodesk-agent", "-p", "lampodesk-viewer")
    run(*cargo, "-p", "lampodesk-icon", "--features", "build", "--example", "macos-resources")
    app = work / "lampodesk.app"
    macos = app / "Contents" / "MacOS"
    resources = app / "Contents" / "Resources"
    macos.mkdir(parents=True)
    resources.mkdir()
    for name in PROGRAMS:
        # A fresh file, without Finder or quarantine attributes from the build directory.
        shutil.copyfile(release / name, macos / name)
        (macos / name).chmod(0o755)
    iconset = work / "lampodesk.iconset"
    version, short = subprocess.check_output(
        [release / "examples" / "macos-resources", iconset], text=True
    ).splitlines()
    run("/usr/bin/iconutil", "-c", "icns", iconset, "-o", resources / "lampodesk.icns")
    info = {
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundlePackageType": "APPL",
        "CFBundleIdentifier": APP_ID,
        "CFBundleName": "lampodesk",
        "CFBundleDisplayName": "lampodesk",
        "CFBundleExecutable": "lampodesk",
        "CFBundleIconFile": "lampodesk.icns",
        "CFBundleShortVersionString": short,
        "CFBundleVersion": version,
        "LSMinimumSystemVersion": "12.3",  # ScreenCaptureKit
        "LSApplicationCategoryType": "public.app-category.utilities",
        "NSHighResolutionCapable": True,
        "NSLocalNetworkUsageDescription": "lampodesk connects to computers on your local network for remote desktop sharing.",
    }
    plist = app / "Contents" / "Info.plist"
    plist.write_bytes(plistlib.dumps(info))
    run("/usr/bin/plutil", "-lint", plist)
    identity = sign(app)
    verify(app, identity)
    check_versions(app, version)
    return app, version, identity


def check_versions(app, version):
    with tempfile.TemporaryDirectory(prefix="lampodesk-test-") as home:
        env = dict(os.environ, HOME=home, CFFIXED_USER_HOME=home)
        for name in PROGRAMS:
            binary = app / "Contents" / "MacOS" / name
            output = subprocess.check_output([binary, "--version"], env=env, text=True).strip()
            if output != f"{name} {version}":
                raise SystemExit(f"{name} does not match CFBundleVersion ({version})")


def disk_image(app, version, identity, work):
    image = work / f"lampodesk-{version}-macos-{os.uname().machine}.dmg"
    contents = work / "image"
    contents.mkdir()
    run("/usr/bin/ditto", "--norsrc", app, contents / app.name)
    (contents / "Applications").symlink_to("/Applications")
    shutil.copyfile(GUIDE, contents / GUIDE_NAME)
    run("/usr/bin/hdiutil", "create", "-fs", "HFS+", "-format", "UDZO", "-volname",
        "lampodesk", "-srcfolder", contents, image)
    run("/usr/bin/hdiutil", "verify", image)
    mount = work / "mounted"
    mount.mkdir()
    run("/usr/bin/hdiutil", "attach", "-readonly", "-nobrowse", "-noautoopen",
        "-mountpoint", mount, image)
    try:
        if os.readlink(mount / "Applications") != "/Applications":
            raise SystemExit("Unexpected Applications link")
        if (mount / GUIDE_NAME).read_bytes() != GUIDE.read_bytes():
            raise SystemExit("Missing or changed installation guide")
        verify(mount / app.name, identity)
        check_versions(mount / app.name, version)
    finally:
        run("/usr/bin/hdiutil", "detach", mount)
    image.replace(OUTPUT / image.name)
    print(OUTPUT / image.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dmg", action="store_true", help="also create and verify the disk image")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("macOS is required")
    os.chdir(ROOT)
    OUTPUT.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=OUTPUT) as temp:
        work = Path(temp)
        app, version, identity = bundle(work)
        final = OUTPUT / app.name
        previous = work / "previous.app"
        if final.exists():
            final.rename(previous)
        try:
            app.rename(final)
        except OSError:
            if previous.exists():
                previous.rename(final)
            raise
        print(final, flush=True)
        if args.dmg:
            disk_image(final, version, identity, work)


if __name__ == "__main__":
    main()
