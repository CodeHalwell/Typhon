# 03 — ML pipeline orchestrator

The demo trains a linear regression model with NumPy. Each run splits
the synthetic dataset 80/20, estimates normalisation parameters from the
training rows and applies them to both partitions. It evaluates the model
on the held-out rows and appends metrics to a JSONL experiment log.

- **Generic stages** use `Stage[I, O]` with a callable that transforms a
  `Batch[I]` into a `Result[Batch[O], PipelineError]`.
- **Job states** use the `JobPending | JobRunning | JobSucceeded | JobFailed` union.
- **Hyperparameter sweeps** support grid and random search.
- **In-memory registries** store dataset hashes and model versions with metrics.

## Files

| File | Responsibility |
|---|---|
| `src/domain/ids.ty` | `newtype` IDs for datasets, runs, jobs, models |
| `src/domain/datatypes.ty` | Generic typed samples and batch wrappers |
| `src/pipeline/stages.ty` | Generic stages, standardisation and train/test splitting |
| `src/pipeline/pipeline.ty` | Orchestration, training and evaluation |
| `src/registry/registry.ty` | Dataset and model registries |
| `src/registry/tracker.ty` | JSONL experiment tracker |
| `src/pipeline/sweep.ty` | Grid and random sweep runners |
| `src/main.ty` | Worked end-to-end example training a tiny linear model |

## Features exercised

- Generic types `Stage[I, O]`, `Sample[T]`, `Batch[T]` (PEP 695)
- `lazy import np = numpy` — numpy isn't touched at import time
- `newtype` for every ID kind
- Sealed-union job states with exhaustive `match`
- `with` and `?` propagate errors through `_build_pipeline`
- Frozen job specifications and training configurations

## Running

```bash
cd examples/apps/03-ml-orchestrator
tyc sync
tyc check src/
tyc build
uv run --no-sync python build/main.py
```

The default grid runs 12 jobs. Check the printed winner and inspect
`typhon-experiments.jsonl` for training losses and evaluation metrics.
