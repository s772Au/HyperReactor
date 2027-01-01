"""Effect-free model advice contract for Ring2/Program Trigger integration."""
from __future__ import annotations
import json, time
from dataclasses import dataclass, asdict

SCHEMA="hyperreactor.trigger.model-advice/1"
LABELS={"stop","redirect","query","none","hold"}

@dataclass(frozen=True)
class Advice:
 schema: str
 status: str
 source: str
 intent: str
 confidence: float
 model_revision: str
 input_revision: str
 utterance_id: int
 observed_at_us: int
 execution_authorized: bool
 reason: str

def advise(*, source: str, intent: str, confidence: float, model_revision: str,
           input_revision: str, current_revision: str, utterance_id: int,
           observed_at_us: int, now_us: int, final: bool, max_age_us: int=100_000,
           threshold: float=.80, conflict: bool=False) -> dict:
 if source not in {"text","audio","fusion","vision","motion"} or intent not in LABELS:
  raise ValueError("unsupported source or intent")
 if not isinstance(model_revision,str) or not model_revision or not isinstance(input_revision,str) or not input_revision:
  raise ValueError("revisions are required")
 if type(utterance_id) is not int or utterance_id <= 0 or type(observed_at_us) is not int or observed_at_us < 0:
  raise ValueError("invalid utterance identity or timestamp")
 if not isinstance(confidence, (int, float)) or isinstance(confidence, bool) or not 0.0 <= confidence <= 1.0:
  raise ValueError("confidence outside [0,1]")
 age=max(0, now_us-observed_at_us)
 status="suggestion"; reason="candidate"
 if not final: status,reason="defer","partial transcript is not a final input"
 elif input_revision != current_revision: status,reason="abstain","input revision is stale"
 elif age > max_age_us: status,reason="abstain","input age exceeded freshness bound"
 elif conflict: status,reason="abstain","text and audio candidates conflict"
 elif confidence < threshold: status,reason="abstain","confidence below advisory threshold"
 return asdict(Advice(SCHEMA,status,source,intent,float(confidence),model_revision,input_revision,utterance_id,observed_at_us,False,reason))

def run_contract_tests():
 now=1_000_000
 cases=[
  advise(source="text",intent="stop",confidence=.97,model_revision="distilbert@local",input_revision="r1",current_revision="r1",utterance_id=1,observed_at_us=now-10_000,now_us=now,final=True),
  advise(source="audio",intent="redirect",confidence=.95,model_revision="whisper@local",input_revision="r1",current_revision="r1",utterance_id=2,observed_at_us=now-10_000,now_us=now,final=False),
  advise(source="fusion",intent="stop",confidence=.99,model_revision="fusion@local",input_revision="r0",current_revision="r1",utterance_id=3,observed_at_us=now-10_000,now_us=now,final=True),
  advise(source="fusion",intent="none",confidence=.99,model_revision="fusion@local",input_revision="r1",current_revision="r1",utterance_id=4,observed_at_us=now-10_000,now_us=now,final=True,conflict=True),
  advise(source="motion",intent="hold",confidence=.55,model_revision="motion@local",input_revision="r1",current_revision="r1",utterance_id=5,observed_at_us=now-10_000,now_us=now,final=True),
  advise(source="text",intent="query",confidence=.91,model_revision="distilbert@local",input_revision="r1",current_revision="r1",utterance_id=6,observed_at_us=now-200_000,now_us=now,final=True),
 ]
 assert cases[0]["status"]=="suggestion" and cases[0]["execution_authorized"] is False
 assert [x["status"] for x in cases[1:]]==["defer","abstain","abstain","abstain","abstain"]
 return {"schema":SCHEMA,"cases":cases,"all_effect_free":all(not x["execution_authorized"] for x in cases)}

if __name__=="__main__": print(json.dumps(run_contract_tests(),ensure_ascii=False,indent=2))
