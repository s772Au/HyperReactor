"""Train a frozen Whisper head on a bounded Google Speech Commands v0.02 subset."""
from __future__ import annotations
import argparse, hashlib, io, json, random, time, wave
from pathlib import Path
import torch
from torch import nn
from transformers import WhisperFeatureExtractor, WhisperModel

LABEL_NAMES = ["yes","no","up","down","left","right","on","off","stop","go","zero","one","two","three","four","five","six","seven","eight","nine","bed","bird","cat","dog","happy","house","marvin","sheila","tree","wow","backward","forward","follow","learn","visual","_silence_"]

def sha256(path: Path) -> str:
    h=hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda:f.read(1024*1024),b''): h.update(chunk)
    return h.hexdigest()

def decode_wave(raw: bytes) -> torch.Tensor:
    with wave.open(io.BytesIO(raw), 'rb') as w:
        if w.getnchannels()!=1 or w.getsampwidth()!=2 or w.getframerate()!=16000: raise ValueError('expected mono PCM16 16kHz WAV')
        data=w.readframes(w.getnframes())
    return torch.frombuffer(bytearray(data), dtype=torch.int16).to(torch.float32).div_(32768.0)

def macro_f1(y_true, y_pred, classes):
    scores=[]
    for k in classes:
        tp=sum(a==k and b==k for a,b in zip(y_true,y_pred)); fp=sum(a!=k and b==k for a,b in zip(y_true,y_pred)); fn=sum(a==k and b!=k for a,b in zip(y_true,y_pred)); p=tp/max(1,tp+fp); r=tp/max(1,tp+fn); scores.append(2*p*r/max(1e-12,p+r))
    return sum(scores)/len(scores)

def read_rows(path, selected):
    import pyarrow.parquet as pq
    rows=pq.read_table(path, columns=['audio','label','file','speaker_id']).to_pylist()
    return [r for r in rows if int(r['label']) in selected]

def sample_train(rows, selected, seed, max_per_class):
    rng=random.Random(seed); out=[]
    for label in selected:
        bucket=[r for r in rows if int(r['label'])==label]; rng.shuffle(bucket); out.extend(bucket[:min(max_per_class,len(bucket))])
    rng.shuffle(out); return out

def main():
    p=argparse.ArgumentParser(); p.add_argument('--model',required=True); p.add_argument('--train-parquet',required=True); p.add_argument('--validation-parquet',required=True); p.add_argument('--out',type=Path,required=True); p.add_argument('--device',default='cuda:0'); p.add_argument('--seed',type=int,required=True); p.add_argument('--epochs',type=int,default=25); p.add_argument('--batch',type=int,default=16); p.add_argument('--max-per-class',type=int,default=700); p.add_argument('--labels',default='3,18,20,21,22,23,30'); args=p.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    selected=[int(x) for x in args.labels.split(',')]; device=torch.device(args.device); started=time.perf_counter(); random.seed(args.seed); torch.manual_seed(args.seed)
    train_path=Path(args.train_parquet); val_path=Path(args.validation_parquet); train_all=read_rows(train_path,selected); val_rows=read_rows(val_path,selected); train_rows=sample_train(train_all,selected,args.seed,args.max_per_class)
    if not train_rows or not val_rows: raise SystemExit('empty selected subset')
    train_label_counts={label:sum(int(r['label'])==label for r in train_all) for label in selected}; val_label_counts={label:sum(int(r['label'])==label for r in val_rows) for label in selected}
    missing_train=[label for label,count in train_label_counts.items() if count == 0]; missing_val=[label for label,count in val_label_counts.items() if count == 0]
    if missing_train or missing_val:
        raise SystemExit(f"selected labels are missing from source shards: train={missing_train}, validation={missing_val}; refusing a degenerate head")
    train_speakers={r['speaker_id'] for r in train_rows}; val_speakers={r['speaker_id'] for r in val_rows}; overlap=len(train_speakers & val_speakers)
    extractor=WhisperFeatureExtractor.from_pretrained(args.model,local_files_only=True); encoder=WhisperModel.from_pretrained(args.model,local_files_only=True).to(device).eval()
    for q in encoder.parameters(): q.requires_grad_(False)
    def embed(items):
        out=[]
        with torch.inference_mode():
            for i in range(0,len(items),args.batch):
                waves=[decode_wave(item['audio']['bytes']).numpy() for item in items[i:i+args.batch]]
                inp=extractor(waves,sampling_rate=16000,return_tensors='pt').input_features.to(device); out.append(encoder.encoder(inp).last_hidden_state.mean(1).float())
        return torch.cat(out)
    tx,dx=embed(train_rows),embed(val_rows); ty=torch.tensor([int(r['label']) for r in train_rows],device=device); dy=torch.tensor([int(r['label']) for r in val_rows],device=device); classes=sorted(selected); index={c:i for i,c in enumerate(classes)}; ty=torch.tensor([index[int(r['label'])] for r in train_rows],device=device); dy=torch.tensor([index[int(r['label'])] for r in val_rows],device=device)
    head=nn.Sequential(nn.LayerNorm(tx.shape[-1]),nn.Linear(tx.shape[-1],256),nn.GELU(),nn.Dropout(.10),nn.Linear(tx.shape[-1] if False else 256,len(classes))).to(device); opt=torch.optim.AdamW(head.parameters(),lr=.002,weight_decay=.02)
    for _ in range(args.epochs):
        order=torch.randperm(len(ty),device=device)
        for idx in order.split(64):
            opt.zero_grad(set_to_none=True); loss=nn.functional.cross_entropy(head(tx[idx]),ty[idx],label_smoothing=.01); loss.backward(); opt.step()
    with torch.inference_mode():
        logits=head(dx); pred=logits.argmax(1).cpu().tolist(); ytrue=dy.cpu().tolist(); ypred=[classes[i] for i in pred]; yactual=[classes[i] for i in ytrue]; acc=sum(a==b for a,b in zip(yactual,ypred))/len(yactual); f1=macro_f1(yactual,ypred,classes); cm=[[sum(a==r and b==c for a,b in zip(yactual,ypred)) for c in classes] for r in classes]; probe=dx[:1]
        for _ in range(20): head(probe)
        if device.type=='cuda': torch.cuda.synchronize(device)
        values=[]
        for _ in range(200):
            t=time.perf_counter_ns(); head(probe)
            if device.type=='cuda': torch.cuda.synchronize(device)
            values.append(time.perf_counter_ns()-t)
        values.sort(); p95=values[int(.95*len(values))-1]/1e6
    payload={'schema':'hyperreactor.speech-commands-v0.02.whisper-head/1','dataset':'Google Speech Commands v0.02 parquet','license':'CC-BY-4.0','source_url':'https://huggingface.co/datasets/google/speech_commands','source_shard_train':train_path.name,'source_shard_validation':val_path.name,'rows_train_source':len(train_all),'rows_train_used':len(train_rows),'rows_validation_used':len(val_rows),'train_label_counts':{str(k):v for k,v in train_label_counts.items()},'validation_label_counts':{str(k):v for k,v in val_label_counts.items()},'max_per_class':args.max_per_class,'classes':classes,'class_names':{str(c):LABEL_NAMES[c] for c in classes},'accuracy':acc,'macro_f1':f1,'confusion':cm,'p95_ms_head_only_after_frozen_encoder':p95,'train_seconds':time.perf_counter()-started,'device':str(device),'train_data_sha256':sha256(train_path),'validation_data_sha256':sha256(val_path),'speaker_overlap_count':overlap,'warning':'real English short-word audio; original Speech Commands labels retained; no HyperReactor four-label mapping; advisory only'}
    args.out.parent.mkdir(parents=True,exist_ok=True); torch.save({'schema':payload['schema'],'classes':classes,'class_names':payload['class_names'],'state_dict':head.state_dict()},args.out.with_suffix('.pt')); payload['checkpoint_sha256']=sha256(args.out.with_suffix('.pt')); payload['data_sha256']=hashlib.sha256((payload['train_data_sha256']+payload['validation_data_sha256']).encode()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps(payload,ensure_ascii=False,sort_keys=True))
if __name__=='__main__': main()

