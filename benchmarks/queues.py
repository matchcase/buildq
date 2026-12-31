"""Additional Linux queue observations on private fixtures. No system cache flush.

Pass an explicit reference executable to compare side by side, or pass
--rust-only to measure the Rust release binary standalone.
"""
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from startup import binary_identity, describe, invoke, resolve_binaries


def fixtures(root):
    config = root / "empty"
    config.touch()
    state = root / "queue"
    env = dict(os.environ, BUILDQ_CONFIG=str(config), BUILDQ_STATE=str(state),
               BUILDQ_MIN_FREE_GB="0", BUILDQ_WARN_FREE_GB="0")
    for key in ("BUILDQ_ACTIVE_JOB", "BUILDQ_REMOTE", "CARGO_TARGET_DIR"):
        env.pop(key, None)
    return env, state


def tickets(state):
    held = []
    for i in range(1, 101):
        f = (state / f"{i:020d}-fixture.job").open("x")
        fcntl.flock(f, fcntl.LOCK_EX)
        f.write('{"command":"true","directory":"."}\n')
        if i == 1:
            f.write("running\n")
        f.flush()
        held.append(f)
    return held


def cpu_ticks(pid):
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(stat[11]) + int(stat[12])


def observe(binary, root):
    env, state = fixtures(root)
    copy = root / "cold"
    shutil.copy2(binary, copy)
    cold = []
    with copy.open("rb") as f:
        os.fsync(f.fileno())
        for _ in range(20):
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            cold.append(invoke(copy, "help", env))
    durable = [invoke(binary, "true", env) for _ in range(30)]
    held = tickets(state)
    status = [invoke(binary, "status", env) for _ in range(30)]
    for f in held[1:]:
        f.close()
    idle = []
    handoff = []
    for i in range(10):
        with subprocess.Popen([binary, "--", "true"], env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as proc:
            deadline = time.monotonic() + 5
            while not any(state.glob("00000000000000000002-*.job")) or (state / "00000000000000000002-fixture.job").exists():
                if time.monotonic() > deadline:
                    proc.terminate()
                    raise TimeoutError("waiter did not enqueue")
                time.sleep(.002)
            if i == 0:
                t = cpu_ticks(proc.pid)
                time.sleep(2)
                idle.append((cpu_ticks(proc.pid) - t) / os.sysconf("SC_CLK_TCK"))
            time.sleep(.025 * i)
            start = time.perf_counter_ns()
            held[0].close()
            assert proc.wait(timeout=3) == 0
            handoff.append(time.perf_counter_ns() - start)
        if i != 9:
            held = tickets(state)
            for f in held[1:]:
                f.close()
    samples = dict(cold_help=cold, durable_true=durable, status_100=status, handoff=handoff)
    return dict(median_p95_ms={key: describe(values) for key, values in samples.items()},
                idle_cpu_seconds_per_2s=idle[0], samples_ns=samples)


if __name__ == "__main__":
    binaries = resolve_binaries(description=__doc__)
    output = {
        "binaries": {name: binary_identity(name, path) for name, path in binaries.items()}
    }
    Path("target").mkdir(exist_ok=True)
    for name, binary in binaries.items():
        with tempfile.TemporaryDirectory(dir="target") as d:
            output[name] = observe(binary, Path(d).resolve())
    print(json.dumps(output))
