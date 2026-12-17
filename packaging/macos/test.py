#!/usr/bin/env python3
"""Exercise an installed copy with a disposable HOME and sharing disabled."""
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
from build import OUTPUT, PROGRAMS, check_versions


def check_dock_policy(controller, env):
    # Scope the check to this controller and its child. The user may have another
    # copy open, and inspecting the Dock itself would require Accessibility access.
    agent = subprocess.check_output(
        ["/usr/bin/pgrep", "-P", str(controller.pid), "-x", "lampodesk-agent"],
        text=True, env=env, timeout=5,
    ).strip()
    subprocess.run(["/usr/bin/swift", "-", str(controller.pid), str(int(agent))],
                   input="""
import AppKit
let controller = NSRunningApplication(processIdentifier: Int32(CommandLine.arguments[1])!)
let agent = NSRunningApplication(processIdentifier: Int32(CommandLine.arguments[2])!)
guard controller?.activationPolicy == .regular else { fatalError("Controller missing from Dock") }
guard agent?.activationPolicy == .prohibited else { fatalError("Agent is not background-only") }
""", text=True, env=env, check=True, timeout=60)


def smoke(app, home):
    macos = app / "Contents" / "MacOS"
    info = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
    if (info["CFBundleIdentifier"] != "com.lampodesk.app"
            or info["CFBundleExecutable"] != "lampodesk"
            or set(p.name for p in macos.iterdir()) != set(PROGRAMS)):
        raise SystemExit("Unexpected app layout")
    check_versions(app, info["CFBundleVersion"])
    config = home / "Library/Application Support/lampodesk/config.toml"
    config.parent.mkdir(parents=True)
    config.write_text("ice_servers = []\n[host]\nsharing = false\n")
    legacy = config.with_name("appearance")
    legacy.write_text("dark")
    endpoint = home / "test.sock"
    env = dict(os.environ, HOME=str(home), CFFIXED_USER_HOME=str(home))
    env.pop("LAMPODESK_CONTROLLER_ENDPOINT", None)
    env.pop("LAMPODESK_PASSWORD", None)
    ctl = [macos / "lampodesk-agent", "--config", config, "--endpoint", endpoint, "ctl"]
    controller = subprocess.Popen([macos / "lampodesk", "--agent-config", config, "--endpoint", endpoint],
                                  env=env, cwd=home, stdout=subprocess.DEVNULL)
    try:
        for _ in range(100):
            if controller.poll() is not None:
                raise SystemExit("Controller exited during startup")
            if endpoint.is_socket():
                status = subprocess.check_output([*ctl, "status"], text=True, env=env, timeout=5)
                if "State:    off" not in status or not Path(str(config) + ".device.json").exists():
                    raise SystemExit("Test agent is not using the isolated, sharing-off profile")
                break
            time.sleep(0.15)
        else:
            raise SystemExit("The controller did not start its bundled agent")
        check_dock_policy(controller, env)
        subprocess.run([macos / "lampodesk-viewer", "--config", config, "device-code"],
                       env=env, stdout=subprocess.DEVNULL, check=True, timeout=10)
        preferences = home / "Library/Preferences/com.lampodesk.app.plist"
        if legacy.exists() or plistlib.loads(preferences.read_bytes()).get("Appearance") != "dark":
            raise SystemExit("The controller did not migrate its appearance to the bundle preferences")
    finally:
        if controller.poll() is None:
            controller.terminate()
        controller.wait(timeout=10)
        if endpoint.is_socket():
            subprocess.run([*ctl, "stop"], env=env, check=True, timeout=5)
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", app], check=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="lampodesk-") as directory:
        home = Path(directory)
        copy = home / "Test Applications/lampodesk.app"
        shutil.copytree(OUTPUT / "lampodesk.app", copy)
        smoke(copy, home)
        # A changed sealed resource must invalidate the outer signature.
        with (copy / "Contents/Resources/lampodesk.icns").open("ab") as icon:
            icon.write(b"tampered")
        verify = subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", copy],
                                stderr=subprocess.PIPE)
        if verify.returncode == 0:
            raise SystemExit("Tampered resources passed signature verification")
    print("Isolated controller, background agent, Dock policy, viewer and tamper checks passed.")
