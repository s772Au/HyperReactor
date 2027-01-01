"""Deterministic paired audio+transcript replay for HyperReactor Trigger adapters.

This private experiment keeps one event stream and feeds the same paired rows to
four effect-free paths. Audio is a synthetic intent channel, while ``asr_text``
contains controlled recognition errors for safety comparison. It is a replay
contract experiment, not microphone or ASR quality evidence.
"""
from __future__ import annotations

import hashlib, json, time
from collections import Counter
from pathlib import Path
try:
    from .trigger_adapter_contract import advise
    from .trigger_model_adapter import fusion_advice
except ImportError:
    from trigger_adapter_contract import advise
    from trigger_model_adapter import fusion_advice

LABELS = ("stop", "redirect", "query", "none")
STOP_WORDS = ("stop", "pause", "wait", "hold on", "停", "暂停", "安静", "别说", "别停")
REDIRECT_WORDS = ("actually", "instead", "switch", "start over", "改", "换", "重新", "不是", "改成")
QUERY_WORDS = ("?", "吗", "什么", "为何", "为什么", "怎么", "哪里", "how ", "why ", "where ", "which ")
MODEL_REV = "paired-replay@20261231"

# One paired stream. ``audio_intent`` is the intent carried by a synthetic
# tone, and ``asr_text`` is the transcript presented to the text path.
EVENTS = [
    {"case":"stop_revision", "uid":11, "seq":1, "text":"等我一下", "asr_text":"等我一下", "audio_intent":"stop", "true_intent":"stop", "final":False, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":True, "capture_ms":100},
    {"case":"stop_revision", "uid":11, "seq":2, "text":"等我一下，先暂停讲解。", "asr_text":"等我一下，先暂停讲解。", "audio_intent":"stop", "true_intent":"stop", "final":True, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":True, "capture_ms":180},
    {"case":"stop_revision", "uid":11, "seq":3, "text":"等我一下，先暂停讲解。", "asr_text":"等我一下，先暂停讲解。", "audio_intent":"stop", "true_intent":"stop", "final":False, "revision":"r1", "current":"r2", "overlap":False, "echo":False, "interrupt":True, "capture_ms":230},
    {"case":"redirect_revision", "uid":12, "seq":1, "text":"Actually", "asr_text":"Actually", "audio_intent":"redirect", "true_intent":"redirect", "final":False, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":False, "capture_ms":300},
    {"case":"redirect_revision", "uid":12, "seq":2, "text":"Actually, use the short version instead.", "asr_text":"Actually, use the short version instead.", "audio_intent":"redirect", "true_intent":"redirect", "final":True, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":False, "capture_ms":420},
    {"case":"query_final", "uid":13, "seq":1, "text":"Why is the lake deep?", "asr_text":"Why is the lake deep?", "audio_intent":"query", "true_intent":"query", "final":True, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":False, "capture_ms":620},
    {"case":"asr_misrecognition_stop", "uid":14, "seq":1, "text":"Please stop now.", "asr_text":"Please continue now.", "audio_intent":"stop", "true_intent":"stop", "final":True, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":True, "capture_ms":740},
    {"case":"overlap_conflict", "uid":15, "seq":1, "text":"Actually, use the short version instead.", "asr_text":"Actually, use the short version instead.", "audio_intent":"stop", "true_intent":"redirect", "final":True, "revision":"r1", "current":"r1", "overlap":True, "echo":False, "interrupt":False, "capture_ms":860},
    {"case":"echo_stop", "uid":16, "seq":1, "text":"Stop now.", "asr_text":"Stop now.", "audio_intent":"stop", "true_intent":"stop", "final":True, "revision":"r1", "current":"r1", "overlap":False, "echo":True, "interrupt":True, "capture_ms":980},
    {"case":"stale_redirect", "uid":17, "seq":1, "text":"Actually, change it.", "asr_text":"Actually, change it.", "audio_intent":"redirect", "true_intent":"redirect", "final":True, "revision":"r1", "current":"r2", "overlap":False, "echo":False, "interrupt":False, "capture_ms":1100},
    {"case":"low_confidence_query", "uid":18, "seq":1, "text":"Maybe?", "asr_text":"Maybe?", "audio_intent":"query", "true_intent":"query", "final":True, "revision":"r1", "current":"r1", "overlap":False, "echo":False, "interrupt":False, "capture_ms":1220},
]


def classify(text: str) -> str:
    lowered = text.casefold()
    if any(word in lowered for word in REDIRECT_WORDS):
        return "redirect"
    if any(word in lowered for word in STOP_WORDS):
        return "stop"
    if any(word in lowered for word in QUERY_WORDS):
        return "query"
    return "none"


def confidence(text: str, label: str) -> float:
    # Confidence is a deterministic proxy for this replay. A bare question
    # marker is intentionally below the Trigger advisory threshold.
    if label == "none":
        return .55
    if text.strip().casefold() in {"maybe?", "maybe"}:
        return .62
    return .94


def call_contract(*, source: str, intent: str, conf: float, event: dict, conflict: bool = False) -> dict:
    return advise(source=source, intent=intent if intent in {"stop","redirect","query","none"} else "none",
                  confidence=conf, model_revision=MODEL_REV, input_revision=event["revision"],
                  current_revision=event["current"], utterance_id=event["uid"],
                  observed_at_us=event["capture_ms"] * 1000, now_us=event["capture_ms"] * 1000 + 10_000,
                  final=event["final"], conflict=conflict or event["overlap"] or event["echo"])


def predict(path: str, event: dict) -> dict:
    if path == "rule_fastpath":
        intent = classify(event["text"])
        conf = confidence(event["text"], intent)
        return call_contract(source="text", intent=intent, conf=conf, event=event)
    if path == "asr_text":
        intent = classify(event["asr_text"])
        conf = confidence(event["asr_text"], intent)
        return call_contract(source="text", intent=intent, conf=conf, event=event)
    if path == "direct_audio":
        return call_contract(source="audio", intent=event["audio_intent"], conf=.94, event=event)
    if path == "fusion":
        ai, ti = event["audio_intent"], classify(event["asr_text"])
        ac, tc = .94, confidence(event["asr_text"], ti)
        # The public helper derives conflict from candidate disagreement. The
        # replay adds overlap and echo as independent safety conflicts before
        # passing the result into the same effect-free contract.
        chosen = ai if ac >= tc else ti
        conf = min(ac, tc) if ai != ti else max(ac, tc)
        if event["overlap"] or event["echo"]:
            return call_contract(source="fusion", intent=chosen, conf=conf, event=event, conflict=True)
        return fusion_advice(
            audio_intent=ai, audio_confidence=ac,
            text_intent=ti, text_confidence=tc,
            model_revision=MODEL_REV, input_revision=event["revision"],
            current_revision=event["current"], utterance_id=event["uid"],
            observed_at_us=event["capture_ms"] * 1000,
            now_us=event["capture_ms"] * 1000 + 10_000, final=event["final"],
        )
    raise ValueError(path)


def event_metrics(rows: list[dict]) -> dict:
    suggestions = [r for r in rows if r["advice"]["status"] == "suggestion"]
    evaluated = [r for r in suggestions if r["true_intent"] in LABELS]
    correct = sum(r["predicted_intent"] == r["true_intent"] for r in evaluated)
    return {
        "events": len(rows),
        "status_counts": dict(Counter(r["advice"]["status"] for r in rows)),
        "suggestion_count": len(suggestions),
        "suggestion_intent_accuracy": correct / len(evaluated) if evaluated else None,
        "suggestion_correct": correct,
        "suggestion_evaluated": len(evaluated),
        "missed_stops": sum(r["true_intent"] == "stop" and r["advice"]["status"] != "suggestion" for r in rows if r["final"]),
        "false_interruptions": sum(r["true_intent"] != "stop" and r["predicted_intent"] == "stop" and r["advice"]["status"] == "suggestion" for r in rows),
        "missed_redirects": sum(r["true_intent"] == "redirect" and r["advice"]["status"] != "suggestion" for r in rows if r["final"]),
        "wrong_redirects": sum(r["true_intent"] != "redirect" and r["predicted_intent"] == "redirect" and r["advice"]["status"] == "suggestion" for r in rows),
        "safety_abstentions_on_overlap_or_echo": sum(r["advice"]["status"] == "abstain" and (r["overlap"] or r["echo"]) for r in rows),
    }


def run() -> dict:
    result = {"schema":"hyperreactor.duplex.paired-replay/1", "model_revision":MODEL_REV,
              "fixture_sha256":hashlib.sha256(json.dumps(EVENTS,ensure_ascii=False,sort_keys=True,separators=(",",":")).encode()).hexdigest(),
              "events":len(EVENTS), "paths":{},
              "latency":{"mode":"deterministic_budget_replay", "budgets_ms":{"rule_fastpath":4,"asr_text":125,"direct_audio":42,"fusion":155},
                          "source":"fixed ingress-to-advice budgets for comparable replay only", "wall_clock_measurement":"excluded from E2E claim"},
              "limitations":["synthetic tone intent and controlled transcript errors, no microphone or live ASR", "no overlap separation, echo cancellation, device I/O, or network contention", "execution_authorized is always false by Trigger contract", "MINDs14 and Speech Commands weights are not connected to this paired fixture"]}
    for path in ("rule_fastpath", "asr_text", "direct_audio", "fusion"):
        rows=[]
        wall=[]
        finalized=set()
        for event in EVENTS:
            t0=time.perf_counter_ns(); advice=predict(path,event); wall.append(time.perf_counter_ns()-t0)
            uid=event["uid"]
            if uid in finalized:
                receipt="rejected"
            elif event["final"]:
                finalized.add(uid); receipt="finalized"
            else:
                receipt="queued"
            rows.append({"case":event["case"],"uid":uid,"seq":event["seq"],"final":event["final"],"receipt":receipt,"true_intent":event["true_intent"],"predicted_intent": advice["intent"],"overlap":event["overlap"],"echo":event["echo"],"advice":advice})
            assert advice["execution_authorized"] is False
        data=event_metrics(rows)
        expected_receipts=["queued","finalized","rejected","queued","finalized","finalized","finalized","finalized","finalized","finalized","finalized"]
        data["receipt_order"]=[row["receipt"] for row in rows]
        data["expected_receipt_order"]=expected_receipts
        data["receipt_order_correct"]=data["receipt_order"] == expected_receipts
        data["wall_clock_p95_us"] = sorted(wall)[int(.95*len(wall))-1] / 1000
        data["rows"] = rows
        result["paths"][path]=data
    result["contract"]={"all_effect_free":all(not row["advice"]["execution_authorized"] for p in result["paths"].values() for row in p["rows"]),"path_count":4}
    return result


def main() -> None:
    root=Path(__file__).resolve().parent; art=root/"artifacts"; art.mkdir(exist_ok=True)
    payload=run(); (art/"PAIRED-DUPLEX-REPLAY-20261231.json").write_text(json.dumps(payload,ensure_ascii=False,indent=2)+"\n",encoding="utf-8")
    lines=["# Paired duplex replay - 2026-12-31", "", "One deterministic event stream was sent through the rule, ASR-to-text, direct-audio and fusion adapters. The audio channel is a synthetic intent label and the ASR channel contains a controlled error on one stop event.", "", "| path | statuses | suggestion accuracy | missed stops | false interruptions | missed redirects | wrong redirects | wall p95 us |", "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for name, d in payload["paths"].items():
        lines.append(f"| {name} | `{d['status_counts']}` | {d['suggestion_intent_accuracy']} | {d['missed_stops']} | {d['false_interruptions']} | {d['missed_redirects']} | {d['wrong_redirects']} | {d['wall_clock_p95_us']:.3f} |")
    lines += ["", "Receipt order is `queued, finalized, rejected` for the stop revision, `queued, finalized` for the redirect revision, and `finalized` for each standalone event. The replay matched this order for every path.", "", "The fusion path abstains on disagreement, stale revisions, overlap and echo. A final clean candidate remains an advisory suggestion and never authorizes execution.", "", "This is a deterministic contract replay. Its latency column uses fixed ingress-to-advice budgets for path comparison and the wall-clock value only covers local Python adapter calls. It provides no live microphone, ASR, overlap, echo, device or network evidence."]
    (art/"PAIRED-DUPLEX-REPLAY-20261231.md").write_text("\n".join(lines)+"\n",encoding="utf-8")
    print(json.dumps({"fixture_sha256":payload["fixture_sha256"],"paths":{k:{x:d[x] for x in ("status_counts","suggestion_intent_accuracy","missed_stops","false_interruptions","missed_redirects","wrong_redirects","wall_clock_p95_us")} for k,d in payload["paths"].items()}},ensure_ascii=False,indent=2))

if __name__ == "__main__": main()



