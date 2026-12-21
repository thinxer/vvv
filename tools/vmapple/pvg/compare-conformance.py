"""Compare single-device conformance replay logs, retaining every raw verdict."""

import argparse
from collections import Counter
from pathlib import Path
import sys


ACCEPTED = {"announced", "exact"}


def matrix(path):
    lines = path.read_text().splitlines()
    totals = Counter()
    for line in lines[lines.index("verdicts") + 1:]:
        if not line.strip():
            break
        verdict, count = line.split()
        totals[verdict] = int(count)

    start = lines.index("matrix") + 1
    column, device = lines[start].split(maxsplit=1)
    if column != "case":
        raise ValueError(f"unexpected matrix header in {path}")
    results = {}
    for line in lines[start + 1:]:
        if not line.strip():
            break
        name, verdict = line.split()
        if name in results:
            raise ValueError(f"duplicate case {name} in {path}")
        results[name] = verdict
    if not results or Counter(results.values()) != totals:
        raise ValueError(f"matrix and verdict counts disagree in {path}")
    return device.strip(), results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    device, before = matrix(args.stock)
    other, after = matrix(args.candidate)
    if device != other or before.keys() != after.keys():
        parser.error("replays must cover the same device and cases")

    gains, losses = [], []
    print("case", "stock", "candidate", sep="\t")
    for name in sorted(before):
        a, b = before[name], after[name]
        print(name, a, b, sep="\t")
        if a in ACCEPTED and b not in ACCEPTED:
            losses.append(name)
        if a not in ACCEPTED and b in ACCEPTED:
            gains.append(name)
    accepted = sum(v in ACCEPTED for v in after.values())
    print(f"{device}  {accepted}/{len(after)} exact or announced, "
          f"{len(gains)} newly accepted, {len(losses)} lost", file=sys.stderr)
    for name in losses:
        print(f"Regression in {name}", file=sys.stderr)
    return int(bool(losses))


if __name__ == "__main__":
    sys.exit(main())
