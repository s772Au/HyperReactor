"""Replay matched corrections and quotations through the duplex_intent Host."""
import argparse
from dataclasses import dataclass
import json
import math
from pathlib import Path
import subprocess
import unicodedata

from fit import LABELS, MAX_CHARS, normalize

MAX_PAIRS = 64
MAX_BYTES = 64 * 1024


@dataclass(frozen=True)
class Pair:
    first: str
    second: str
    partial: str
    correction: str
    quotation: str


def cases(data, *, link_last=False):
    if not data or len(data) > MAX_BYTES:
        raise ValueError("expected 1 to 65536 bytes of UTF-8 pairs")
    lines = data.decode("utf-8").replace("\r\n", "\n").removesuffix("\n").split("\n")
    if len(lines) > MAX_PAIRS:
        raise ValueError("expected at most 64 pairs")
    result = []
    seen = set()
    for i, line in enumerate(lines, 1):
        fields = line.split("\t")
        if len(fields) != 6 or any(
            unicodedata.category(c) in {"Cc", "Zl", "Zp"} for s in fields for c in s
        ):
            raise ValueError(f"row {i} needs six control-free fields")
        first, second, a, replace, quote, b = fields
        if first not in LABELS or second not in LABELS or first == second:
            raise ValueError(f"row {i} needs two different intent labels")
        if not all(map(normalize, (a, replace, quote, b))) or normalize(a) == normalize(b):
            raise ValueError(f"row {i} needs two distinct requests and two spoken links")
        if link_last:
            partial = f"{a} {b}"
            change, keep = (f"{partial} {link}" for link in (replace, quote))
        else:
            partial = a
            change, keep = (f"{a} {link} {b}" for link in (replace, quote))
        for text in (change, keep):
            key = normalize(text)
            if len(text) > MAX_CHARS or not key or key in seen:
                raise ValueError(f"row {i} has a long, unsupported or duplicate final turn")
            seen.add(key)
        result.append(Pair(first, second, partial, change, keep))
    return result


def unique_object(entries):
    obj = dict(entries)
    if len(obj) != len(entries):
        raise ValueError("duplicate receipt field")
    return obj


def advice(output, scored):
    lines = output.decode("utf-8").splitlines()
    if len(lines) != (2 if scored else 1):
        raise ValueError("unexpected number of replay records")
    receipt = json.loads(lines[0], object_pairs_hook=unique_object)
    if (
        not isinstance(receipt, dict)
        or set(receipt) != {"advice", "committed", "cancelled", "effects"}
        or type(receipt["committed"]) is not int or receipt["committed"] != 2
        or type(receipt["effects"]) is not int or receipt["effects"] != 0
        or receipt["cancelled"] != [11] or type(receipt["cancelled"][0]) is not int
    ):
        raise ValueError("unexpected Host outcome")
    answer = receipt["advice"]
    if scored:
        score = json.loads(lines[1], object_pairs_hook=unique_object)
        if not isinstance(score, dict) or set(score) != {"candidate", "probability"}:
            raise ValueError("invalid score record")
        p = score["probability"]
        if (
            score["candidate"] not in LABELS or answer not in ("defer", score["candidate"])
            or type(p) not in (float, int) or not 0 <= p <= 1 or not math.isfinite(p)
        ):
            raise ValueError("score and advice disagree")
    elif answer != "defer":
        raise ValueError("unexpected advice without weights")
    return answer


def replay(host, weights, partial, final):
    command = [host] + ([weights] if weights is not None else []) + ["--revisions"]
    ran = subprocess.run(
        command, input=f"{partial}\n{final}\n".encode("utf-8"),
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True, timeout=10,
    )
    return advice(ran.stdout, weights is not None)


def evaluate(pairs, submit):
    counts = dict(pairs=len(pairs), both_correct=0, both_first=0, both_second=0)
    for name in ("correction", "quotation"):
        counts[name] = dict(correct=0, wrong=0, deferred=0)
    for pair in pairs:
        change = submit(pair.partial, pair.correction)
        keep = submit(pair.partial, pair.quotation)
        counts["both_correct"] += int(change == pair.second and keep == pair.first)
        counts["both_first"] += int(change == keep == pair.first)
        counts["both_second"] += int(change == keep == pair.second)
        for name, answer, truth in (
            ("correction", change, pair.second), ("quotation", keep, pair.first)
        ):
            outcome = "deferred" if answer == "defer" else "correct" if answer == truth else "wrong"
            counts[name][outcome] += 1
    return counts


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("host", type=Path, help="path to your built duplex_intent executable")
    args.add_argument("suite", type=Path, help="UTF-8 pairs TSV")
    args.add_argument("--weights", type=Path)
    args.add_argument(
        "--link-last", action="store_true",
        help="queue both requests and append the spoken link only in the final transcript",
    )
    ns = args.parse_args()
    try:
        with ns.suite.open("rb") as f:
            pairs = cases(f.read(MAX_BYTES + 1), link_last=ns.link_last)
        host = ns.host.resolve(strict=True)
        weights = ns.weights.resolve(strict=True) if ns.weights else None
        counts = evaluate(pairs, lambda a, b: replay(host, weights, a, b))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        args.exit(1, f"Pair replay failed ({error})\n")
    print(json.dumps(counts))


if __name__ == "__main__":
    main()
