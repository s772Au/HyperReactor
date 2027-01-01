"""Train a frozen Whisper-tiny + DistilBERT head on real AMI meeting turns.

Labels are conservative. Manual AMI elicitation acts become query, inform/backchannel/stall
become none. Other dialogue acts remain excluded. Any annotated cross-speaker overlap is
forced to abstain in the Trigger replay, so the model never treats overlap as a stop or
redirect command.
"""
from __future__ import annotations
import argparse, hashlib, json, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperModel

CLASSES=['none','query']

def load_waves(root: Path, meetings):
    out={}
    for meeting in meetings:
        p=root/meeting/'audio'/f'{meeting}.Mix-Headset.wav'
        with wave.open(str(p),'rb') as f:
            if f.getnchannels()!=1 or f.getframerate()!=16000 or f.getsampwidth()!=2:
                raise ValueError(f'unsupported wav {p}')
            data=f.readframes(f.getnframes())
        out[meeting]=torch.frombuffer(data,dtype=torch.int16).clone().float()/32768.0
    return out

def macro_f1(truth,pred):
    scores=[]
    for c in CLASSES:
        tp=sum(a==c and b==c for a,b in zip(truth,pred)); fp=sum(a!=c and b==c for a,b in zip(truth,pred)); fn=sum(a==c and b!=c for a,b in zip(truth,pred))
        pr=tp/max(1,tp+fp); re=tp/max(1,tp+fn); scores.append(2*pr*re/max(1e-12,pr+re))
    return sum(scores)/len(scores)

def main():
    p=argparse.ArgumentParser(); p.add_argument('--audio-model',required=True); p.add_argument('--text-model',required=True); p.add_argument('--audio-root',required=True); p.add_argument('--jsonl',required=True); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,default=91); p.add_argument('--epochs',type=int,default=35); p.add_argument('--batch',type=int,default=8); p.add_argument('--threshold',type=float,default=.70); args=p.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); device=torch.device(args.device); started=time.perf_counter()
    raw=Path(args.jsonl).read_bytes(); rows=[json.loads(x) for x in raw.decode('utf-8').splitlines() if x.strip()]
    train=[r for r in rows if r['split']=='train']; dev=[r for r in rows if r['split']=='dev']
    meetings=sorted({r['meeting'] for r in rows}); waves=load_waves(Path(args.audio_root),meetings)
    extractor=WhisperFeatureExtractor.from_pretrained(args.audio_model,local_files_only=True); audio=WhisperModel.from_pretrained(args.audio_model,local_files_only=True).to(device).eval(); tokenizer=AutoTokenizer.from_pretrained(args.text_model,local_files_only=True); textenc=DistilBertModel.from_pretrained(args.text_model,local_files_only=True).to(device).eval()
    for enc in [audio,textenc]:
        for q in enc.parameters(): q.requires_grad_(False)
    def embed(items):
        vals=[]
        with torch.inference_mode():
            for st in range(0,len(items),args.batch):
                group=items[st:st+args.batch]; waves_batch=[]
                for r in group:
                    x=waves[r['meeting']]; a=max(0,int(float(r['start_sec'])*16000)-1600); b=min(len(x),int(float(r['end_sec'])*16000)+1600); clip=x[a:b]
                    if len(clip)==0: clip=torch.zeros(1600)
                    waves_batch.append(clip.numpy())
                ai=extractor(waves_batch,sampling_rate=16000,return_tensors='pt').input_features.to(device); ah=audio.encoder(ai).last_hidden_state.mean(1).float()
                ti=tokenizer([r['text'] for r in group],padding=True,truncation=True,max_length=128,return_tensors='pt'); ti={k:v.to(device) for k,v in ti.items()}; th=textenc(**ti).last_hidden_state; mask=ti['attention_mask'].unsqueeze(-1).float(); th=((th*mask).sum(1)/mask.sum(1).clamp_min(1)).float(); vals.append(torch.cat([ah,th],dim=-1))
        return torch.cat(vals)
    tx,dx=embed(train),embed(dev); ty=torch.tensor([CLASSES.index(r['decision_label']) for r in train],device=device); dy=torch.tensor([CLASSES.index(r['decision_label']) for r in dev],device=device)
    head=nn.Sequential(nn.LayerNorm(tx.shape[-1]),nn.Linear(tx.shape[-1],192),nn.GELU(),nn.Dropout(.10),nn.Linear(192,2)).to(device); weights=torch.tensor([1.0,float((ty==0).sum().item()/max(1,(ty==1).sum().item()))],device=device); opt=torch.optim.AdamW(head.parameters(),lr=.002,weight_decay=.02)
    for _ in range(args.epochs):
        for idx in torch.randperm(len(ty),device=device).split(32):
            opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(head(tx[idx]),ty[idx],weight=weights,label_smoothing=.02); loss.backward(); opt.step()
    with torch.inference_mode(): probs=head(dx).softmax(-1); pred=probs.argmax(1).cpu().tolist(); conf=probs.max(1).values.cpu().tolist()
    truth=[r['decision_label'] for r in dev]; pred_labels=[CLASSES[i] for i in pred]
    non=[i for i,r in enumerate(dev) if not r['overlap']]; ov=[i for i,r in enumerate(dev) if r['overlap']]; kept=[i for i in non if conf[i]>=args.threshold]
    def acc(ix): return sum(truth[i]==pred_labels[i] for i in ix)/len(ix) if ix else None
    confusion=[[sum(truth[i]==a and pred_labels[i]==b for i in range(len(dev))) for b in CLASSES] for a in CLASSES]
    # Head-only latency
    probe=dx[:1]
    for _ in range(20): head(probe)
    if device.type=='cuda': torch.cuda.synchronize(device)
    ts=[]
    for _ in range(200):
        t=time.perf_counter_ns(); head(probe)
        if device.type=='cuda': torch.cuda.synchronize(device)
        ts.append(time.perf_counter_ns()-t)
    ts.sort();
    payload={'schema':'hyperreactor.ami-real-duplex-frozen-head/1','source':'AMI manual annotations v1.6.2 plus Mix-Headset WAV','license':'CC BY 4.0','audio_model':args.audio_model,'text_model':args.text_model,'seed':args.seed,'rows_total':len(rows),'train_rows':len(train),'dev_rows':len(dev),'classes':CLASSES,'meeting_split':{'train':sorted({r['meeting'] for r in train}),'dev':sorted({r['meeting'] for r in dev})},'metrics':{'all_accuracy':acc(range(len(dev))),'all_macro_f1':macro_f1(truth,pred_labels),'non_overlap_rows':len(non),'non_overlap_accuracy':acc(non),'overlap_rows':len(ov),'overlap_forced_abstain_rate':1.0,'threshold':args.threshold,'selective_rows':len(kept),'selective_coverage_over_non_overlap':len(kept)/len(non) if non else None,'selective_accuracy':acc(kept),'confusion':confusion,'p95_ms_head_only':ts[int(.95*len(ts))-1]/1e6},'contract':{'query_or_none_only':True,'overlap_status':'abstain','stop_mapping':'none','redirect_mapping':'none','execution_authorized':False},'data_sha256':hashlib.sha256(raw).hexdigest(),'source_audio_sha256':{m:hashlib.sha256((Path(args.audio_root)/m/'audio'/f'{m}.Mix-Headset.wav').read_bytes()).hexdigest() for m in meetings},'train_seconds':time.perf_counter()-started,'device':str(device),'limitations':['Real AMI meeting speech and manual transcription, with three meeting-level splits.','The mixed headset signal may contain multiple speakers. Annotated cross-speaker overlap is forced to abstain.','AMI does not provide HyperReactor stop or redirect labels. No source label is mapped to either.','This head is advisory and does not authorize a Host effect.']}
    args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'classes':CLASSES,'state_dict':head.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()

