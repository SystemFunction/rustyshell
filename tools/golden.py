#!/usr/bin/env python3
"""Records what PowerShell prints for the cases in tests/golden.

usage: golden.py [--add CASES.txt TOPIC] [--record] [--exe PATH] [topic ...]

A topic file holds cases:

    #### case NAME
    script text
    #### expect
    output of PowerShell (stdout, then `[err]` with stderr, then the exit code)

Without options the cases run in rustyshell and differences are printed.
`--record` runs them in pwsh and rewrites the expected output, so only this
step needs PowerShell. `--add` reads cases separated by `## name` lines.
"""
import argparse
import difflib
import os
import pathlib
import re
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

ROOT = pathlib.Path(__file__).resolve().parent.parent
DIR = ROOT / "tests" / "golden"
PRELUDE = (
    "[Threading.Thread]::CurrentThread.CurrentCulture='en-US';"
    "[Threading.Thread]::CurrentThread.CurrentUICulture='en-US';"
    "[Console]::OutputEncoding=[Text.UTF8Encoding]::new()\n"
)


WIDTH = 72


def load(topic):
    cases, cur, part = [], None, None
    for line in (DIR / f"{topic}.txt").read_text("utf-8").split("\n"):
        if line.startswith("#### case "):
            cur = [line[10:], [], []]
            cases.append(cur)
            part = 1
        elif line == "#### expect":
            part = 2
        elif cur:
            cur[part].append(line)
    return [(n, "\n".join(s), "\n".join(e)) for n, s, e in cases]


def save(topic, cases):
    text = "".join(f"#### case {n}\n{s}\n#### expect\n{e}\n" for n, s, e in cases)
    (DIR / f"{topic}.txt").write_text(text.removesuffix("\n"), "utf-8", newline="\n")


def run(exe, script):
    with tempfile.TemporaryDirectory(prefix="golden", ignore_cleanup_errors=True) as top:
        # Long messages wrap at the window width, so the folder in them has
        # the same length everywhere.
        top = os.path.realpath(top)
        d = os.path.join(top, "d" * max(1, WIDTH - len(top) - 6), "case")
        os.makedirs(d)
        file = os.path.join(d, "case.ps1")
        pathlib.Path(file).write_text(PRELUDE + script, "utf-8-sig")
        env = dict(os.environ, NO_COLOR="1", POWERSHELL_TELEMETRY_OPTOUT="1", POWERSHELL_UPDATECHECK="Off")
        try:
            r = subprocess.run([exe, "-NoProfile", "-NonInteractive", "-File", file], cwd=d, env=env, capture_output=True, timeout=60, stdin=subprocess.DEVNULL)
        except subprocess.TimeoutExpired:
            return "[timeout]"
        out = r.stdout.decode("utf-8", "replace")
        if r.stderr:
            out += "\n[err]\n" + r.stderr.decode("utf-8", "replace")
        out += f"\n[exit {r.returncode}]"
        return re.sub(re.escape(d), "<dir>", out.replace("\r\n", "\n"), flags=re.I)


def main():
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    p = argparse.ArgumentParser()
    p.add_argument("--add", nargs=2, metavar=("CASES", "TOPIC"))
    p.add_argument("--record", action="store_true")
    p.add_argument("--exe", default=str(ROOT / "target" / "debug" / "rustyshell.exe"))
    p.add_argument("-n", type=int, default=30, help="lines per difference")
    p.add_argument("topics", nargs="*")
    a = p.parse_args()
    if a.add:
        cases, name, body = [], None, []
        for line in pathlib.Path(a.add[0]).read_text("utf-8-sig").split("\n") + ["## "]:
            if line.startswith("## "):
                if name:
                    cases.append((name, "\n".join(body).rstrip("\n"), ""))
                name, body = line[3:].strip(), []
            else:
                body.append(line)
        old = load(a.add[1]) if (DIR / f"{a.add[1]}.txt").exists() else []
        names = {c[0] for c in cases}
        save(a.add[1], [c for c in old if c[0] not in names] + cases)
        a.topics, a.record = [a.add[1]], True
    topics = a.topics or sorted(f.stem for f in DIR.glob("*.txt"))
    failed = 0
    with ThreadPoolExecutor(8) as ex:
        for t in topics:
            cases = load(t)
            got = list(ex.map(lambda c: run("pwsh" if a.record else a.exe, c[1]), cases))
            if a.record:
                save(t, [(n, s, g) for (n, s, _), g in zip(cases, got)])
                print(f"{t}: {len(cases)} recorded")
                continue
            bad = 0
            for (n, _, want), g in zip(cases, got):
                if g != want:
                    bad += 1
                    print(f"=== {t}/{n}")
                    diff = list(difflib.unified_diff(want.split("\n"), g.split("\n"), lineterm="", n=1))[2:]
                    print("\n".join(x[:200] for x in diff[: a.n]))
            print(f"--- {t}: {len(cases) - bad}/{len(cases)}")
            failed += bad
    sys.exit(bool(failed))


if __name__ == "__main__":
    main()
