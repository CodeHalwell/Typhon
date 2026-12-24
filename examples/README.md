# Typhon example suite

A curated tour of the Typhon language, kept deliberately tight: every
small example earns its place by showing a feature you can't read off
the cheat sheet, and every "app" under [`apps/`](apps/) is a multi-file
production-shaped project that stresses the language end-to-end.

The suite was pruned in May 2026 — the old `12-math-operations`,
`13-dates-and-times`, basic sorting / stack / queue exercises and the
PDF / image / streaming demos were removed because they didn't surface
anything you couldn't see in the foundations or the apps. What's left
is the high-signal subset.

The single-file examples pair a `.ty` file with its emitted `.py` companion.
Run a standard-library example directly from the repository root:

```bash
tyc run examples/01-hello-world/hello.ty
```

> Tip: standard-library examples run with Python 3.13 or later
> after `tyc build`, because Typhon emits a `typhon_runtime/` package
> next to the build output. The checked-in `.py` alongside each `.ty`
> needs that same runtime on its `sys.path` — copy the example into a
> `tyc init` playground and rebuild for the cleanest way to actually
> execute it.

```bash
tyc init playground
cp examples/01-hello-world/hello.ty playground/src/main.ty
cd playground
tyc build
uv run python build/main.py
```

For examples that need packages, set `target = "3.13"` under `[python]` in
the playground's `typhon.toml`. Add the packages with `tyc add` before
building, then run the program with `uv run python build/main.py`.

| Examples | Dependencies |
|---|---|
| 06, 17 | `pydantic` |
| 28 | `fastapi`, `uvicorn`, `pydantic` |
| 29 | `numpy` |
| 33 | `torch` |
| 38, 40, 43 | `anthropic` and an `ANTHROPIC_API_KEY` for live calls |

Example 47 ships as a real multi-file project with its own
`typhon.toml`; see [`47-mini-app/README.md`](47-mini-app/README.md) for
build/run steps. The full production-shaped apps live under
[`apps/`](apps/).

## The lineup

### Foundations (1–10) — the language itself

| # | Topic | Highlights |
|---|---|---|
| 01 | Hello, world | first program, `let`, `-> None` |
| 02 | Variables & types | `let` vs `mut`, primitives, `T?` |
| 03 | Control flow | `if`, `while`, `for`, comprehensions |
| 04 | Collections | `list`, `dict`, `tuple`, `set`, slicing |
| 05 | Functions & generics | params, returns, `[T]`, default args |
| 06 | Classes & models | `class`, `impl`, `model`, `frozen`, `extend` |
| 07 | Error handling | `Result[T, E]`, `?`, `with`-chains |
| 08 | Sealed unions & match | `type X = A \| B`, exhaustive `match` |
| 09 | Interfaces | structural typing, `Protocol` emit |
| 10 | Pipes & guards | `\|>`, `guard ... else: return` |

### Daily-driver stdlib (15, 17, 20, 21)

| # | Topic | Highlights |
|---|---|---|
| 15 | Comptime config | `comptime let`, `env()`, build constants |
| 17 | File I/O — JSON | parsing into models, validation |
| 20 | Logging | structured logs, levels, formatters |
| 21 | CLI tool | argparse-style, subcommands |

### Async & web (23, 24, 28)

| # | Topic | Highlights |
|---|---|---|
| 23 | Async basics | `async def`, `await`, error propagation |
| 24 | Async gather & go | parallel awaits, fire-and-forget |
| 28 | FastAPI server | endpoints, pydantic models, deps |

### Numeric & ML (29, 33)

| # | Topic | Highlights |
|---|---|---|
| 29 | NumPy arrays | vectorised ops, broadcasting, linalg |
| 33 | PyTorch tensors | tensor ops, autograd, device |

### LLMs and agents (38, 40, 43)

| # | Topic | Highlights |
|---|---|---|
| 38 | Anthropic — basic call | client, system+user messages |
| 40 | LLM tool use | tool schemas, dispatch, results |
| 43 | Agent framework | tool registry, ReAct-style loop |

### Putting it together (47)

| # | Topic | Highlights |
|---|---|---|
| 47 | Mini app — research assistant | multi-file project: API, DB, LLM, agent |

### Language features (48, 49, 59, 60)

| # | Topic | Highlights |
|---|---|---|
| 48 | `newtype` IDs | nominal aliases, `UserId`/`PostId`/`Email`, escape-upward rule, `tyc::newtype_violation` |
| 49 | Enums | `enum` keyword (v0.11), `enum.auto()` numbering, explicit values + resume, `match` on members, `.name`/`.value` |
| 59 | Boundary casts | `try_result` (v0.15) exception→`Result`, `as!` (v0.14/v0.15) sound runtime-checked cast at an untyped JSON boundary |
| 60 | `rescue` boundaries | `rescue` (v1.0-alpha) lambda-free exception→`Result`: postfix `EXPR rescue e: ERR` and block `rescue e: ERR:` over a suite |

### High-signal algorithms & patterns (50, 56, 57, 58, 68)

| # | Topic | Highlights |
|---|---|---|
| 50 | Linked list | generic sealed union (`Cons[T] \| Nil`), exhaustive `match`, `while` loops |
| 56 | State machine | sealed-union `State`, transition function, exhaustive matching |
| 57 | Iterators & generators | `yield`, generic `take[T]`, infinite naturals, windowed/chunked |
| 58 | Context managers | `@contextmanager`, `Iterator[T]`, timing & indentation blocks |
| 68 | JSON-RPC builder | `newtype RequestId`, `try_result` + `as!` boundary parsing, sealed `Response` union |

### Large multi-file apps

See [`apps/README.md`](apps/README.md) for the sixteen multi-file projects.
Each has its own `typhon.toml`, `src/` tree, and run recipe.

### Bonus

| Path | Topic | Highlights |
|---|---|---|
| [testing/](testing/) | pytest | `Result`-aware assertions, parametrised tests |

The [compile-fail corpus](../corpus/compile-fail/) pairs rejected programs with
repairs. It covers Typhon syntax and types, Python standard-library calls, and
third-party signatures.

## Conventions used in this suite

- Single-file examples can run directly. Multi-file examples document their entry point.
- Errors that the caller might want to handle are returned via `Result[T, E]`;
  truly exceptional conditions still raise.
- `class` is preferred for internal types, `model` for anything crossing a
  trust boundary (HTTP payloads, env, file formats).
- HTTP examples start a local server. The NumPy and PyTorch examples use small
  arrays and tensors.
- Examples that hit a paid API (Anthropic) read the key from an env var so
  they fail loudly if you haven't set it.
