"""Compile the engine-only DM fixture and check its output from three fresh RustDream VMs."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tomllib

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def run(command, env=None):
    p = subprocess.run(command, cwd=HERE, env=env, stdin=subprocess.DEVNULL,
                       capture_output=True, timeout=60,
                       creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    output = (p.stdout + p.stderr).decode("utf-8", errors="replace")
    if p.returncode:
        raise RuntimeError(f"{command[0]} exited {p.returncode}\n{output}")
    return output


def check_world(exe, name, env, expected):
    output = run([exe, "bridge.dmb", "--auto", "--quiet", "--boot",
                  "--boot-max-rss-mib", "256", "--boot-wall-limit", "30"], env)
    found = {}
    for line in output.splitlines():
        if line.startswith("BRIDGE "):
            label, value = line[7:].split("=", 1)
            if label in found:
                raise ValueError(f"duplicate probe output {label}")
            found[label] = json.loads(value)
    if found != expected:
        differences = [f"{k}: expected {expected.get(k)!r}, got {found.get(k)!r}"
                       for k in sorted(found.keys() | expected.keys())
                       if k not in found or k not in expected or found[k] != expected[k]]
        raise RuntimeError(f"{name}: " + "; ".join(differences) + "\n" + output)
    if name == "enabled" and ("forced bridge probe panic" not in output or
                               "internal error" not in output or
                               not any(line.lstrip().startswith("0:") for line in output.splitlines())):
        raise RuntimeError("missing panic diagnostic or backtrace\n" + output)
    print(f"PASS {name} ({len(found)} DM checks)", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/release/byond-dmb.exe")
    parser.add_argument("--skip-compile", action="store_true")
    args = parser.parse_args()
    if not args.skip_compile:
        dm = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin")) / "dm.exe"
        output = run([dm, "bridge.dme"])
        if "0 errors" not in output:
            raise RuntimeError(output)
    exe = args.runtime.resolve()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    env = dict(os.environ, RUSTDREAM_API="external", RUSTYOND_BRIDGE="1",
               RUSTYOND_BRIDGE_TEST="1", RUSTYOND_BRIDGE_DISABLE="")
    core = {"early_api": "1", "config": "1", "hello": f"rustdream {version} api 1",
            "unknown": "rustdream: rd_missing: unknown function"}
    check_world(exe, "enabled", env, {
        **core, "core": 1, "fresh_caps": 1,
        "arity": "rustdream: rd_caps: expected 0 arguments, got 1",
        "type": "rustdream: rd_test_values: argument 1 must be a number",
        "fraction": "rustdream: rd_test_values: argument 1 must be an integer in i64 range",
        "spec_key": "rustdream: rd_test_values: unknown spec key 'typo'",
        "typed_values": 1, "list_copy": 1, "spec_copy": 1, "alist_order": 1,
        "proc_owner": 1, "image_inherits_code": 1, "proc_body_limit": 1,
        "panic": "rustdream: rd_test_panic: internal error", "after_panic": 1,
    })
    check_world(exe, "capability filter", dict(env, RUSTYOND_BRIDGE_TEST="0",
                RUSTYOND_BRIDGE_DISABLE="planet, core"), {
        **core, "core": None, "fresh_caps": None,
        "test_hidden": "rustdream: rd_test_panic: unknown function",
    })
    check_world(exe, "disabled", dict(env, RUSTYOND_BRIDGE="0"),
                {"early_api": None, "config": None, "missing_library": 1})


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.TimeoutExpired, ValueError) as exc:
        sys.exit(str(exc))
