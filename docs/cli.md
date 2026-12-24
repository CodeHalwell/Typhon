# CLI Reference

> Excerpted from the [long-term plan](long-term-plan.md). The plan is the source of truth.

Typhon ships a single binary, `tyc`, that handles every stage of the workflow. Subcommands are built with `clap` v4.

## Subcommands

| Command | Purpose |
|---------|---------|
| `tyc build` | Full pipeline: parse, check, analyse, desugar, emit, format. Also bootstraps the Python environment — merges the owned keys (`[project] name/version/requires-python/dependencies`, plus `[dependency-groups].dev` when `[dev-dependencies]` is non-empty) into `pyproject.toml` (preserving any user-managed `[tool.*]` / other `[project]` keys) and runs `uv sync` so `.venv` is ready. `uv sync` failure is downgraded to a warning. `--check` is a dry-run mode that lists every file that *would* be written without touching disk. |
| `tyc check` | Up to analyser, no emit. Used by CI. |
| `tyc fmt` | Format `.ty` source. The pipeline runs a Typhon-aware whitespace normaliser first (collapsing interior whitespace, tidying bracket/comma spacing, expanding leading tabs, normalising line-endings) and then, when the post-normalised buffer contains no Typhon-only tokens, pipes it through `ruff format` for the spacing rules around `:`, `=`, and `->`. If `ruff` is missing on `PATH` or fails, the in-process output is kept. |
| `tyc lsp` | Run as a Language Server on stdio. `--log-level {error,warn,info,debug}` (default `info`) sets the threshold for the status messages forwarded to the editor over `window/logMessage`; `--stdio` is accepted as a no-op for `vscode-languageclient`. |
| `tyc init` | Scaffold a new project: `typhon.toml`, `src/`, `tests/`. The generated `src/main.ty` includes a frozen dataclass, an `impl` block, a `mut` binding, and a `Result`/`?`/`match` example; the generated `typhon.toml` ships the commonly-tuned `[strictness]` / `[emit]` keys with a comment (the full list is in [configuration.md](configuration.md)). |
| `tyc install skill` | Write the embedded `typhon` Claude skill (`SKILL.md` + sibling reference docs + the `references/` example programs) into `.claude/skills/typhon/` of the current project. The skill is bundled into the binary at build time, so it works offline. `--force` overwrites an existing copy, `--dir PATH` targets another root, `--list` previews the files without writing. |
| `tyc trace` | Map a Python traceback (a file argument, or stdin when omitted) back to Typhon source via `.py.map` files. Every row is rewritten, not just the `File "…", line N` header: the source row under each frame becomes the real `.ty` row and the column anchors are dropped, so no emitted Python is shown under a `.ty` line. Frames inside an `ExceptionGroup` traceback (`  |   File "…"`, as every failed `gather:` prints) are rewritten too. `--map-dir DIR` adds a directory to search for sidecars; by default each frame's map is located from its own `.py` path (`<dir>/.sourcemaps/<rel>.py.map`, then a legacy adjacent `.py.map`). |
| `tyc profile` | Build, then find the hot functions: on a 3.15+ target, run the program under CPython's sampling profiler and map the stacks back to `.ty` lines; below 3.15 (or with `--instrument`), instrument every top-level function instead. See [`tyc profile`](#tyc-profile), including the round trip into `[strictness] pgo-memoise`. |
| `tyc migrate` | Convert typed Python (`.py`) to Typhon (`.ty`): rewrites `Optional[T]`/`T \| None` → `T?`, adds `let`/`mut` to module-level annotated assigns *and* function-body plain assignments, strips `@dataclass` decorators. |
| `tyc ty` | Build the project and run Astral's `ty` checker against the emitted Python. Requires `ty` on `PATH` (`pip install ty`). Supports `--watch` for continuous feedback. |
| `tyc stubtest` | Build the project and run `python -m mypy.stubtest` against every emitted `.pyi` stub. Complements `tyc check --stubs` (which performs an AST diff) by catching dynamically-created attributes the AST cannot see. Requires `mypy` in the chosen interpreter (`pip install mypy`). |
| `tyc repl` | Interactive Typhon evaluator. Reads `.ty` source one block at a time, compiles it through the full pipeline, and executes the result with a Python interpreter. |
| `tyc debug` | Build the project and launch the emitted Python under a debugger (default `pdb`). Repeatable `--break <ty-file>:<line>` flags translate Typhon source locations through the v2 `.py.map` and inject `-c "break …"` into the debugger session, so breakpoints set on `.ty` lines fire on the corresponding emitted Python lines. |
| `tyc run` | Execute a Typhon program. By default uses the in-process tree-walking VM ([docs/vm.md](vm.md)) — no `.py` is written, no CPython is spawned; a program importing a module the VM does not model takes the compiled path automatically (`--no-fallback` to refuse). `--compile` (alias `--no-vm`) forces the build-then-exec path; pair with `--temp` to build into a tempdir that is removed on exit. |
| `tyc explain <code>` | Print the diagnostic catalog entry for a `tyc::` code (mirrors `rustc --explain`). Accepts the short form (`immutable_assign`) or the fully-qualified `tyc::immutable_assign`. Use `tyc explain --list` to print every code the explainer knows about. Every catalog page also lives at `docs/diagnostics/<code>.md` and is linked from the `url(...)` clause on each diagnostic. |
| `tyc cheatsheet` | Print the 30-second Typhon cheat sheet (from [docs/cheatsheet.md](cheatsheet.md)) to stdout. Handy when you need a syntax refresher without leaving the terminal. |
| `tyc add` / `tyc remove` / `tyc sync` | Lightweight package-manager surface over `uv`: rewrite `[dependencies]` / `[dev-dependencies]` in `typhon.toml` and run `uv sync` to install. |

## Typical workflow

```bash
# Build the compiler
cd tyc
cargo build --release

# Scaffold a new project
./target/release/tyc init myapp
cd myapp

# Format and check
tyc fmt src/
tyc check src/

# Emit Python (also generates pyproject.toml + .venv + runs `uv sync`)
tyc build
```

## `tyc build`

Use a dedicated output directory such as `build/`. Keep hand-written files
in `src/`. The current compiler refuses a source directory as its own output,
including via `--out`. When the trees overlap it checks for collisions before
writing. On beta.8, pointing output at `src/` can overwrite a Python file.
If you replace your last `.ty` file with Python on beta.8, build into a fresh
output directory to avoid running stale code.

When a build includes Typhon sources, keep
`typhon_runtime/` available for generated helpers. Overlapping trees reserve
these paths up front, even when a particular build uses no runtime helpers.

In addition to the codegen pipeline, every `tyc build` bootstraps the
Python environment for the project:

1. **`pyproject.toml` merge.** The keys this tool owns — `[project] name`,
   `version`, `requires-python`, `dependencies`, plus
   `[dependency-groups] dev` when `[dev-dependencies]` is non-empty —
   are derived from `typhon.toml` and written into `pyproject.toml` at
   the project root. If the file already exists, the merge is
   non-destructive: header comments, `[tool.*]` tables, and any
   `[project]` keys the user manages themselves (`authors`, `readme`,
   `classifiers`, …) are preserved byte-for-byte.
2. **`uv sync --python <target>`.** Materialises `.venv` (creating it on
   first run) and installs the manifest, pinned to the `[python] target`
   (`3.13`, `3.15t`, …) so `.venv` runs the Python the code was checked
   against; changing the target recreates `.venv` on the next build. When `uv` isn't on `PATH`, or when `uv sync`
   itself returns non-zero, the failure is downgraded to a warning so
   the `.py` artefacts still land — the codegen output is useful
   regardless of whether the install step resolved.
   `tyc build` prints what the merge added to or removed from the
   dependency lists. `typhon.toml` owns them, so a package added with
   `uv add` rather than `tyc add` is dropped — the note says so. A
   `model` declaration (`pub model` included) adds `pydantic`.
   With `--no-sync` and an existing `uv.lock`, a changed manifest is
   relocked with `uv lock --no-build` (resolution only: nothing is installed and no package is built from source) so a
   later `uv sync --locked` does not fail on a stale lockfile.
3. **`.py` files in `src/` are copied verbatim** to the output dir
   (skipping `__pycache__/`, `tests/`, `.venv/`, and dotfiles), so a
   hand-written Python helper next to your `.ty` source is importable
   from the emitted code. A relative `.py` import that resolves outside
   `src/` fires `tyc::orphan_py_import`.

4. **Stale outputs are removed.** Each output directory keeps a
   `.tyc-build-manifest` of the files the build wrote; a file an earlier
   build wrote that this one did not (a renamed or deleted module, a
   `typhon_runtime/` the code no longer needs) is deleted. For a build
   directory from before the manifest existed, compiled modules with a
   leftover `.sourcemaps/` sidecar and the generated `typhon_runtime/`
   are recognised the same way. Cleanup leaves unrelated files in place. **If you commit `build/`, commit `.tyc-build-manifest` with
   it** (and don't let a `.*` rule in `.gitignore` drop it): a build on
   a fresh clone reads it to know which files it may remove.
5. **Emitted Python passes `ruff check`.** With `[emit] format = true`
   and `ruff` on `PATH`, the import block is sorted with `ruff check
   --fix --select I` using the project's own ruff settings, after
   `ruff format`. The compiler also places `__all__` after the imports,
   imports only the `Ok` / `Err` / `Result` names a module uses, and
   keeps the generated `typhon_runtime/` lint-clean.

**Building tests and other directories.** `tyc build` compiles the source
tree (`[project] src`). Pass a directory inside the project to compile that
instead — typically `tyc build tests/` — or a single file
(`tyc build tests/test_calc.ty`). The unit is type-checked against the
project's modules (so `from calc import add` with the wrong arguments fails
the build) and written to `<out>/<path>` (`build/tests/`), or to `--out`.
A generated `conftest.py` puts the project's build output on `sys.path`, so
`pytest build/tests` imports the compiled modules; a `conftest.ty` /
`conftest.py` of your own replaces it. A partial build leaves
`pyproject.toml` and the project's own output alone. A path inside `src/`
builds the whole project, as before; a path inside the build output is an
error.

The intent is that `tyc build` followed by `python build/main.py` works
out of the box on a freshly cloned project, no separate `tyc sync`
step required. That holds for a flat source root even when its modules
import each other with `from .sibling import x`: the emitted `build/`
directory is not a package, so those imports are emitted absolute
(`from sibling import x`), which is what `python build/main.py` — where
`build/` is `sys.path[0]` — resolves. A source root that *is* a package
(with `__init__.ty` or `__init__.py`) uses relative imports for its
generated runtime as well. Run it from the project root with
`python -m build.main` or `tyc run --compile`.

| Flag | Effect |
|------|--------|
| `--out DIR` / `-o` | Override the `[project] out` directory. Relative paths resolve against the project root. |
| `--no-format` | Skip the `ruff format` post-process. |
| `--check` | Dry-run: list every file that *would* be created or overwritten without touching disk. The full pipeline still runs, so type errors continue to surface. |
| `--no-sync` | Skip the `uv sync` step; `pyproject.toml` is still merged so the next regular build picks the manifest up, and an existing `uv.lock` is refreshed with `uv lock --no-build` when the dependency list changed. Also honoured via `TYC_NO_SYNC=1`. |
| `--optimise` / `-O` (alias `--optimize`) | Apply `[optimise] level = 1` for this invocation — flip the default of `auto-memoise`, `auto-gather`, `auto-parallel`, and `pgo-memoise` to on. Overrides a config `level = 0`, but an explicit `[strictness]` entry for any of those knobs still wins (so `-O` never silently re-enables a knob you set to `false` by hand). See [`[optimise]`](configuration.md#optimise). |
| `--with-ty` (v0.12.0) | After a successful emit, run Astral's `ty` over the emitted Python (typeshed-backed second-stage check) and re-attribute its diagnostics to the `.ty` source. `ty` errors fail the build. Equivalent to setting `[checker] external = "ty"` for one invocation; requires `ty` on `PATH`. |

When `[checker] external = "ty"` is set in `typhon.toml` (see [configuration.md](configuration.md#checker)), the same `ty` pass runs automatically after every `tyc build`. `tyc check --with-ty` works too — since `check` is normally emit-free, it builds to a throwaway directory first. This is the only path that type-checks against **typeshed**, so it catches misuse of C-extension and stdlib APIs that runtime venv introspection can't model (e.g. `os.path.join(1, 2)`). See [`tyc ty`](#tyc-ty) and [ty-integration.md](ty-integration.md).

> **Third-party argument-type checking (v0.12.0).** Independently of `ty`, `tyc build` / `tyc check` now type-check the *arguments* to fully-typed third-party functions and constructors via venv signature introspection (not just their arity) — a wrong-typed argument fires `tyc::type_mismatch`. A declared dependency that's imported but can't be introspected surfaces the `unintrospectable-dependency` warning (`[strictness] unintrospectable-dependency`, default `"warn"`). Since v1.0.0-beta.6 introspection also **follows return types into their classes** (functions, methods and properties, transitively, up to 400 classes per module), records properties as properties, and reads PEP 702 `__deprecated__` markers: calls on a dependency's return values are arity- and type-checked, a deprecated call warns with `tyc::deprecated`, and calling a returned object whose class has no `__call__` is `tyc::not_callable`. Followed classes are permissive in assignability, and their nullable (`X | None`) results stay `Unknown`.

## `tyc check`, `tyc fmt`, `tyc init`, `tyc lsp`, `tyc trace`

The remaining daily-loop commands have small flag sets:

| Command | Flag | Effect |
|---------|------|--------|
| `tyc check [PATH]...` | `--stubs` | Also parse + type-check every `.dty` under the checked paths and diff each stub's surface against its sibling `.ty` (preferred) or `.py` implementation; findings surface as `tyc::stub_mismatch` at the `[strictness] stub-check` severity (default `"error"`). |
| | `--with-ty` | Build to a throwaway directory and run Astral's `ty` over it (see [`tyc build`](#tyc-build)). |
| `tyc fmt [PATH]...` | `--check` / `-c` | Exit non-zero if any file would change; write nothing. The only `fmt` flag — there is no `--diff` / `--quiet`. `tyc fmt` collects `.ty` files only (`.dty` stubs are not formatted). A file that does not parse is reported and skipped rather than aborting the walk; the command still exits non-zero, with a count of the files it could not format. The formatter accepts exactly what `tyc check` accepts — both run the same sugar-expansion chain — formatting converges in one pass, and `tyc build` emits byte-identical Python before and after it (bar a generated `__typhon_guard_N` temporary, numbered from the line it came from). A file that resolves outside the project (the nearest directory above the path with a `typhon.toml`) — through `src -> ../elsewhere` or a link inside the tree — is skipped with a warning, never written through. |
| `tyc init [NAME]` | `--dir DIR` / `-d` | Directory to initialise (default `.`). With `NAME`, the scaffold lands in `<DIR>/<NAME>/`; without it, `DIR` itself is initialised and its basename becomes the project name. An existing `typhon.toml` or `src/main.ty` (or a symlink at either path) stops it before it writes anything. The generated `typhon.toml` targets Python 3.15 (`[python] target = "3.15"`; change it to `"3.13"` or `"3.14"` to support older interpreters), and leaves `auto-memoise` / `auto-gather` / `auto-parallel` / `pgo-memoise` unset, so `[optimise] level = 1` and `tyc build -O` turn them on. |
| `tyc lsp` | `--log-level LEVEL` | `error` / `warn` / `info` (default) / `debug` — threshold for status messages forwarded over `window/logMessage`. `--stdio` is accepted as a no-op. |
| `tyc trace [TRACEBACK]` | `--map-dir DIR` | Extra directory to search for `.py.map` sidecars (`<DIR>/.sourcemaps/<file>.py.map`, then `<DIR>/<file>.py.map`). Without a `TRACEBACK` argument the traceback is read from stdin. |

`tyc lsp` loads `typhon.toml` with the same validating loader as the CLI (an absolute or `..` `[project] src` is refused, not walked; an invalid file is reported as a diagnostic on `typhon.toml` and each open file is checked on its own) and lists the source tree with the same symlink-safe walk, cached across keystrokes and refreshed on watched-file create/delete events, when a file missing from the listing is opened, or after five seconds. A malformed frame gets a `-32700` / `-32600` error reply and the server keeps reading; it exits 0 after `shutdown` + `exit` and 1 on `exit` without `shutdown` or when stdin closes first.

`tyc check DIR` splits `DIR` at every nested `typhon.toml`: each nested project is checked with its own config and module set, as `tyc check <that project>` would check it, and files outside every nested project are checked together under the config found for `DIR`. A folder of independent apps (`tyc check examples/`) therefore never resolves one app's imports against another app's modules.

The binary has no global flags beyond `--help` / `--version`: no `--quiet`, `--verbose`, `--color`, or `--manifest` (every command discovers `typhon.toml` by walking up from the path it was given).

## `tyc profile`

`tyc profile` has two modes. **Sampling** is the default when `[python] target` is 3.15 or later; **instrumenting** is the default below that, and `--instrument` / `--sample` pick one explicitly.

### Sampling (3.15+)

Runs the normal `tyc build`, then runs the built entry point under CPython 3.15's sampling profiler, Tachyon (`python -m profiling.sampling`, [PEP 799](https://peps.python.org/pep-0799/)). Nothing is rewritten, so methods, nested functions, lambdas and coroutines are all visible, and the overhead is low. Tachyon's collapsed stacks are mapped through the build's `.py.map` sidecars, so every frame from the project names its `.ty` file and line (`src/main.ty:fib:4`); frames from the stdlib and third-party packages are left as they are. The result is written to `typhon-profile.collapsed` next to `typhon.toml` (the input format of [speedscope](https://www.speedscope.app/), inferno and `flamegraph.pl`), and a summary of the hottest functions is printed:

```text
1532 samples
  self%   total%  function (hottest line)
  71.2%    71.2%  fib (src/main.ty) @ src/main.ty:4
   9.8%    81.0%  Runner.go (src/main.ty) @ src/main.ty:13
```

```bash
tyc profile                          # build, run under the sampler, write typhon-profile.collapsed
tyc profile -- --bench 10            # arguments after `--` go to the program
tyc profile --mode cpu --rate 10khz  # CPU time only, sampled at 10 kHz
```

| Flag | Effect |
|------|--------|
| `--sample` / `--instrument` | Pick the mode instead of following the target. |
| `--python PYTHON` | Interpreter to sample under. Default: the project's `.venv`, then `python3.<minor>` for the target. It must have `profiling.sampling` (CPython 3.15+); an older one fails with a pointer to `--instrument`. |
| `--entry FILE` | Entry point inside the build directory (default `main.py`). A package entry runs as `python -m`. |
| `--rate RATE` | Sampling rate, e.g. `10khz` (Tachyon's default is 1 kHz). |
| `--mode wall\|cpu\|gil\|exception` | What a sample counts (default `wall`). |
| `--async-aware` | Rebuild stacks from asyncio tasks. |
| `--all-threads` | Sample every thread, not only the main one. |
| `--top N` | Rows in the printed summary (default 15). |
| `--out DIR` / `-o` | Build directory, forwarded to `tyc build`. |

Tachyon's raw output is kept in `<out>/.profile/tachyon.collapsed`. With `[optimise] jit = true` the program runs with `PYTHON_JIT=1`, as under `tyc run --compile`. The profiler reads the target process's memory, so a container or CI runner that forbids `ptrace` can reduce the sample count; Tachyon reports an error rate when that happens.

### Instrumenting

Runs the normal `tyc build`, then rewrites every emitted `.py` so each **top-level** `def` / `async def` (not methods, not nested functions, not the generated `typhon_runtime/` helpers) is wrapped in a lightweight timing decorator, and drops a `typhon_profile.py` helper next to the emitted code. `tyc profile --instrument` only produces the build. You run the instrumented entry point yourself with a representative workload, and on interpreter exit an `atexit` hook writes `typhon-profile.json` — a JSON object keyed `"<module>.<qualname>"` (`fn.__module__` + `fn.__qualname__`) with `{"calls": N, "total_seconds": F}` values.

```bash
tyc profile --instrument             # instrumented build → build/ (or --out DIR)
python build/main.py --bench         # run from the project root; typhon-profile.json is written on exit
tyc build                            # [strictness] pgo-memoise = true promotes hot pure fns to @functools.cache
```

| Flag | Effect |
|------|--------|
| `--out DIR` / `-o` | Output directory for the instrumented build, forwarded to `tyc build`. |

The `[strictness] pgo-memoise` round trip reads this mode's `typhon-profile.json`; the sampling mode doesn't produce one. Round-trip rules worth knowing:

- **Run from the project root.** The profile is written to the process's working directory (override with the `TYPHON_PROFILE_OUT` environment variable), while `tyc build` reads `typhon-profile.json` from the directory that holds `typhon.toml`.
- **Keys match per module.** A `users.find_user` sample only promotes `find_user` in `src/users.ty`. The entry module runs as `__main__`, so its functions are recorded as `__main__.<fn>`; both that spelling and `main.<fn>` are accepted for `src/main.ty`, so the default layout round-trips out of the box. A bare `<fn>` key (no module qualifier) matches by name as a fallback for profiles produced by other tools.
- **Only inferred-pure functions are promoted**, and only when their recorded call count meets `[strictness] pgo-min-calls` (default 100). A function already carrying `@memo` is never double-decorated. A missing profile is neither an error nor a warning — PGO is best-effort and simply promotes nothing.

## `tyc explain`

Print the catalog entry for any `tyc::` diagnostic. Useful when a
diagnostic in the terminal isn't self-explanatory and you don't want to
context-switch to a browser.

```bash
tyc explain immutable_assign           # short code
tyc explain tyc::immutable_assign      # fully-qualified — both work
tyc explain --list                     # print every code the explainer knows about, one per line
```

The `--list` flag prints one fully-qualified code per line, suitable for piping
to `grep` or `fzf` (`tyc explain --list | fzf | xargs tyc explain`).

Every diagnostic emitted by `tyc` also carries a `url(https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/<code>.md)`
attribute (rendered inline by miette), so the same page is one click away
in any terminal that linkifies URLs. The full catalog lives under
[`docs/diagnostics/`](diagnostics/README.md).

## `tyc cheatsheet`

Print the 30-second Typhon cheat sheet ([`docs/cheatsheet.md`](cheatsheet.md))
to stdout. Same content the `tyc init` scaffold links to, kept embedded
in the binary so it works offline.

```bash
tyc cheatsheet                  # straight to stdout
tyc cheatsheet | less           # paginate it
```

## `tyc migrate`

Converts typed Python (`.py`) to Typhon (`.ty`) in one pass:

- `Optional[T]` / `T | None` → `T?`
- `Union[T, None]` (and `Union[None, T]`, including the `typing.Union[...]` qualified form) → `T?`; multi-arm unions fall through to PEP 604 pipe syntax, and the now-dead `typing.Union` import is elided.
- `class X(Generic[T]):` → `class X[T]:` (PEP 695). Multi-parameter generics (`Generic[T, U]` → `[T, U]`), mixed bases (`class X(Generic[T], OtherBase):` → `class X[T](OtherBase):`), and qualified `typing.Generic` forms are all covered. Module-level `T = TypeVar("T")` declarations (including bounded / `constraints=` forms) are dropped because Typhon's PEP 695 syntax expresses bounds inline; the `TypeVar` / `Generic` imports are elided when no longer referenced.
- Module-level annotated assignments (`x: int = 1`) gain `let` (or `mut` when later reassigned).
- Function-body plain assignments (`user = find_user(1)`, `total = 0`) gain `let` on first occurrence per function, promoted to `mut` if the same name is reassigned anywhere else in the file (the reassignment flag is file-wide, so an accumulator named `total` in one function will also tag a one-shot `total = 0` in another function as `mut` — a deliberate over-approximation, since `mut` on an unmutated binding still type-checks). Subsequent assignments to the same name in the same scope are left bare (correct re-binding). Class-body annotated assignments are left untouched — those are field declarations, not locals.
- `@dataclass` decorators and their `from dataclasses import dataclass` are dropped.

- `@dataclass(frozen=True)` becomes the `frozen` modifier, which binds to the class *name* and sits ahead of any base list: `class Vec frozen(Base):`.
- A rewrite that deletes the only statement of a block (a `Protocol` import that `interface` made dead, say) leaves a `pass` behind so the header still has a suite.

Rewrites fire on code only. Text inside a string literal — a docstring's prose, a doctest, an embedded template — is copied through verbatim, and a method's whole body travels with it into the `impl` block, however its signature or docstring is laid out.

The output is designed to pass `tyc check` cleanly out of the box; accumulators / counters surfaced as `mut` are worth a manual review when porting larger codebases. As a scale check, 1,110 of the 1,114 `.py` files in a CPython 3.13 `lib/` tree (stdlib plus site-packages) migrate to source that parses as Typhon; the four that do not are heavily metaprogrammed (`typing_extensions`, `pkg_resources`, `yaml.resolver`).

```bash
# Convert a single file (writes app.ty alongside app.py):
tyc migrate src/app.py

# Preview without writing (prints to stdout):
tyc migrate --check src/app.py
```

`PATH` is a `.py` file or a directory. A directory is migrated whole, `tests/` included; only directories nobody writes by hand are skipped — virtual environments (any directory holding a `pyvenv.cfg`, plus `.venv`, `.tox`, `.nox`), VCS metadata (`.git`, `.hg`, `.svn`, `.bzr`), caches (`__pycache__`, `.mypy_cache`, `.pytest_cache`, …), `node_modules` and `build`.

`--force` (`-f`) overwrites existing `.ty` files. Without it, `tyc migrate` refuses before writing anything when any target `.ty` already exists, and names it; a `.ty` that is a symlink is never written through, even with `--force`.

`--check` is a preview mode: it prints the migrated source to stdout instead of writing `.ty` files, but it does not compare against the input and always exits 0 on a successful migration. CI users who want a fail-on-diff signal should diff `--check` output against a checked-in `.ty`; a native exit-1-on-changes mode is a deliberate follow-up.

## `tyc ty`

Builds the project and runs Astral's [`ty`](https://github.com/astral-sh/ty) type checker against the emitted Python files. Requires `ty` to be installed separately (`pip install ty` or `uv tool install ty`).

```bash
# One-shot check:
tyc ty

# Write emitted Python to an explicit directory (useful in CI):
tyc ty --out build/

# Watch mode — re-runs on every .ty / .dty change:
tyc ty --watch

# Pass extra flags to `ty check` verbatim:
tyc ty -- --error-on-warning
```

| Flag | Purpose |
|------|---------|
| `--out DIR` | Write emitted Python here instead of a temp dir |
| `--ty-bin BIN` | Path to the `ty` executable (default: `ty`) |
| `--no-build` | Skip the build step; requires `--out` so the directory is known |
| `--watch` | Watch source directory and re-run on `.ty` / `.dty` changes |
| `--raw` | Forward `ty`'s output verbatim (opt out of `.py` → `.ty` source-map re-attribution) |

The current compiler gives `ty` the build's import paths, including the package parent where needed. It excludes generated runtime implementations from diagnostics while keeping them importable. Application modules and copied Python files are checked. The integration is tested with `ty` 1.5.0. On published beta.8, `tyc ty` also checks generated helpers. To check just the starter entry point, use `ty check build/main.py` after `tyc build`.

**Build-integrated since v0.12.0.** The same `ty` pass is wired into the build via `[checker] external = "ty"` (or `--with-ty` on `tyc build` / `tyc check`) — see [`tyc build`](#tyc-build). The standalone `tyc ty` command and the build hook share one `run_ty_check` helper, so `tyc ty` stays the way to run it ad-hoc (watch mode, explicit output dir, extra flags). An embedded in-process `ty` checker (Phase 2) was prototyped and proven feasible but is **not shipped**: it requires a git dependency on `astral-sh/ruff` that the repo's `cargo deny` policy disallows, and offers no capability the subprocess path lacks. See [ty-integration.md](ty-integration.md).

## `tyc stubtest`

Runtime probe that complements `tyc check --stubs`. The `--stubs` check performs an AST-level diff between every `.dty` stub and its sibling implementation; `tyc stubtest` adds the runtime introspection step that catches dynamically-created attributes the AST cannot see — `__init_subclass__` injection, metaclass-driven member registration, Pydantic auto-generated fields, and so on. Under the hood it builds the project and runs `python -m mypy.stubtest <module>` for every emitted `.pyi`.

```bash
# Build into a temp directory and probe every stub:
tyc stubtest

# Keep the build output for inspection:
tyc stubtest --out build/

# Re-use an existing build:
tyc stubtest --out build/ --no-build

# Probe against a specific virtualenv:
tyc stubtest --python .venv/bin/python

# Continue past the first failure to get the full drift report:
tyc stubtest --keep-going

# Forward extra flags to mypy.stubtest:
tyc stubtest -- --allowlist stubtest-allow.txt --ignore-positional-only
```

| Flag | Purpose |
|------|---------|
| `--out DIR` | Write emitted Python here instead of a temp dir |
| `--no-build` | Skip the build step; requires `--out` so the directory is known |
| `--python BIN` | Python interpreter (default: `python3`) |
| `--keep-going` | Probe every module even after one reports drift |

Requires `mypy` to be installed in the chosen interpreter (`pip install mypy`). When `mypy` is missing the command surfaces a clear error pointing the user at the install command rather than failing opaquely inside the subprocess.

## `tyc repl`

Interactive Typhon evaluator. Each prompt accumulates source, recompiles the whole session through the full Typhon pipeline, and executes the result with a Python interpreter. Only the new tail of stdout is displayed after each input.

```bash
# Start the REPL (auto-detects python3.13 / python3.12 / python3):
tyc repl

# Pre-load a .ty file as the initial session:
tyc repl --load src/lib.ty

# Use a specific interpreter:
tyc repl --python python3.13
```

**REPL commands:**

| Input | Effect |
|-------|--------|
| `:quit` | Exit the REPL |
| `:reset` | Clear the accumulated session |
| `:show` | Dump the current session source |

**Known limitations:** each prompt re-executes the entire accumulated session (pure-scratch semantics); side effects fire once per prompt. Multi-line blocks end on the first blank line. No readline/arrow-key support.

## `tyc debug`

Builds the project, then execs the configured Python debugger on the emitted entry-point. Frames surface as `build/*.py` paths; pair with `tyc trace` to remap captured tracebacks back to `.ty` source via the `.py.map` sidecars.

```bash
# Step through build/main.py under pdb:
tyc debug

# Different entry point + debugger:
tyc debug --entry api.py --debugger pudb

# Forward args to the script:
tyc debug -- --verbose --port 8080

# Set a breakpoint on a Typhon line. `tyc` translates it through .py.map
# and passes `-c "break build/main.py:N"` to the debugger:
tyc debug --break src/main.ty:42

# Multiple breakpoints stack:
tyc debug --break src/main.ty:42 --break src/lib/io.ty:7
```

| Flag | Purpose |
|------|---------|
| `--entry FILE` | Entry-point file relative to the build dir (default `main.py`) |
| `--python PATH` | Python interpreter (default `python3`) |
| `--debugger MODULE` | Module to launch under `python -m` (default `pdb`; e.g. `pudb`, `ipdb`, `debugpy`) |
| `--break TY:LINE` | Set a breakpoint at `<ty-file>:<line>` (Windows-style `C:\foo.ty:10` and POSIX paths both work — the line number is parsed from the segment after the last `:`). Repeatable. Lines that don't appear in the `.py.map` table surface a warning and are skipped. |
| `--no-build` | Skip rebuilding; assume `build/` is current |
| `--raw-pdb` | Launch `python -m pdb` directly, without the Typhon-aware `pdb.Pdb` subclass (v0.5.0) whose `do_list` / `do_where` / prompt read `.ty` coordinates. Only meaningful with `--debugger pdb` (the default); another debugger disables the wrapper automatically |

## `tyc run`

Executes a Typhon program. Two execution modes:

- **VM (default).** Runs the source in the in-process tree-walking interpreter from `tyc-vm`. No `.py` is written, no CPython is spawned. See [docs/vm.md](vm.md) for the supported feature surface.
- **`--compile`** (alias `--no-vm`). Uses the "build then exec CPython" path explicitly.

**Automatic fallback (v1.0.0-beta.1).** `tyc run` scans the program's imports *before* executing anything. If one names a module the VM does not model (`sqlite3`, `subprocess`, `numpy`, …) it prints a `note:` saying which, then takes the `--compile` path — so a program never dies with `ModuleNotFoundError` on code `tyc build` runs fine, and never half-executes before switching. `--no-fallback` turns that into a hard failure instead, for a hermetic run or to find out whether the VM covers a program.

Both modes type-check before executing. VM mode runs `tyc check` directly; `--compile` mode runs the full `tyc build` pipeline (which includes the check). The VM used to skip the static pass and crash with a Python-style `NameError` on programs that should have surfaced `tyc::unknown_name`; v0.3.1 gates VM execution behind the check pipeline, so unresolved names / type errors / arity mismatches fail the same way they would under `tyc check` or `tyc build`. The `TYC_SKIP_CHECK=1` env var disables the pre-VM check for the rare case where you want the legacy run-only-the-VM behaviour (mostly: probing the VM against deliberately-broken inputs in stress harnesses). `--compile` has no equivalent bypass — the build pipeline always type-checks.

**Projects and scripts.** The VM loads sibling `.ty` modules on demand and honours relative imports. For a package entry, compiled execution runs the selected file with its package context so relative imports resolve and a same-named module cannot replace it. You can run `tyc run --compile src/cli.ty` directly. A file under the project's configured `src` uses that project's settings, dependencies and interpreter. A standalone script gets a temporary project with its imported siblings. Diagnostics retain the original script path. Both single-file paths use temporary build output and reject `--no-build`. Temporary runs keep the package name and reuse the existing environment. Run `tyc sync` first if dependencies need installing.

**Package imports.** In the current compiler, a Typhon sibling import such as `from helper import get` keeps its package context under both `tyc run` and `python -m app.main`. Handwritten Python helpers are copied verbatim. When a helper needs the same `Ok` class as the application, use `from .typhon_runtime import Ok` in the package root or `from ..typhon_runtime import Ok` one subpackage down. The CLI also resolves a bare `from typhon_runtime import Ok` to that package runtime, while direct `python -m app.main` uses Python’s normal import search path.

**Validation and template strings.** `tyc run` selects CPython before running code that declares a `model` or uses Pydantic's `BaseModel`. An unrelated method named `model_validate` can still run in the VM. Template strings also require CPython (3.14+). With `--no-fallback` these programs fail before execution.

**VM coverage parity with the compiled path (v0.9.0).** The VM now handles `Result` combinators (`.map` / `.map_err` / `.and_then` / `.or_else` on `Ok` / `Err`), write/append/binary `open()` modes (plus `__enter__` / `__exit__`), class patterns on built-in types in `match` (`case str() as s:`, `case int() as n:`), `frozenset` as a dict key, deep `freeze let`, comptime substitution, `lazy import np = numpy`, `class!` exception fields surviving `except X as e:`, `dataclasses.field(default_factory=...)` per-instance factories, and native shims for `collections.deque` / `heapq` / `contextlib.contextmanager` / `pydantic.BaseModel`. See [docs/vm.md](vm.md) for the full surface.

**VM capabilities.** The VM dispatches dunders and rich comparisons on user instances (`__add__` + reflected forms, `__eq__` / `__lt__` / …, `__str__` / `__repr__` / `__len__` / `__getitem__` / `__contains__`), runs ordinary `yield` and `yield from` generators lazily, models `type(x)` as a real type object (`type(x).__name__`, `type(x) == int`), invokes `@property` getters on attribute read and binds `cls` for `@classmethod` (both inherited through bases). The long tail of builtins lands — `divmod`, `pow` (2- and 3-arg), `format`, `ascii`, `int(str, base)` (incl. `base=0`), full set algebra, the missing string methods, `json.dumps(indent=…)`, `time.perf_counter` / `process_time`, `math.gcd` / `lcm` / `factorial` / `isqrt` / `comb` / `perm` — and `max` / `min` / `list.sort` accept `key=` / `reverse=` / `default=` kwargs. A `model` declaration, a `BaseModel` base or a Pydantic import switches `tyc run` to compiled Python before execution. Standalone scripts need Pydantic in the selected Python environment. Avoid `--no-fallback` for untrusted input because the VM can construct and serialize models without Pydantic validation. See [docs/vm.md](vm.md) for the full surface.

**VM parity sweep + `enum` (v0.11.0).** Closes 22 findings from a fresh v0.10.0 stress round. The new `enum Name:` keyword sugars over `enum.Enum` with `enum.auto()` for bare members. Two new VM value kinds land: `Value::Complex` (native complex arithmetic with promotion across int / float, hashable for dict / set keys) and a dict-view kind backing `dict.keys()` / `.values()` / `.items()` (repr / iterate / `in` / `len` match CPython). Bare `super()` is rewritten by `tyc-desugar` to the explicit two-arg `super(EnclosingClass, self)` form so `@dataclass(slots=True)` no longer crashes; `__call__` dispatches on callable instances; `__post_init__` fires after auto-generated construction; multi-level inheritance accumulates fields across the full MRO. New / expanded stdlib shims: native `enum` / `datetime` (naïve / UTC) / `pathlib` (`/` join, `.suffixes`, `.parts`) / `collections.defaultdict` (factory invoked via subscript `__missing__`). Real `re.Match.group` / `.groups` / `.groupdict` capture groups; banker's `round`; `bytes` methods (`decode` / `hex` / `fromhex` / …); `itertools.groupby(key=)`; `str.split(maxsplit=)` as a pure-keyword arg; f-string `{x=}` debug conversion; `str %` / f-string `%` runtime formatting. **VM value semantics align with CPython** — dataclass instance eq / repr / hash is value-based (keyed on class identity, not name), set / frozenset equality is order-independent, float repr matches CPython's shortest round-tripping form. The type checker tightens: `None` flows into `object`, `str %` is type-checked, and `(5).items()` / `5["a"]` / `for x in 5:` fire at check time. `tyc init` seeds `allow-secret-comptime = false` in the generated `typhon.toml`. See [docs/vm.md](vm.md) and [CHANGELOG.md](../CHANGELOG.md#0110--2026-06-04) for the full surface.

The script's exit code propagates verbatim, so shell pipelines see the child's status unchanged. Parse, build, and spawn failures surface as the usual miette errors with exit code 1.

```bash
# Default (VM) — resolve src/main.ty under typhon.toml's [project] src:
tyc run

# Run a specific .ty file directly:
tyc run src/cli.ty

# Forward args to the script after `--` (populates sys.argv):
tyc run -- --port 8080 ./input.csv

# Force the compile-and-exec path (the VM takes it automatically for an
# import it cannot model):
tyc run --compile

# …or require the VM, failing instead of falling back:
tyc run --no-fallback

# Compile mode with an ephemeral build dir:
tyc run --compile --temp -- --port 8080

# Compile mode against a non-default entry point:
tyc run --compile --entry api.py
```

| Flag | Mode | Purpose |
|------|------|---------|
| `--compile` (alias `--no-vm`) | switch | Build to `.py` and exec CPython instead of using the VM |
| `--no-fallback` | vm | Require the VM. Models and template strings fail before execution. Unsupported imports surface the VM’s own error. |
| `--entry FILE` | compile | Entry-point file relative to the build dir (default `main.py`) |
| `--python PATH` | both | Python interpreter. Defaults to the project's `.venv`, else `python3.<minor>` for `[python] target`, else `python3` — a project targeting 3.13+ must not be run by whatever `python3` is first on `PATH`, since the emitted PEP 695 syntax is a `SyntaxError` on 3.11 |
| `--temp` / `-t` | compile | Build into a tempdir that is deleted on exit; mutually exclusive with `--no-build` |
| `--no-build` | compile | Skip rebuilding; assume the persistent `build/` is current |

`--entry`, `--temp` and `--no-build` require `--compile`. You can pass `--python` without `--compile` to choose the interpreter for an automatic fallback.

## `tyc add` / `tyc remove` / `tyc sync`

Manage project dependencies declared in `[dependencies]` and `[dev-dependencies]` of `typhon.toml`. The commands rewrite the manifest and shell out to [`uv`](https://github.com/astral-sh/uv) for the install step; `uv` itself is not bundled, so when it is missing the manifest still updates and the command prints a clear "install uv" message.

```bash
# Add a runtime dependency (latest), then a dev dependency at a version:
tyc add requests
tyc add --dev pytest@8.2

# Remove a package:
tyc remove rich

# Materialise [dependencies] into a generated pyproject.toml and uv sync:
tyc sync

# Preview the generated pyproject.toml without writing or installing:
tyc sync --dry-run
```

`tyc add name@git+https://…` (any value containing `://`, or starting with `file:`) records a [PEP 508 direct reference](https://peps.python.org/pep-0508/), rendered as `name @ URL` in `pyproject.toml`. When `pyproject.toml` declares `dynamic = ["version"]`, the merge leaves `version` to the build backend rather than adding a static one, which `uv sync` would reject.

`tyc add` / `tyc remove` update `typhon.toml` and `pyproject.toml` together: when `pyproject.toml` is a symlink or does not parse as TOML, the command fails before writing either file, so a failed `tyc add` never leaves the dependency half-added.

`--no-sync` on `tyc add` / `tyc remove` skips the `uv` install step — useful for batching edits and running `tyc sync` once at the end. `--dev` on either targets `[dev-dependencies]`, and `--dir DIR` (default `.`) selects the project whose `typhon.toml` to edit; `tyc sync` takes the project directory as its positional argument instead.

## CI integration

`tyc check` is the recommended command for CI: it runs everything up to the analyser without emitting `.py` output, so it fails fast on type errors without producing artifacts. A path with nothing to check (no `.ty` files) exits 1, so a mistyped path cannot pass. A piped `tyc repl` (a script fed on stdin) exits 1 when any snippet failed to compile or raised.

## Editor integration

`tyc lsp` runs on stdio and speaks LSP. The reference VS Code extension wires it up; any LSP-aware editor can use it directly. Diagnostics, hover, go-to-definition, completion, and code actions are exposed through the same Salsa-backed query engine the CLI uses.

Completion has two modes. Open completion (cursor outside any member access) returns every binding visible from the cursor's scope plus the Typhon keyword and common-builtin sets. **Member-access completion** triggers on `.` and prefers **venv-driven introspection**: the LSP locates the project's `.venv/bin/python` (walking upward from the edited file for `typhon.toml`) and shells to it with a tiny embedded `dir(module) + inspect.signature` helper, so every stdlib module and every third-party package the user `uv add`-ed appears in the popup with real signatures and docstring first-lines. Each `(project, module)` result is cached for the session and invalidated when `.venv/pyvenv.cfg` mtime changes (covers `uv sync`, `uv pip install`, deleting `.venv`). Aliased imports (`import numpy as np`) resolve back to the source module before introspection. Dotted submodule access (`os.path.<TAB>`) is supported. Mid-keystroke buffers that don't parse — the typical state right after typing `.` — go through a single-character fix-up so the resolver can still see the surrounding imports. When no venv exists and no `python3` is on PATH, the LSP falls back to a small curated table of stdlib stubs (`os`, `sys`, `json`, `math`, `re`, `pathlib`, `datetime`, `collections`, `itertools`, `functools`, `typing`, `asyncio`, `logging`, `dataclasses`) so the editor remains useful before `uv sync`.
