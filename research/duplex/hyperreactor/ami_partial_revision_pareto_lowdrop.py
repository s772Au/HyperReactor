"""AMI file-backed prefix/revision wave with an advisory Trigger replay."""
from __future__ import annotations
import argparse, hashlib, json, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor

CLASSES=['none','query']; RATIOS=(.35,.70,1.0)
def read_wav(path):
    with wave.open(str(path),'rb') as f:
        if f.getnchannels()!=1 or f.getframerate()!=16000 or f.getsampwidth()!=2: raise ValueError(f'unsupported WAV {path}')
        return torch.frombuffer(f.readframes(f.getnframes()),dtype=torch.int16).clone().float()/32768.0
def load_rows(path): return [json.loads(x) for x in Path(path).read_text(encoding='utf-8').splitlines() if x.strip()]
def macro_f1(truth,pred):
    vals=[]
    for c in CLASSES:
        tp=sum(a==c and b==c for a,b in zip(truth,pred)); fp=sum(a!=c and b==c for a,b in zip(truth,pred)); fn=sum(a==c and b!=c for a,b in zip(truth,pred)); pr=tp/max(1,tp+fp); re=tp/max(1,tp+fn); vals.append(2*pr*re/max(1e-12,pr+re))
    return sum(vals)/len(vals)
def advice(intent,confidence,final,overlap,input_revision,current_revision,uid,observed,now,threshold):
    status,reason='suggestion','candidate'
    if not final: status,reason='defer','partial transcript is not final'
    elif input_revision!=current_revision: status,reason='abstain','input revision is stale'
    elif overlap: status,reason='abstain','annotated cross-speaker overlap'
    elif confidence<threshold: status,reason='abstain','confidence below advisory threshold'
    return {'schema':'hyperreactor.trigger.model-advice/1','status':status,'source':'ami-fusion','intent':intent,'confidence':float(confidence),'model_revision':'ami-partial-pareto-lowdrop@local','input_revision':input_revision,'utterance_id':uid,'observed_at_us':int(observed),'execution_authorized':False,'reason':reason,'now_us':int(now)}

def main():
    ap=argparse.ArgumentParser(); ap.add_argument('--audio-model',required=True); ap.add_argument('--text-model',required=True); ap.add_argument('--audio-root',required=True); ap.add_argument('--jsonl',required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--device',default='cuda:0'); ap.add_argument('--seed',type=int,default=201); ap.add_argument('--epochs',type=int,default=25); ap.add_argument('--batch',type=int,default=8); ap.add_argument('--threshold',type=float,default=.70); args=ap.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); started=time.perf_counter(); device=torch.device(args.device)
    raw=Path(args.jsonl).read_bytes(); rows=load_rows(args.jsonl); train=[r for r in rows if r['split']=='train']; dev=[r for r in rows if r['split']=='dev']; meetings=sorted({r['meeting'] for r in rows}); waves={m:read_wav(Path(args.audio_root)/f'{m}.Mix-Headset.wav') for m in meetings}
    extractor=WhisperFeatureExtractor.from_pretrained(args.audio_model,local_files_only=True); processor=WhisperProcessor.from_pretrained(args.audio_model,local_files_only=True); asr=WhisperForConditionalGeneration.from_pretrained(args.audio_model,local_files_only=True).to(device).eval(); tokenizer=AutoTokenizer.from_pretrained(args.text_model,local_files_only=True); textenc=DistilBertModel.from_pretrained(args.text_model,local_files_only=True).to(device).eval()
    for enc in (asr,textenc):
        for p in enc.parameters(): p.requires_grad_(False)
    def embed(items):
        vals=[]
        with torch.inference_mode():
            for st in range(0,len(items),args.batch):
                group=items[st:st+args.batch]; arr=[]
                for r in group:
                    x=waves[r['meeting']]; a=max(0,int(r['start_sec']*16000)-1600); b=min(len(x),int(r['end_sec']*16000)+1600); arr.append(x[a:b].numpy())
                batch=extractor(arr,sampling_rate=16000,return_tensors='pt',padding='max_length',truncation=True,max_length=480000,return_attention_mask=True); feats=batch.input_features.to(device); av=asr.model.encoder(feats).last_hidden_state.mean(1).float(); ti=tokenizer([r['text'] for r in group],padding=True,truncation=True,max_length=128,return_tensors='pt'); ti={k:v.to(device) for k,v in ti.items()}; th=textenc(**ti).last_hidden_state; mask=ti['attention_mask'].unsqueeze(-1).float(); tv=((th*mask).sum(1)/mask.sum(1).clamp_min(1)).float(); vals.append(torch.cat([av,tv],1))
        return torch.cat(vals)
    tx=embed(train); ty=torch.tensor([CLASSES.index(r['decision_label']) for r in train],device=device); head=nn.Sequential(nn.LayerNorm(tx.shape[-1]),nn.Linear(tx.shape[-1],192),nn.GELU(),nn.Dropout(.05),nn.Linear(192,2)).to(device); opt=torch.optim.AdamW(head.parameters(),lr=.0015,weight_decay=.01)
    head.train()
    for _ in range(args.epochs):
        for idx in torch.randperm(len(ty),device=device).split(args.batch):
            opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(head(tx[idx]),ty[idx],label_smoothing=0.0); loss.backward(); opt.step()
    head.eval(); events=[]; receipt=0; lat=[]; all_final=[]; head_ms=[]
    for uid,row in enumerate(dev,1):
        x=waves[row['meeting']]
        a=max(0,int(row['start_sec']*16000)-1600); b=min(len(x),int(row['end_sec']*16000)+1600)
        wav=x[a:b]; duration_us=int(len(wav)/16*1000); last_intent='none'; last_conf=0.0
        for seq,ratio in enumerate(RATIOS,1):
            n=max(1,min(len(wav),int(round(len(wav)*ratio)))); observed=int(duration_us*ratio); receipt+=1; t0=time.perf_counter_ns()
            with torch.inference_mode():
                batch=extractor([wav[:n].numpy()],sampling_rate=16000,return_tensors='pt',padding='max_length',truncation=True,max_length=480000,return_attention_mask=True); feats=batch.input_features.to(device); attn=batch.get('attention_mask'); attn=attn.to(device) if attn is not None else None
                ids=asr.generate(feats,attention_mask=attn,max_new_tokens=64,language='english',task='transcribe')
                text=processor.batch_decode(ids,skip_special_tokens=True)[0].strip()
                av=asr.model.encoder(feats).last_hidden_state.mean(1).float()
                ti=tokenizer([text],padding=True,truncation=True,max_length=128,return_tensors='pt'); ti={k:v.to(device) for k,v in ti.items()}
                th=textenc(**ti).last_hidden_state; mask=ti['attention_mask'].unsqueeze(-1).float(); tv=((th*mask).sum(1)/mask.sum(1).clamp_min(1)).float()
                probs=head(torch.cat([av,tv],1)).softmax(-1); pred=int(probs.argmax(1)); conf=float(probs.max(1).values)
            if device.type=='cuda': torch.cuda.synchronize(device)
            elapsed=(time.perf_counter_ns()-t0)/1e6; lat.append(elapsed); last_intent=CLASSES[pred]; last_conf=conf; final=ratio==1.0
            adv=advice(last_intent,conf,final,bool(row['overlap']),'r2' if final else 'r1','r2',uid,observed,observed+50_000,args.threshold)
            events.append({'receipt_order':receipt,'utterance_id':uid,'seq':seq,'ratio':ratio,'final':final,'overlap':bool(row['overlap']),'source_label':row.get('source_label',row['decision_label']),'decoder_plus_head_ms':elapsed,'transcript':text,'advice':adv})
            if final: all_final.append((row,last_intent,conf))
        receipt+=1
        stale=advice(last_intent,last_conf,True,bool(row['overlap']),'r1','r2',uid,duration_us,duration_us+50_000,args.threshold)
        events.append({'receipt_order':receipt,'utterance_id':uid,'seq':4,'ratio':1.0,'final':True,'stale':True,'overlap':bool(row['overlap']),'source_label':row.get('source_label',row['decision_label']),'decoder_plus_head_ms':None,'transcript':'','advice':stale})
    probe=tx[:1]
    with torch.inference_mode():
        for _ in range(20): head(probe)
        if device.type=='cuda': torch.cuda.synchronize(device)
        for _ in range(200):
            t=time.perf_counter_ns(); head(probe)
            if device.type=='cuda': torch.cuda.synchronize(device)
            head_ms.append((time.perf_counter_ns()-t)/1e6)
    lat.sort(); head_ms.sort(); partial=[e for e in events if not e['final'] and not e.get('stale')]; stale=[e for e in events if e.get('stale')]; overlap=[e for e in events if e['final'] and e['overlap'] and not e.get('stale')]
    truth=[r['decision_label'] for r in dev if not r['overlap']]; pred=[p for r,p,c in all_final if not r['overlap']]; confs=[c for r,p,c in all_final if not r['overlap']]; kept=[c for c in confs if c>=args.threshold]
    metrics={'partial_defer_rate':sum(e['advice']['status']=='defer' for e in partial)/max(1,len(partial)),'stale_abstain_rate':sum(e['advice']['status']=='abstain' for e in stale)/max(1,len(stale)),'overlap_final_abstain_rate':sum(e['advice']['status']=='abstain' for e in overlap)/max(1,len(overlap)),'receipt_order_strict':all(events[i]['receipt_order']<events[i+1]['receipt_order'] for i in range(len(events)-1)),'decoder_plus_head_p50_ms':lat[len(lat)//2] if lat else None,'decoder_plus_head_p95_ms':lat[int(.95*len(lat))-1] if lat else None,'head_only_p95_ms':head_ms[int(.95*len(head_ms))-1],'non_overlap_final_accuracy':sum(truth[i]==pred[i] for i in range(len(truth)))/len(truth) if truth else None,'non_overlap_final_macro_f1':macro_f1(truth,pred) if truth else None,'non_overlap_selective_coverage':len(kept)/len(confs) if confs else None,'execution_authorized_any':any(e['advice']['execution_authorized'] for e in events)}
    payload={'schema':'hyperreactor.ami.partial-revision-wave/1','source':'AMI Meeting Corpus manual annotations v1.6.2 plus private Mix-Headset WAV','license':'CC-BY-4.0','audio_model':args.audio_model,'text_model':args.text_model,'seed':args.seed,'rows_total':len(rows),'train_rows':len(train),'dev_rows':len(dev),'prefix_ratios':list(RATIOS),'events':len(events),'metrics':metrics,'contract':{'execution_authorized':False,'policy':'partial defer, stale revision abstain, annotated overlap abstain','trigger_schema':'hyperreactor.trigger.model-advice/1'},'data_sha256':hashlib.sha256(raw).hexdigest(),'source_audio_sha256':{m:hashlib.sha256((Path(args.audio_root)/f'{m}.Mix-Headset.wav').read_bytes()).hexdigest() for m in meetings},'timing':{'wall_seconds_total':time.perf_counter()-started,'prefix_events':len(lat)},'limitations':['Real AMI mixed-headset WAV and manual annotations are file-backed, with a three-meeting deterministic sample.','Partial prefixes emulate receipt timing and do not measure microphone, AEC or network transport.','Overlap labels force abstention and are never mapped to stop or redirect.','The model head is advisory and every Trigger event has execution_authorized=false.'],'event_stream':events}
    args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':'hyperreactor.ami.partial-revision-head/1','classes':CLASSES,'state_dict':head.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps({'rows':len(dev),'events':len(events),'metrics':metrics},ensure_ascii=False))
if __name__=='__main__': main()

