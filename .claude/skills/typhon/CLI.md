# `tyc` Subcommand Reference

The full `tyc` surface. For background and design rationale, see `docs/cli.md` and `docs/long-term-plan.md`.

`tyc` is a single Rust binary built from `tyc/Cargo.toml`. Each subcommand reuses the same Salsa-backed pipeline (`tyc-syntax → tyc-resolve → tyc-types → tyc-analyse → tyc-desugar → tyc-emit → tyc-format`); third-party introspection rides on the side crate `tyc-venv`. The current release is **v1.0.0-beta.9**.

```bash
# One-time: build the compiler
cd tyc && cargo build --release && cd ..
alias tyc="$PWD/tyc/target/release/tyc"

# Or install a pre-built binary
curl -sSL https://raw.githubusercontent.com/codehalwell/typhon/main/install.sh | sh   # macOS/Linux
iwr -useb https://raw.githubusercontent.com/codehalwell/typhon/main/install.ps1 | iex  # Windows PowerShell
```

---

## Daily commands

### `tyc check [PATHS]`

Parse, resolve, type-check, and analyse — **no emit**. The CI-recommended command.

```bash
tyc check src/
tyc check src/ tests/
tyc check --stubs            # also diff every .dty against the module it describes
tyc check --with-ty          # (v0.12.0) also run Astral's `ty` over a throwaway build
```

Exits non-zero on any `tyc::*` diagnostic at `"error"` severity. Diagnostics are formatted via miette.

**v0.3.1: grouped diagnostics by source file** — errors render as `-- errors in ./src/a.ty --` blocks instead of interleaved by analysis phase, with a per-code summary tally and `tyc explain <code>` suggestion at the bottom.

**v0.12.0: third-party argument-type checking.** `tyc check` now consults venv signature introspection (the `tyc-venv` crate) for the *types* of arguments to fully-typed third-party functions / constructors, not just their arity — a wrong-typed argument fires `tyc::type_mismatch`. A declared dependency that's imported but can't be introspected surfaces the `unintrospectable-dependency` warning (`[strictness] unintrospectable-dependency`, default `"warn"`). `--with-ty` (normally emit-free `check` builds to a throwaway directory first) additionally runs the `ty` typeshed pass — see [`tyc ty`](#tyc-ty) and `[checker]` below.

**v1.0.0-beta.6: return types are followed.** Introspection follows a third-party function's, method's or property's annotated return class into that class, so calls and attribute reads on a dependency's *return values* are checked too (`result.usage()` on a property is `tyc::not_callable`; a PEP 702 `@deprecated` API warns as `tyc::deprecated`). From v1.0.0-beta.7, a dependency's generic class built without explicit type arguments (`Agent(model, output_type=Review)`) fits an annotation that names them (`-> Agent[None, Review]`), the same way `AgentRunResult[Any]` already fit `AgentRunResult[Review]`.

### `tyc build [PATHS]`

Full pipeline: parse → check → analyse → desugar → emit → format. Writes:

- `build/*.py` — the emitted modules.
- `build/.sourcemaps/*.py.map` — v2 source maps (per-statement `out_line → ty_line`). Location moved here in v0.6.1; legacy adjacent layout still readable.
- `build/typhon_runtime/` — generated package if you use `Result`, `go`, `lazy let`, `freeze let`, or auto-parallel.
- `build/*.pyi` — companion stubs for every `.dty`.
- `build/pyproject.toml` — merged with user-managed `[tool.*]` tables.

`[emit] format = true` (the default) runs `ruff format` post-emit, then sorts imports with `ruff check --fix --select I` (project ruff settings), so the output passes `ruff check`.

`tyc build tests/` (or `tyc build tests/test_x.ty`) compiles that directory/file instead of `src/`, type-checked against the project's modules, into `build/tests/` with a generated `conftest.py` that puts `build/` on `sys.path` — then `pytest build/tests`. Files an earlier build wrote that the current one does not are removed (tracked in `<out>/.tyc-build-manifest` — commit it alongside a committed `build/`, so a build on a fresh clone knows what it may remove). The build prints any change it makes to `pyproject.toml`'s dependency lists; `typhon.toml` owns them (`tyc add`, not `uv add`), and `--no-sync` refreshes an existing `uv.lock`.

| Flag | Effect |
|---|---|
| `--out DIR` / `-o DIR` | Override `[project] out` |
| `--no-format` | Skip `ruff format` post-process |
| `--check` | Dry-run — list every file that *would* be created/overwritten without touching disk. Full pipeline still runs, so type errors surface |
| `--no-sync` (env: `TYC_NO_SYNC=1`) | Skip `uv sync` but still merge `pyproject.toml` (and relock an existing `uv.lock` with `uv lock --no-build` if the dependencies changed) |
| `--optimise` / `-O` (alias `--optimize`) | Apply `[optimise] level = 1` for this invocation — flips the default of `auto-memoise`, `auto-gather`, `auto-parallel`, and `pgo-memoise` to on. Overrides a config `level = 0`, but an explicit `[strictness]` entry for any of those knobs still wins |
| `--with-ty` (v0.12.0) | After emit, run Astral's `ty` over the emitted Python (typeshed-backed second-stage check); errors fail the build. Equivalent to `[checker] external = "ty"` for one invocation |

When `[checker] external = "ty"` is set in `typhon.toml` (or `--with-ty` is passed), `tyc build` runs the `ty` pass automatically after a successful emit, re-attributing `ty`'s diagnostics to the originating `.ty` line via the `.py.map` sidecars. This is the only path that type-checks against **typeshed** (C-extension + stdlib APIs that venv introspection can't model). Requires `ty` on `PATH`. `[checker] external-args = [...]` forwards extra flags verbatim.

### `tyc fmt [PATHS]`

Parse and pretty-print `.ty` source in place. Wraps `ruff format` applied to a Typhon-aware printer. Idempotent.

```bash
tyc fmt src/
tyc fmt src/main.ty
tyc fmt --check src/         # -c: exit non-zero if anything would change; write nothing (CI mode)
```

`--check` / `-c` is the only flag — there is no `--diff` or `--quiet`. `tyc fmt` collects `.ty` files only; `.dty` stubs are not formatted.

A file that does not parse is reported and skipped — the walk carries on and the command exits non-zero at the end with a count, so one broken file never leaves a tree half-formatted and `--check` surfaces every failure in one run. The formatter accepts exactly what `tyc check` accepts (same sugar chain), converges in a single pass, and leaves `tyc build`'s emitted Python byte-identical (bar a generated `__typhon_guard_N` temporary, numbered from the line it came from).

In-process whitespace pass handles: trailing spaces, final newline, leading-tab expansion, line-ending normalisation, and **five PEP 8 spacing rules** (v0.3.0): space after `:`, spaces around `->`, space after `,`, single-space around binary `+`/`-` and top-level `=`, two blank lines before top-level `def`/`class`/`async def`. Falls back silently to in-process output on `ruff` failure.

Scientific-notation literals (`1e-12`, `2.5E+7`, `1.0e-12`) survive the whitespace pass intact (v0.7.0).

### `tyc lsp`

Run on stdio as a Language Server.

| Flag | Default | Purpose |
|---|---|---|
| `--log-level LEVEL` | `info` | Threshold for the status messages the server forwards to the editor over `window/logMessage`: `error` / `warn` / `info` / `debug` |

`--stdio` is accepted and ignored (`vscode-languageclient` appends it unconditionally; stdio is the only transport). Features today (verify against current code if it matters — the LSP grows):

- Diagnostics on `did_open` / `did_change`.
- Position-based hover (binding kind + mutability + signature; surfaces venv introspection failure reasons in v0.3.1).
- Go-to-definition (cross-file, `.ty` ↔ `.py` aware via `.py.map`).
- Completions (visible bindings + Typhon keywords + common builtins).
- Attribute resolution against class definitions and re-export-aware import resolution.
- Venv-driven member-access introspection (cached per session, invalidated on `pyvenv.cfg` mtime change; per-module timeout 10s as of v0.3.1).
- Prewarm dotted module path (v0.3.1): `import torch.nn as nn` warms `torch.nn`, not just `torch`.
- Semantic tokens: `newtype` paints as `class` at declaration and references (v0.6.0); class-body fields paint as `property` (v0.6.0).
- "Remove unused import" code action.

Editor wiring: `editors/vscode/` ships a reference extension (v0.2.3). Any LSP-aware editor can attach `tyc lsp` directly. The server does not provide `textDocument/formatting` — run `tyc fmt` from a pre-commit hook or an editor task.

### `tyc init [NAME] [--dir DIR]`

Scaffold a new project. With `NAME`, the scaffold lands in `<DIR>/<NAME>/` (`--dir` / `-d` defaults to `.`); without it, `DIR` itself is initialised and its basename becomes the project name:

```
NAME/
├── typhon.toml      # the commonly-tuned [strictness]/[emit] keys, commented
├── src/
│   └── main.ty      # canonical "Hello, world" — frozen dataclass + impl + Result/?/match
└── tests/
```

The default `typhon.toml` enables `[strictness] no-implicit-any = true`, `unused-import = "warn"`, `exhaustive-match = "error"`, `methods-in-class-body = "warn"`, `suggest-gather = true`, `require-with = "warn"`, `blocking-in-async = "warn"`, `allow-secret-comptime = false`, and `[emit] format = true`, with every other `[strictness]` / `[emit]` key present as a comment.

---

## Run / execute

### `tyc run [PATHS]`

Execute a Typhon program. **Default mode: the in-process tree-walking VM (`tyc-vm`)** — no `.py` written, no CPython spawn.

```bash
tyc run                              # VM, resolves src/main.ty
tyc run src/cli.ty                   # VM on a specific file
tyc run -- --port 8080 ./input.csv   # forward args to sys.argv
tyc run --compile                    # force build-then-exec via CPython
tyc run --no-fallback                # require the VM; do not fall back
tyc run --compile --temp -- --port 8080
```

| Flag | Mode | Purpose |
|---|---|---|
| `--compile` (alias `--no-vm`) | switch | Force build → exec CPython instead of using the VM |
| `--no-fallback` | vm-only | Fail with the VM's `ModuleNotFoundError` instead of taking the compiled path for an unmodelled import |
| `--entry FILE` | compile-only | Entry-point relative to build dir (default `main.py`) |
| `--python PATH` | both | Interpreter for the compiled path. Default: project `.venv` → `python3.<minor>` for `[python] target` → `python3` |
| `--temp` / `-t` | compile-only | Build into a tempdir deleted on exit; mutually exclusive with `--no-build` |
| `--no-build` | compile-only | Skip rebuild; assume persistent `build/` is current |

Compile-only flags are rejected by clap unless `--compile` is also passed. The script's exit code propagates verbatim.

**v1.0.0-beta.1 — automatic fallback.** `tyc run` scans the program's
imports *before* executing anything. An import the VM does not model
(`sqlite3`, `subprocess`, `numpy`, …) prints a `note:` and takes the
`--compile` path, so `tyc run` is a real drop-in for `tyc build` +
CPython rather than failing where the compiled path works. Nothing
half-executes and restarts. `--no-fallback` refuses instead.
Build *progress* now goes to stderr, so the program's stdout is the
program's alone.

**v0.3.1:** `tyc run` (VM mode) gates on the static `tyc check` pipeline first — unresolved names, type mismatches, and arity errors fail the same way `tyc check` would. Set `TYC_SKIP_CHECK=1` to bypass. `--compile` mode always gates on the full `tyc build` pipeline (no equivalent bypass).

**Standalone scripts.** `tyc run --compile script.ty` stages a temporary project with the script and its local imports. In beta.9 a sibling named `main.ty` keeps its own identity, and errors refer to the original files.

**Pydantic (v1.0.0-beta.9).** `tyc run` detects model declarations and Pydantic imports before execution and switches to compiled Python for validation. For a standalone script, install Pydantic in the interpreter selected by `--python` or the default interpreter. The VM alone (`--no-fallback`) does not validate model inputs.

**v0.9.0:** the VM now handles multi-file projects natively. Sibling `.ty` modules under the project source root load on demand; relative imports (`from .repo import x`, `from ..pkg.users import load`) resolve through a `Value::Module` cache. `tyc run --compile` now spawns `python -m <pkg>.main` instead of `python build/main.py` so relative imports in the entry point resolve correctly under the compiled path too. The VM also gained `Result` combinators, write/append/binary `open()` modes, class patterns on built-in types, `frozenset` dict keys, deep `freeze let`, comptime substitution, `lazy import np = numpy`, `class!` exception fields, `dataclasses.field(default_factory=...)` per-instance factories, and native shims for `collections.deque` / `heapq` / `contextlib` / `pydantic`. See [RUNTIME.md](RUNTIME.md) §2.4–§2.4c for the full surface.

See [RUNTIME.md](RUNTIME.md) for the VM's full feature surface and the fallback rules.

---

## Debugging emitted code

### `tyc trace [TRACEBACK_FILE] [--map-dir DIR]`

Read a captured Python traceback (from the file, or from stdin when the argument is omitted) and rewrite frames back to `.ty` source via the `.py.map` sidecars.

Every row is rewritten, not just the `File "…", line N` header: the source row CPython printed under a frame is replaced with the real `.ty` row and the column anchors (`~~~~^^^^`) are dropped, since their columns refer to the emitted line. Otherwise a frame naming `main.ty:10` sits above emitted Python — sometimes a generated name like `__typhon_qi_0__` — that does not exist there. Where the `.ty` is not readable from where `tyc trace` runs, the original row is kept.

```bash
python build/main.py 2> err.log
tyc trace err.log
python build/main.py 2>&1 | tyc trace            # no argument → stdin
tyc trace err.log --map-dir dist/                # sidecars live somewhere else
```

| Flag | Purpose |
|---|---|
| `--map-dir DIR` | Extra directory to search for sidecars (`<DIR>/.sourcemaps/<file>.py.map`, then the legacy adjacent `<DIR>/<file>.py.map`). By default each frame's map is located from its own `.py` path: `<dir>/.sourcemaps/<rel>.py.map` walking up to the build root, then a legacy `<file>.py.map` beside the `.py` |

There is no `--no-color` flag; output is plain text. Use after a production / CI failure where you only have the traceback. Pair with `tyc debug` for live stepping. Paths with spaces use a longest-candidate walk-left lookup (v0.5.0). Cached per-line.

### `tyc profile [PATH] [--sample|--instrument] [--out DIR] [-- ARGS]`

Two modes. **Sampling** (default on a 3.15+ `[python] target`, or `--sample`): builds, runs the entry point under CPython 3.15's Tachyon sampler (`python -m profiling.sampling run --collapsed`, PEP 799), maps every project frame through the `.py.map` sidecars to `src/<file>.ty:<func>:<line>`, writes `typhon-profile.collapsed` next to `typhon.toml` (speedscope / inferno / `flamegraph.pl` format; Tachyon's raw file stays in `<out>/.profile/`), and prints a self%/total% table. No rewriting, so methods, closures and coroutines are covered. Flags: `--python` (default `.venv`, then `python3.<minor>`; must be 3.15+), `--entry FILE` (default `main.py`), `--rate`, `--mode wall|cpu|gil|exception`, `--async-aware`, `--all-threads`, `--top N`, `-- ARGS` for the program. It does **not** write `typhon-profile.json`, so it doesn't feed `pgo-memoise`.

**Instrumenting** (default below 3.15, or `--instrument`): builds, then rewrites every emitted `.py` so each **top-level** `def` / `async def` (not methods, not nested functions, not the generated `typhon_runtime/` helpers) is wrapped in a call-count + wall-clock timing decorator, dropping a `typhon_profile.py` helper next to the emitted code. `tyc profile` does **not** run the program and takes no program arguments — you run the instrumented entry point yourself; on interpreter exit an `atexit` hook writes `typhon-profile.json`, a JSON object keyed `"<module>.<qualname>"` (`fn.__module__` + `fn.__qualname__`) with `{"calls": N, "total_seconds": F}` values. Feeds `[strictness] pgo-memoise`:

```bash
tyc profile --instrument             # instrumented build → build/ (or --out DIR)
python build/main.py --bench         # run from the project root; typhon-profile.json written on exit
tyc build                            # with [strictness] pgo-memoise = true (or [optimise] level = 1),
                                     # hot pure functions are promoted to @functools.cache
```

| Flag | Purpose |
|---|---|
| `--out DIR` / `-o` | Output directory for the instrumented build, forwarded to `tyc build` |

Round-trip rules: run the instrumented program **from the project root** — the profile lands in the process's working directory (override with `TYPHON_PROFILE_OUT`) and `tyc build` reads `typhon-profile.json` from the directory holding `typhon.toml`. Keys match **per module**: `users.find_user` promotes `find_user` in `src/users.ty` only; the entry module runs as `__main__`, so its functions are recorded as `__main__.<fn>`, and both that spelling and `main.<fn>` are accepted for `src/main.ty` (a bare `<fn>` key matches by name as a fallback for other profilers). Only inferred-pure functions whose call count meets `pgo-min-calls` (default 100) are promoted; a function already carrying `@memo` is never double-decorated. A missing profile is neither an error nor a warning — PGO is best-effort.

### `tyc debug`

Builds, then execs `python -m pdb build/main.py` (default debugger).

**v0.5.0: Typhon-aware pdb wrapper.** `tyc debug` writes a one-shot Python wrapper that subclasses `pdb.Pdb`, loads every `.py.map` under the build directory at startup, and overrides `do_list`, `do_where`, `format_stack_entry`, and `prompt` so the **entire debugger UI reads `.ty` coordinates** — list output, stack traces, the prompt itself. Pass `--raw-pdb` to opt out.

```bash
tyc debug
tyc debug --entry api.py --debugger pudb
tyc debug --break src/main.ty:42                  # Typhon-coordinate breakpoint
tyc debug --break src/main.ty:42 --break src/handlers.ty:100   # repeatable
tyc debug --raw-pdb                                 # skip the source-mapping wrapper
tyc debug -- --verbose --port 8080                  # forward args to the script
```

| Flag | Default | Purpose |
|---|---|---|
| `--entry FILE` | `main.py` | Entry-point relative to the build dir |
| `--python PATH` | `python3` | Interpreter |
| `--debugger MODULE` | `pdb` | Module to launch under `python -m` (e.g. `pudb`, `ipdb`, `debugpy`) |
| `--break TY:LINE` | — | Set breakpoint at `<ty-file>:<line>` — translated through `.py.map`. Repeatable. Windows-style `C:\foo.ty:10` and POSIX paths both work |
| `--no-build` | — | Skip rebuild; assume `build/` is current |
| `--raw-pdb` | — | Opt out of the source-mapping wrapper |

Frames surface as `[ty] <src>:<line>` after every pause. Pair with `tyc trace` for captured-traceback remapping.

---

## Migration

### `tyc migrate [--check] PATH`

Convert typed Python (`.py`) → Typhon (`.ty`) in one pass:

- `Optional[T]` / `T | None` / `Union[T, None]` (incl. `typing.Union[...]` qualified form) → `T?` in annotations. Multi-arm `Union` falls through to PEP 604 pipe syntax. Dead `typing.Union` import elided.
- `Optional["Item"]` → `"Item?"` (the `?` goes *inside* the forward-ref string; v0.3.0).
- `class X(Generic[T]):` → `class X[T]:` (PEP 695). Multi-parameter, mixed bases, qualified `typing.Generic` forms all covered (v0.3.1). Module-level `T = TypeVar("T")` (incl. bounded / `constraints=`) is **dropped**. `TypeVar` / `Generic` imports elided when no longer referenced.
- `NewType("X", T)` → `newtype X = T` (v0.5.0). Matching `from typing import NewType` entries pruned.
- `class X(Protocol):` → `interface X:` (v0.5.0). `class X(Protocol[T]):` → `interface X[T]:`. Multi-base forms untouched.
- `@dataclass(frozen=True[, ...])` → `class X frozen:` (v0.5.0). The `@dataclass` decorator and `from dataclasses import dataclass` are dropped (Typhon `class` emits dataclasses). The modifier binds to the class **name**, ahead of any base list — `class X frozen(Base):`, `class X[T] frozen(Base):`.
- A rewrite that empties a block (a `Protocol` import that `interface` made dead inside a version guard) leaves a `pass` under the header, so the output still has a suite.
- Rewrites fire on **code only**: text inside a string literal is copied through verbatim, however much of it reads like code. A method travels into its `impl` block whole — wrapped signature, decorator stack, and a docstring whose backslash continuation reaches column zero.
- Scale check: 1,110 of the 1,114 `.py` files in a CPython 3.13 `lib/` tree (stdlib + site-packages) migrate to source that parses. The four that do not are heavily metaprogrammed (`typing_extensions`, `pkg_resources`, `yaml.resolver`).
- Module-level annotated assignments (`x: int = 1`) gain `let` (or `mut` if later reassigned).
- Function-body plain assignments gain `let` on first occurrence per function, promoted to `mut` if the same name is reassigned anywhere else in the file (file-wide flag — deliberate over-approximation; `mut` on an unmutated binding still type-checks).
- Class-body annotated assignments left untouched (those are field declarations).

```bash
tyc migrate src/app.py            # writes src/app.ty alongside src/app.py
tyc migrate --check src/app.py    # preview: print the migrated source to stdout, write nothing
```

`--check` is a **preview**, not a diff: it prints the migrated source (one block per file) and exits 0 whenever the migration itself succeeds — there is no "changes needed" exit code. To gate CI, diff the preview against a checked-in `.ty`. After migration, run `tyc check src/` and fix the remaining diagnostics manually — typically design-level issues (`try/except` shapes, framework bases), since function-body locals already receive `let` / `mut` (the `mut` promotion is a file-wide over-approximation worth a review on large ports).

The third-party-corpus sweep at `stress/third-party-py-corpus/` round-trips representative fixtures through `tyc migrate` + `tyc check` in CI; the opt-in nightly `stress/pypi-sweep/sweep.py` pip-installs `attrs` / `click` / a small Pydantic-using package and round-trips them.

---

## Second-opinion type-checking

### `tyc ty`

Builds the project, then runs [Astral's `ty`](https://github.com/astral-sh/ty) checker against the emitted Python. Independent verification that the lowering is sound.

**v0.5.0: diagnostic attribution via `.py.map`.** Captures `ty`'s output and rewrites every `path.py:LINE[:COL]:` reference back to `.ty` coordinates via the source-map loader (`commands/source_map.rs`). Pass `--raw` to forward output verbatim.

```bash
pip install ty                    # or: uv tool install ty
tyc ty
tyc ty --out build/               # write emitted Python to an explicit directory
tyc ty --watch                    # re-runs on .ty/.dty change
tyc ty -- --strict                # forward flags to `ty check`
tyc ty --raw                      # disable .ty path attribution
```

| Flag | Purpose |
|---|---|
| `--out DIR` | Write emitted Python here instead of a temp dir |
| `--ty-bin BIN` | Path to the `ty` executable (default: `ty`) |
| `--no-build` | Skip the build step; requires `--out` |
| `--watch` | Watch source dir and re-run on `.ty` / `.dty` changes |
| `--raw` | Opt out of `.py:LINE:COL` → `.ty:LINE:COL` rewriting |

**v0.12.0: the same `ty` pass is wired into the build.** Set `[checker] external = "ty"` in `typhon.toml` (or pass `--with-ty` to `tyc build` / `tyc check`) to run `ty` automatically after a successful emit — `ty` errors fail the build, so it's CI-gating. The standalone `tyc ty` command and the build hook share one `run_ty_check` helper. `tyc ty` remains the way to run it ad-hoc (with `--watch`, explicit `--out`, etc.). The embedded in-process `ty` (Phase 2) was prototyped but is **not shipped** — it needs a git dependency the repo's `cargo deny` policy disallows, and adds no capability over the subprocess path.

See `docs/ty-integration.md` for the integration design notes.

### `tyc stubtest`

Builds, then runs `python -m mypy.stubtest <module>` against every emitted `.pyi`. Runtime introspection probe complementing `tyc check --stubs`'s AST diff — catches dynamically-created members the AST can't see (`__init_subclass__` injection, metaclass-driven member registration, Pydantic auto-generated fields).

```bash
tyc stubtest
tyc stubtest --keep-going          # probe every module past first failure
```

| Flag | Purpose |
|---|---|
| `--out DIR` | Write emitted Python here instead of tempdir |
| `--no-build` | Skip build (requires `--out`) |
| `--python BIN` | Default `python3` |
| `--keep-going` | Probe every module past first failure |

Requires `mypy` in the chosen interpreter. Missing `mypy` surfaces a clear install-pointer error.

---

## Diagnostics catalog

### `tyc explain CODE`

Prints the catalog entry for a `tyc::` code (mirrors `rustc --explain`). Accepts short (`immutable_assign`) or fully-qualified (`tyc::immutable_assign`).

```bash
tyc explain immutable_assign
tyc explain tyc::nullable_use
tyc explain --list                # print every code one per line
tyc explain --list | fzf | xargs tyc explain   # interactive picker
```

Every diagnostic carries a `url(https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/<code>.md)` miette attribute; catalog pages also live under `docs/diagnostics/<code>.md`.

### `tyc cheatsheet`

Prints `docs/cheatsheet.md` to stdout. Embedded in the binary; works offline.

---

## REPL

### `tyc repl`

Interactive Typhon evaluator. Each prompt accumulates source, recompiles the whole session through the full Typhon pipeline, and executes the result with a Python interpreter. Only the new tail of stdout is displayed after each input.

```bash
tyc repl                          # auto-detects python3.13 / python3.12 / python3
tyc repl --load src/lib.ty       # pre-load a .ty file as the initial session
tyc repl --python python3.13     # specific interpreter
```

REPL meta-commands:

| Input | Effect |
|---|---|
| `:quit` | Exit |
| `:reset` | Clear accumulated session |
| `:show` | Dump current session source |

Known limitations:

- Each prompt **re-executes the entire accumulated session**. Side effects fire once per prompt.
- Multi-line blocks end on the first blank line.
- No readline / arrow-key support yet.
- Prompts are skipped when stdin is piped (v0.3.0 O26 fix).

Bare single-line expressions auto-print their `repr(...)` — `>>> 1 + 1` prints `2` — matching the universal REPL convention.

For exploratory typing, paired with `tyc check src/` in a watcher, is usually a better dev loop.

---

## Package management (`uv` surface)

### `tyc add PACKAGE[@VERSION]...`

Rewrite `[dependencies]` / `[dev-dependencies]` in `typhon.toml`, then shell out to `uv` for the install.

```bash
tyc add requests                  # bare name → "*" (any version)
tyc add requests@2.31             # → ">=2.31" (semver-prefix conversion)
tyc add --dev pytest@8.2          # under [dev-dependencies]
tyc add --no-sync foo bar baz     # batch edits; finish with `tyc sync`
tyc add --dir ../other rich       # edit another project's typhon.toml (default: .)
```

| Flag | Purpose |
|---|---|
| `--dev` | Target `[dev-dependencies]` instead of `[dependencies]` (also on `tyc remove`) |
| `--no-sync` | Skip the `uv` install step (also on `tyc remove`) |
| `--dir DIR` | Project directory whose `typhon.toml` to edit, default `.` (also on `tyc remove`; `tyc sync` takes the project directory as its positional `PATH`) |

If `uv` is missing, `tyc add` still rewrites the manifest and prints an "install uv" message.

### `tyc remove PACKAGE`

```bash
tyc remove rich
tyc remove --dev pytest
tyc remove --no-sync foo          # don't run uv afterwards
```

### `tyc sync`

Materialise `[dependencies]` into a generated `pyproject.toml` and run `uv sync` to install.

```bash
tyc sync
tyc sync --dry-run                # print the generated pyproject.toml, don't write/install
```

The generated `pyproject.toml` carries `[project] name/version/requires-python/dependencies` plus `[dependency-groups].dev` when `[dev-dependencies]` is non-empty; user-managed `[tool.*]` tables and other `[project]` keys are preserved byte-for-byte.

---

## Tooling

### `tyc install`

Materialise embedded tooling assets into the current project. The one target today is the `typhon` Claude skill.

```bash
tyc install skill                 # write .claude/skills/typhon/ into the current project
tyc install skill --force         # overwrite an existing copy
tyc install skill --dir ../other  # target a different project root
tyc install skill --list          # print the files that would be written, write nothing
```

`tyc install skill` writes the whole skill tree — `SKILL.md`, every sibling reference (`REFERENCE.md`, `CLI.md`, `PITFALLS.md`, `DIAGNOSTICS.md`, `COOKBOOK.md`, `RUNTIME.md`, `PACKAGING.md`), and the `references/` examples folder with its index — into `<dir>/.claude/skills/typhon/`. The skill is **embedded in the `tyc` binary at build time** (`include_str!`), so the command works from any directory with no network access and no dependency on the Typhon source checkout.

| Flag | Effect |
|---|---|
| `--force` | Overwrite files that already exist. Without it, `tyc install skill` refuses if `.claude/skills/typhon/SKILL.md` is already present (exit code `1`) so an existing, possibly-customised copy is never clobbered |
| `--dir PATH` | Install into `PATH/.claude/skills/typhon/` instead of the current directory |
| `--list` | Dry-run: print every relative path that would be written, then exit `0` without touching disk |

The installed copy is a verbatim snapshot of the skill shipped with the `tyc` you ran, so `tyc --version` tells you which release of the skill you'll get. Re-run with `--force` after upgrading `tyc` to refresh a vendored copy.

---

## CI integration

Recommended pipeline:

```yaml
- run: tyc check src/                  # primary gate; non-zero on any error severity
- run: tyc check --stubs               # if you ship .dty stubs
- run: tyc ty                          # second-opinion (needs `pip install ty`)
- run: tyc stubtest                    # runtime probe (needs mypy in the venv)
```

For projects that publish their `tyc`-built `.py` alongside Typhon source:

```yaml
- run: tyc build
- run: tyc trace ci-traceback.log      # optional; useful when integration tests fail
```

---

## Exit codes (uniform across subcommands)

| Code | Meaning |
|---|---|
| `0` | Success, no diagnostics at `"error"` severity |
| `1` | Diagnostics at `"error"` severity present (or parse/type/build/spawn failure) |
| `2` | Usage / argument error |
| `>2` | Unexpected internal error (please file an issue with the full output) |

Diagnostics at `"warn"` severity do **not** affect exit code.

For `tyc run` / `tyc debug`, the child's exit code propagates verbatim.

---

## Environment variables

| Var | Effect |
|---|---|
| `TYPHON_VERSION` | Used by `install.sh` / `install.ps1` to pin a release tag (default: latest) |
| `TYPHON_INSTALL_DIR` | Used by installers to override the install location |
| `TYC_SKIP_CHECK=1` | Skip the pre-VM static check in `tyc run` (v0.3.1) — does NOT affect `--compile` mode |
| `TYC_NO_SYNC=1` | Equivalent to `--no-sync` on `tyc build` (`tyc add` / `tyc remove` only honour the explicit `--no-sync` flag) |
| `TYPHON_PROFILE_OUT` | Read by the program `tyc profile` instrumented, at run time: where to write the profile (default `typhon-profile.json` in the working directory) |
| `TYC_NO_INTROSPECT=1` | (v1.0.0-alpha.3) Disable venv dependency introspection in `tyc check` / `tyc build` / the LSP — a kill-switch for the "opening a project imports its dependencies" trust boundary. Third-party calls degrade to permissive `Unknown`. See `SECURITY.md`. |
