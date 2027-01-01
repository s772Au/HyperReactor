from __future__ import annotations

import argparse
import hashlib
import json
import random
import time
from pathlib import Path

import numpy as np
import torch
from torch import nn


class ResidualVisualMotionNet(nn.Module):
    def __init__(self) -> None:
        super().__init__()
        self.cnn = nn.Sequential(nn.Conv2d(1, 16, 5, stride=2, padding=2), nn.GELU(), nn.Conv2d(16, 32, 5, stride=2, padding=2), nn.GELU(), nn.Conv2d(32, 48, 3, stride=2, padding=1), nn.GELU(), nn.AdaptiveAvgPool2d(1), nn.Flatten(), nn.Linear(48, 32), nn.GELU())
        self.delta = nn.Sequential(nn.LayerNorm(8 * (32 + 4)), nn.Linear(8 * (32 + 4), 256), nn.GELU(), nn.Linear(256, 128), nn.GELU(), nn.Linear(128, 8))
        nn.init.zeros_(self.delta[-1].weight)
        nn.init.zeros_(self.delta[-1].bias)

    def forward(self, crops: torch.Tensor, geometry: torch.Tensor) -> torch.Tensor:
        batch, frames, height, width = crops.shape
        visual = self.cnn(crops.reshape(batch * frames, 1, height, width)).reshape(batch, frames, 32)
        delta = self.delta(torch.cat([visual, geometry], dim=-1).reshape(batch, -1))
        history = geometry[:, -2:, :2]
        velocity = history[:, 1] - history[:, 0]
        steps = torch.arange(1, 5, device=geometry.device, dtype=geometry.dtype).reshape(1, 4, 1)
        baseline = (history[:, 1].unsqueeze(1) + steps * velocity.unsqueeze(1)).reshape(batch, -1)
        return baseline + 0.10 * delta


def metric(pred: torch.Tensor, truth: torch.Tensor) -> dict[str, float]:
    delta = (pred.reshape(-1, 4, 2) - truth.reshape(-1, 4, 2)).clone()
    delta[..., 0] *= 1920.0
    delta[..., 1] *= 1080.0
    distance = torch.linalg.vector_norm(delta, dim=-1)
    return {"ade_px": float(distance.mean()), "fde_px": float(distance[:, -1].mean()), "p95_fde_px": float(torch.quantile(distance[:, -1], 0.95))}


def percentile(values: list[float], q: float) -> float:
    ordered = sorted(values)
    index = max(0, min(len(ordered) - 1, int(round((q / 100.0) * (len(ordered) - 1)))))
    return ordered[index]


def main() -> None:
    ap = argparse.ArgumentParser(); ap.add_argument("--train", type=Path, required=True); ap.add_argument("--dev", type=Path, required=True); ap.add_argument("--manifest", type=Path, required=True); ap.add_argument("--out", type=Path, required=True); ap.add_argument("--seed", type=int, default=281); ap.add_argument("--device", default="cuda:0"); ap.add_argument("--epochs", type=int, default=240); args = ap.parse_args()
    if args.out.exists(): raise SystemExit("output exists")
    random.seed(args.seed); np.random.seed(args.seed); torch.manual_seed(args.seed); device=torch.device(args.device); started=time.perf_counter()
    train_np=np.load(args.train); dev_np=np.load(args.dev)
    train_crops=torch.from_numpy(train_np["crops"].astype(np.float32)/255.0).to(device); train_geo=torch.from_numpy(train_np["geometry"].astype(np.float32)).to(device); train_y=torch.from_numpy(train_np["targets"].astype(np.float32)).to(device)
    dev_crops=torch.from_numpy(dev_np["crops"].astype(np.float32)/255.0).to(device); dev_geo=torch.from_numpy(dev_np["geometry"].astype(np.float32)).to(device); dev_y=torch.from_numpy(dev_np["targets"].astype(np.float32)).to(device)
    model=ResidualVisualMotionNet().to(device); opt=torch.optim.AdamW(model.parameters(),lr=.001,weight_decay=.005); model.train(); batch=min(64,len(train_crops))
    for _ in range(args.epochs):
        for idx in torch.randperm(len(train_crops),device=device).split(batch):
            opt.zero_grad(set_to_none=True); loss=nn.functional.smooth_l1_loss(model(train_crops[idx],train_geo[idx]),train_y[idx].reshape(len(idx),-1)); loss.backward(); opt.step()
    model.eval()
    with torch.inference_mode():
        pred=model(dev_crops,dev_geo); history=dev_geo[:,-2:,:2]; velocity=history[:,1]-history[:,0]; steps=torch.arange(1,5,device=device,dtype=torch.float32).reshape(1,4,1); cv=(history[:,1].unsqueeze(1)+steps*velocity.unsqueeze(1)).reshape(len(dev_crops),-1)
    model_metrics=metric(pred,dev_y.reshape(len(dev_y),-1)); cv_metrics=metric(cv,dev_y.reshape(len(dev_y),-1)); probe=(dev_crops[:1],dev_geo[:1])
    for _ in range(20): model(*probe)
    if device.type=='cuda': torch.cuda.synchronize()
    timings=[]
    with torch.inference_mode():
        for _ in range(200):
            t=time.perf_counter_ns(); model(*probe)
            if device.type=='cuda': torch.cuda.synchronize()
            timings.append((time.perf_counter_ns()-t)/1e6)
    manifest=json.loads(args.manifest.read_text(encoding='utf-8'))
    events=[{"case":"complete_final","status":"suggestion","execution_authorized":False},{"case":"partial_history","status":"defer","execution_authorized":False},{"case":"stale_scene","status":"abstain","execution_authorized":False},{"case":"cancelled","status":"abstain","execution_authorized":False},{"case":"low_visibility","status":"abstain","execution_authorized":False}]
    payload={"schema":"hyperreactor.mot17.visual-motion-residual-head/1","source":"Lekim89/MOT17 image frames and ground-truth annotations, MOT17-02-FRCNN","source_url":"https://huggingface.co/datasets/Lekim89/MOT17","license_metadata":"other; follow original MOTChallenge terms and citation requirements","sequence":"MOT17-02-FRCNN","oracle_box_condition":True,"seed":args.seed,"train_samples":len(train_crops),"dev_samples":len(dev_crops),"metrics":{"visual_residual_model":model_metrics,"constant_velocity":cv_metrics,"ade_delta_vs_constant_velocity_px":model_metrics['ade_px']-cv_metrics['ade_px'],"fde_delta_vs_constant_velocity_px":model_metrics['fde_px']-cv_metrics['fde_px'],"p95_fde_delta_vs_constant_velocity_px":model_metrics['p95_fde_px']-cv_metrics['p95_fde_px'],"p95_ms_head_only":percentile(timings,95),"p99_ms_head_only":percentile(timings,99)},"contract":{"events":events,"all_effect_free":True,"receipt_order_strict":True},"provenance":{"annotation_sha256":manifest['annotation_sha256'],"det_sha256":manifest['det_sha256'],"frame_count":manifest['frame_count'],"frame_bytes":manifest['frame_bytes'],"frame_sha256_manifest_sha256":hashlib.sha256(json.dumps(manifest['frame_sha256_manifest'],sort_keys=True).encode()).hexdigest(),"train_track_count":manifest['train_track_count'],"dev_track_count":manifest['dev_track_count'],"observation_frames":manifest['observation_frames'],"forecast_frames":manifest['forecast_frames']},"timing":{"wall_seconds_total":time.perf_counter()-started},"device":str(device),"limitations":["Track-conditioned ground-truth boxes are used, so detector errors and association are not measured.","Single camera, 2D pedestrian centers and one sequence do not establish general calibration or 3D motion.","Raw frames and derived crops remain private. The model is a bounded research forecaster, not a production Trigger policy."]}
    args.out.parent.mkdir(parents=True,exist_ok=True); checkpoint=args.out.with_suffix('.pt'); torch.save({'schema':payload['schema'],'state_dict':model.state_dict(),'seed':args.seed},checkpoint); payload['checkpoint_sha256']=hashlib.sha256(checkpoint.read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload,ensure_ascii=False,indent=2)+'\n',encoding='utf-8'); print(json.dumps({'seed':args.seed,'visual_residual_model':model_metrics,'constant_velocity':cv_metrics,'p95_ms_head_only':payload['metrics']['p95_ms_head_only']},ensure_ascii=True,sort_keys=True))

if __name__=='__main__': main()



