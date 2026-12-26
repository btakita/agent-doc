#!/usr/bin/env python3
"""Shared check for docs/topics/phone-first-load.md.

Encodes a replica's whole graph in Rust, bootstraps it in ahead-of-time compiled
Dart, compares text and every element's id, origin and tombstone, then converges
concurrent phone and desktop edits both ways. The histories include relayed
keystrokes and text whose origin is still in flight. A load that is cut short or
has an unknown first byte must be refused.

Prints bytes, encode and decode cost, and load time: encode, transfer at 1 or 10
Mbit/s, decode up to the first visible text, and the first keystroke with the
text it shows. A decoder that defers its work pays for it in that keystroke.

--input measures a local session document as well. Its content is never printed
and stays in a temporary directory that is removed at the end.
"""

import argparse
import json
import os
import statistics
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGE = ROOT / "agent-doc-merge" / "dart"


def run(*command, **kwargs):
    done = subprocess.run(
        [str(part) for part in command],
        check=False, capture_output=True, text=True, timeout=600, **kwargs,
    )
    if done.returncode:
        raise SystemExit(f"FAIL {' '.join(map(str, command[:3]))}\n{done.stderr[-2000:]}")
    return done.stdout


def build(dart, lazily, work):
    env = {**os.environ, "CARGO_PROFILE_DEV_OPT_LEVEL": "2"}
    built = run(
        "cargo", "build", "--locked", "--message-format=json",
        "-p", "agent-doc-merge", "--example", "first_load_check", cwd=ROOT, env=env,
    )
    rust = next(
        message["executable"]
        for message in map(json.loads, built.splitlines())
        if message.get("target", {}).get("name") == "first_load_check"
        and message.get("executable")
    )
    config = work / "package_config.json"
    config.write_text(json.dumps({
        "configVersion": 2,
        "packages": [
            {"name": name, "rootUri": path.resolve().as_uri(),
             "packageUri": "lib/", "languageVersion": "3.5"}
            for name, path in {"agent_doc_first_load": PACKAGE, "lazily": lazily}.items()
        ],
    }))
    phone = work / "phone"
    run(dart, "compile", "exe", f"--packages={config}", "-o", phone,
        PACKAGE / "bin" / "first_load_check.dart")
    return rust, phone


def measure(rust, phone, case, text, runs):
    with tempfile.TemporaryDirectory(prefix="first-load-") as directory:
        report = json.loads(run(rust, "prepare", case, directory, *text))
        times = [json.loads(run(phone, "time", directory)) for _ in range(runs)]
        run(phone, "refuse", directory)
        run(phone, "edit", directory)
        run(rust, "merge", directory)
        run(phone, "converge", directory)
    report["decode_ms"] = round(statistics.median(t["ms"] for t in times), 1)
    report["first_key_ms"] = round(statistics.median(t["key_ms"] for t in times), 1)
    report["peak_rss_mb"] = round(statistics.median(t["rss"] for t in times) / 2**20)
    for megabits in (1, 10):
        transfer = report["bytes"] * 8 / megabits / 1000
        report[f"load_ms_{megabits}mbit"] = round(
            report["encode_ms"] + transfer + report["decode_ms"]
            + report["first_key_ms"])
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lazily-dart", type=Path, required=True)
    parser.add_argument("--dart", default="dart")
    parser.add_argument("--input", type=Path)
    parser.add_argument("--runs", type=int, default=7)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="first-load-build-") as work:
        rust, phone = build(args.dart, args.lazily_dart, Path(work))
        cases = [("synthetic", ())]
        if args.input:
            cases.append(("input", (args.input,)))
        for name, text in cases:
            for case in ("single", "history", "keystrokes", "late-origin"):
                report = measure(rust, phone, case, text, args.runs)
                print(f"PASS {name}-{case} {json.dumps(report)}", flush=True)


if __name__ == "__main__":
    main()
