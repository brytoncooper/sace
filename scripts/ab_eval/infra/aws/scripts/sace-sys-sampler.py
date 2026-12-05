#!/usr/bin/env python3
"""Append machine-level Linux samples using procfs and the SACE service cgroup."""

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import time

MIB = 1024**2


def cpu_ticks(proc: Path) -> tuple[int, int]:
    ticks = list(map(int, (proc / "stat").read_text().splitlines()[0].split()[1:9]))
    # Guest time is already included in user and nice.
    return sum(ticks), ticks[3] + ticks[4]


def cpu_utilization(old: tuple[int, int], new: tuple[int, int]) -> float | None:
    total, idle = (b - a for a, b in zip(old, new))
    if total <= 0:
        return None
    return round(100 * min(1.0, max(0.0, (total - idle) / total)), 2)


def server_rss(proc: Path, cgroup_procs: Path) -> float:
    rss_kib = 0
    try:
        pids = cgroup_procs.read_text().split()
    except FileNotFoundError:
        return 0.0

    for pid in pids:
        try:
            status = (proc / pid / "status").read_text()
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        if "Name:\tsace-server\n" not in status:
            continue
        for line in status.splitlines():
            if line.startswith("VmRSS:"):
                rss_kib += int(line.split()[1])
                break
    return round(rss_kib / 1024, 2)


def sample(proc: Path, storage: Path, cgroup_procs: Path, cpu_pct: float | None) -> dict:
    memory = {}
    for line in (proc / "meminfo").read_text().splitlines():
        name, values = line.split(":", 1)
        memory[name] = int(values.split()[0])

    return {
        "ts": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "cpu_pct": cpu_pct,
        "mem_used_mb": round((memory["MemTotal"] - memory["MemAvailable"]) / 1024, 2),
        "mem_avail_mb": round(memory["MemAvailable"] / 1024, 2),
        "disk_used_mb": round(shutil.disk_usage(storage).used / MIB, 2),
        "load_1m": os.getloadavg()[0],
        "sace_server_rss_mb": server_rss(proc, cgroup_procs),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interval", type=float, default=15)
    parser.add_argument("--storage", type=Path, default=Path("/opt/sace-bench"))
    parser.add_argument("--output", type=Path, default=Path("/opt/sace-bench/results/sys.jsonl"))
    parser.add_argument(
        "--cgroup-procs", type=Path,
        default=Path("/sys/fs/cgroup/system.slice/sace-standalone.service/cgroup.procs"),
    )
    args = parser.parse_args()
    if not 0 < args.interval < float("inf"):
        parser.error("--interval must be finite and positive")

    proc = Path("/proc")
    previous = cpu_ticks(proc)
    deadline = time.monotonic()
    with args.output.open("a", buffering=1) as output:
        while True:
            deadline += args.interval
            time.sleep(max(0, deadline - time.monotonic()))
            current = cpu_ticks(proc)
            row = sample(proc, args.storage, args.cgroup_procs, cpu_utilization(previous, current))
            output.write(json.dumps(row, allow_nan=False) + "\n")
            previous = current


if __name__ == "__main__":
    main()
