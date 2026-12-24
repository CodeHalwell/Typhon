# 47 — Mini research assistant

A small research assistant answers questions and can save or retrieve notes.

- **`src/models.ty`** — `model` types at the HTTP boundary, internal `class` types,
  and a union of tool events.
- **`src/store.ty`** — SQLite-backed note storage with `Result[T, E]` returns.
- **`src/agent.ty`** — Anthropic-backed agent loop with two tools (`save_note`,
  `search_notes`) and a list of events.
- **`src/api.ty`** — FastAPI endpoints to ask questions, list notes and search them.
- **`src/main.ty`** — uvicorn entry point.

The `python/` directory contains the emitted modules for inspection.
`tyc build` generates `build/` with its matching `typhon_runtime`.

## Run

Use `tyc`, `uv` and Python 3.13 or later. Set `ANTHROPIC_API_KEY` in your
shell before starting the server. The server checks that the key is present
before opening SQLite. Each `POST /ask` can make multiple billable Anthropic
requests and send matching notes to the model. Use sample data.

```bash
cd examples/47-mini-app
export NOTES_DB="$HOME/typhon-demo-notes.sqlite3"
tyc run --compile
```

In a second terminal, try the local endpoints. The first request lists
existing notes without contacting Anthropic.

```bash
curl http://127.0.0.1:8000/notes
curl -X POST http://127.0.0.1:8000/ask -H 'content-type: application/json' \
     -d '{"question":"What is the Pythagorean theorem? Save a one-liner note."}'
curl http://127.0.0.1:8000/notes
curl 'http://127.0.0.1:8000/notes/search?q=theorem'
```

The answer includes `tool_calls` and `notes_saved`. The model chooses whether
to call a tool. The notes routes read the local database even after a restart.
The server binds to loopback and has no authentication. Stop it with Ctrl+C.
