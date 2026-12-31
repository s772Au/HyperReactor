"""Build a speaker-disjoint, label-preserving Speech Commands parquet split."""
from __future__ import annotations
import argparse, hashlib
from pathlib import Path
import pyarrow as pa
import pyarrow.parquet as pq

def train_speaker(speaker: str, holdout_mod: int) -> bool:
    digest = hashlib.sha256(str(speaker).encode("utf-8")).hexdigest()
    return int(digest[:8], 16) % 5 != holdout_mod

def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--train-out", type=Path, required=True)
    p.add_argument("--validation-out", type=Path, required=True)
    p.add_argument("--labels", default="0,1,2,3,4,5,6,7,8,9")
    p.add_argument("--holdout-mod", type=int, default=0)
    args = p.parse_args()
    if not 0 <= args.holdout_mod < 5:
        raise SystemExit("holdout-mod must be in [0, 4]")
    labels = {int(x) for x in args.labels.split(",") if x.strip()}
    table = pq.read_table(args.source)
    rows = [row for row in table.to_pylist() if int(row["label"]) in labels and row.get("speaker_id")]
    train = [row for row in rows if train_speaker(row["speaker_id"], args.holdout_mod)]
    validation = [row for row in rows if not train_speaker(row["speaker_id"], args.holdout_mod)]
    args.train_out.parent.mkdir(parents=True, exist_ok=True)
    args.validation_out.parent.mkdir(parents=True, exist_ok=True)
    pq.write_table(pa.Table.from_pylist(train, schema=table.schema), args.train_out, compression="zstd")
    pq.write_table(pa.Table.from_pylist(validation, schema=table.schema), args.validation_out, compression="zstd")
    train_speakers = {r["speaker_id"] for r in train}
    validation_speakers = {r["speaker_id"] for r in validation}
    print({"source_rows": table.num_rows, "selected_rows": len(rows), "train_rows": len(train), "validation_rows": len(validation), "speaker_overlap": len(train_speakers & validation_speakers)})

if __name__ == "__main__":
    main()

