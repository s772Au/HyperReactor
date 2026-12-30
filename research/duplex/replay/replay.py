"""Simulate a serial recognizer and an independent advice worker at 16 kHz."""
import argparse
import json
import sys


LIMIT = 1 << 20
SAMPLE_NS = 62_500
MAX_SAMPLES = 30 * 16_000
MAX_SERVICE_NS = 120 * 10**9


def require(condition):
    if not condition:
        raise ValueError("invalid replay")


def fields(value, names):
    require(type(value) is dict and value.keys() == set(names.split()))


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs))
    return obj


def duration(value, scale):
    require(type(value) is int and 0 <= value <= MAX_SERVICE_NS // scale)
    return value * scale


def validate(turn):
    fields(turn, "setup_us frames")
    frames = turn["frames"]
    require(type(frames) is list and 1 <= len(frames) <= 256)
    previous = 0
    for index, frame in enumerate(frames):
        fields(frame, "end_sample speech_us advice_ns text final")
        last = index == len(frames) - 1
        require(frame["final"] is last)
        end = frame["end_sample"]
        require(type(end) is int and 0 < end <= MAX_SAMPLES)
        # A separate final marker may close a partial at the same offset.
        require(end > previous or (last and end == previous))
        previous = end
        text = frame["text"]
        require(type(text) is str and (not last or text.strip()))
        text.encode("utf-8", "strict")


def replay(turn, *, latest_speech=False):
    validate(turn)
    frames = turn["frames"]
    heard = duration(turn["setup_us"], 1000)
    free = 0
    timeline = []
    for index, frame in enumerate(frames):
        capture = frame["end_sample"] * SAMPLE_NS
        speech = duration(frame["speech_us"], 1000)
        cost = duration(frame["advice_ns"], 1)
        deadline = None if frame["final"] else frames[index + 1]["end_sample"] * SAMPLE_NS
        # A cumulative request can replace a waiting one, even on a tie.
        # Neither worker is preempted. Only work that starts advances its clock.
        decode = max(heard, capture)
        if latest_speech and deadline is not None and decode >= deadline:
            timeline.append(dict(capture_ns=capture, heard_ns=None, ready_ns=None, status="coalesced"))
            continue
        heard = decode + speech
        start = max(heard, free)
        if deadline is not None and start >= deadline:
            ready = None
            status = "skipped"
        else:
            # A score already in flight still occupies the worker.
            ready = free = start + cost
            status = "stale" if deadline is not None and ready >= deadline else "delivered"
        timeline.append(dict(capture_ns=capture, heard_ns=heard, ready_ns=ready, status=status))
    return dict(frames=timeline, final_lag_ns=free - capture)


def revision_pair(frames, timeline):
    # An earlier delivery cannot stand in for a lost correction. The
    # two-line consumer has no field for missing or stale revisions.
    require(len(frames) >= 2 and timeline[-2]["status"] == "delivered")
    lines = [frame["text"] for frame in frames[-2:]]
    for text in lines:
        require(text.strip() and len(text) <= 128)
        require(not any(
            ord(c) < 32 or 127 <= ord(c) <= 159 or c in "\u2028\u2029" for c in text
        ))
    return lines


def render(source, finals, revision=None, *, latest_speech=False):
    raw = source.read(LIMIT + 1)
    require(len(raw) <= LIMIT)
    try:
        turns = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
    except RecursionError as error:
        raise ValueError("invalid nesting") from error
    require(type(turns) is list and 1 <= len(turns) <= 8)
    reports = [replay(turn, latest_speech=latest_speech) for turn in turns]
    if revision is not None:
        require(not finals and type(revision) is int and 1 <= revision <= len(turns))
        selected = revision - 1
        return revision_pair(turns[selected]["frames"], reports[selected]["frames"])
    if finals:
        return [turn["frames"][-1]["text"] for turn in turns]
    return reports


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--latest-speech", action="store_true",
                        help="recognize only the latest waiting capture (independent cumulative audio)")
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--finals", action="store_true", help="write only the final transcript array")
    output.add_argument("--revision-pair", type=int, action="append", metavar="TURN",
                        help="write a delivered partial immediately preceding the final, then the final (1-based turn)")
    args = parser.parse_args()
    revision = None
    if args.revision_pair:
        if len(args.revision_pair) != 1 or args.revision_pair[0] not in range(1, 9):
            parser.error("select exactly one turn from 1 to 8")
        revision = args.revision_pair[0]
    try:
        result = render(sys.stdin.buffer, args.finals, revision, latest_speech=args.latest_speech)
    except (ValueError, OSError):
        print("invalid replay input", file=sys.stderr)
        return 2
    if revision is None:
        data = json.dumps(result, ensure_ascii=False, separators=(",", ":"))
    else:
        data = "\n".join(result)
    sys.stdout.buffer.write(data.encode("utf-8") + b"\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
