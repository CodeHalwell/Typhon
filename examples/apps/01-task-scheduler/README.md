# 01 — Task scheduler

A single-process scheduler using FastAPI, SQLite and an async worker pool.

- **Worker pool** with N async workers competing for tasks off a priority queue
- **DAG dependencies** — tasks wait for every dependency to succeed and are cancelled when a dependency fails
- **Retry/backoff** with exponential delay, max attempt cap, and jitter
- **Persistent state** via SQLite for tasks, dependencies and events
- **HTTP control plane** (FastAPI) for submitting tasks and querying status
- **Structured event log** modelled as a sealed-union stream
- **Graceful shutdown** that drains in-flight tasks

## Files

| File | Responsibility |
|---|---|
| `src/domain/ids.ty` | `newtype` wrappers for the ID kinds in the system |
| `src/domain/models.ty` | `model` types at the HTTP boundary, internal `class` types |
| `src/runtime/config.ty` | `freeze let` + `comptime let` for runtime constants |
| `src/storage/store.ty` | SQLite-backed durable storage with `Result[T, E]` returns |
| `src/runtime/scheduler.ty` | DAG resolution + ready-queue management |
| `src/runtime/worker.ty` | Async worker loop with retry/backoff |
| `src/runtime/handlers.ty` | Sample task handlers registered with the scheduler |
| `src/transport/api.ty` | FastAPI endpoints and worker lifecycle |
| `src/main.ty` | Starts Uvicorn on the loopback interface |

## Features exercised

- `newtype TaskId = int`, `newtype RunId = int`, `newtype JobName = str`
- `freeze let` config (port, worker count, retry policy)
- `comptime let` for build-time constants
- Sealed-union event stream + exhaustive `match`
- `Result[T, StoreError]` everywhere persistence happens
- `go worker.loop()` for spawning workers and `asyncio.gather` for draining them
- `impl` blocks for `Scheduler`, `Worker`, `Store`
- `pub` markers for module exports
- Pattern-matched state machines for task lifecycle

## Running

```bash
cd examples/apps/01-task-scheduler
tyc sync
tyc check src/
tyc build
SCHED_DB=scheduler.db uv run --no-sync python build/main.py
# in another shell:
curl -X POST localhost:8000/tasks \
     -H 'content-type: application/json' \
     -d '{"job":"hello","args":{"name":"world"},"priority":5}'
# Use the task_id returned by the POST.
curl localhost:8000/tasks/1
curl 'localhost:8000/events?since=0'
```

On a fresh database the first response is `{"task_id":1}`. Poll the task
until its status is `succeeded`. To submit a dependent task, include
`"depends_on":[1]` in the JSON object. Unknown IDs return HTTP 422.
Ctrl+C stops the server after in-flight work finishes.
