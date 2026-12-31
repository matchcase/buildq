"""Benchmark buildq startup and queue overhead. Emit raw nanoseconds as JSON.

Pass an explicit reference executable to interleave a comparison, or pass
--rust-only to measure the Rust release binary standalone.
"""
import argparse
import hashlib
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

CASES = {"help": ["--help"], "status": ["status", "--local"],
         "true": ["--", "true"], "version": ["--version"]}


def _validate_executable(raw_path, label, parser):
    resolved = Path(os.path.realpath(raw_path))
    if not resolved.is_file():
        parser.error(f"{label} binary does not exist: {raw_path} (resolved: {resolved})")
    if not os.access(resolved, os.X_OK):
        parser.error(f"{label} binary is not executable: {resolved}")
    return resolved


def resolve_binaries(argv=None, description=None):
    parser = argparse.ArgumentParser(description=description or __doc__)
    parser.add_argument(
        "reference",
        nargs="?",
        help="Path to an external reference executable (e.g. historical Python CLI).",
    )
    parser.add_argument(
        "--rust",
        default="target/release/buildq",
        help="Path to the Rust buildq executable (default: target/release/buildq).",
    )
    parser.add_argument(
        "--rust-only",
        action="store_true",
        help="Measure only the Rust executable without a reference baseline.",
    )
    args = parser.parse_args(argv)
    if args.rust_only and args.reference is not None:
        parser.error("cannot combine a reference binary path with --rust-only")
    if not args.rust_only and args.reference is None:
        parser.error("pass an explicit reference binary path or --rust-only")

    rust_bin = _validate_executable(args.rust, "Rust", parser)
    binaries = {"rust": rust_bin}
    if args.reference is not None:
        ref_bin = _validate_executable(args.reference, "reference", parser)
        if os.path.realpath(rust_bin) == os.path.realpath(ref_bin):
            parser.error(
                f"Rust and reference binaries resolve to the same executable: {rust_bin}"
            )
        binaries["python"] = ref_bin
    return binaries


def binary_identity(name, path):
    data = path.read_bytes()
    info = {
        "path": str(path),
        "size_bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    }
    if name == "rust":
        proc = subprocess.run(
            [str(path), "--version"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=False,
        )
        info["version"] = proc.stdout.strip() if proc.returncode == 0 else None
    else:
        # Do not invoke --version on a legacy reference binary: the historical
        # Python CLI treated unknown leading flags as a command to execute.
        first_line = data.splitlines()[0] if data else b""
        if first_line.startswith(b"#!"):
            info["shebang"] = first_line.decode("utf-8", errors="replace").strip()
        info["version"] = None
    return info


def invoke(binary, case, env):
    start = perf_counter_ns()
    subprocess.run([binary, *CASES[case]], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, check=True, env=env)
    return perf_counter_ns() - start


def trial(root, binaries):
    envs = {}
    raw = {}
    for name, binary in binaries.items():
        state = root / name
        env = dict(os.environ, BUILDQ_STATE=str(state), BUILDQ_CONFIG=str(root / "empty"),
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
            value = invoke(binaries[name], case, envs[name])
            if i >= 5:
                raw[name, case].append(value)
    for name in binaries:
        logs = list((root / name / "logs").glob("*.json"))
        assert len(logs) == 106 and all(json.loads(p.read_bytes())["exit"] == 0 for p in logs)
    return {"/".join(key): data for key, data in raw.items()}


def describe(data):
    return [round(v / 1e6, 3) for v in
            (statistics.median(data), sorted(data)[math.ceil(.95 * len(data)) - 1])]


if __name__ == "__main__":
    binaries = resolve_binaries()
    identities = {name: binary_identity(name, path) for name, path in binaries.items()}
    runs = []
    loads = []
    for _ in range(3):
        loads.append(os.getloadavg())
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root / "empty").touch()
            runs.append(trial(root, binaries))
        print({key: describe(data) for key, data in runs[-1].items()}, file=sys.stderr, flush=True)
    summary = {key: describe([n for run in runs for n in run[key]]) for key in runs[0]}
    print(json.dumps(dict(binaries=identities,
                          kernel=platform.release(), arch=platform.machine(),
                          rustc=subprocess.check_output(["rustc", "-V"], text=True).strip(),
                          python=platform.python_version(), loads=loads,
                          median_p95_ms=summary, samples_ns=runs)))
