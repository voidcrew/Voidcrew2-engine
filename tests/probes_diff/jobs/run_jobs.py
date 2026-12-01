"""Check the engine-only job API using a single sequenced VM per worker configuration."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
FINAL = "done:A2m12w22|B2m12w22|F3m13w23|C4m14w24|2,100,test job failed,0,1,0"


def run(command, env):
    result = subprocess.run(command, cwd=HERE, env=env, stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=45,
                            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    text = (result.stdout + result.stderr).decode("utf-8", errors="replace")
    if result.returncode:
        raise RuntimeError(f"{command[0]} exited {result.returncode}\n{text}")
    return text


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/release/byond-dmb.exe")
    parser.add_argument("--skip-compile", action="store_true")
    parser.add_argument("--log-dir", type=Path)
    args = parser.parse_args()
    env = dict(os.environ, RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="",
               RUSTYOND_BRIDGE_TEST="1", RUSTYOND_JOB_LATENCY="2", RUSTYOND_JOBS="1")
    env.pop("RUSTYOND_JOB_LOG", None)
    if not args.skip_compile:
        dm = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin")) / "dm.exe"
        output = run([dm, "jobs.dme"], env)
        if "0 errors" not in output:
            raise RuntimeError(output)
    cmd = [args.runtime.resolve(), "jobs.dmb", "--auto", "--boot-max-rss-mib", "256",
           "--boot-wall-limit", "30"]
    mapping = run(cmd, env)
    def proc(name):
        return re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]

    start, finish = proc("start_jobs"), proc("finish_jobs")
    with tempfile.TemporaryDirectory() as temporary:
        folder = (args.log_dir or Path(temporary)).resolve()
        folder.mkdir(exist_ok=True, parents=True)
        logs = []
        for workers in (0, 4):
            log = folder / f"jobs-{workers}.tsv"
            output = run([*cmd, "--quiet", "--jobs", str(workers), "--exec-seq",
                          f"{start},{finish}", "--exec-seq-until", "done:"],
                         dict(env, RUSTYOND_JOB_LOG=str(log)))
            if (f"JOB workers={workers} caps=1" not in output
                    or f"SEQ proc[{start}] -> started:1: (tag 0x06)" not in output
                    or f"SEQ proc[{finish}] -> {FINAL} (tag 0x06)" not in output):
                raise RuntimeError(f"--jobs {workers}: unexpected continuation results\n{output}")
            logs.append(log.read_bytes())
        if logs[0] != logs[1]:
            raise RuntimeError(f"inline and threaded traces differ\n{logs!r}")
        rows = [line.split("\t") for line in logs[0].decode().splitlines()]
        if ([r[3] for r in rows].count("submit") != 3
                or [r[3] for r in rows].count("complete") != 3
                or [r[3] for r in rows].count("wake") != 4
                or any(int(r[7]) != 2 for r in rows if r[3] in ("wake", "complete"))
                or not any(r[3] == "complete" and r[5] != "-" for r in rows)):
            raise RuntimeError(f"unexpected event log: {rows!r}")
        print(f"PASS fixed-latency wait chains and byte-identical logs ({len(rows)} events)")
    hidden = run([*cmd, "--quiet", "--exec-seq", proc("hidden_test")],
                 dict(env, RUSTYOND_BRIDGE_TEST="0"))
    if " -> rustdream: rd_test_job: unknown function (tag 0x06)" not in hidden:
        raise RuntimeError(hidden)
    print("PASS production test function is hidden")


if __name__ == "__main__":
    main()
