#!/usr/bin/env python3
"""Wall time of the scripts in this folder in PowerShell and RustyShell.

usage: run.py EXE [ROUNDS] [name ...]   (best of ROUNDS, start-up included)
"""
import pathlib
import subprocess
import sys
import time

HERE = pathlib.Path(__file__).resolve().parent


def best(exe, script, rounds):
    low, out = 1e9, b""
    for _ in range(rounds):
        start = time.perf_counter()
        out = subprocess.run([exe, "-NoProfile", "-File", str(script)], capture_output=True, timeout=300).stdout
        low = min(low, time.perf_counter() - start)
    return low * 1000, out.replace(b"\r", b"")


def main():
    exe = sys.argv[1]
    rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 5
    names = sys.argv[3:] or sorted(p.stem for p in HERE.glob("*.ps1"))
    print(f"{'script':8} {'pwsh':>8} {'rusty':>8} {'factor':>7}")
    for n in names:
        a, x = best("pwsh", HERE / f"{n}.ps1", rounds)
        b, y = best(exe, HERE / f"{n}.ps1", rounds)
        print(f"{n:8} {a:5.0f} ms {b:5.0f} ms {a / b:6.1f}x{'' if x == y else '  OUTPUT DIFFERS'}", flush=True)


main()
