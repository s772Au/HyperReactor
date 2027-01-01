"""Pareto sweep for the SLUE-HVB Whisper-tiny decoder-transcript fusion head.
The encoders and decoder stay frozen. Three small head optimizers are compared on the
same generated transcripts, and the selected result remains advisory-only.
"""
from __future__ import annotations
import argparse, hashlib, json, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import AutoTokenizer, DistilBertModel, WhisperFeatureExtractor, WhisperForConditionalGeneration, WhisperProcessor
CLASSES=["none","query"]
def read_wav(path):
    with wave.open(str(path),"rb") as f:
        if f.getnchannels()!=1 or f.getframerate()!=16000 or f.getsampwidth()!=2: raise ValueError(f"unsupported wav {path}")
        return torch.frombuffer(f.readframes(f.getnframes()),dtype=torch.int16).clone().float()/32768.0
def macro_f1(truth,pred):
    vals=[]
    for c in CLASSES:
        tp=sum(a==c and b==c for a,b in zip(truth,pred)); fp=sum(a!=c and b==c for a,b in zip(truth,pred)); fn=sum(a==c and b!=c for a,b in zip(truth,pred)); p=tp/max(1,tp+fp); r=tp/max(1,tp+fn); vals.append(2*p*r/max(1e-12,p+r))
    return sum(vals)/len(vals)
def main():
    ap=argparse.ArgumentParser(); ap.add_argument('--audio-model',required=True); ap.add_argument('--text-model',required=True); ap.add_argument('--audio-root',required=True); ap.add_argument('--jsonl',required=True); ap.add_argument('--out',type=Path,required=True); ap.add_argument('--device',default='cuda:0'); ap.add_argument('--seed',type=int,default=151); ap.add_argument('--epochs',type=int,default=35); ap.add_argument('--batch',type=int,default=8); ap.add_argument('--decode-batch',type=int,default=8); ap.add_argument('--threshold',type=float,default=.70); args=ap.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); device=torch.device(args.device); started=time.perf_counter(); raw=Path(args.jsonl).read_bytes(); rows=[json.loads(x) for x in raw.decode().splitlines() if x.strip()]; train=[r for r in rows if r['split']=='train']; dev=[r for r in rows if r['split']=='validation']
    extractor=WhisperFeatureExtractor.from_pretrained(args.audio_model,local_files_only=True); processor=WhisperProcessor.from_pretrained(args.audio_model,local_files_only=True); asr=WhisperForConditionalGeneration.from_pretrained(args.audio_model,local_files_only=True).to(device).eval(); tokenizer=AutoTokenizer.from_pretrained(args.text_model,local_files_only=True); textenc=DistilBertModel.from_pretrained(args.text_model,local_files_only=True).to(device).eval()
    for enc in (asr,textenc):
        for q in enc.parameters(): q.requires_grad_(False)
    def encode(items):
        texts=[]; av=[]; tv=[]
        with torch.inference_mode():
            for st in range(0,len(items),args.decode_batch):
                group=items[st:st+args.decode_batch]; waves=[read_wav(Path(args.audio_root)/r['audio_path']) for r in group]; batch=extractor([w.numpy() for w in waves],sampling_rate=16000,return_tensors='pt',padding='max_length',truncation=True,max_length=480000,return_attention_mask=True); feats=batch.input_features.to(device); attn=batch.get('attention_mask'); attn=attn.to(device) if attn is not None else None; ids=asr.generate(feats,attention_mask=attn,max_new_tokens=64,language='english',task='transcribe'); out_text=processor.batch_decode(ids,skip_special_tokens=True); texts.extend(out_text); av.append(asr.model.encoder(feats).last_hidden_state.mean(1).float()); ti=tokenizer(out_text,padding=True,truncation=True,max_length=128,return_tensors='pt'); ti={k:v.to(device) for k,v in ti.items()}; th=textenc(**ti).last_hidden_state; mask=ti['attention_mask'].unsqueeze(-1).float(); tv.append(((th*mask).sum(1)/mask.sum(1).clamp_min(1)).float())
        return texts,torch.cat(av),torch.cat(tv)
    train_text,train_audio,train_textvec=encode(train); dev_text,dev_audio,dev_textvec=encode(dev); tx=torch.cat([train_audio,train_textvec],1); dx=torch.cat([dev_audio,dev_textvec],1); ty=torch.tensor([CLASSES.index(r['query_label']) for r in train],device=device); truth=[r['query_label'] for r in dev]; non=[i for i,r in enumerate(dev) if not r['overlap']]; ov=[i for i,r in enumerate(dev) if r['overlap']]
    variants=[('baseline',.10,.002,.02,.02),('lowdrop',.05,.0015,.01,0.0),('balanced',0.0,.0015,.01,0.0)]; class_counts=torch.bincount(ty,minlength=2).float(); weights=(class_counts.sum()/class_counts.clamp_min(1)); weights=weights/weights.mean(); all_metrics={}; best=None
    def accuracy(ix,pred_labels): return sum(truth[i]==pred_labels[i] for i in ix)/len(ix) if ix else None
    for n,(name,drop,lr,wd,smooth) in enumerate(variants):
        torch.manual_seed(args.seed+n*1000); head=nn.Sequential(nn.LayerNorm(tx.shape[-1]),nn.Linear(tx.shape[-1],192),nn.GELU(),nn.Dropout(drop),nn.Linear(192,2)).to(device); opt=torch.optim.AdamW(head.parameters(),lr=lr,weight_decay=wd); loss_weights=weights.to(device) if name=='balanced' else None
        for _ in range(args.epochs):
            for idx in torch.randperm(len(ty),device=device).split(32):
                opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(head(tx[idx]),ty[idx],weight=loss_weights,label_smoothing=smooth); loss.backward(); opt.step()
        with torch.inference_mode(): probs=head(dx).softmax(-1); pred=probs.argmax(1).cpu().tolist(); conf=probs.max(1).values.cpu().tolist()
        labels=[CLASSES[i] for i in pred]; kept=[i for i in non if conf[i]>=args.threshold]; grid=[]
        for threshold in [0.50,0.60,0.70,0.75,0.80,0.85,0.90]:
            k=[i for i in non if conf[i]>=threshold]; grid.append({'threshold':threshold,'coverage':len(k)/len(non) if non else None,'accuracy':accuracy(k,labels)})
        probe=dx[:1]
        for _ in range(20): head(probe)
        if device.type=='cuda': torch.cuda.synchronize(device)
        ts=[]
        for _ in range(200):
            t=time.perf_counter_ns(); head(probe)
            if device.type=='cuda': torch.cuda.synchronize(device)
            ts.append(time.perf_counter_ns()-t)
        ts.sort(); metric={'all_accuracy':accuracy(range(len(dev)),labels),'all_macro_f1':macro_f1(truth,labels),'non_overlap_accuracy':accuracy(non,labels),'selective_accuracy':accuracy(kept,labels),'selective_coverage':len(kept)/len(non) if non else None,'threshold':args.threshold,'threshold_grid':grid,'p95_ms_head_only':ts[int(.95*len(ts))-1]/1e6,'overlap_forced_abstain_rate':1.0}; all_metrics[name]=metric; score=(metric['selective_accuracy'] or 0.0,metric['selective_coverage'] or 0.0,metric['non_overlap_accuracy'] or 0.0,-metric['p95_ms_head_only'])
        if best is None or score>best['score']: best={'name':name,'score':score,'state':{k:v.detach().cpu() for k,v in head.state_dict().items()}}
    payload={'schema':'hyperreactor.slue-hvb.asr-pareto-head/1','source':'ASAPP SLUE-HVB / Gridspace-Stanford Harper Valley','license':'CC BY 4.0','audio_model':args.audio_model,'text_model':args.text_model,'seed':args.seed,'rows_total':len(rows),'train_rows':len(train),'dev_rows':len(dev),'classes':CLASSES,'selected_variant':best['name'],'variants':all_metrics,'overlap_rows':len(ov),'asr_empty_rows':sum(not x.strip() for x in train_text+dev_text),'mean_transcript_chars':sum(len(x) for x in train_text+dev_text)/max(1,len(train_text)+len(dev_text)),'contract':{'query_or_none_only':True,'overlap_status':'abstain','stop_mapping':'none','redirect_mapping':'none','execution_authorized':False,'decoder_transcript_training':True},'data_sha256':hashlib.sha256(raw).hexdigest(),'train_seconds':time.perf_counter()-started,'device':str(device),'limitations':['Bounded SLUE-HVB research labels and offline decoder transcripts.','The variant selection is an exploratory dev-set Pareto search and is not a production promotion.','No source act maps to stop or redirect.','Overlap abstains and every output remains advisory.']}
    args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'classes':CLASSES,'selected_variant':best['name'],'state_dict':best['state']},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()
