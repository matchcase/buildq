"""Interleave the local reference and release build. Emit raw nanoseconds."""
import json
import math
import os
import platform
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path
from time import perf_counter_ns

BIN = {"rust": Path("target/release/buildq").resolve(),
       "python": Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path.home()/".local/bin/buildq"}
CASES = {"help": ["--help"], "status": ["status", "--local"],
         "true": ["--", "true"], "version": ["--version"]}


def invoke(binary, case, env):
    start = perf_counter_ns()
    subprocess.run([binary, *CASES[case]], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, check=True, env=env)
    return perf_counter_ns() - start


def trial(root):
    envs = {}
    raw = {}
    for name, binary in BIN.items():
        state = root/name
        env = dict(os.environ, BUILDQ_STATE=str(state), BUILDQ_CONFIG=str(root/"empty"),
                   BUILDQ_MIN_FREE_GB="0", BUILDQ_WARN_FREE_GB="0")
        for k in ("BUILDQ_ACTIVE_JOB", "BUILDQ_REMOTE", "CARGO_TARGET_DIR"):
            env.pop(k, None)
        envs[name] = env
        invoke(binary, "true", env)
        for case in CASES:
            if name == "python" and case == "version":
                continue  # The reference would attempt to exec an unknown program.
            raw[name, case] = []
    keys = sorted(raw, key=lambda k: k[1])
    for i in range(105):
        offset = i % len(keys)
        for name, case in keys[offset:] + keys[:offset]:
            value = invoke(BIN[name], case, envs[name])
            if i >= 5:
                raw[name, case].append(value)
    for name in BIN:
        logs = list((root/name/"logs").glob("*.json"))
        assert len(logs) == 106 and all(json.loads(p.read_bytes())["exit"] == 0 for p in logs)
    return {"/".join(key): data for key, data in raw.items()}


def describe(data):
    return [round(v / 1e6, 3) for v in
            (statistics.median(data), sorted(data)[math.ceil(.95 * len(data))-1])]


if __name__ == "__main__":
    runs = []
    loads = []
    for _ in range(3):
        loads.append(os.getloadavg())
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root/"empty").touch()
            runs.append(trial(root))
        print({key: describe(data) for key, data in runs[-1].items()}, file=sys.stderr, flush=True)
    summary = {key: describe([n for run in runs for n in run[key]]) for key in runs[0]}
    print(json.dumps(dict(kernel=platform.release(), arch=platform.machine(),
                          rustc=subprocess.check_output(["rustc", "-V"], text=True).strip(),
                          python=platform.python_version(), loads=loads,
                          median_p95_ms=summary, samples_ns=runs)))
