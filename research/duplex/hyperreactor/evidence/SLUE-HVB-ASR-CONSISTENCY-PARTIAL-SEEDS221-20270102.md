# SLUE-HVB consistency partial seeds 221/222 (2027-01-02)

Status: **diagnostic / negative control**. Frozen Whisper-tiny and multilingual DistilBERT encoders feed a 192-unit query/none head trained with four bounded transcript variants. Mean clean accuracy/F1 are 0.906250/0.906230; corruption accuracy/F1 are 0.902083/0.901993. Mean clean selective accuracy is 0.936796 at 0.938144 coverage, while corrupt selective accuracy is 0.928046 at 0.932990 coverage. Head-only p95 is 0.250638 ms.

The pair is retained as a negative control because quality trails the calibrated-small candidates and seed 222 drops under corruption. Query/none, partial defer, overlap abstention, stale/cancelled/low-confidence refusal, `execution_authorized=false` and `effect_invoked=false` are explicit.

Checkpoints:

- `hvb-asr-consistency-partial-seed221-gpuhub-a-20270102.pt` (899145 bytes, SHA-256 `9ec618164afa9b9b587b580345a7d563ee4c8f5439e7a8bf47cc2c50362b733d`)
- `hvb-asr-consistency-partial-seed222-gpuhub-b-20270102.pt` (899145 bytes, SHA-256 `f651ed5bb1cc165a2c814977f9681a440b7eeabb7e19fb4120156d92f9248769`)
