"""Robust synthetic target observer with occlusion, noise and absent-target slices.

The model emits an observation and presence score only. It never emits a device
coordinate or an effect. All scenes are generated and the result is research
coverage for the adapter contract, not real-camera evidence.
"""
from __future__ import annotations
import argparse, hashlib, json, random, time
from pathlib import Path
import torch
from torch import nn
import torch.nn.functional as F

H = W = 48

class Detector(nn.Module):
    def __init__(self):
        super().__init__()
        self.net = nn.Sequential(
            nn.Conv2d(1, 16, 5, 2, 2), nn.SiLU(),
            nn.Conv2d(16, 32, 3, 2, 1), nn.SiLU(),
            nn.Conv2d(32, 64, 3, 2, 1), nn.SiLU(),
        )
        self.head = nn.Sequential(nn.Flatten(), nn.Linear(64 * 6 * 6, 128), nn.SiLU(), nn.Linear(128, 3))
    def forward(self, x):
        return self.head(self.net(x).flatten(1)).sigmoid()

def draw_square(image, cx, cy, size, value):
    image[cy-size:cy+size+1, cx-size:cx+size+1] = value

def make_batch(n, rng, device, *, occlusion_prob=0.30, absent_prob=0.10, outlier_prob=0.05):
    x = torch.rand(n, 1, H, W, device=device) * 0.08
    y = torch.zeros(n, 3, device=device)
    occluded = torch.zeros(n, dtype=torch.bool, device=device)
    detectable = torch.zeros(n, dtype=torch.bool, device=device)
    for i in range(n):
        present = rng.random() >= absent_prob
        if present:
            cx = rng.randrange(6, W-6); cy = rng.randrange(6, H-6); size = rng.choice([2, 3, 4, 5])
            draw_square(x[i, 0], cx, cy, size, 0.75 + 0.25 * torch.rand((), device=device))
            y[i] = torch.tensor([cx/(W-1), cy/(H-1), 1.0], device=device)
            if rng.random() < occlusion_prob:
                occluded[i] = True
                # Keep a visible part in most cases, while retaining a small
                # fully-hidden tail for explicit abstention coverage.
                ox = max(0, min(W-5, cx + rng.randrange(-size, size+1)))
                oy = max(0, min(H-5, cy + rng.randrange(-size, size+1)))
                ow = rng.choice([2, 3, 4, 5])
                x[i, 0, oy:oy+ow, ox:ox+ow] *= rng.uniform(0.0, 0.2)
            detectable[i] = True
        # Distractors include bright blobs and rectangles that are not labels.
        for _ in range(rng.randrange(0, 7)):
            dx = rng.randrange(3, W-3); dy = rng.randrange(3, H-3)
            dsz = rng.choice([1, 2, 2, 3])
            draw_square(x[i, 0], dx, dy, dsz, 0.20 + 0.45 * torch.rand((), device=device))
        if rng.random() < outlier_prob:
            x[i, 0] = (x[i, 0] + torch.randn((H, W), device=device) * 0.18).clamp(0, 1)
        if rng.random() < 0.25:
            x[i] = F.avg_pool2d(x[i][None], 3, 1, 1)[0]
    return x.clamp(0, 1), y, occluded, detectable

def evaluate(model, rng, device, *, occlusion_prob, absent_prob, name):
    with torch.inference_mode():
        x, y, occluded, detectable = make_batch(4096, rng, device, occlusion_prob=occlusion_prob, absent_prob=absent_prob, outlier_prob=.10)
        pred = model(x)
        present = y[:, 2] > .5; visible = pred[:, 2] > .5
        both_present = present & visible
        mae = (pred[:, :2] - y[:, :2]).abs().mean(1)
        loc_mae = mae[present].mean().item() if present.any() else None
        loc_p95 = torch.quantile(mae[present], .95).item() if present.any() else None
        tp = (visible & present).sum().item(); fp = (visible & ~present).sum().item(); fn = (~visible & present).sum().item()
        precision = tp / max(1, tp + fp); recall = tp / max(1, tp + fn)
        oc_idx = present & occluded
        oc_recall = ((visible & oc_idx).sum().item() / max(1, oc_idx.sum().item())) if oc_idx.any() else None
        return {
            "slice": name, "samples": len(y), "present": int(present.sum()),
            "occluded_present": int(oc_idx.sum()), "center_mae_normalized": loc_mae,
            "center_p95_normalized": loc_p95, "presence_precision": precision,
            "presence_recall": recall, "occluded_presence_recall": oc_recall,
            "false_positive_presence": fp, "missed_presence": fn,
        }

def main():
    p = argparse.ArgumentParser(); p.add_argument('--out', type=Path, required=True); p.add_argument('--device', default='cuda:0')
    p.add_argument('--seed', type=int, default=81); p.add_argument('--steps', type=int, default=1400); args = p.parse_args()
    if args.out.exists(): raise SystemExit('output exists')
    random.seed(args.seed); torch.manual_seed(args.seed); rng = random.Random(args.seed); device = torch.device(args.device)
    model = Detector().to(device); opt = torch.optim.AdamW(model.parameters(), lr=.002, weight_decay=.01); started = time.perf_counter()
    model.train()
    for _ in range(args.steps):
        x, y, _, _ = make_batch(128, rng, device, occlusion_prob=.35, absent_prob=.12, outlier_prob=.08)
        opt.zero_grad(set_to_none=True); pred = model(x)
        presence_loss = F.binary_cross_entropy(pred[:, 2], y[:, 2])
        present = y[:, 2] > .5
        loc_loss = F.smooth_l1_loss(pred[present, :2], y[present, :2]) if present.any() else pred[:, :2].sum() * 0
        (presence_loss + 2.0 * loc_loss).backward(); opt.step()
    model.eval()
    slices = [
        evaluate(model, rng, device, occlusion_prob=0.0, absent_prob=0.0, name='clean'),
        evaluate(model, rng, device, occlusion_prob=.55, absent_prob=0.0, name='partial_occlusion'),
        evaluate(model, rng, device, occlusion_prob=.0, absent_prob=.35, name='absent_target'),
    ]
    payload = {'schema':'hyperreactor.target-recognizer.synthetic-robust/1','seed':args.seed,'train_steps':args.steps,'device':str(device),'train_seconds':time.perf_counter()-started,'slices':slices,'warning':'synthetic bright-square scenes with distractors, blur, noise, partial occlusion and absent targets; coordinates are read-only observations and never device commands'}
    args.out.parent.mkdir(parents=True, exist_ok=True); torch.save({'schema':payload['schema'],'state_dict':model.state_dict()}, args.out.with_suffix('.pt')); payload['checkpoint_sha256']=hashlib.sha256(args.out.with_suffix('.pt').read_bytes()).hexdigest(); args.out.write_text(json.dumps(payload, ensure_ascii=False, indent=2)+'\n'); print(json.dumps(payload, ensure_ascii=False, sort_keys=True))
if __name__ == '__main__': main()

