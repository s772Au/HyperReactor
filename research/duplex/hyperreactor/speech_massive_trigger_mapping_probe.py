from __future__ import annotations
import hashlib,json
from pathlib import Path

LABELS = [
"alarm_query","alarm_remove","alarm_set","audio_volume_down","audio_volume_mute","audio_volume_other","audio_volume_up","calendar_query","calendar_remove","calendar_set","cooking_query","cooking_recipe","datetime_convert","datetime_query","email_addcontact","email_query","email_querycontact","email_sendemail","general_greet","general_joke","general_quirky","iot_cleaning","iot_coffee","iot_hue_lightchange","iot_hue_lightdim","iot_hue_lightoff","iot_hue_lighton","iot_hue_lightup","iot_wemo_off","iot_wemo_on","lists_createoradd","lists_query","lists_remove","music_dislikeness","music_likeness","music_query","music_settings","news_query","play_audiobook","play_game","play_music","play_podcasts","play_radio","qa_currency","qa_definition","qa_factoid","qa_maths","qa_stock","recommendation_events","recommendation_locations","recommendation_movies","social_post","social_query","takeaway_order","takeaway_query","transport_query","transport_taxi","transport_ticket","transport_traffic","weather_query"
]
POLICY = ("stop","redirect","query","none")

def inspect(label: str) -> dict:
    # These categories are deliberately conservative. A domain action or a
    # domain-specific question cannot authorize a conversational Trigger.
    if label.endswith("_query"):
        return {"candidate":"query","decision":"reject","reason":"domain-specific query, not a user question about the active HyperReactor turn"}
    if label in {"audio_volume_mute","audio_volume_down","audio_volume_up","play_music","play_podcasts","play_radio","play_audiobook","play_game","iot_hue_lightoff","iot_wemo_off"}:
        return {"candidate":"stop","decision":"reject","reason":"object-level media or device action, not a request to stop the active Trigger"}
    if label in {"audio_volume_other","iot_hue_lightchange","iot_hue_lightdim","iot_hue_lighton","iot_hue_lightup","iot_wemo_on","calendar_set","calendar_remove","email_sendemail","lists_createoradd","lists_remove","takeaway_order","transport_taxi","transport_ticket"}:
        return {"candidate":"redirect","decision":"reject","reason":"object-level command has no evidence of correcting a prior conversational instruction"}
    if label in {"general_greet","general_joke","general_quirky"}:
        return {"candidate":"none","decision":"reject","reason":"social or general utterance is not a verified no-trigger policy example"}
    return {"candidate":None,"decision":"reject","reason":"no independently authored HyperReactor policy mapping"}

def run():
    rows=[{"source_intent":x,**inspect(x)} for x in LABELS]
    return {
      "schema":"hyperreactor.speech-massive.trigger-mapping-probe/1",
      "dataset":"FBK-MT/Speech-MASSIVE train_115 label inventory",
      "dataset_revision":"ff792febc16187a21e5bca38fb02a55daf91dc05",
      "license":"CC-BY-NC-SA-4.0 research-only",
      "policy_labels":list(POLICY),
      "source_label_count":len(LABELS),
      "source_labels_sha256":hashlib.sha256("\n".join(LABELS).encode()).hexdigest(),
      "mapped_count":0,
      "rejected_count":len(rows),
      "promotion":"reject mapping and do not train a HyperReactor policy head from these labels",
      "reason":"Speech-MASSIVE intents describe domain tasks. They do not provide independently authored conversational stop, redirect, query or none labels.",
      "rows":rows,
      "limitations":["label-name inspection is not a substitute for utterance-level semantic annotation","no source label grants execution authority","a future mapped corpus needs independent HyperReactor turns and review"]
    }

def main():
    root=Path(__file__).resolve().parent; out=root/'artifacts'; out.mkdir(exist_ok=True)
    payload=run(); (out/'SPEECH-MASSIVE-TRIGGER-MAPPING-PROBE-20270101.json').write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8')
    lines=['# Speech-MASSIVE trigger mapping probe — 2027-01-01','',f"The pinned Speech-MASSIVE inventory contains {len(LABELS)} domain intents. A conservative review rejected all mappings to HyperReactor `stop`, `redirect`, `query` and `none`.",'','| result | count |','| --- | ---: |',f"| source intents | {len(LABELS)} |",f"| accepted mappings | 0 |",f"| rejected mappings | {len(LABELS)} |",'', 'The labels ending in `_query` are domain-specific questions. Media, device and transport labels are object-level commands. General/social labels do not prove a no-trigger policy. None of these categories independently authorizes a conversational Trigger decision.','', 'The dataset is CC-BY-NC-SA-4.0. This probe does not train or promote a policy head. Independently authored HyperReactor turns remain required for a real stop/redirect/query/none corpus.']
    (out/'SPEECH-MASSIVE-TRIGGER-MAPPING-PROBE-20270101.md').write_text('\n'.join(lines)+'\n',encoding='utf-8')
    print(json.dumps({"mapped_count":0,"rejected_count":len(LABELS),"source_labels_sha256":payload["source_labels_sha256"]},ensure_ascii=False))
if __name__=='__main__': main()

