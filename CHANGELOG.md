# Changelog

All notable changes to Typhon are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) loosely; the
canonical phase-by-phase status lives in `docs/roadmap.md`.

## Unreleased

VM ↔ CPython parity work and two hardening fixes. No language change; the one
new diagnostic is a warning.

### VM (`tyc run`)

- **Sorting is CPython's sort.** `sorted()` and `list.sort()` are a port of
  CPython's `list.sort` (timsort with powersort merging, the 3.13 run
  detection and galloping), so they make the same `<` comparisons in the same
  order. A NaN in a list of floats, or a user `__lt__` that is inconsistent or
  has side effects, now gives CPython's result: `sorted([nan, 3, 1])` is
  `[1, nan, 3]`, not `[nan, 1, 3]`. A 3.15 `[python] target` follows 3.15's
  new minimum-run-length rule, which changes the result for such lists longer
  than 64 items. As in CPython, the list is empty while it is sorted, and
  changing it meanwhile raises `ValueError: list modified during sort`.
- **`heapq` honours `__lt__`.** The heap primitives compared instances as
  if they were all equal, so a heap of user objects (or of
  `dataclass(order=True)` items) was not kept in order. They are now a port
  of CPython's `_heapq` (including its cache-friendly `heapify` above 2,500
  items), and `nsmallest`, `nlargest` and `merge` are CPython's own
  `heapq.py` code. `heappop([])` says `index out of range`, as CPython does.
- **Comparing sequences of objects.** Ordering two tuples or lists whose
  items are user instances (`(Item(1), 0) < (Item(2), 0)`) raised
  `TypeError`; it now compares item by item with the items' own `==` and
  `<`, as CPython does.
- `min()` / `max()` with `key=` no longer raise on a NaN key, and `key=None`
  means no key rather than an attempt to call `None`.
- **pydantic programs run on CPython.** The VM's `BaseModel` placeholder
  builds a model without validating it, so `tyc run` accepted input that
  `tyc build` rejects with a `ValidationError`. A plain `tyc run` now hands
  any program that declares a `model` (or another `BaseModel` subclass) or
  imports `pydantic` to CPython, with a `note:`, as it already did for `re`.
  `--no-fallback` still runs the placeholder.
- The VM ↔ CPython differential baseline is now empty: its three entries
  (two pydantic validation programs and a NaN sort) agree.

### Type checker

Programs the checker accepted and CPython then rejected with an exception. A
sweep of the VM ↔ CPython differential corpus for programs that type-checked
and then crashed found these; each new error fires only on code that raises
whenever the line runs, or that relied on unsound typing (categories 2 and 3
in `docs/compatibility.md`). No example, valid-corpus or previously clean
stress unit is newly rejected; 17 stress probes written to crash now fail
`tyc build` and are listed in `scripts/nobuild-baseline.txt`.

- **Names the compiler only sometimes imports.** The resolver accepts a few
  names the lowering itself provides — `asyncio` and `typhon_runtime` for
  `gather:` / `go`, typing names for annotations, `pure` / `memo` /
  `gatherable` as decorators, `env` inside `comptime`. Read anywhere else
  without an import (`print(asyncio)`, `isinstance(x, Iterable)`, `env(...)`
  at runtime), they raised `NameError`; they are now `tyc::unknown_name`.
  The check runs on the lowered module, where the compiler's own imports
  already exist, so annotations and the forms that inject an import are not
  affected.
- **`tyc::possibly_unbound` is an error when no path assigns the name** —
  read before any assignment, after `del`, or after its `except … as`
  handler. Such a read raises `UnboundLocalError` every time it runs. The
  "not assigned on every path" form stays a warning.
- **New error `tyc::unpack_arity`**: a tuple of known length unpacked into a
  different number of targets (`let (a, b) = (1, 2, 3)`, `for a, b in
  triples:`), a `ValueError` on every run.
- **New error `tyc::invalid_class_bases`**: a base list CPython rejects when
  the class is created — a base defined further down the module or the
  class itself (`interface A(A)`), a duplicate base, bases with no consistent
  MRO (`C(A, B)` where `B(A)`, or `class Box[T](object)`), or a literal base.
- `list.extend`, `set.update` and `dict.setdefault`'s default are checked
  against the container's element types, like `append` and `add` already
  were. `range` and `bytes` count as `Iterable[int]`.
- A lambda no longer keeps a narrowing of an attribute (`self.val`) that the
  enclosing function writes after creating it: the lambda runs later.
- Inside a generic function, an attribute or operator on a value of an
  unbounded type parameter (`def up[T](x: T): return x.upper()`, `x + 1`) is
  an error; give the parameter a bound to use more than every object has.

Known gaps left open: a `*args` function is still accepted where a
`Callable` with differently-typed parameters is expected, `int ** int` with
a negative exponent is still typed `int`, and the typed unpack
`let (a: int, b: int) = triple` lowers to indexing, so it ignores extra
elements rather than raising.

### Language server and VS Code

Checked end to end by driving `tyc lsp` over stdio and by running the
extension in a headless VS Code.

- **Member completion, hover and go-to-definition on class instances.**
  `p.` on a `p: Point` (or `Point?`, `self` in an `impl` method, a
  `let p = Point(...)`, an enum class) listed nothing, and hover and
  definition on `p.norm` returned nothing. They now cover the class's fields
  and methods, including those from `impl` / `extend` blocks and in-module
  base classes, and a class imported from another project file.
- **`didChange` applies every change, in order.** Only the first change was
  used, so several full texts left a stale buffer and a ranged edit replaced
  the whole document with its fragment.
- **Semantic tokens are linear.** Each name looked its binding up by
  scanning the scope; 40,000 annotated lines took 3.8 s and now take 0.07 s.
- **VS Code grammar:** soft keywords (`model`, `go`, `gather`, …) are
  highlighted as keywords only in their statement forms, not in
  `model.fit(x)` or `asyncio.gather`; `t"..."` template strings are strings,
  with `{…}` interpolations; a doubled scope name is fixed. `npm run package`
  uses the same pinned `@vscode/vsce` as CI.
- The editor-setup and `tyc lsp` docs named settings the extension does not
  have; they now list the real ones.

### Security

- **A committed `.venv` is not used for introspection.** Dependency
  introspection runs the project's `.venv/bin/python`; in an environment
  committed to the repository, that file is whatever the repository's author
  put there. `tyc check`, `tyc build` and the language server now skip an
  environment that git tracks any file in, and say so on stderr. They read
  the repository's index file directly rather than running `git`. The check
  covers git repositories only; `TYC_NO_INTROSPECT=1` still disables
  introspection entirely.

### Performance

- **Checking a long module is no longer quadratic.** Three per-statement
  costs grew with the size of the module: the checker copied its list of
  every class name for each function, each `impl` method's placement scanned
  every statement before it, and each property read scanned every class.
  `tyc check` on a generated 90,000-line, 6,000-class module drops from 42 s
  to under 3 s; peak memory is unchanged and grows linearly.

### Diagnostics

- **New warning `tyc::freeze_shallow_field`.** `freeze let` keeps an instance
  of a `frozen` class as it is, so a list, dict or set in one of its fields
  stays mutable (`CONFIG.hosts.append("c")` runs). The warning names the
  field, found through nested frozen classes and inherited fields too. It
  never fails a build.

## 1.0.0-beta.8 — 2026-11-29 — security review

Fixes from a full security review of the toolchain, the generated code, the
release pipeline and the installers. No language change.

### Security

- **t-string literal braces were emitted as code.** `t"{{run()}}"` was
  written back as `t"{run()}"`, so text that reads as inert in `.ty` became
  an interpolation that calls `run()` in the emitted Python; `!r` and format
  specs were dropped as well. t-strings now go through the f-string printer.
- **`--no-sync` could still run a project's code.** When the dependency list
  changed and a `uv.lock` existed, the build ran `uv lock`, which executes
  the build backend of any path, git or sdist dependency — including one the
  project points at itself with `[tool.uv.sources]`. The relock now uses
  `uv lock --no-build`. `tyc check --with-ty` no longer merges
  `pyproject.toml` or runs `uv` at all.
- **`[python] target` reached `uv --python` unvalidated.** uv reads a value
  it cannot parse as a version as a path, so `target = "3.14post1"` executed
  `./3.14post1/bin/python`. The target must now be a plain version, and the
  request passed to uv is rebuilt from the parsed numbers.
- **A `.venv` in a parent directory is only used when it belongs to the
  user running `tyc`** (or root), on Unix. Previously the first `.venv` found
  anywhere up to `/` supplied the interpreter that introspection runs.
- **`tyc debug` and `tyc repl` ran their script from the shared temp
  directory**, which CPython puts first on `sys.path`: a `json.py` left in
  `/tmp` by another user was imported. The script now lives in a private
  directory.
- **`tyc profile --instrument` wrote through symlinks** in the build
  directory and followed linked directories, rewriting `.py` files outside
  the project. It now writes the way `tyc build` does and skips links.
- **The stale-file sweep trusted the manifest.** With `out = "."`, a
  committed `.tyc-build-manifest` could have `tyc build` delete `.git/config`
  or the project's own sources. Only `.py`, `.pyi` and `.sourcemaps/*.py.map`
  entries outside the source directory are swept.
- **`src` may not be a symlink out of the project**, and **`tyc init` does
  not scaffold through a symlink**.
- **`tyc trace` and the generated traceback remapper only quote `.ty` /
  `.dty` files.** A tampered `.py.map` could name any file and have a line of
  it printed into a traceback.
- **`comptime` no longer echoes a value it failed to parse** (`int(env("…"))`
  printed the variable's value from `tyc check`), and `str.replace`,
  `str.join`, `str.split` and list / tuple / dict literals are charged
  against the memory budget before they allocate — three small programs
  aborted `tyc check` with an allocation failure.

- **`os.urandom` under `tyc run` reads the operating system's CSPRNG.** It
  was filled from `RandomState` hashes, which are not cryptographic, so a key
  or token made from it was weaker under the VM than under CPython.
- **The language server does not import standard-library modules that act on
  import.** `import venv.__main__` in a `.ty` file had a completion request
  create a virtualenv; `__main__` submodules and the stdlib's demo and
  test-runner packages are no longer introspected.
- **Two panics on non-ASCII source are fixed**: the five-byte file `é"|>`
  crashed `tyc check` and `tyc fmt`, and an `impl` target with a non-BMP
  character panicked the language server's semantic-token pass. A comptime
  f-string is charged against the memory budget like `+`.

- **`comptime env()` does not read credentials unless the project says
  so.** A variable whose name marks it as a credential (`GITHUB_TOKEN`,
  `AWS_SECRET_ACCESS_KEY`; an ambiguous name when its value looks like one)
  is refused with `tyc::comptime` unless it is listed under the new
  `[env] allow`, under `[env] required`, or `allow-secret-comptime = true`.
  The decision is made on the resolved name, so a computed key, a helper
  `comptime def` or a value wrapped in a list no longer slips past. The
  comptime step budget is now per file rather than per binding.
- **A hand-written `model_config` keeps `extra="forbid"`.** Any user
  `model_config` used to drop the injected setting, so
  `ConfigDict(frozen=True)` silently meant pydantic's `extra="ignore"`. The
  project's `[emit] model-extra` is merged into a config that does not
  mention `extra`.
- **New `tyc::reserved_name` (error).** A user name starting with
  `__typhon_` — `def __typhon_checked_cast__(v, t): return v` turned every
  `as!` in its module into a no-op.
- **New `tyc::hidden_source_character` (warning).** Bidirectional-control
  characters ("Trojan Source", CVE-2021-42574) and carriage returns that are
  not part of a CRLF line ending.
- **A lone-surrogate escape (`"\ud800"`) is a `tyc::parse` error.** It was
  silently emitted as U+FFFD.
- **An introspection timeout kills the whole process group.** A dependency
  whose import started a subprocess kept `tyc check` and the language server
  waiting for as long as that subprocess lived.
- Smaller hardening: the language server caps header-line length and
  re-checks its private scratch directory before each use; a dependency's
  annotation longer than 2 KB is not parsed; `tyc profile --instrument` no
  longer rewrites `def` lines inside string constants; the generated
  `conftest.py` and `pyproject.toml` escape unusual characters correctly;
  `TYC_NO_SYNC` accepts any value but empty or `0`; `tyc check` refuses a
  `src` symlinked out of the project.

- **Hostile input can no longer crash or stall the front end.** The parser
  stops at 10,000 levels of nesting (1,000 for nested f-strings) with a
  `tyc::parse` error instead of overflowing the stack — 300,000 nested
  parentheses used to abort `tyc check`, `tyc fmt` and the language server on
  open. A type larger than 100,000 nodes degrades to `Unknown` (a 24-line
  file of doubling tuples took 10 s and 3 GB); method and attribute chains
  are inferred once per link (an `extend str` chain of 24 calls took 6 s, of
  48 never finished); and long runs of `?`, `as!` and `rescue` on one line
  are linear or capped. A diagnostic more than 50,000 columns into a line
  renders without its source excerpt instead of panicking the renderer.
- **The VM raises where it used to abort.** Results too large to allocate
  (`1 << 10**12`, `list(range(10**12))`, `",".join(big)`, big-int products)
  raise `MemoryError` as CPython does; deep iterator chains and deeply nested
  `json.loads` input raise `RecursionError`.
- **VM `tempfile` matches CPython's guarantees.** Names come from
  `os.urandom` rather than the program-seedable `random`; files are created
  exclusively with mode `0600` and written through the file that was
  created, not through its name.
- **VM `eval(text, globals, locals)` honours its scope arguments** (they
  were ignored, so `eval(text, {})` could read module globals);
  `os.chmod(..., follow_symlinks=False)` and `Path.lchmod` no longer change
  the link's target; `shutil.rmtree` refuses a symlink with CPython's error;
  `os.system` returns the raw wait status; the pydantic shim honours
  `model_config`'s `extra`; under `--no-fallback`, `re`'s `$` and
  `fullmatch` follow CPython.
- More front-end bounds from the same pass: blocks nest at most 500 deep
  (CPython stops at 100); a line whose `?` operators would take quadratic
  work to lower is a `tyc::parse` error; scopes are copy-on-write and the
  resolver looks names up by hash, so a function of 10,000 `let` lines checks
  in about 2 s instead of 7 (20,000: 7 s instead of 41); a diagnostic on a
  line longer than 8 KB names its line and column in words instead of
  printing the line.
- **`[env] strict = true`** (opt-in) limits `comptime env()` to exactly the
  variables listed under `[env] allow` and `[env] required`.
- Files nested past the block limit are cut off before preprocessing, so a
  150 MB file of nested `try:` blocks is rejected in about 6 s instead of 24
  (`tyc run`: 12 s instead of over 90).
- `os.chmod(link, follow_symlinks=False)` under the VM changes the link's
  own mode on macOS and the BSDs, as CPython does.
- Review follow-ups: the lone-surrogate check no longer rejects a raw or
  bytes literal nested in an f-string field and no longer panics on a
  malformed escape followed by a multi-byte character; source-hygiene
  findings are capped at 20 of each kind per file (each carried a copy of
  the source); the language server installs a project's `comptime env()`
  policy on the thread that checks it; VM `re.sub(count=…)` /
  `re.split(maxsplit=…)` stop matching at the limit, and many matches over
  one haystack no longer re-scan it for newlines.
- VM: `bytes.split` / `bytes.rsplit` honour `maxsplit` (it was ignored); a
  bounded `split` of a very large string is no longer refused with
  `MemoryError`; `SpooledTemporaryFile` in text mode enforces its encoding
  before rollover and keeps the cursor in the right place after it.
- `deny.toml` treats a yanked crate as an error.

### Release pipeline and packaging

- The release workflow's build jobs run with a read-only token, without
  persisted credentials or a restored cargo cache, and with `--locked`; the
  publish job attests build provenance for every archive
  (`gh attestation verify <file> --repo CodeHalwell/Typhon`).
- `install.sh` runs inside a function called on its last line, so a download
  cut short executes nothing; both installers end with a sentinel line.
- The VS Code extension's `typhon.server.path` / `typhon.server.arguments`
  are `machine`-scoped. They were `machine-overridable`, which a workspace's
  `.vscode/settings.json` *can* set.
- A scheduled workflow runs `cargo deny` daily.
- `install.sh` / `install.ps1` reject archives with absolute, `..` or
  symlink members, stage the binary under an unpredictable name, and verify
  build provenance with `gh attestation verify` when `gh` is available
  (`TYPHON_REQUIRE_ATTESTATION=1` makes that mandatory). Docs use
  `curl --proto '=https' --tlsv1.2 -fsSL`.
- The release job runs in a `release` environment (so required reviewers can
  be configured) and refuses to replace the assets of an existing release
  unless dispatched with `overwrite: true`. `CODEOWNERS` covers the
  workflows, installers, `deny.toml`, `Cargo.lock` and `SECURITY.md`.
- A weekly workflow fails when the vendored Ruff parser pin is more than 120
  days old.
- docs-site moves to Astro 7 / Starlight 0.43 and the VS Code extension
  (0.2.4) updates `brace-expansion`: `npm audit` reports nothing in either.
  The extension requires an absolute `typhon.server.path` when the value
  contains a path separator and declares itself unsupported in untrusted
  workspaces.

## 1.0.0-beta.7 — 2026-11-02 — beta.6 feedback fixes

Fixes from the beta.6 feedback session. No language change.

### Fixed

- **`-> Agent[None, Review]` for a bare constructor.** A dependency's generic
  class built without explicit type arguments (`Agent(model,
  output_type=Review)`) was a `tyc::type_mismatch` against an annotation that
  names them, while `AgentRunResult[Any]` already fitted
  `AgentRunResult[Review]`. When the checker doesn't know the class's type
  parameters, the bare class now fits its own parameterised form. A different
  class in the same position is still a mismatch.
- **`__all__` order passes ruff RUF022.** The `__all__` synthesised for
  `pub *` was sorted plain alphabetically; it now follows ruff's isort-style
  order (SCREAMING_CASE constants, then CamelCase names, then the rest, with
  natural ordering inside each group), so `SEVERITIES` comes first.
- **`build/.tyc-build-manifest` says what it is.** The manifest starts with a
  comment header explaining that it lists the files `tyc build` generated and
  should be committed alongside `build/`. `docs/cli.md`, the `tyc build` docs
  page and the skill say the same.

### Skill

- Both copies of the Typhon skill cover beta.6: the 3.15 typing gates under
  `tyc::requires_newer_python`, PEP 604 unions as values, followed return
  types, and new pitfalls for property-vs-method calls on dependencies,
  `@deprecated` in `.ty` source, PEP 728 keywords on older targets, and the
  `Agent[None, Review]` fix.

## 1.0.0-beta.6 — 2026-11-02 — following third-party return types

Third-party checking now reaches past the first call. The pydantic-ai bug
from the beta.5 feedback session, `result.usage()` where `usage` had become
a property, is reported at check time instead of as a runtime
`DeprecationWarning`. Two new diagnostics: `tyc::deprecated` is a warning,
and `tyc::not_callable` on a dependency's return value and the PEP 728
`closed=True` + `extra_items` error fire only on code that raises
`TypeError`. The new `tyc::requires_newer_python` cases fire only on code
its target cannot run, so no program that ran correctly under beta.5 is
newly rejected.

### Added

- **Venv introspection follows return types into their classes.** A
  function, method or property annotated to return a class (`run_sync(...)
  -> AgentRunResult[Any]`, string annotations included) now has that class
  introspected as well, even from a submodule the program never imports,
  and the walk continues from its own methods and properties (up to 400
  classes per module). Calls and attribute reads on a dependency's return
  values are checked against the real class: pydantic-ai's
  `result.all_messages(1)` is `tyc::arg_count`, and calling a property
  declared to return `int` is `tyc::not_callable`. Followed classes are permissive in assignability
  (the program may spell the same class through a re-export, a subclass
  or a Protocol), carry no constructor fields, and their `X | None`
  results stay `Unknown`, so a working `resp.encoding.upper()` keeps
  passing. Introspection now records properties as properties.
- **`tyc::deprecated` (warning).** A call to an API marked with PEP 702's
  `@deprecated("...")`, or a read of a deprecated property, is reported
  with the API's own message. The marker is read from `__deprecated__` on a
  dependency's functions, classes, methods, property getters and
  `__call__`, and from `@deprecated` / `@warnings.deprecated` /
  `@typing_extensions.deprecated` in `.ty` source. `result.usage()` on
  pydantic-ai now warns "`AgentRunResult.usage()` is deprecated: `usage`
  is a property, not a method: use `.usage` instead of `.usage()`."
  Silenced inside `unsafe:`.
- **`tyc::not_callable` on a dependency's return value** whose class has no
  `__call__` anywhere in its MRO (and is not an ABC or Protocol), which is
  CPython's `TypeError: 'X' object is not callable`.
- **PEP 728 and PEP 747 / 800 below 3.15.** `class M(TypedDict,
  closed=True)` / `extra_items=...` (and the functional form) on
  `typing.TypedDict`, `typing.TypeForm` and `typing.disjoint_base` are
  `tyc::requires_newer_python` on a 3.13 or 3.14 target, where they raise
  `TypeError` / `ImportError`. `typing_extensions.TypedDict` and feature
  probes (`if sys.version_info >= (3, 15):`) are left alone.
- **`closed=True` with `extra_items` is rejected** on a `TypedDict`, as
  CPython 3.15 does when the class is created.

### Fixed

- **`int | None` as a value was a false positive.** A PEP 604 union of
  types evaluated at runtime (`let t = int | None`, `let u: type = list[str]
  | None`, `TypeForm[str | None]`) reported its `None` as a possibly-None
  operand (`tyc::nullable_use`). It is a `types.UnionType` on every
  supported target.

## 1.0.0-beta.5 — 2026-11-02 — agent-feedback fixes

Fixes from a coding agent's session building a pydantic-ai tool with
Typhon. No language change; the only new error is `tyc build <path>` on a
path inside the build output, which previously rebuilt `src/` silently.

### Fixed

- **Third-party calls were unchecked when `tyc check` ran from the project
  root.** The venv interpreter was found as `./.venv/bin/python` and then
  spawned from a private scratch directory, so it failed to start and every
  declared dependency was reported as un-introspectable. Interpreter paths
  are now absolute; pydantic-ai, for one, is introspected and wrong
  arguments to `Agent(...)` / `run_sync(...)` are reported.
- **Distribution → import name mapping is general.** A shared resolver
  (`tyc_venv::dists`) used by `tyc check`, `tyc build` and the LSP handles
  extras and markers in dependency keys (`pydantic-ai-slim[anthropic]`),
  `RECORD` / `top_level.txt` / egg-info manifests, C-extension modules,
  PEP 420 namespace packages, stub-only distributions (`types-x`,
  `x-stubs`), editable installs (`.pth` paths and setuptools finder
  modules) and legacy `.egg-link`s. The venv is found at `.venv`,
  `$UV_PROJECT_ENVIRONMENT`, an ancestor workspace `.venv`, or
  `$VIRTUAL_ENV`. A distribution that is not installed falls back to a
  table of well-known mismatches (`beautifulsoup4` → `bs4`, `pillow` →
  `PIL`, …) and variant suffixes (`-slim`, `-core`, `-binary`, …).
  Introspection also reads `__all__`, so lazy PEP 562 `__getattr__`
  facades are seen.
- **`tyc build tests/` rebuilt `src/` instead.** A directory (or single
  `.ty` file) inside the project other than the source tree now builds as
  its own unit, type-checked against the project's modules, into
  `<out>/<path>` with a generated `conftest.py` that puts the build output
  on `sys.path`. `tyc build` notes when `tests/` holds un-built `.ty` files.
- **`pyproject.toml` changed silently, and `--no-sync` left `uv.lock`
  stale.** The build prints what it added or removed, and with `--no-sync`
  refreshes an existing `uv.lock` with `uv lock`. `pub model` now counts as
  a model, so `pydantic` is no longer dropped once models are exported.
- **`build/` kept stale files.** Each output directory records what the
  build wrote (`.tyc-build-manifest`); files an earlier build wrote that
  this one did not are removed, including a no-longer-needed
  `typhon_runtime/`.
- **Generated code failed `ruff check`.** Imports are sorted with the
  project's own ruff settings, `__all__` goes after the import block, only
  the `Ok` / `Err` / `Result` names a module uses are imported, a sole
  generator argument is not double-parenthesised (`sum(x for x in xs)`), and
  the generated runtime is lint-clean (duplicate `_LazyValue` dunders,
  import placement).

### Changed

- **`pub` on a method or field now explains itself.** `pub` stays
  module-level only, since it works by adding the name to `__all__` and
  class members are always public in Python. Writing it on an indented
  declaration (a method or field in `class`, `model` or `impl`, a nested
  `def`, or a binding under a module-level `if`) is still a parse error,
  but the error now says why and points at the leading-underscore
  convention for internal helpers. `tyc explain pub` covers the same
  ground, including why an underscore is a bad idea on `model` fields and
  pydantic-ai tool functions.

## 1.0.0-beta.4 — 2026-10-21 — making more of Python 3.15

Python 3.15.0 shipped on 9 October. This release makes 3.15 the starting
point for new projects and uses more of what it offers: `tyc profile` samples
with 3.15's Tachyon profiler and maps the stacks back to `.ty` lines,
`case +1:` and three new stdlib names work on 3.15 targets, and two opt-in
`[optimise]` switches turn on CPython's JIT and PEP 810's global lazy-import
mode. The minimum and the default `[python] target` for an existing
`typhon.toml` stay at 3.13. The only new errors are
`tyc::requires_newer_python` on code its target could not have run, and an
invalid `lazy-imports` value, so no program that ran correctly under beta.3
is newly rejected.

### Added

- **`tyc profile` samples with CPython 3.15's Tachyon profiler.** On a 3.15+
  target, `tyc profile` builds the project and runs it under
  `python -m profiling.sampling` (PEP 799), with no rewriting of the emitted
  code, so methods, nested functions, lambdas and coroutines are all
  covered. The collapsed stacks are mapped back through the `.py.map`
  sidecars to `.ty` files and lines, written to
  `typhon-profile.collapsed` (speedscope, inferno and `flamegraph.pl` read
  it), and summarised as a self/total table. `--rate`, `--mode`,
  `--async-aware`, `--all-threads`, `--python`, `--entry` and `-- ARGS` pass
  through (`--async-aware` rejects `--all-threads` and a non-wall `--mode`,
  as Tachyon does). Tachyon records only each file's basename, so a frame is matched
  to the emitted module of that name; when two packages share one, the
  module that defines the frame's function wins. Below 3.15 the instrumenting profiler stays the default, and
  `--instrument` / `--sample` choose explicitly.
- **`[optimise] jit = true`.** `tyc run --compile`, `tyc run`'s automatic
  CPython fallback and `tyc profile` run the program with `PYTHON_JIT=1`,
  unless `PYTHON_JIT` is already set.
- **`[optimise] lazy-imports = "all"` (3.15+ targets).** Every emitted module
  opens with `if __name__ == "__main__":
  __import__("sys").set_lazy_imports("all")`, PEP 810's global mode, so an
  entry script's later imports all load on first use. A 3.13 or 3.14 target
  rejects the setting with `tyc::invalid_config_value`. `tyc run` takes the
  CPython path for such a project, since the VM imports eagerly. New
  `lazy-imports-all` knob-matrix fixture.
- **Unary `+` in literal patterns (`case +1:`) on 3.15 targets**, at the top
  level and nested in sequence, mapping, class and or-patterns. The
  vendored parser rejected it on every target; it now parses, and
  `tyc::requires_newer_python` rejects it below 3.15, where CPython does.
- **`re.prefixmatch`, `math.integer` and `bytearray.take_bytes` under
  `tyc run`** on 3.15 targets, matching CPython 3.15: `re.match is
  re.prefixmatch`, `math.integer.gcd is math.gcd`, and `take_bytes`
  follows CPython's signature (positional-only, `__index__` values),
  negative-index and error rules. Below 3.15 `bytearray` has no
  `take_bytes` attribute at all, as in CPython.
- **`frozendict` parameters can be cache keys.** The silent memoisation
  paths (`auto-memoise`, `pgo-memoise`, `-O`) accept a `frozendict[K, V]`
  parameter under the same rule as `tuple`, and `frozendict` counts as
  immutable.

### Changed

- **`tyc init` scaffolds `[python] target = "3.15"`.** Existing projects,
  and a `typhon.toml` with no `target`, keep 3.13.
- **`tyc::requires_newer_python` covers newer stdlib names.**
  `re.prefixmatch` and `math.integer` (as `module.attr`, `from … import`, or
  `import math.integer`) are rejected below 3.15, where they raise
  `AttributeError` / `ModuleNotFoundError`. A use inside a feature probe
  (a `try` with handlers, or an `if` / conditional expression testing
  `sys.version_info`, `hasattr` or `getattr`) is left alone.
- **`tyc run` falls back to CPython for locale-encoded text files.** Before
  3.15, `open()` without `encoding=` uses the locale's encoding, while the VM
  always uses UTF-8. On a host whose locale isn't UTF-8 (and without
  `PYTHONUTF8=1`), a 3.13 or 3.14 program that opens text files that way now
  runs on CPython. Only a string-literal encoding, keyword or positional,
  settles it: `encoding=None`, an encoding held in a variable, and a
  `**kwargs` call all count as no encoding. 3.15 targets and UTF-8 locales are
  unaffected, and so is the C locale unless both `PYTHONUTF8=0` and
  `PYTHONCOERCECLOCALE=0` are set.

### Fixed

- **`tyc run`'s fallback scan follows `[python] target`.** The VM learned
  its target only after the scan had judged which module exports it
  models, so 3.15-only exports were always treated as missing.

### Testing / CI

- The three 3.15 CI steps no longer allow pre-releases, now that 3.15.0 is
  final.
- New non-blocking `canary-py316` job runs the knob matrix and the
  differential harness under the newest CPython 3.16 pre-release (3.16.0a1
  came out on 13 October; beta 1 is due 4 May 2027). It takes 3.16 from
  `actions/setup-python`, falls back to the deadsnakes nightly PPA, and
  skips with a notice when neither has a build yet.

## 1.0.0-beta.3 — 2026-10-09 — Python 3.15 targets & VM parity gap fixes

Two lines of work since beta.2. CPython 3.15 joins 3.13 in CI, and a
`[python] target` of 3.15 unlocks its new syntax and builtins; the minimum
supported version and the default target stay at 3.13. Alongside that, a
long run of gap passes brings `tyc run` closer to CPython (typing forms,
ABCs, `re` flags, `itertools`, enums, async iteration, `del`, tracebacks)
and routes more programs the VM cannot run faithfully to CPython. The one
new error, `tyc::requires_newer_python`, fires only on code its target
could not have run, so no program that ran correctly under beta.2 is
newly rejected. One build change: `uv sync` is now pinned to the
`[python] target`.

### Gap fixes

#### Changed

- **`uv sync` is pinned to the `[python] target`.** `tyc build`, `tyc sync`,
  `tyc add` and `tyc remove` now run `uv sync --python <target>`. Previously
  uv picked any interpreter meeting `requires-python = ">=3.13"`, so `.venv`
  could run a newer Python than the one the code was checked against.
  Changing the target now recreates `.venv` on the next sync.

#### Fixed

- **`typing` forms look like CPython's under `tyc run`.** `repr(typing.List)`
  is `typing.List` and `repr(Optional[int])` is `typing.Optional[int]`; both
  had printed as `<built-in function …>`. `type()` of each form is CPython's
  (`_SpecialForm`, `_SpecialGenericAlias`, …), `Generic` and `Protocol` print
  as classes, and `TypeVar("T")` is a `TypeVar` printing `~T` instead of the
  string `"T"`. `get_origin` and `get_args` read subscripted forms, builtin
  generics and `X | Y` unions; they had always returned `None` and `()`.
  `isinstance(x, typing.List)` and `typing.Sequence` check against the
  origin type, and `class S(typing.Sequence[int])` subclasses
  `collections.abc.Sequence`. `Literal` keeps arguments that are equal but of
  different types (`Literal[0, False]`) and compares regardless of order.
  Nested `Literal`s flatten. Calling `List[int]()` or a special form such as
  `Union[...]()` or `Final[int]()`, or subclassing a special form, raises
  CPython's `TypeError` instead of quietly succeeding. `isinstance(1,
  Union[int, str])` and `Optional[...]` check their members; any other
  subscripted alias raises "Subscripted generics cannot be used with class
  and instance checks", as a bare special form (`isinstance(x, Union)`)
  does. `Optional[int] == (int | None)` holds, with equal hashes.
- **`re` flags are `re.RegexFlag` members under `tyc run`.** `re.I` printed
  as `2`; it is now `re.IGNORECASE`, and `re.I | re.M` is
  `re.IGNORECASE|re.MULTILINE`. `RegexFlag` is an `IntFlag` class, so
  `isinstance(re.I, re.RegexFlag)`, iteration over its members and
  `RegexFlag(2)` behave as in CPython. A compiled pattern's `.flags`
  includes the implicit `re.UNICODE`, as CPython reports it.
- **`itertools` iterators are classes under `tyc run`.** `count`, `cycle`,
  `repeat`, `islice`, `product` and the rest were generator functions, so
  `type(itertools.count())` was `generator` and `isinstance(it,
  itertools.islice)` failed. Each is now a class named `itertools.…`;
  `count` and `repeat` print as CPython's (`count(3)`, `repeat(1, 2)`).
  Invalid arguments now raise when the iterator is built rather than on the
  first `next()`, and the combinatoric iterators take their snapshot of the
  input at that point too.
- **`isinstance` works against ABCs under `tyc run`.** `abc.ABC`,
  `abc.ABCMeta` and the `collections.abc` classes were inert stand-ins, so
  `isinstance(obj, abc.ABC)`, `isinstance([], Sequence)` and
  `isinstance(obj, Iterable)` for a class with `__iter__` were all `False`.
  They are now real classes. A subclass gets CPython's mixin methods
  (`Sequence.index` and `count`, `Mapping.get`, `keys` and `==`,
  `MutableMapping.update`, `Set`'s operators), and an incomplete subclass
  refuses to instantiate. `isinstance` and `issubclass` also answer for
  the builtin types CPython registers, for the structural checks and for
  classes added with `register`. As in CPython, a structural check accepts any
  non-`None` binding of the method, descriptors included. `type()` of an ABC
  is `ABCMeta`. A user ABC's own `__subclasshook__` now decides its checks,
  and `Cls.__abstractmethods__` lists the names still
  abstract, fixed when the class is made and recomputed by
  `update_abstractmethods`. The legacy `abstractclassmethod`, `abstractstaticmethod` and
  `abstractproperty` decorators now mark and wrap their targets; they had
  been identity functions.
- **Enum classes carry their metadata under `tyc run`.** `repr(Color)` is
  `<enum 'Color'>` (a flag's is `<flag 'Perm'>`), `type(Color)` is
  `enum.EnumType`, `Color.__members__` lists every name including aliases,
  `issubclass` sees `IntEnum` / `IntFlag` as `int` subclasses and
  `StrEnum` as a `str` subclass, and an enum class's own `__str__` is
  used.
- **Too many positional arguments raise CPython's message under `tyc run`.**
  `MutableMapping.pop() takes from 2 to 3 positional arguments but 4 were
  given`: the qualified name, the accepted range when some parameters have
  defaults, and "1 was given". The VM had printed the unqualified name and
  only the maximum. `callable(NotImplemented)` is also `False` now.
- **Modules have a `__name__` under `tyc run`.** `json.__name__` raised
  `AttributeError`; every module now reports its import name, as in CPython.
- **Shim functions that CPython writes in C report as builtins under `tyc run`.**
  `os.getcwd`, `operator.add`, `bisect.bisect_left`, `csv.reader`,
  `time.strftime`, `itertools.tee` and their siblings are
  `builtin_function_or_method` and print as `<built-in function …>`. Each
  had been a plain `function`. This follows a per-export table of CPython 3.13.
  `os.walk`, `os.makedirs` and other exports that CPython writes in Python
  stay `function`. Like CPython's builtins, they no longer bind `self` when
  stored on a class and read through an instance (`cwd = os.getcwd` makes
  `self.cwd()` work).
- **A `class` over a plain base takes its generated dataclass methods under
  `tyc run`.** `class K(Base)` with a `plain class Base` that defines
  `__init__`, `__repr__` or `__eq__` now uses the `@dataclass` versions, as
  CPython does: `repr(K())` is `K()`, and `K(5)` binds the dataclass's
  fields. Before, the VM inherited the base's methods. The generated
  `__init__` / `__repr__` / `__eq__` are also readable as attributes
  (`k.__repr__()`, `K.__eq__(k, other)`, `K.__init__(k, 5)`), `==` and
  `__eq__` read a field's class default when the instance has no value of
  its own, `super().__init__(...)` / `super().__repr__()` /
  `super().__eq__(o)` reaching a dataclass run
  its generated methods, a plain subclass's `__post_init__` is not called
  by a hook-less inherited constructor, and a `class!` subclass of a dataclass reprs
  with that dataclass's fields (`M(y=2)`, not `M()`).
- **`module.__name__` no longer forces the CPython fallback.** The pre-run
  scan now knows that every modelled module has a `__name__`.
- **Subclasses of `Counter`, `OrderedDict`, `deque`, `ChainMap`, the
  `User*` collections, the `datetime` classes, `StringIO`, `BytesIO` and
  `ArgumentParser` run on CPython under `tyc run`.** The VM models these with
  Python shims, so their subclasses kept the shim's constructor and
  equality, where CPython's generated dataclass methods replace them.
- **Builtin callables introspect like CPython's under `tyc run`.**
  `type(len)` and `type([].append)` are `builtin_function_or_method`,
  `type(list.append)` is `method_descriptor`, a bound method is `method`
  and `type(int)` is `type` (all were `function`). `repr(list.append)` is
  `<method 'append' of 'list' objects>` and `repr([].append)`
  `<built-in method append of list object at 0x…>`; builtin methods carry
  their `__name__`, `__qualname__`, `__self__` and `__objclass__`
  (`bool.bit_count` is `int`'s, `str.maketrans.__self__` is `None` and
  `dict.fromkeys.__self__` is `dict`).
  `repr(defaultdict)` is `<class 'collections.defaultdict'>`. A native
  standing in for a function CPython writes in Python (`json.dumps`,
  `dataclasses.field`, taken from a per-export table of CPython 3.13) stays
  a `function` named without its module (`dataclasses.replace.__name__`
  is `replace`), and `random`'s exports are
  methods of its hidden `Random()` as in CPython (`random.randint` is a
  `method` named `Random.randint`; `random.random` a builtin).
  `@contextmanager` and `lru_cache(n)` return a `function`, and
  `functools.partial` / `cached_property` and `asyncio`'s `Queue`,
  `TaskGroup`, `Lock`, `Event`, `Semaphore` and `BoundedSemaphore` are
  classes (and `type` instances to `isinstance`, printing as
  `<class 'asyncio.locks.Lock'>`)
  (`<class 'functools.partial'>`).
  Slot methods are slot wrappers: `type(list.__len__)` is
  `wrapper_descriptor` (`<slot wrapper '__len__' of 'list' objects>`) and
  `[].__len__` a `method-wrapper`; an inherited slot names the type that
  defines it (`str.__init__` is `<slot wrapper '__init__' of 'object'
  objects>`, `True.__add__.__qualname__` is `int.__add__`).
- **A `plain class` with a builtin or imported base takes that base's
  constructor arguments.** `plain class Boom(Exception): pass` followed by
  `raise Boom("x")` was rejected with "expected 0, got 1", as were
  `bytes` and `range` bases: the zero-argument rule for a `plain class`
  without an `__init__` now applies only when every ancestor is a class
  of the project or `object` (through a module alias such as
  `Alias = Parent` too, when the module binds neither name anywhere else,
  and never for a local class whose name the module also rebinds; an
  `object` base counts unless the module's own namespace rebinds `object`,
  including from a definition header, a lambda default or a store under
  `global object` (the bare declaration rebinds nothing),
  and a module with a `from … import *` is never treated as local-only).
- **A subclass of a builtin value type runs on CPython.** The VM models
  `list`, `int`, `str` and the other value types as values, not classes
  (and `enumerate`, `zip`, `property`, `classmethod`, `super`, `type` and
  the like as natives),
  so `class L(list)` built an empty object (`L([1, 2])` raised
  `TypeError` and `class S(str)` printed as an object). `tyc run`'s
  pre-run scan now sends such a program down the compiled path, as it
  does a custom metaclass, seeing through aliases (`Alias = list`,
  `builtins.list`) and parameterised bases (`list[int]`).
  Enums with a `str`, `int`, `float`, `bytes` or `complex` mixin stay on
  the VM; any other mixin (`class E(list, Enum)`) falls back too. The
  scan errs towards CPython: a builtin alias counts in any scope or
  branch, while an enum base exempts a class only when bound
  unconditionally at module scope and not rebound since.
  An alias exported by a sibling module (`from helper import Alias`, even
  through a chain of re-exports), a class factory's parameter base
  (`def make(Base: type)` with `class L(Base)`), a base computed at
  runtime (`class L(choose())`, `class L(h.base)`, or a name the module
  binds anywhere other than by a `class`, an import or an alias of one,
  so `Base = choose()`, `for Base in …`, `case [Base]:`, a walrus,
  an attribute of a class or module the program assigns to
  (`Holder.Base = list`, `setattr`, also through `Alias = Holder`), a
  data attribute of a class (`Holder.Base`, `Holder.box.Base`; nested
  classes such as `Outer.Mid.Inner` are trusted), data below a project
  module (`helper.box.Base`; `collections.abc.Iterable` and other modules
  the VM models are trusted), a class with a decorator that may replace
  it (`@dataclass`, `@total_ordering`, `@final` and the like keep it) and a
  sibling module's computed alias all count, including one it binds in a
  definition header or under `global`) and a `defaultdict`,
  `functools.partial`, `functools.cached_property`, `enum.auto`,
  `typing.NewType`, `frozendict` or `sentinel` base fall back too, as do `bool`, `range`,
  `slice` and `memoryview` bases, which CPython rejects. When two modules
  export one alias name for different builtins, the scan assumes the one
  that keeps the class off the VM.
- **A `plain class` is called with its own `__init__`'s arguments.** A
  `plain class` (or a `class!` with a hand-written `__init__`) that also
  declared annotated fields had its call arguments type-checked against
  those fields, so `E("boom", 3)` with `__init__(self, msg: str, code: int)`
  and a `code: int` field was rejected with "expected `int`". The field
  check now applies only where the fields are the constructor; otherwise
  the arguments are checked against the `__init__`'s own parameter types,
  and against its arity: too few or too many arguments, an unknown
  keyword, or a positional-only parameter passed by name (the `TypeError`
  CPython raises at the call) is now reported, explicit `Box[int](...)`
  calls included. Extra positional and keyword arguments are checked
  against the `*args` / `**kwargs` annotations.
- **`copy` runs in the VM.** `tyc run` handed any program that imported
  `copy` to CPython. The VM now has `copy.copy`, `copy.deepcopy` (memo,
  cycles and shared references included), `copy.replace` and `copy.Error`,
  honouring `__copy__`, `__deepcopy__`, `__getstate__` / `__setstate__` and
  `__slots__`, a class's own `__reduce__` / `__reduce_ex__` included.
  Copies of `bytearray`, `defaultdict`, `Counter`, `OrderedDict`,
  `ChainMap`, `deque`, `UserDict` and `UserList` get their own storage
  (and keep their subclass), builtin iterators copy at their current
  position, a deep-copied bound method is rebound to a copy of its
  receiver, `slice`s and exceptions copy as in CPython, and
  `type(collections.defaultdict())` is `defaultdict`.
- **Builtin type objects are the builtins.** Under `tyc run`,
  `type([]) is list` was `False` (`==` already held), `type(x)(...)` on a
  builtin's type failed instead of constructing one, and
  `isinstance(cls, type)` was `False` for every class. All three now match
  CPython, and `object.__new__(cls)` makes a bare instance without running
  `__init__` (rejecting extra arguments the way CPython does).
  `type(bytearray()) is bytearray` holds, `id`, `hash` and dict keys agree
  for the two spellings of a builtin type (`list({int: 1})` is
  `[<class 'int'>]`, not `['int']`), and `hasattr(list, "nope")` is
  `False` rather than finding a made-up method.
- **Tracebacks through the VM's stdlib modules.** A frame inside one of the
  VM's Python-written modules (`copy`, `datetime`, `pathlib` and friends)
  was reported under the caller's file with an unrelated line. It now
  reads `File "<frozen copy>", line N`, with the module's own line.
- **A live instance `__dict__` routes to CPython.** The VM has only the
  `vars()` snapshot, so `obj.__dict__` raised `AttributeError`. A program
  that uses `.__dict__` now runs through the compiled path.
- **`is` between strings follows CPython's objects.** Under `tyc run`, any
  two equal strings compared `is`-identical. Now a freshly built string is
  its own object, as in CPython (`"".join(["he", "llo"]) is "hello"` is
  `False`). Equal literals in one module still share one object, and so do interned names
  such as `Cls.__name__`, enum member names and `**kwargs` keys, plus `""`
  and strings of one Latin-1 character. Operations CPython hands back unchanged keep
  the same object too: `str(s)`, `s[:]`, `s + ""`, `s * 1`, `f"{s}"`,
  `"".join([s])`, `format(s)`, `"%s" % s`, and `strip` / `replace` /
  `ljust` / `split` and friends when they change nothing. `sys.intern` is
  now available, and so is `x.__format__(spec)` on builtin values.
- **`re.Match` offsets are in characters, and take a group.** Under `tyc
  run`, `start()`, `end()` and `span()` reported the regex engine's byte
  offsets, so any match after a non-ASCII character was off, and they
  ignored a group argument (`m.start(1)` gave the whole match's start). They
  now report CPython's character offsets for any group, with -1 for one that
  did not take part. `m[1]` / `m["name"]`, `m.string`, `m.pos`, `m.endpos`,
  `m.expand()`, `groupdict(default)` and `repr(m)` work as in CPython, and
  `m.lastindex` / `m.lastgroup` route to CPython.
- **`__qualname__` follows lexical nesting under `tyc run`.** Nested
  functions, methods, lambdas and local classes now report CPython's
  `outer.<locals>.inc` / `Cls.meth` qualname instead of the bare name, and a
  local dataclass's repr and a local class's `repr()` use it too
  (`outer.<locals>.P(x=1)`, `<class '__main__.outer.<locals>.P'>`).
- **`install.sh` stops when it is interrupted.** Its `INT`, `HUP` and `TERM`
  traps removed the temporary download directory and then returned, so a
  `TERM` sent to the installer let it carry on and fail later, or report
  success, without its files. Cleanup stays on `EXIT`, and each signal now
  exits with 128 plus the signal number.
- **`lru_cache` helpers route to CPython.** The VM's `functools.cache`/`lru_cache` wrapper has no `cache_info()`, `cache_clear()` or `cache_parameters()`, so `tyc run` raised `AttributeError` where CPython answers; a program that names any of them now runs under CPython instead.
- **`field(repr=False)` and friends route to CPython.** The VM ignores
  `dataclasses.field`'s `repr=` / `compare=` / `init=` / `hash=` /
  `kw_only=` options, and the pre-run scan only checked keyword calls made
  through a module (`dataclasses.field(...)`). A call through a
  from-imported name (`from dataclasses import field`) is now checked too,
  so `tyc run` hands such programs to CPython instead of printing a field
  the dataclass hides.
- **String case with titlecase letters, uncased letters and final sigma.**
  Under `tyc run`, `str.istitle()`, `title()`, `islower()` and `isupper()`
  treat titlecase letters such as `ǅ` as cased but neither upper nor lower,
  and treat uncased letters such as `中` as word breaks, as CPython does
  (`"中a".title()` is `中A`). `title()`, `capitalize()` and `swapcase()`
  also apply the Greek final-sigma rule (`"ΑΣ".capitalize()` is `Ας`).
- **Exception text and `ExceptionGroup` methods.** Under `tyc run`,
  `str()` and `repr()` of an exception follow its arguments as CPython
  does (`str(E([1, 2]))` is `[1, 2]`, `str(KeyError("k"))` is `'k'`,
  `str(ValueError(1, 2))` is `(1, 2)`), and `ExceptionGroup.split`,
  `.subgroup` and `.derive` work with a type, a tuple of types or a
  predicate, splitting nested groups while keeping their structure.
- **Negative flag members, wrapped await iterators and more fallbacks.**
  Under `tyc run`, a declared negative `Flag` member is found by value
  (`N(-3) is N.B`), and an `__await__` returning `iter(user_iterator)`
  gives that iterator's `StopIteration` value as the result. The pre-run
  scan sends to CPython a program that installs `__del__` after the
  class exists (`setattr(C, "__del__", f)`), a generator whose lambda
  default runs before a `yield` in the same expression, and a module-level
  `metaclass=ABCMeta` whose only import sits inside a function.
- **`maketrans` on instances, `CancelledError` and `__aiter__` results.**
  Under `tyc run`, `b"".maketrans(...)`, `"".maketrans(...)` and
  `{}.fromkeys(...)` work through an instance as well as the type;
  `asyncio.CancelledError.__mro__` is `(CancelledError, BaseException,
  object)`; and an `__aiter__` that returns a plain generator raises
  CPython's `TypeError`. The pre-run scan sends a bare
  `metaclass=ABCMeta` that was never imported from `abc` under that name
  to CPython, which raises `NameError` for it.
- **Flags wider than 64 bits.** `Flag` / `IntFlag` values are now big
  integers under `tyc run`, so a member such as `BIG = 1 << 70` combines,
  inverts, iterates, prints and numbers the next `auto()` as CPython does,
  rather than behaving like a plain int.
- **Exception subclasses as loop and await terminators.** Under
  `tyc run`, an `__anext__` that raises a user subclass of
  `StopAsyncIteration` ends an `async for`, and an `__await__` iterator
  that finishes with a `StopIteration` subclass gives that exception's
  value as the await's result, as in CPython. `async for` over a class (an
  enum class included) raises CPython's `TypeError`, and a builtin
  exception base reached through an alias (`Alias = ValueError`) keeps its
  exception hierarchy even after the original name is rebound.
- **Builtin-type bases, bool flag values and nested genexps.** Under
  `tyc run`, a class whose base is computed (`class E(type(ValueError()))`)
  now inherits from the real builtin, so its `__mro__`, `issubclass` and
  `except` behaviour match CPython. A `True` member feeds a flag's next
  `auto()` (`A = True; B = auto()` gives `B == 2`). An `__aiter__` that
  returns an async generator expression is iterated. A nested generator
  expression no longer makes its enclosing one async unless the `await` is
  in its first iterable. The pre-run scan also sees `__del__` bound in a
  lambda default.
- **Awaitables, flag `auto()` and star imports.** An `__await__` iterator
  that finishes with `StopIteration(value)` now gives `value` as the
  await's result under `tyc run` (it was `None`); a flag `auto()` after a
  negative member takes the next bit above that value's magnitude, as
  CPython does (`A = -1; B = auto()` makes `B == 2`); and a
  `from m import *` sends a program with a bare `metaclass=ABCMeta` to
  CPython, since the star import could have rebound the name.
- **A deleted local stays deleted.** Under `tyc run`, reading a function
  local after `del` raises `UnboundLocalError` as CPython does, instead of
  reading a module-level binding of the same name. `async for` over a plain
  coroutine raises CPython's `TypeError`; a lambda default containing
  `await` makes a generator expression async; and the pre-run scan trusts
  a dotted `metaclass=abc.ABCMeta` only when `abc` was bound by
  `import abc`.
- **More async-iteration parity.** A generator expression with an `await`
  in its element or a filter (`(await f(x) for x in xs)`) is an async
  generator under `tyc run`, as in CPython, so `async for` iterates it; and
  an `__aiter__` result whose class also defines `__await__` is used as the
  iterator rather than awaited.
- **Async generators are not awaitables.** Calling an `async def` that
  contains `yield` yields an async generator under `tyc run`: `await` on it
  and returning one from `__anext__` now raise CPython's `TypeError`
  naming `async_generator`, and `async for` over an async generator
  expression (`(x async for x in src)`) iterates instead of being rejected
  as a synchronous iterator.
- **`del obj[...]` parity.** A user `__delitem__` now receives slice keys
  (`del obj[1:2]`, the `bytearray` shim's slice delete); `del xs[k]`
  honours `k.__index__`; `del` on a class's `__dict__` mappingproxy raises
  `TypeError`; and a dict key is no longer coerced through `__index__` on
  lookup, store or delete. Yields in a nested `def`'s annotations now make
  the enclosing function a generator too.
- **Generator detection sees every `yield`.** A function whose only
  `yield` sits in a dict display, an `assert`, an `elif` test, a `del` or
  assignment target, or a nested `def`'s default is now a generator under
  `tyc run`: a dict-display yield runs lazily on the VM, and positions it
  cannot suspend at route the program to CPython. Before, such a function
  ran as a plain function and raised `yield outside of a generator`.
- **More `async for` / class-body / flag parity.** `async for` over a dict
  view, and a sync `__anext__` returning any non-awaitable (a builtin type
  included), raise CPython's `TypeError`; a `def` after `global f` in a
  class body binds the global and adds no method; iterating a negative
  `Flag` value raises `ValueError: -1 is not a positive integer`; and
  `from abc import ABCMeta as abc` no longer makes `metaclass=abc.ABCMeta`
  look like the real `ABCMeta` to the pre-run scan.
- **`enum.Flag` / `enum.IntFlag` under `tyc run`.** The VM now matches
  CPython 3.13 for flag values: `Perm(6)` returns the composite instead of
  raising `ValueError`; `IntFlag` members combine into `<Perm.R|W: 6>`
  (also with a plain int, as in `Perm.R | 1`) rather than a bare `int`;
  `~member` complements within the declared bits; iterating a flag value
  or class yields only its single-bit members, and `len()` of a value
  counts its set bits;
  `Perm(0)` is falsy and prints as `Perm(0)` / `<Perm: 0>`; composites are
  cached so `(A | B) is (B | A)`; a `Flag` given an undeclared bit raises
  CPython's `invalid value` error while an `IntFlag` keeps it; negative
  values (`Perm(-1)`, `Perm.R | -8`) follow CPython's boundary rules; and
  `auto()` after a multi-bit member picks the next free bit. `P.B | True`
  keeps the `IntFlag` type, and a composite that also contains an alias
  is named in CPython's order (`<P.A|C|AB|8: 15>`).
- **`del` under `tyc run`.** `del (a, b)` and `del [xs[0], d["k"]]` work
  instead of raising `NotImplementedError`; `del` honours `global` and
  `nonlocal` declarations; `del` in a class body unbinds the class
  attribute (a deleted method or property included) and honours the class
  body's own `global` / `nonlocal` declarations; and deleting an unbound name raises `NameError` (module or
  class scope) or `UnboundLocalError` (function scope) as CPython does,
  where the VM used to do nothing.
- **`bytes.translate` and `bytes.maketrans` under `tyc run`.** Both were
  missing (they take `bytes` or `bytearray` arguments), so a program using them failed with `AttributeError` in the VM
  but ran on CPython.
- **`async for` over a hand-written async iterator under `tyc run`.** The
  VM used to call `__anext__` until exhaustion before the loop body ran
  once, so output interleaved differently from CPython and an endless
  source hit the 1,000,000-item cap even when the loop `break`s. Each
  `__anext__` now runs just before the body that consumes its item, and a
  plain `for` or `list()` over such an object raises CPython's
  `TypeError` instead of driving `__anext__`. `async for` over a list,
  tuple, string, dict, set, range, a synchronous iterator or generator, or
  a class without `__aiter__`, or over
  an `async def __aiter__`, raises CPython's `TypeError` too, where the VM
  iterated it. Async comprehensions (`[x async for x in it]`) follow the
  same protocol, and a plain value (or a non-awaitable instance) returned
  from a synchronous `__anext__` is CPython's `TypeError`.
- **`tyc run` no longer runs a generator early without saying so.** A
  generator (or generator lambda) whose `yield` the VM cannot suspend (in
  a loop test, a `with` item, or two in one expression) ran its whole body at the call, so its
  side effects came out in the wrong order. The pre-run scan now sends such
  a program to CPython with a `note:`, as it already does for unmodelled
  modules. `--no-fallback` keeps the old behaviour.
- **`__mro__` and `__bases__` of builtin types and exceptions under
  `tyc run`.** `ValueError.__mro__` and `bool.__mro__` raised
  `AttributeError`, and a class deriving from a builtin exception listed
  only itself and `object`. They now give CPython's chain
  (`AppError, ValueError, Exception, BaseException, object`), and
  `__bases__` works on every class, with the C3 order kept when a builtin
  type or exception is mixed with other bases (`class E(ValueError,
  Mixin)`, `class ML(list)`, `class Meta(type)`).
- **`tyc run` sends more programs it cannot run faithfully to CPython.**
  A class with a custom `metaclass=` (anything but the real `ABCMeta` or
  `type`, including `abc.ABCMeta` after the program reassigns it or
  `setattr`s it, `ABCMeta` read off a computed value, and the `abc` module itself under
  an `ABCMeta` alias), a class defining or assigning `__del__`, and any use of `with_traceback` / `__traceback__`
  now take the compiled path with a `note:`. Before, the VM silently
  skipped the metaclass and the finaliser, and raised `AttributeError` for
  the traceback attributes.

#### Documentation

- The VM docs (`docs/vm.md`, `tyc run` page, bundled skill) no longer say
  generators are eager and `send()` is unsupported. Generators have been
  lazy for a while; only a `yield` the tree-walk cannot suspend still falls
  back to eager collection.
- `tyc check --help` describes what `--stubs` actually does (a surface diff
  against the sibling implementation), not the old parse-only behaviour.
- The docs site names the real stubtest command, `python -m mypy.stubtest`.
- `tyc init` docs no longer claim the generated `typhon.toml` lists every
  key. `TYPE_SYSTEM_FRONTIER.md` records that integer accumulator loops
  already parallelise. Four comments pointing at moved review files are
  fixed.

### Python 3.15 support

CPython 3.15 joins 3.13 in CI as an interpreter for emitted code, and a
`[python] target` of 3.15 now unlocks 3.15's new syntax and builtins. The
minimum supported version and the default `[python] target` stay at 3.13,
so no emitted program changes. The one new error,
`tyc::requires_newer_python`, fires only on code its target could not have
run.

#### Added

- **`tyc::requires_newer_python` (error).** `tyc check`, `build`, `run` and
  the editor now reject syntax and builtins newer than `[python] target`.
  The front end parses against the newest grammar, so a 3.15 unpacking
  comprehension on a 3.13 target used to type-check and then fail when
  CPython 3.13 compiled the emitted `.py`. Covered: unparenthesised
  `except A, B:` and t-strings (3.14), comprehension unpacking and the
  `frozendict` / `sentinel` builtins (3.15). Typhon's own `lazy import`
  is exempt, and a module that defines its own `frozendict` or `sentinel`
  is left alone. On 3.13 targets `frozendict` and `sentinel` were already
  `tyc::unknown_name` errors.
- **PEP 798 unpacking comprehensions on 3.15 targets.**
  `[*xs for xs in lists]`, `{*xs for xs in lists}`, `(*xs for xs in lists)`
  and `{**d for d in ds}` run under `tyc run` (the VM raised `TypeError`)
  and type-check with the spread element type (`list[int]` rather than an
  unchecked element, and no false `type mismatch` on the dict form).
- **`frozendict` (PEP 814) and `sentinel` (PEP 661) on 3.15 targets.** The
  checker types `frozendict[K, V]` as a hashable, read-only mapping (typed
  subscripts and `get` / `items` / `keys` / `values` / `copy` /
  `fromkeys`, no mutators, item assignment rejected, assignable to
  `Mapping[K, V]`), and `sentinel` as a class usable in annotations. The VM
  implements both to match CPython 3.15, including `freeze let` over a
  `frozendict`.
- **Target-aware stdlib vetting.** `tyc::unknown_module` now judges stdlib
  imports against `[python] target`: `sre_compile` / `sre_constants` /
  `sre_parse` are unknown on 3.15, and `annotationlib` and `compression`
  (3.14) and `profiling` (3.15) are known from their release. The 26 roots
  removed by 3.13 or earlier (`imp`, `distutils`, `cgi`, `telnetlib`, …)
  are no longer treated as stdlib on any target, and `cProfile`, `pyexpat`
  and a few other present roots were missing and are added. The diagnostic
  stays a warning.
- **`lazy from M import …` on 3.15 targets (PEP 810).** A module-level
  `lazy from json import dumps, loads as parse` now compiles to CPython
  3.15's native lazy from-import, which defers loading until a name is
  used. On 3.13 and 3.14 targets it stays an error, now
  `tyc::requires_newer_python` rather than `tyc::lazy_usage`, since there
  is no way to defer it there. `lazy from M import *`,
  `lazy from __future__ import …` and a `lazy from` below module level
  remain `tyc::lazy_usage` errors on every target; CPython 3.15 rejects
  them too. `tyc check` and `tyc run` treat the import as an ordinary
  from-import.
- **`freeze let` makes a dict a `frozendict` on 3.15 targets.** With
  `[python] target` 3.15 or later, a frozen `dict` is now CPython 3.15's
  builtin `frozendict` (PEP 814) rather than a `MappingProxyType` view, so
  it is genuinely immutable, hashable and picklable. This changes the
  `repr` and `type` of frozen dicts in existing 3.15-target programs;
  3.13 and 3.14 targets, and the generated runtime they get, are
  unchanged. `tyc run` follows the target too.
- **TypedDict `extra_items` (PEP 728).** A dict literal checked against
  `class T(TypedDict, extra_items=V)` may carry undeclared keys whose
  values are `V`s; other undeclared keys are still rejected.
- **`TypeForm` and `disjoint_base` under `tyc run`.** The VM's `typing`
  module now exposes 3.15's `TypeForm` (PEP 747) and `@disjoint_base`
  (PEP 800), and 3.13's `ReadOnly`, so programs using them no longer fall
  back to CPython.

#### Fixed

- **`{**d for d in ds}` emitted a set comprehension.** The printer dropped
  the `**` of a keyless dict comprehension, so the 3.15 build wrote
  `{d for d in ds}` and failed at runtime with "unhashable type: 'dict'".
- **`tyc run` follows `[python] target`.** The VM reported
  `sys.version_info` as 3.13 whatever the target, so a
  `sys.version_info >= (3, 15)` guard took a different branch under
  `tyc run` than on the 3.15 interpreter a 3.15-target build runs on. It
  now reports the target's version, and on a 3.15 target
  `PurePath.is_reserved()` (removed in 3.15) raises `AttributeError` as it
  does in CPython. 3.13-target programs see no change.
- **The VM accepts `TypedDict` class keywords.** `class T(TypedDict,
  total=False)`, and 3.15's `closed=` / `extra_items=`, raised
  "`__init_subclass__()` takes no keyword arguments" under `tyc run`; the
  keywords now go to `TypedDict` as they do in CPython.
- **The VM's `**` unpacking accepts any mapping.** Dict displays, calls and
  dict comprehensions took only a real `dict`; they now accept any object
  with `keys()` and `__getitem__`, as CPython does.

- **`deep_freeze` accepts a 3.15 `frozendict`.** `freeze let` over a value
  holding PEP 814's builtin `frozendict` raised `TypeError` ("cannot freeze
  frozendict") on CPython 3.15. The generated `typhon_runtime/freeze.py`
  now treats it like `MappingProxyType`: it stays a `frozendict` and its
  values are frozen. On 3.13 and 3.14 the runtime is unchanged in
  behaviour.
- **`tyc repl` finds `python3.14` and `python3.15`.** Interpreter discovery
  tried only `python3.13`, `python3.12` and `python3`, so a machine with
  only a newer versioned interpreter fell through to whatever `python3`
  was.

#### Testing / CI

- Two new jobs run existing gates under CPython 3.15:
  `differential-py315` (the VM ↔ CPython differential over `examples/`,
  `stress/` and `corpus/valid/`) and `knob-matrix-py315` (the opt-in knob
  matrix). Every unit that ran on 3.13 still runs on 3.15. Eight stress
  units print differently because CPython itself changed (3.14/3.15 error
  message wording, compensated `sum` over mixed int/float, pathlib treating
  a trailing `.` as a suffix); the VM keeps 3.13's behaviour and those units
  are listed in the new `scripts/differential-baseline-py315.txt`, which
  `scripts/vm-differential.sh --extra-baseline` unions with the main
  baseline.
- New `target-py315` knob fixture covering unpacking comprehensions,
  `frozendict` and `sentinel` under CPython 3.15 and the VM.
- The PEP 810 knob fixture now executes. `scripts/knob-matrix.sh` gains a
  `min-python=3.N` fixture key: below that interpreter a fixture is
  build-only by design, and the 3.15 leg runs it under CPython and the VM.

## 1.0.0-beta.2 — 2026-10-04 — first published beta: Windows build fix

The first beta with published binaries: 1.0.0-beta.1 plus one build fix.
The `v1.0.0-beta.1` tag's release build failed on `x86_64-pc-windows-msvc`,
so no beta.1 binaries or GitHub Release were published. Everything listed
under 1.0.0-beta.1 below ships in this release. No language change, and no
change in behaviour on Linux or macOS.

### Fixed

- **Windows build.** Windows-only VM code had drifted while no CI job
  compiled it:
  - The `os.stat` fallback passed an `f64` where `Value::FloatData` now takes
    a `VmFloat`.
  - The non-unix `os.symlink` called a helper that no longer exists; it now
    raises `OSError`.
  - The `os.umask` fallback left a variable unused, which fails with warnings
    denied.

### Testing / CI

- The `test` job type-checks the whole workspace for
  `x86_64-pc-windows-msvc` with warnings denied. A check needs no Windows
  linker, so it runs on the existing Ubuntu runner.

## 1.0.0-beta.1 — 2026-10-04 — first beta: four review-remediation waves & a frozen surface

The first beta: four review-remediation waves on top of alpha.9 — the
2026-09-01 beta-readiness review and the backlog it deferred, the 2026-09-30
release-readiness review, and the remediation of the six 2026-10-03 full
reviews (W1–W7). Together they close the ways a check-clean program could
still crash, miscompile, or behave differently under `tyc run` than under
CPython: type-checker soundness (field narrowings dropped wherever a call or
write can reach them, loops joining their exit paths, nullable receivers of
every shape, union member access, `match` exhaustiveness over `Result`
payloads, `T?`, `bool`, literal unions and nested sealed unions, and enforced
`Callable`, `yield` and container-write contracts); lowering (an inline `?`
keeps Python's evaluation order, `|>` works in every expression position, an
`impl` method may read a name bound after its class, and `extend BUILTIN`
reaches every receiver shape and crosses a `pub *` facade); VM ↔ CPython
parity (C3 method resolution, CPython-ordered sets, value-mixin enums, a
stdlib-shim audit, and an automatic CPython fallback for programs the VM does
not model — the differential baseline falls from 167 entries to single
figures); and tooling, where `tyc fmt` refuses output that changes what a
program means, `tyc build`, `tyc fmt` and the dependency commands refuse to
write through symlinks, and the language server survives symlink loops and
malformed frames. CI gains a `compileall` pass over every emitted module, a
no-build baseline, the `fmt-corpus`, `fmt-guard` and `valid-corpus` jobs, and
a non-blocking macOS job.

**No new syntax** — the one newly accepted spelling, `"Node"?` for a nullable
quoted forward reference, is additive. The new error-level diagnostics fire
only on programs that already crashed at runtime or emitted Python CPython
refuses to compile: `tyc::alias_not_a_class` (`case Poly():` or
`isinstance(x, Poly)` on a `type` alias), `tyc::invalid_pattern` (a `match`
pattern the CPython compiler rejects), `tyc::impl_forward_reference` (an
`impl` method that must stay in the class body reading a name bound after the
class), and `tyc::reserved_module_name` (an error only when a program imports
from `typhon_runtime` something the generated runtime does not provide;
otherwise a warning). Apart from the exceptions below, the checks tightened
under existing codes reject only code that already failed at runtime or relied
on unsound typing. **One documented exception changes a default:
`[strictness] nullable-use` now defaults to `"error"`**, so dereferencing a
nullable field without a guard — a warning since alpha.7 — fails the check;
`nullable-use = "warn"` relaxes it during a migration. The release's other
deliberate narrowings on code that may run (`x += 1` on a `let`, `unsafe:`
containment following derived values, the wider exhaustiveness check, `del` /
`except … as` ending a `let`) each have an escape and are listed in
`docs/compatibility.md`, the new compatibility policy. Under it **the surface
is now frozen for the beta line**: the forms it lists keep their syntax and
meaning in every beta release, and a deprecation or breaking change follows
its warn-first process.

The sections below cover the four waves. The first was the beta-readiness
review remediation described further down; the second closed the backlog that
review deferred; the third is the 2026-09-30 release-readiness review
(`docs/reviews/release-readiness-review-2026-09-30.md`); the fourth,
summarised first, is the remediation of the six 2026-10-03 full reviews,
grouped by workstream (W1–W7).

### Fourth wave — 2026-10-03 reviews

#### W1 — checker flow, narrowing, exhaustiveness

- **Narrowing over a sealed-union alias works on the negative branch
  again (regression from the third wave).** With `type Pet = Dog | Cat | Fish`,
  the `else` of `isinstance(p, Dog)`, the code after `if isinstance(p, Dog):
  return`, `not isinstance(p, (Dog, Cat))`, an `… or …` early exit, a
  ternary, a comprehension filter, a `case _:` after `case Fish():`, and a
  `case Dog() | Cat() as an:` capture all kept the whole alias, so the
  third wave's union member check rejected correct code such as `p.fins`.
  The alias now expands to its variants before a variant is stripped, a
  second strip in the same condition starts from the first, an unguarded
  irrefutable arm narrows later arms to what is left, and an or-pattern
  capture is the union of what its alternatives match. Programs that read a
  member some variant still lacks are rejected as before.
- **Passing an object to a call no longer forgets its field narrowings
  unless the callee can write them (regression from the third wave).**
  `if it.price is not None: print(it); t += it.price` — and the same with
  `out.append(it)`, `logging.info("%s", it)`, a local helper that never
  writes `price`, or any call on a `frozen` object's own fields — was
  rejected. The checker now summarises, per module, which fields each local
  function, constructor and method can write (transitively through local
  calls), and a statement-position call invalidates only those. Builtins,
  the standard library and methods of builtin values write none; an
  imported non-stdlib function, a callable parameter, `setattr` and
  anything else it cannot see may still write any field, so
  `clear(b)` with `b.value = None` inside stays rejected.
- **`nullable-use = "error"` stays the default; the narrowing gaps it
  exposed are closed.** A method call `self.conn.execute(…)` no longer drops
  the narrowing of `self.conn` itself, only of fields below it that the
  method can write; `self.log("x")` keeps `self.conn` narrowed unless `log`
  can write `conn`. Attribute paths now narrow on truthiness like plain
  names: `if head.nxt: head.nxt.v`, `if not self.data: return`,
  `head.nxt.v if head.nxt else 0`, `head.nxt and head.nxt.v > 5`.
- **`match` exhaustiveness covers every closed subject.** A `Result[T, E]`
  match must handle `Ok` and `Err`, and when `E` (or `T`) is a sealed
  union, enum, `bool` or literal union, the payload patterns must cover it:
  the README's `match load(...)` with `Err(NotFound(..))` and
  `Err(Timeout(..))` now reports `Err(Denied)` missing instead of falling
  through. A match over `T?` must handle `None` once its arms cover `T`;
  `bool` and literal-union subjects must cover every value. `missing_return`
  follows the same rules for `Result`. All forms report
  `tyc::non_exhaustive_match` and honour `[strictness] exhaustive-match`.
  Over the example and stress corpus no previously clean unit is rejected.
- **Nested sealed unions flatten to their leaf classes.** With
  `type Poly = Rect | Tri` and `type Shape = Circle | Poly`, arms for
  `Circle`, `Rect` and `Tri` are exhaustive (they used to report "missing
  Poly").
- **New `tyc::alias_not_a_class` (error).** `case Poly():` and
  `isinstance(x, Poly)` on a `type` alias were accepted and raise
  `TypeError` on CPython (a `type` statement makes a `TypeAliasType`, not a
  class). The help text lists the variants to match or test instead.
- **Loops join their exit paths.** The `else:` suite of a `for` loop was
  never type-checked (`for … else: let bad: str = 1` passed). After a
  `while` loop the checker restored the pre-loop state, so a narrowing the
  body invalidated (`while running: x = None`, or `b.v = None`) survived
  the loop; after a `for` loop the body's state flowed on as if the loop
  always ran, so `last = v` in the body made a nullable `last` look set even
  for an empty iterable. The loop head now joins the pre-loop state, the
  end of the body and every `continue`; after the loop the checker joins
  the natural exit (the `else` suite, with the negated `while` test) and
  every `break`. A nullable declaration with a non-`None` initializer
  (`mut x: int? = 5`) now starts out narrowed, as the same value assigned
  on the next line would. No previously clean corpus unit changes.
- **Field narrowings are invalidated wherever a call or write can reach
  them.** Every call now drops the narrowings its callee can write as it is
  evaluated, not only a call in statement position: `let n: int = clear(b)`,
  `print(clear(b), b.value + 1)` and `case 1 if clear(b):` no longer keep a
  stale `b.value`. A callee known to write field `f` drops `f` on every
  object, since it may reach one through an alias (`h.reset()` with
  `h.b is b`). A write through an object with no access path
  (`reg["k"].v = None`, `hs[0].name = None`) drops that field everywhere.
  `yield` drops field narrowings, since the caller runs in between. A
  lambda or nested `def` no longer keeps the narrowing of a captured name
  that the enclosing body reassigns after it (or inside a loop around it).
- **Fewer false invalidations.** A field write no longer drops the
  same-named field's narrowing on every object: only on objects whose
  static type can alias the written one, and only when the written value no
  longer fits the narrowing. `if src.name is not None: dst.name = src.name;
  src.name.upper()` and `acc.email = None` next to an unrelated
  `p.email` narrowing now check. A nested `def` that rebinds a local
  through `nonlocal` resets that local only on a call that can reach it
  (calling it, or a nested `def` that calls it); once it escapes (stored,
  passed, returned, or a nested class method) every call still resets it,
  as before.
- **A `type` alias over a nullable type is nullable.** With
  `type OptStr = str | None` (or `= str?`, `= User | None`), a parameter,
  annotated binding, field or return typed `OptStr` was an opaque name to
  every nullable check: `s.upper()` was accepted and crashes on `None`, and
  `if s is None: return ""` could not narrow `s`. Such aliases now expand to
  their right-hand side; messages show `str | None` where they showed
  `OptStr`.
- **`except E as e` binds `e` to `E`** (the union for `except (A, B) as
  e`). It was never bound, so `return Err(e)` in a `-> Result[int, str]`
  function and `let m: int = e` passed. Block `rescue` lowers to the same
  handler and is covered too.
- **`unsafe:` containment follows derived values (deliberate narrowing).**
  `tyc::unsafe_value_leak` only tracked the bare name, so after
  `unsafe: let data = json.loads(raw)`, `return data["name"]` from a
  `-> str` function — and `pair[0]`, `data.count + 1`, `[x for x in data]`,
  `data.get("k")` or a lambda reading `data` — crossed into typed code
  unchecked. Values built from an unsafe binding now carry its origin, as
  Rule 5 specifies. This rejects programs that happen to run correctly when
  the untyped value has the right shape, in the same way the existing
  bare-name check does; the stress probe
  `stress/round-2026-05-20/cases/33_unsafe_leak.ty` is one, and moves to
  `scripts/nobuild-baseline.txt`. Re-assert at the boundary with
  `value as! T`, or annotate the binding inside the block. The
  `unsafe_value_leak` doc page no longer recommends an annotated re-bind
  outside the block, which is itself reported.
- **`del NAME` and `except … as NAME` cannot end a `let`.** Both remove the
  binding (an `except … as` name is deleted when the handler ends), so a
  module constant or local `let` could vanish and a later read would raise
  `NameError` / `UnboundLocalError`. Both now report
  `tyc::immutable_assign`. A `for` or `with … as` target rebinding a `let`
  stays allowed, as decided in R2-17.
- **Older narrowing gaps.** `isinstance(x, list)` / `dict` / `tuple` now
  removes `list[int]` / `dict[…]` / `tuple[…]` on the negative branch; a
  walrus is truthy-narrowed like the name it binds
  (`if (xs := d.get("a")) and len(xs) > 0`); and a walrus inside a
  comprehension binds in the enclosing scope at its declared type, as PEP
  572 specifies (it used to disappear with the comprehension and read as
  an unchecked `Unknown`, though it may hold `None`).
- **The transitive `go_outside_async` scan respects shadowing.** A sync
  function whose parameter (or local, nested `def` or import) is named like
  a module-level spawner no longer counts as calling that spawner, so
  `def schedule(start): start()` called at module level is not reported
  because a module-level `def start(): go work(1)` exists.
- **`typing` names used as values need their import.** `Union`, `Optional`,
  `Any`, `List`/`Dict`/`Set`/`Tuple`/`FrozenSet`, `Type`, `TypeVar`,
  `Generic`, `Self`, `ClassVar`, `Final`, `Literal` and `NoReturn` stay
  usable without an import inside annotations and `type` statements, which
  the emitted module never evaluates; as runtime values (`t is Union`,
  `TypeVar("T")`, a `Generic[T]` base) they raised `NameError` and now
  report `tyc::unknown_name`. `Protocol` and the `collections.abc` names
  are unaffected: the build imports them.
- **Diagnostic wording.**
  - `tyc::non_exhaustive_match` names the subject by what it is. Only a
    real sealed union is called one; an enum reads
    "on enum \`Color\`: missing member(s) BLUE", and `Result`, `T?`,
    `bool` and literal-union subjects are named by their type
    ("on \`bool\`: missing case(s) False") instead of
    "on sealed union \`bool\`".
  - `tyc::unsafe_value_leak` recommends a checked cast spelled on the
    escaping expression (`data["name"] as! str`) or an annotation inside the
    block. It recommended `let typed: T = name` outside the block, which is
    itself reported. A target `as!` cannot check gets only the annotation
    advice.
  - `tyc::nullable_use`: when the function already checks the value for
    `None` above the use (`if self.conn is None: return`) but the narrowing
    cannot reach it — a call, assignment, `await` or `yield` in between, a
    check on another path, a closure that may run later — the help says so
    and suggests copying a field into a local and guarding that, instead of
    asking for a guard that is already there (W1-03).

#### W2 — checker expressions

- W2-05: frozen bindings and aliases carry recursively immutable tuple, Mapping and frozenset types; read-only tuple views and tuple concatenation remain usable. Unhandled mutations reject; deliberate mutations caught by their matching handler warn. Mapping proxies are recursively frozen, while frozen dataclass instances preserve identity and field values. The banking read and caught-failure corpus probes remain accepted.

- W2-04: checked casts expand transparent and concrete generic aliases, enforce Literal membership, preserve NewType base checks, and terminate recursive/cyclic values. Bare parameters and unsupported parameterised contracts are refused; `docs/language.md` records the supported-target table. The emitted CPython runtime rejects the JSON alias repro at the cast.

- W2-02: debug builds support `TYC_REPORT_UNCHECKED=1 tyc check PATH`, reporting per-file Unknown annotation, return and member sites without changing severity. Examples baseline after builtin typing: 266 files, 206 annotated sites, 179 returns, 952 member sites (1337 total). Per-file counts are kept with the W2 reports on the `fix/W2-codex` branch.

- W2-03: shared fields and properties on unions return the union of their types. Direct method calls must satisfy every variant's arity and parameter types and return the union of their results, with generic receiver parameters substituted and async methods returning coroutines.

- W2-19: attribute inference folds receiver chains iteratively and compares recorded narrowing paths without building every receiver prefix. On this Mac, debug checks at 2k/4k/8k links fell from 1.18s/4.84s/34.44s (8k stack abort) to 0.125s/0.210s/0.559s, all successful.

- W2-20: `check_module_with_imports_and_types` exposes the checker's contextual expression types by preprocessed-source byte span, including Callable lambda parameters and match captures, for extension lowering.

- W2-01: builtin calls retain their result and iterator element types, including per-call overloads for `round`, `min`/`max`, numeric conversions and container constructors. `super()` resolves the base method contract. Fresh container copies may widen their elements; constant-false expression branches do not introduce diagnostics. The 1,481-unit checker corpus retains its baseline; no newly rejected unit was added.

- W2-06: `Callable` contracts are enforced: aliases respect defaults and maximum arity, a positional `Callable` rejects keyword substitution, class factories are accepted, ParamSpec keeps argument shapes and keyword names, and unions of functions and lambdas stay callable.
- W2-07: `await` operands are checked on concrete names and fields, and stored coroutines keep their wrapper type.
- W2-08: powers and augmented assignments are typed by their result. A provably negative integer exponent (`2 ** -1`, `n **= -1`) gives `float`; an exponent of unknown sign keeps `int`, so `def power(base: int, exp: int) -> int` still checks. `bool += int` and nullable augmented operands are rejected.
- W2-09: `@dataclass(order=True)` ordering is recognised, plain enum ordering is rejected unless caught, and `in` on a `str` requires a `str` operand.
- W2-10: `gather` results, `go` task handles, exception-mapper parameters and chained `Result` combinators carry their inferred types.
- W2-11: `go` on a callee known to be synchronous (including sync aliases and callable parameters) is rejected.
- W2-12: generic type parameters stay rigid inside nested types in a generic body.
- W2-13: newtypes keep their base type's method contracts (`Email.split()` is `list[str]`), and distinct string newtypes do not mix.
- W2-14: container writes check keys, indices and `update()` payloads.
- W2-15: interface conformance rejects covariant mutable fields, frozen implementations of writable fields, getter-only properties for writable members, and incompatible parameter names.
- W2-16: property and `ClassVar` writes are checked, with inherited slot semantics.
- W2-17: builtin constructors accept their keywords (int methods, enum and builtin-subclass constructors, positional-only parameters, `isinstance` union targets); a nullable `len()` argument reports one diagnostic.
- W2-18: the class-attribute slot lint fires only on class-level accesses, and the `Result` error wording covers plain returns as well as `?`.
- A lambda with no expected `Callable` type has its body checked. `let g = lambda: v.upper()` with `v: str?` passed, because only a lambda checked against a `Callable` contract had its body inferred. Its parameters are `Unknown` (and shadow outer names), so only errors that hold for any argument fire: free variables, the calls made on them, literals. A captured name reassigned after the lambda is read at its declared type, as for a contract-checked lambda. Corpus: 0 newly rejected.
- `yield` is checked against the generator's element type. In a function annotated `-> Iterator[T]`, `Iterable[T]`, `Generator[T, S, R]` or an async form, `yield v` must produce a `T` (a bare `yield` produces `None`): `yield maybe_int` with `maybe_int: int?` in `-> Iterator[int]` passed, and the operand was not inferred at all, so `yield v.upper()` on a nullable `v` passed too. `yield from` operands are inferred. A `yield` inside a lambda is not attributed to the enclosing function. Corpus: 0 newly rejected.
- A union member read on classes derived from builtin exceptions is checked. The union member check skipped every class with a base it could not see, and every exception class has one, so `except (A, B) as e: e.code` passed when only `A` defines `code` and raised `AttributeError` whenever a `B` was caught. A builtin exception base now counts as known through a fixed table of its public attributes (`args`, `SystemExit.code`, `OSError.errno`, …). Still permissive: any other unseen base, a `__getattr__`, and an attribute the module writes on a non-`self` receiver (`err.code = 404`) or through `setattr` / `vars` / `__dict__`. Corpus: 0 newly rejected.
- Diagnostic rendering fixes from the docs audit:
  - `tyc check` draws each diagnostic with the marker of the bucket it was reported in, so a warning no longer shows the error `×` (a `[strictness]` knob at `"warn"`, a mutation caught by its handler). `tyc::unknown_module` and `tyc::typing_alias_deprecated` are always warnings and say so on every surface; their doc pages, which called them errors, are corrected (both run fine at runtime when the module is installed / the alias is used, so they stay warnings and `tyc check` exits 0).
  - `tyc build` does the same for the warnings it prints itself (the strictness-filtered check results, `stdlib_module_shadow`, the build-time secret scan and `orphan_py_import`); `tyc run` already renders through `tyc check`.
  - An item assignment into a frozen `Mapping` / tuple / `frozenset` (W2-05) is reported at the assignment instead of under "(no location)".
  - Messages name `tuple[T, ...]` instead of the internal `tuple_variadic`.
  - `go` on a call that is not a coroutine reads "`go` needs a coroutine, but `work(1)` returns `int`" instead of "expected `a coroutine for go`".
  - A diagnostic on a rewritten line (`go f(x)`, a `?` expansion) is anchored to the spanned text on the original line when it appears there, instead of the carried-over column (which could land past the end of the expression).

#### W3 — cross-module & analysis passes

- **Post-review fixes.** Cross-module free-function shapes now retain whether a
  function is `async`, so both `from provider import make; make()` and
  `import provider; provider.make()` type as coroutines until awaited instead of
  masquerading as the declared result type. The docs site labels unreleased
  beta.1 behaviour, generates working GitHub edit links, and builds without
  unknown-code-language warnings. The symlink-escape regression test now asserts
  stable diagnostic fragments rather than terminal-width-dependent wrapping.
- **Extension calls in typed lambdas and pattern captures are lowered**
  (W3-08). A lambda parameter takes the type of its contextual `Callable`
  annotation, and `match` sequence / mapping / `as` / or-pattern captures
  take the subject's type, so `x.slug()` on such a receiver is rewritten to
  the `extend BUILTIN` function instead of raising `AttributeError`.
- **`-O` / `auto-memoise` can no longer change what a program prints**
  (W3-04, W3-05). A plain `@pure` under `-O` is held to the full
  cache-safety proof — `@pure` is a purity claim, not a cacheability claim —
  so `@pure def window(n) -> list[int]` is no longer cached (a caller's
  `append` leaked into the next call) and `stress/…/05-knn-toy.ty` no longer
  fails with `unhashable type: 'Point'`. The silent paths (`auto-memoise`,
  `pgo-memoise`, `-O`) now also refuse: recursive functions (direct or
  mutual — the cache wrapper deepens every frame, turning a working depth
  into `RecursionError`); `float`, `Decimal`, path, datetime and `Callable`
  parameters, and `int` / `str` inside a tuple key (`0.0 == -0.0`,
  `(True,) == (1,)`); `Callable` results; `frozen` classes / `NamedTuple`s
  with a mutable field; user classes named like stdlib types (`Flag`,
  `Path`, `Decimal`, `UUID`, `date`, `Pattern` are resolved through the
  imports first); constructors that run code (`__post_init__`, a
  hand-written `__init__`, a foreign base); class-attribute reads; whatever
  an `assert` evaluates; `decimal` (context-dependent), `Path.cwd()` /
  `Path.exists`, and `heapq.heappush` / `bisect.insort` /
  `operator.setitem` on a non-fresh argument; nested `def`s; and a call to a
  `@pure` helper whose own check was inconclusive. A silent path emits
  `@functools.lru_cache(maxsize=1024, typed=True)` — typed, so `show(True)`
  no longer returns the cached `show(1.0)`, and bounded, so a cache keyed on
  every rendered document or crawled URL no longer retains them all. An
  explicit `@memo` keeps `@functools.cache`. None of this adds a
  `tyc::impure_pure_fn` error: every new finding is "not provably pure",
  which only withholds the optimisation.
- **auto-gather resolves callees correctly and raises the original
  exception** (W3-07). A `@gatherable` *method* no longer makes a
  same-named module-level function eligible — a bare-name call never
  reaches a method — so `stress/round-2026-09-01/analyse/p_gather.ty`
  prints `['a', 'b']` under `-O` as it does by default. A folded run now
  hands callers the failing call's own exception (the earliest failing task
  in source order) instead of the `TaskGroup`'s `ExceptionGroup`, so
  `try: await load(-1) except ValueError:` in a *calling* frame catches it
  under `-O` too.
- **auto-parallel and the reduction rewrite no longer change program
  semantics** (W3-09). The comprehension rewrite now requires the same
  bounded, effect-free iterable as the reduction rewrite (a display, a
  builtin `range(...)`, or a `list` / `tuple` / `set` / `frozenset`-annotated
  name in scope): `map_pure` reads the whole iterable first, so
  `[parse(l) for l in lines()]` over a printing generator read lines `4` and
  `5` before the `ValueError`, and an infinite iterator hung. A parameter,
  local or comprehension target that shadows a pure function's name is no
  longer treated as that function (both rewrites). And the reduction rewrite
  requires each element to be a provable `int`, not just an `int`
  accumulator: `total += field(r)` with `field -> Any` over `1e16, -1e16`
  printed `1.0` instead of `0.0`.
- **comptime: a step budget, CPython-faithful values, and a real anchor**
  (W3-10). Each `comptime let` now has a 10-million-step evaluation budget,
  so exponential recursion inside the 64-frame depth cap (`f(n - 1) +
  f(n - 1)`, `f(40)`) fails with `tyc::comptime` instead of hanging
  `tyc check`, `tyc build` and the LSP. Values CPython would raise on are
  build errors rather than inlined `inf` / `nan` / U+FFFD: `10.0 ** 400`,
  `0.0 ** -1`, `0 ** -1`, `(-8.0) ** 0.5` (complex), and a lone-surrogate
  string literal (`"\ud800"`); `strip()` / `lstrip()` / `rstrip()` now strip
  U+001C–U+001F as `str.isspace()` does. A type mismatch on a `comptime let`
  is reported at the binding instead of line 1, column 1, and a deep
  recursion's error names the call once instead of once per frame.
- **Every `tyc::comptime` error points at its source** (W3-10 follow-up).
  `tyc check` grouped comptime evaluation failures under "(no location)"
  and `tyc build` printed them without a snippet; each now carries a `.ty`
  span — the innermost failing part of the initialiser (`time.time()` in
  `comptime let NOW: float = time.time()`, or the `boom(3)` call whose
  `comptime def` body failed), or the binding name when it lacks an
  annotation or initialiser — relocated through the preprocessor's line
  map. Message text and exit codes are unchanged.
- **`tyc::contains_secret_literal` redesigned** (W3-06, warn-level). The
  165-entry keyword cross-product is replaced by a word matcher shared by
  the lint and the `tyc build` scan (`tyc-analyse/src/secrets.rs`): the name
  is split into words (squashed words segmented, so `APIKEYS` now warns), a
  credential noun (`PASSWORD`, `SECRET`, `TOKEN`, `CREDENTIAL`) or a
  qualified key noun (`API_KEY`, `DB_PASS`) names a secret, and a metadata
  word after it (`TOKEN_LIMIT`, `PASSWORD_MIN_LENGTH`, `CREDENTIALS_PATH`,
  `AUTHORIZATION_URL`, `AWS_ACCESS_KEY_ID`), a counting word (`MAX_TOKENS`)
  or a non-secret qualifier (`PRIMARY_KEY`, `SORT_KEY`, `PUBLIC_KEY`) rules
  it out. Ambiguous names (`KEY`, `STRIPE_KEY`, `DATABASE_DSN`,
  `SESSION_COOKIE`) warn only on a credential-shaped value (known token
  prefix, PEM private key, URL with a password, long high-entropy run);
  placeholders (`""`, `"xxxx"`, `"<token>"`) never warn. The build scan
  fires only on string values (no more `comptime let TOKEN_LIMIT: int`
  warning) and also checks the key of every `env("…")` the binding reads,
  through `comptime def` calls too, so `comptime let DEPLOY_CFG: str =
  env("AWS_SECRET_ACCESS_KEY")` now warns.
- **`extend BUILTIN:` travels through a `pub *` facade** (W3-02). With
  `pkg/text.ty` declaring `extend str: def slug(...)` and `pkg/__init__.ty`
  holding `pub *`, a consumer importing `from pkg import describe` got
  `tyc::attribute_not_found` on `s.slug()`, and no surface lowered the
  call. The facade's aggregated shape now carries every
  constituent's extension methods (sub-packages included), the emitted
  `__init__.py` re-exports the lifted `__typhon_ext_*` helpers, and the VM
  loads a facade's constituents' extensions — checker, build and `tyc run`
  agree.
- **Cross-module `extend User:` is seen by the modules that import it**
  (W3-03). Module B's `extend User:` of A's class patches `User` when B is
  imported, but a module C importing both got `tyc::attribute_not_found`
  on `u.tracking_id()`. B now publishes the patched methods (a
  `__typhon_extend_<Class>@<module>` sentinel in its shapes), and a module
  that imports B — by name, as a module, or through a `pub *` facade —
  sees them on its `User`, on `a.User`, and on a `User` returned by an
  imported function. A module that does not import B is still rejected:
  nothing guarantees B's patch ran. The docs-site `extend` page now shows
  the real lowering (a module-level patch, not a merged class body).
- **Lint false positives and negatives** (W3-11; warn / advice level).
  `shared_mut_across_tasks` now sees in-place mutation of module state
  (`SEEN[k] = …`, `LOG.append(…)`, `del CACHE[k]`, `Cls.attr = …`) and a
  same-module helper writing on the spawned task's behalf; a parameter or
  local of the same name is not module state. `gather_opportunity` treats
  two awaits on the same receiver (`conn.execute` twice, `client.login()`
  then `client.fetch()`) as dependent. `blocking_in_async` follows import
  aliases (`from time import sleep`, `import time as t`, `import
  subprocess as sp`). `resource_not_managed` no longer fires on
  `self.fh = open(…)`, a handle closed in a later `finally`, or one handed
  to `ExitStack.enter_context` / `closing`, and now flags handles used and
  dropped inline (`open(p).read()`, `json.load(open(p))`).
  `perf_membership_in_loop` is silent for lists whose elements are not
  provably hashable and when the loop may mutate the list through a call;
  `perf_sorted_first` is silent inside a `try` catching `IndexError` /
  `LookupError`. Under `[strictness] require-with = "error"` or
  `blocking-in-async = "error"` the newly-caught shapes fail the build.
- **`go` on an imported synchronous function is rejected** (W3, extending
  W2-11). `from helpers import work` + `go work()`, where `work` is a plain
  `def` in a project `.ty` module, passed `tyc check` and raised
  `TypeError: a coroutine was expected` from `asyncio.create_task` at
  runtime; it is now `tyc::type_mismatch` ("`go` needs a coroutine, but
  `work()` returns `int`"), as for a same-module `def` (`await work()`
  likewise). Shapes
  carry a new `ArityInfo::declared_sync` flag, set only for an undecorated
  `def` extracted from `.ty` source — `.dty`, bundled and venv-introspected
  stubs, decorated functions and module-qualified calls stay permissive.

#### W4 — CLI, LSP, filesystem safety
- **LSP definition URIs rebased onto client workspace root.** `goto_definition` now uses the client's declared workspace root URI (preserving symlink prefixes such as `/var/folders` or `/tmp` rather than macOS `/private/var/...`) or open-document URI, preventing editors from opening duplicate tabs on cross-file jumps.
- **Build escape test uses stable assertion.** The regression test asserts on the unrendered error message rather than terminal-width-dependent formatting from miette.
- **Dependencies commands preserve pyproject.toml and reject symlinks.** `tyc sync`, `tyc add`, and `tyc remove` now update `pyproject.toml` via `merge_pyproject` with `atomic_write`, preserving comments, authors, and `[tool.*]` tables while refusing symlinked targets. Edits to `typhon.toml` also enforce atomic writes and reject symlinks.
- **Migrate overwrite safety, symlink loop protection, and semantic preservation.** `tyc migrate` now skips virtual environments, VCS metadata, caches, `node_modules` and `build` directories, avoids symlink loops and escaping symlinks, refuses to overwrite existing `.ty` files without `--force`, and writes atomically. Preserves custom `@dataclass(...)` decorators on plain classes, treats `+=` as reassignment (`mut`), moves method aliases (`__radd__ = __add__`) into `impl` blocks, preserves `from typing import Union` when used at runtime, and protects `Union` arguments inside `isinstance(...)` calls from rewriting.
- **Build confinement anchored to config directory and validated upfront.** `tyc build` now confines build outputs to `config_dir` (the directory enclosing `typhon.toml`) rather than the invocation path, fixing builds invoked from subdirectories (`cd proj/src && tyc build` or `tyc build src`). Output confinement is validated before writing anything to disk, preventing `pyproject.toml` mutations or empty directory creation when the output destination escapes the project root.
- **Open consumers refresh when a dependency changes** (W4-09). When a
  module changes — an edit, an unsaved buffer opened or closed, or a
  watched-file change on disk — the LSP re-checks the open documents that
  import it, so a consumer's error appears as soon as the module it imports
  changes. (W4-10 narrowed this from "every open document".)
- **`tyc install skill` refuses to write through a symlink** (W4-13, install
  half). Every destination component is checked before the first write, and
  writes are atomic.
- **`tyc check DIR` checks nested projects separately** (W4-06). A directory
  argument is split at every nested `typhon.toml`; each project is checked
  with its own config and database, as `tyc check <project>` would check it,
  and files outside every nested project keep the config found for `DIR`.
  `tyc check examples/` used to report 34 errors from apps resolving each
  other's modules; it is now clean.
- **LSP hover, definition, completion and semantic tokens follow sugar
  expansion** (W4-07). Editor positions are mapped through the same expansion
  line table diagnostics use, with the column recovered by locating the
  identifier among the lines its source line expanded into. Below a `?`,
  `gather:` or with-chain, hover named a desugaring temporary
  (`__typhon_q_0__`), the wrong line's binding or nothing; go-to-definition
  and the hover range pointed at the expanded buffer's line; member completion
  read the wrong receiver. Desugaring temporaries (`__typhon_*`) are never
  offered by hover, definition or completion. Cross-file definitions map back
  through the target file's own table.
- **The language server survives symlink loops and refuses an escaping
  `src`** (W4-08). `tyc lsp` lists sources with the CLI's symlink-safe walk
  (now shared from `tyc-venv`, which also fixes the venv import scan that hung
  `tyc check` on a `src/a -> .` loop when a dependency was declared) and loads
  `typhon.toml` with the CLI's validating loader (moved to `tyc-venv` and
  re-exported as `tyc::config`), so an absolute or `..` `[project] src` is
  refused instead of walked. `ln -s . src/a; ln -s . src/b` used to stall
  diagnostics for good. The source listing is cached instead of re-walked on
  every keystroke.
- **Language-server robustness** (W4-11). A malformed frame (truncated or
  non-UTF-8 JSON, non-JSON, a JSON array, a message without `"jsonrpc"`) gets
  a `-32700` / `-32600` reply and the server keeps reading; tower-lsp-server
  used to stop after the first one and exit 0. `tyc lsp` exits 1 on `exit`
  without `shutdown` (the spec's code) or when stdin closes first, 0 after
  `shutdown`. Reopening a closed document reuses its Salsa input (300 reopen
  cycles took RSS from 5 MB to 75 MB). An invalid `typhon.toml` is reported as
  a diagnostic on the file — on the offending key, or at a TOML syntax error —
  instead of silently falling back to defaults, and clears once fixed.
- **Language-server performance** (W4-10). Edits are checked once the
  keystrokes pause (100 ms debounce): a burst of 51 full-text changes used to
  be checked and published 51 times, the last 9.6 s after the burst. A newer
  edit supersedes a pending or running check — the check stops between its
  phases and never publishes a superseded result. An edit refreshes only the
  open documents that import the edited module, never the edited document a
  second time (W4-09 re-checked every open document on every keystroke).
  `semanticTokens/full` is linear (positions came from a scan from offset 0
  per token: 20k lines took 15.3 s), and its parse and token walk, like the
  Salsa queries behind hover, completion and go-to-definition, run on a
  blocking thread instead of the server's single async thread. The check
  releases the database lock around venv introspection.
- **`typhon_runtime` is a reserved module name** (W4-12, new
  `tyc::reserved_module_name`). The runtime package `tyc build` generates
  replaced a project's own `src/typhon_runtime` module or package: check and
  build were clean, then the program failed with `ImportError: cannot import
  name 'helper'`. `tyc build` now fails before writing the runtime when the
  program imports a name or submodule from `typhon_runtime` that the generated
  runtime does not provide (a program that could not start); otherwise `tyc
  build` and `tyc check` warn that the name is reserved. No program that runs
  today is rejected.
- **`tyc fmt` refuses to write through a symlink leaving the project**
  (W4-13, fmt half). `tyc fmt src/` with `src -> ../elsewhere` reformatted the
  link's target; files that resolve outside the project (the nearest directory
  above the argument with a `typhon.toml`, never one reached through a
  symlinked directory) are now skipped with a warning, as `tyc fmt .` already
  did.
- **`tyc init` no longer pins the optimiser knobs, and checks before
  writing** (W4-14). The scaffold wrote `auto-memoise = false`,
  `auto-gather = false` and `pgo-memoise = false`, and an explicit
  `[strictness]` entry beats `[optimise] level` and `-O`, so `tyc build -O`
  did nothing on every new project; the three lines are gone (they were the
  defaults) and a comment explains how the knobs follow `[optimise] level`.
  (Lands with W3-04's `-O` memoise safety.) `tyc init` over an existing
  `src/main.ty` used to write `typhon.toml` and `tests/` before failing; every
  refusal now comes first, a symlink at either path counts as present, and
  both files are written atomically.
- **Smaller CLI fixes** (W4-15).
  - `tyc check` on a path with nothing to check (an empty directory, a
    `.py`-only tree, a mistyped path) exits 1 instead of passing, so CI cannot
    go green without checking anything.
  - A piped `tyc repl` (a script fed on stdin) exits 1 when any snippet failed
    to compile or raised; it exited 0.
  - The `pyproject.toml` merge no longer writes a static `[project] version`
    when the file declares `dynamic = ["version"]` (`uv sync` rejected the
    pair).
  - `tyc add pkg@git+https://…` records a PEP 508 direct reference
    (`pkg @ git+https://…`) instead of `pkg==git+https://…`.
  - `tyc debug` writes its wrapper's string literals as Python escapes; Rust's
    `{:?}` produced `\u{200b}` for a zero-width space in a path, a Python
    `SyntaxError`.
  - `tyc trace` rewrites frames inside `ExceptionGroup` tracebacks (the
    `  |   File "…"` rows every failed `gather:` prints), keeping the gutter.
- **Warnings for parallel settings that cannot take effect** (W4-16).
  `[python] free-threaded = true` with a target lacking the `t` suffix, and
  `[strictness] auto-parallel-reductions = true` while `auto-parallel`
  resolves to off (after `[optimise] level` and `tyc build -O`), are now
  reported by `tyc check` and `tyc build`. Decision: warnings, not
  config-load errors — both combinations build and run today (one only
  switches on advice lints, the other is a no-op), and validation only
  rejects configs that cannot work. The free-threading preset on the docs
  site now uses `target = "3.14t"`.
- **Docs: `tyc migrate --force`** is now documented in `docs/cli.md` and on
  the docs site (it overwrites existing `.ty` files; without it the command
  refuses before writing anything).
- **`tyc migrate DIR` migrates `tests/` again.** The migrate overwrite-safety
  change above walked the tree with the build's source filter, which skips
  every `tests/` and hidden directory, so a project's test suite was silently
  left unmigrated while the command reported success. Migration now has its
  own filter that keeps every user-authored directory and skips only virtual
  environments (any directory with a `pyvenv.cfg`), VCS metadata, caches,
  `node_modules` and `build`.
- **`tyc migrate` keeps comments after a stripped constructor.** Removing a
  trivial `__init__` also removed every comment line between it and the next
  statement, whatever its indent — a column-zero `# keep this` after the
  class, or the comment above the next method. A comment dedented to the
  class body's level or shallower now ends the method; comments inside it
  still go with it.
- **`extend BUILTIN:` helpers reach consumers of a source-root facade and of
  `from .. import name`.** A `pub *` facade at the source root
  (`src/__init__.ty`) looked its siblings up as `.text` instead of `text`, so
  the generated `__init__.py` did not re-export their `extend str:` helpers.
  And `tyc build` resolved `from . import name` / `from .. import name` only
  as a submodule, never as a name read off the package: a consumer's
  `describe(s).slug()` stayed a method call, so check and build were clean
  and CPython raised `AttributeError`. A name that is not a submodule now
  resolves through the package, and the helper is imported from it.
- **`tyc::reserved_module_name` covers reads through a bare
  `import typhon_runtime`.** The W4-12 check looked only at `from
  typhon_runtime import …` and `import typhon_runtime.sub`, so a program that
  defined `typhon_runtime.ty`, called `typhon_runtime.helper()` after a bare
  `import typhon_runtime`, and used `Result` built cleanly, then raised
  `AttributeError` once the generated runtime replaced the module. Attribute
  reads through a bare import (or `… as alias`) are now checked against the
  generated runtime; a name the file rebinds elsewhere, an attribute it sets
  itself, and dunders are not counted, so no program that runs is rejected.
- **A refused `pyproject.toml` no longer leaves `tyc add` half-done.**
  `tyc add` / `tyc remove` refused a symlinked or unparseable
  `pyproject.toml` only after rewriting `typhon.toml`, so the command failed
  with the dependency already added (or removed). Both files are now rendered
  first and written together; a refusal changes neither, and a failed
  `pyproject.toml` write restores `typhon.toml`.

#### W5 — VM & harness

**The VM test suite is green on macOS again, and no longer hides tests.**
A debug-build VM frame needs ~97 KiB of native stack (release: ~7 KiB), so
`slot_recursion_fib` — 20 frames deep — overflowed libtest's 2 MiB thread
stack and aborted the whole `tyc-vm` test binary, leaving 84 tests
unreported. `run_capturing` and `run_project` now run the interpreter on a
scoped 256 MiB worker stack, matching `tyc/src/main.rs`.

**Host-derived test expectations, not one platform's literals.** The math
test pinned glibc libm values while the VM deliberately calls the *host*
libm (Apple libm differs by an ulp); the `random`, `filesystem` and `math`
transcripts likewise recorded one host's errno numbers, `OSError`
subclass, tempdir and locale-encoding spelling. All four now compute their
expectations from the hosting `python3.13` at test time. `tyc-vm` goes
from 148 reported tests (84 hidden) to **232 passing** on macOS. One
cosmetic residual: CPython spells the default text encoding `UTF-8` on
macOS and the `io` shim lowercases it — documented in `docs/vm.md`.

**The verification shell gates run on macOS.** Both `scripts/` gates used
four GNU-only constructs, and one failed silently: `find -printf` built
the differential's project list (with the error swallowed by
`2>/dev/null`), so on BSD find the list came out empty, every
project-internal `.ty` was mis-discovered as a standalone unit, and a run
covered 1,699 units instead of ~1,481 — a different corpus with no error.
`-exec dirname` (POSIX) replaces it, and both gates now refuse to run when
discovery finds nothing. `xargs -a`/`-d` became `tr '\n' '\0' | xargs -0`,
`grep -P` became `awk` field matching, and the absent GNU `timeout` is
provided by a small PATH executable (`scripts/portable.sh`). Verified on
macOS: the differential covers 1,481 units and PASSes with its five
baseline divergences, and the knob matrix is 12/12 (previously unrunnable).

**The perf gate compares like with like.** Its verdict was an absolute
median against one committed number recorded on a single host, so an
unchanged tree read as +140% on another machine. It now builds a control
from the latest release tag in the same run and interleaves candidate and
control timings, failing only on the ratio; the absolute baseline stays
for reporting and a `--no-control` fallback, and `--update` records the
host that produced it.

**Post-review fixes.** Cross-module free-function shapes now retain whether a
function is `async`, so both `from provider import make; make()` and
`import provider; provider.make()` type as coroutines until awaited instead of
masquerading as the declared result type. The docs site labels unreleased
beta.1 behaviour, generates working GitHub edit links, and builds without
unknown-code-language warnings. The symlink-escape regression test now asserts
stable diagnostic fragments rather than terminal-width-dependent wrapping.

- **VM `re` follows Python semantics** (W5-13). A program importing `re`
  runs on compiled CPython under normal `tyc run`; with `--no-fallback` the
  VM subset honours `re.ASCII` and refuses unsupported flags.
- **NaN identity in containers** (W5-14). `[nan] == [nan]`, `nan in [nan]`
  and NaN dict keys match CPython's identity-first comparison.
- **The frozen marker no longer collides with user data** (W5-15). Frozen
  dicts and sets carry the flag outside their contents; freezing a frozen
  dataclass instance returns the same object, and enum members, dates,
  times, timedeltas, timezones and paths pass through unchanged, as in the
  emitted runtime.
- **C3 method resolution and live class namespaces** (W5-07). The VM
  computes each class's `__mro__` by C3 and resolves attributes, `super()`
  and `__mro__` through it, instead of walking bases depth-first and
  copying every base's methods and class attributes into each subclass at
  creation. A diamond `D(B, C)` now resolves `D > B > C > A` (it printed
  `D>B>A`, and a cooperative `__init__` diamond skipped a base); an
  attribute set on a base after a subclass exists is visible through it; a
  subclass's own class attribute shadows an inherited method; an
  inconsistent base order raises CPython's MRO `TypeError`. Also fixed
  along the way: `classmethod(f)` / `staticmethod(f)` / `property(f)`
  called as functions bind correctly (`cls` was left unbound and a
  property read returned a method), `super()` finds class attributes,
  works inside classmethods and as a value (`super().name`),
  `__init_subclass__` and `__set_name__` run at class creation, data
  descriptors' `__set__` / `__delete__` and `@prop.deleter` are honoured,
  and `del Cls.attr` / `delattr(Cls, …)` work.
- **Sets iterate in CPython's order** (W5-08). VM sets were a Rust
  `HashSet` with a random seed — a different iteration order on every
  run — while `repr` sorted, so the VM even disagreed with itself
  (`s = {-1, 0, 1}; print(s, list(s))`). Sets are now a reproduction of
  CPython's table with CPython's hashes, so iteration, `repr`, `pop()` and
  every set operation match CPython (`{5, 3, 1, 100, 33, 2}` prints
  `{1, 33, 3, 100, 5, 2}`; strings match under `PYTHONHASHSEED=0`). Also:
  the set methods accept any iterable; `pop`, `intersection_update`,
  `difference_update` and `symmetric_difference_update` exist;
  `frozenset | set` is a `frozenset`; `isinstance(frozenset(), set)` is
  `False`; `frozenset(f) is f`.
- **Value-mixin enums behave as their value** (W5-10). `class Mode(str,
  Enum)` members compared unequal to their string (`Mode.FAST == "fast"`
  was `False`, `{"fast": 1}.get(Mode.FAST)` was `None`), `class L(int,
  Enum)` likewise, and `isinstance(IntEnum.X, int)` was `False`. Members
  of `IntEnum` / `StrEnum` / `IntFlag` and of data-type-mixin enums now
  equal, hash and order as their value (in containers and dict keys too,
  keeping member identity), are instances of the value's type, encode in
  `json` as the value, and `str()` / `format()` follow CPython 3.12+.
  `StrEnum`'s `auto()` gives the lower-cased name, and duplicate values
  become aliases.
- **Changing a dict or set while iterating it raises** (W5-11). Adding
  or removing keys inside `for k in d:` completed silently on the VM;
  CPython raises `RuntimeError: dictionary changed size during
  iteration` (and `Set changed size during iteration`). Dict and set
  iterators now walk the live container and raise the same errors. Dict
  views (`keys()` / `values()` / `items()`) became live views of the dict
  rather than snapshots (`k in d.keys()` is a lookup), and `reversed()`
  of a list / dict is live while refusing non-sequences as CPython does.
- **Oversized results raise instead of aborting `tyc run`** (W5-12).
  `"a" * 2**62`, `bytes(2**62)`, `zfill` / `ljust` / `rjust` / `center`,
  `to_bytes`, `os.urandom` and huge f-string / `format` widths aborted the
  process (exit 134) and `bytes(2**63)` panicked; they now raise CPython's
  `MemoryError` / `OverflowError`. Float precisions of 65,536 and more
  panicked in Rust's formatter and now format exactly ("precision too big"
  past `INT_MAX`); `round(x, n)` clamps `n` as CPython does. A
  self-referential `json.dumps` overflowed the native stack and now
  raises `ValueError: Circular reference detected` (`RecursionError`
  past 9,997 levels). A raised `sys.setrecursionlimit` no longer lets deep
  recursion overflow the native stack: the VM checks its remaining stack
  on every call and raises `RecursionError`. `repr` of nested lists past
  100 levels printed `[...]`; it now detects self-reference by identity,
  as CPython does, and raises `RecursionError` only past CPython's depth,
  where deep `==` / `<` likewise raise instead of answering `False` /
  `TypeError`.
- **`as!` on the VM follows the checked-cast target table** (W5-16).
  The VM's cast check disagreed with the compiled runtime in both
  directions: newtypes and `Literal` targets accepted anything, `type`
  aliases (`IntList`, `Pair[int]`) were rejected outright or accepted
  without looking, `Sequence[int]` / `Mapping[...]` skipped their
  elements, an `interface` with only data members accepted any value, and
  `Box[int]` / `Callable[...]` were accepted where the runtime refuses
  them. The VM now expands aliases from their definitions, checks a
  newtype's declared base, and matches `typhon_runtime/cast.py` case by
  case, including its refusals and its failure messages.
- **`freeze let` values match the runtime's** (W5-17). A frozen dict
  reported `type(D).__name__ == "dict"` and `isinstance(D, dict)` on the
  VM; the generated runtime makes it a `mappingproxy`, which is not a
  `dict`. Both now agree. (Frozen dataclass instances already passed
  through unchanged; a parity test now pins that against the runtime.)
- **Remaining silent VM divergences closed** (W5-18). The VM now matches
  CPython on: correctly rounded float `repr` ties; `OverflowError` for
  ints too large for a float (`float(10**400)`, `10**400 // 3.0`), for
  `2.0**10000` and for an over-large `int / int` (now correctly rounded:
  `10**400 / 10**399` is `10.0`, not `nan`); the 4,300-digit int/str
  limit with `sys.get/set_int_max_str_digits`; `f"{x!s:<8}"`;
  `f"{None:>6}"`, `format(1, ',_')`, `'%c' % 0x110000`, `'abc'.split('')`
  and `1 in "abc"` raising; huge slice bounds clipping and huge indices
  raising `IndexError`; `raise e from e`; `iter(g) is g`;
  `True.bit_length()`; set-like comparisons of keys / items views;
  `dict.fromkeys` / `str.maketrans` (dispatched on their first argument
  before — the lead's `corpus/valid/textwrap.ty` case); three-argument
  `type()`; class decorators (they were silently skipped, so
  `@total_ordering` and registry decorators had no effect);
  `Cls.__dict__`; abstract-class instantiation errors;
  `@dataclass(order=True)` and `repr=False`; 3.13 docstring dedenting;
  `in` through `__iter__` / `__getitem__`; `__await__`; `NotImplemented`;
  `Box[int]` / `list[int]` generic aliases (and `class Named(Box[int])`);
  runtime `int | str` unions in `isinstance`. The remaining known gaps
  (type-alias objects, `__del__`, metaclasses, lone surrogates) are listed
  in `docs/vm.md`.
- **Four VM performance cliffs are linear now** (W5-22). `del d[k]` /
  `d.pop(k)` shifted every later key (draining 80k keys took 19 s, now
  0.03 s): a dict deletes by leaving a hole, as CPython's does.
  `OrderedDict.popitem(last=False)` (47.8 s for 60k items, now 0.16 s),
  `deque.popleft` / `appendleft`, and `len(s)` / `s[i]` / `s[a:b]` on a
  long string no longer rescan their whole container per call; `len()`
  of a dict or set no longer counts its keys. An exhausted dict or set
  iterator now ignores later mutation (it raised `RuntimeError` where
  CPython raises `StopIteration`).
- **Keyword arguments bind like CPython's, and the pre-run scan covers
  builtins and keywords** (W5-21, partial). Builtin-type methods bind
  keywords to their 3.13 signatures — before, a keyword reached most
  methods as a stray positional tuple (`s.replace("a", "b", count=2)`
  raised, `b.hex(sep=":")` was silently ignored, `d.get(k, default=0)`
  returned `None` where CPython raises). `round(ndigits=)`, `int(base=)`,
  `math.prod(start=)`, `heapq.nlargest(key=)`, `json.loads(object_hook=)`
  and friends are accepted. `tyc run` routes a program to the compiled
  path when it uses a CPython builtin the VM lacks (`exec`, `memoryview`,
  `globals`, …), `.add_note()`, or a keyword the VM would reject or
  ignore.
- **One front end for every VM entry point** (W5-20). The entry program,
  imported sibling modules and the embedded stdlib shims all go through
  `tyc_syntax::preprocess::expand_and_preprocess_mapped` — the chain
  `tyc check` and `tyc build` run — instead of two hand-assembled copies
  that had drifted (they ran `expand_lazy_lets` before
  `expand_typed_let_unpack`, the reverse of the canonical order).
- **VM tracebacks report the `.ty` source** (W5-19). Frames carry the line
  the user wrote and its text — an 8-line file with one `?` no longer
  reports `line 10`, and an `as!` frame no longer shows
  `__typhon_checked_cast__(…)`. Uncaught chained exceptions print their
  cause / context sections, deep recursion collapses into "[Previous line
  repeated N more times]", and a user-raised `KeyError` keeps its quotes.
  The recursion limit now counts the module frame, so a program that
  catches `RecursionError` sees the depth CPython reports (one less than
  before).
- **Programs that schedule tasks run on CPython under `tyc run`** (W5-09).
  The VM runs a coroutine to completion when it is created, so
  `create_task` printed the task body before the caller continued,
  `asyncio.wait_for` ignored its timeout, `gather:` / `asyncio.gather`
  did not interleave, and `go` ran the spawned task before the spawning
  code went on — all silently, with exit 0. The pre-run scan now sends a
  program that uses `go`, `gather:` or an `asyncio` scheduling member
  (`create_task`, `ensure_future`, `gather`, `wait`, `wait_for`,
  `timeout`, `as_completed`, `TaskGroup`, `shield`, `to_thread`, the
  queues and locks, the event-loop accessors) to the compiled path, with
  a `note:` naming the member. Sequential `await` chains stay on the VM.
  A CPython-style ready queue in the VM remains open work.

#### W6 — CI, docs & hygiene

- Clippy passes on Rust 1.98 as well as the pinned 1.94 (`question_mark`,
  `unnecessary_sort_by`, `useless_conversion` at three sites).
- `.gitignore` covers `.DS_Store` and the root `/.venv/`.
- Docs-site "Edit page" links point at each file's real location (the
  `baseUrl` double-prefix is gone).
- Pages describing unreleased beta.1 behaviour carry a banner, and
  `status.mdx` names alpha.9 as the current release.
- New non-blocking macOS CI job; workflows hardened (least-privilege
  permissions, re-pinned actions, cold release builds).
- Dependabot ignores reverted bumps; `engines.vscode` bumped to `^1.138.0`.
- The README flagship exhaustiveness claim is scoped to direct matches.
- After W1-04/W1-05 the claim is full strength again: the README,
  `docs/language.md` and the docs-site match pages describe exhaustiveness
  over `Result` payloads, `T?`, `bool`, literal unions and nested sealed
  unions, with the binary's real `non_exhaustive_match` output.
- The docs site carries the W2-04 `as!` supported-target table (refused
  targets are a check-time error, not a silent accept) and the W2-05 frozen
  binding types (`freeze let` now has a reference section).
- The docs-site `tyc run` page documents the automatic CPython fallback,
  `--no-fallback`, and that a program importing `re` runs on compiled
  CPython (W5-13); it no longer says there is no fallback.
- The docs-site language reference matches the W1/W2 checker: `del` and
  `except … as` cannot end a `let`, `typing` names used as runtime values
  need their import, `go` needs a coroutine, `int ** int` with a negative
  literal exponent is `float`, and interface conformance (parameter names,
  optional parameters, writable fields) is described as the checker
  enforces it — the old "optional parameters match in either direction"
  sentence was wrong.
- Every code `tyc explain --list` prints now has a docs-site section: 44
  codes had only their `docs/diagnostics` page. They are on the existing
  catalog pages plus a new *Lints & Performance Advice* page, each with an
  example checked against the binary, and the catalog index lists every
  code. A `shipped_docs.rs` test fails when a code the compiler declares is
  missing from `tyc explain --list`, from `docs/diagnostics/`, or from the
  docs-site catalog and its index. `missing_initialiser` and
  `python_semantic_drift` are listed but never emitted; their pages say so.
- New `fmt-corpus` CI job (W7-03 request): a copy of `examples/`,
  `stress/` and `corpus/valid/` has its code de-formatted (`let x: T = 1` →
  `let x:T=1`, no space after `,` or `:`, `=` and `->` squeezed, trailing
  blanks; strings and comments untouched), `tyc fmt` runs over it, and every
  unit must emit exactly the Python AST the unmodified corpus emits. A file
  `tyc fmt` refuses only after de-formatting also fails the job. First run:
  1,224 built units identical, 264 non-building on both sides.
- `scripts/emitted-ast.py equiv A B` is the emitted-AST equivalence harness
  (step 0 of `docs/design/sugar-as-ast-nodes.md`): A and B are `tyc`
  binaries or git revisions; every corpus unit is built with both and the
  `ast.dump` of every emitted `.py` compared, listing the units that
  changed. Documented in `docs/differential-testing.md` and
  `CONTRIBUTING.md`.
- New compatibility policy for the beta line (`docs/compatibility.md`, and
  *Project → Compatibility Policy* on the docs site), linked from the
  README: the additive-on-correct-programs rule, the four categories every
  narrowing is filed under, the exceptions made since alpha.2, the surface
  frozen for beta (each form checked against the binary), how deprecations
  and breaking changes are made after beta, and what counts as a bug.
- Docs cite only diagnostic codes the binary emits (`tyc explain --list`
  minus `freeze`/`pub`, now language topics), locked in by a guard test.
- New nullable-operator docs page listing the accepted spellings with the
  real warning.
- The docs site registers the Typhon grammar (no more unknown-code-language
  build warnings); the gitignore block uses a known lexer.
- `go` lowering docs match the binary (`tasks.spawn`, no thread pool).
- Secret-lint comments describe the shared keyword table.
- `|>` precedence docs match the parser.
- Stale job counts fixed, `--no-sync` documented, review note, CONTRIBUTING.
- Reviews moved to `docs/reviews/` with repaired links.
- New `fmt-guard` CI job (no out-of-scope reformats); fuzz/sharding
  recommendations recorded.
- New `corpus/valid/` valid-programs corpus (~2.3k lines of migrated
  stdlib, hand-fixed once) with its own `valid-corpus` CI job (a `tyc check`
  false-positive sweep plus a scoped VM ↔ CPython differential); the seed
  triage baselines one VM bug (`dict.fromkeys`) and records one emitter bug
  (explicit `__init_subclass__()` calls).

#### W7 — preprocessor, fmt, lowering

- **`tyc fmt` no longer rewrites `?` into `| None`, and no longer panics on
  a nullable non-ASCII type (W7-01).** The `?` restore was keyed by byte
  column, and the spacing pass moved the column (`let z:int=r?` came back as
  `let z: int = r | None`, `print(x,r?)` as `print(x, r | None)`); when the
  moved column fell inside a multi-byte character (`b:Üü?`) the restore
  panicked. The formatter now carries a marker character through the edits
  instead of a column, and `postprocess_full` never indexes a line at an
  unchecked offset.
- **`tyc fmt` no longer rewrites the contents of string literals, and a
  backslash-continued string no longer breaks `check`/`build` (W7-02).** Two
  scanners lost track of strings across lines. The formatter's own
  triple-quote tracker cleared its state on `y""" + """p` without noticing
  the second literal open, so that literal got comma / `#` spacing and blank
  lines before a `def` inside it. The shared lexical mask reset a single-
  quoted string at end of line even when the line break was escaped
  (`"a,b\` + newline), so the continuation was read as code: fmt respaced it
  (`c,d  e#f"` → `c, d e# f"`), and a `?`, `as!` or `rescue` inside it was
  lowered as sugar (`tyc::parse` on valid code, or a spurious
  module-level-rescue error). The mask now carries a backslash-continued
  string onto the next line, and the formatter uses the mask instead of its
  own tracker. The same fix stops `tyc build` with `[emit] format = true`
  from trimming trailing spaces inside a string the emitter prints as a
  triple-quoted literal (`"\n a \n".splitlines()` printed `['', ' a']` on
  CPython and `['', ' a ']` on the VM).
- **`tyc fmt` checks its own output before writing (W7-03).** The formatter
  lowers its output exactly as it lowered the input, parses both, and
  refuses to write — leaving the file untouched and reporting a formatter
  bug — unless the two module ASTs are equal (positions, comments and the
  line-numbered `__typhon_*` temporaries aside; docstring whitespace is
  tolerated only when `ruff format` ran). The same guard covers the
  `[emit] format = true` pass over emitted Python in `tyc build`.
- **Inline `?` keeps Python's evaluation order (W7-04).** The lift that
  lowers an inline `?` moved its operand above the whole statement, ahead of
  everything Python evaluates before it — on both execution surfaces, so the
  differential gate could not see it. `return Ok(Node(start=self.pos,
  text=self.word()?))` recorded `start` *after* `word()` advanced it;
  `combine(first(), second()?)` ran `second` first and skipped `first`
  entirely when `second` returned `Err`; `[side("a"), counter("b")?,
  side("c")]` ran b, a, c; `d[k()?] = v()?` evaluated the index before the
  value. A new step hoists, in evaluation order, every expression the
  statement evaluates before a propagated operand into a `__typhon_ev_N__`
  temporary — earlier arguments and keyword arguments, earlier display
  elements, left operands, a computed call receiver (`self.peek().m(…)`),
  and an assignment's value ahead of a target that holds a `?`. Literals,
  names, lambdas and dotted-name receivers stay in place; a statement whose
  operand sits under `and`/`or`, a ternary, a lambda, a comprehension or an
  f-string is left as before. Two residual differences need a callee that
  rebinds the exact name or attribute being read: a plain-name or
  dotted-name receiver is read after the operand, and an augmented
  assignment (`self.pos += self.advance()?`) loads its target after it.
- **`gather` works as an ordinary name (W7-05).** A line starting with
  `gather:` was taken as the `gather:` block form wherever it appeared, so
  a class attribute `gather: bool = False` became `async with
  asyncio.TaskGroup()` inside the class body (`SyntaxError` on CPython,
  `NameError` on the VM), a module-level `gather: int = 3` reported a bogus
  `tyc::unknown_name`, and a wrapped parameter `gather: bool = False,` was a
  `tyc::parse` error. The header is now recognised only at the start of a
  statement, and the one-line form only inside an `async def` body — the one
  place either form can lower.
- **An `impl` method can use a name defined after its class (W7-06).**
  Merging `impl Greeter:` into `class Greeter` evaluated each method's
  decorators and parameter defaults where the class is, so `def greet(self,
  word: str = DEFAULT_GREETING)` with `let DEFAULT_GREETING` between the class
  and the block — or a decorator defined between a sealed-union alias and its
  `impl` — raised `NameError` on import, on both surfaces. Such a method is
  now defined at its `impl` block and attached there (`Greeter.greet =
  __typhon_extend_Greeter__greet`, the cross-module `extend` lowering);
  every other method keeps the merged class body exactly as before. A method
  moves only when the hoisted form raised `NameError` and an attribute
  assignment reproduces the class-body behaviour, so dunders, private
  (`__x`) names, `cached_property`/`abstractmethod`, and — until `tyc run`
  dispatches class-attribute functions like CPython — `@property`,
  `@classmethod`, methods a base may also define, and methods of a class
  subclassed before the block or overridden by a subclass keep the old
  placement. The attached method's
  bare `super()` is spelled out, which also fixes `super()` in a
  cross-module `extend` method.
- **A field defaulting to a named list, dict or set no longer fails at
  class creation (W7-07).** `let BASE: list[int] = [1]` then `class Box:
  items: list[int] = BASE` passed `tyc check` and raised `ValueError:
  mutable default … use default_factory` on import, on both surfaces. A
  plain or dotted name default whose value is evidently a `list` / `dict` /
  `set` — by the field's annotation, or by the module-level binding of the
  name — now lowers to `dataclasses.field(default_factory=lambda:
  list(BASE))` (or `dict` / `set`): each instance gets its own shallow
  copy, the same fresh-value-per-instance the literal defaults already get.
- **CRLF files: multi-line strings hold `\n`, as in Python (W7-08).** In a
  file with `\r\n` line endings, `"""a` / `b"""` evaluated to `'a\r\nb'` on
  both surfaces (CPython reads `'a\nb'`), and `tyc fmt`, which writes `\n`,
  changed what the program printed — since W7-03 it refused such files
  instead. The shared source normalisation (BOM, final newline) now also
  reads `\r\n` as `\n`; line numbers and columns are unchanged, so
  diagnostics and source maps point where they did.
- **A with-chain `else` block may declare names (W7-10).** With two or more
  bindings, `with x = f()?, y = g()?: … else err: let msg = …` was rejected
  with a false `tyc::no_block_shadow` (whose "first declared here" label
  then failed to render): the lowering put a copy of the `else` block under
  each binding's guard, one after another, so `msg` was declared once per
  binding. When the `else` block declares a name, the guards are now nested
  `if` / `else`, so the copies sit in mutually exclusive branches — the
  ordinary sibling-branch case — each with its own binding's error type,
  and an `else` block that does not return continues after the chain
  instead of crashing on `.value`. Other chains are lowered exactly as
  before. A single shared copy, as the review proposed, would need the
  checker to type `err` as the union of the bindings' error types and to
  see the gate after it as exhaustive; without that it rejected valid
  programs (`tyc::missing_return`, or a re-assignment error when two
  bindings' `Result` types differ).
- **Metaclasses and `plain class` subclasses emit as written (W7-11).**
  `class Meta(type):` (and any subclass of it, or of `ABCMeta` / `EnumMeta`
  / `EnumType`) no longer gets `@dataclass(slots=True)`, whose generated
  `__init__` replaced `type.__init__` and raised `TypeError` the first time
  a class used the metaclass. A `plain class` subclass no longer receives
  copies of its parent's annotated attributes (that copy exists to feed a
  dataclass constructor, which a `plain class` does not have), so
  `Cfg.debug = True` now reaches a subclass that never declared `debug`; a
  subclass that declares its own keeps it. Both were wrong on CPython; the
  VM still ignores `metaclass=` and snapshots a base's class attributes
  when a subclass is created, so it does not yet print the CPython result
  for either program.
- **`|>` works in every expression position, with one precedence (W7-09).**
  The pipe keeps the precedence it always had at statement level — it binds
  looser than every other expression operator, so its left operand is the
  whole expression to its left (`not 0 |> add(0)` is `add(not 0, 0)`,
  `1 < 2 |> f()` is `f(1 < 2)`) and its right operand must be a call or a
  callable name — and that rule now applies in every expression slot. A
  slot ends at a bracket, a top-level comma, a dict / slice / lambda `:`, a
  keyword-argument or default `=`, a comprehension's `for` / `in` / `if`,
  a statement's `return` / assignment prefix or `if` / `elif` / `while` /
  `for … in` / `assert` header, and an f-string field's `!` / `:` / `=`.
  Pipes in list, set and dict displays, comprehensions, subscripts, slices,
  f-string fields and those headers were a `tyc::parse` error; a pipe after
  a comma in parentheses swallowed the earlier arguments (`g(a, b |> f())`
  lowered to `g(f(a, b))`, now `g(a, f(b))`). To pipe into a comparison,
  parenthesise: `(x |> f()) > 0`.
- **Four low-severity preprocessor and `tyc fmt` gaps closed (W7-12).**
  - A module whose emitted Python opens more than 200 brackets at once
    (list, set and dict displays, comprehensions, calls, subscripts) is a
    `tyc::parse` error — "too many nested parentheses", CPython's own
    compile-time `SyntaxError` for that `.py`. `tyc check` and `tyc run`
    accepted it and `tyc build` emitted a file CPython refused. Grouping
    parentheses do not count: the emitter drops them, and such a program
    still compiles.
  - `go` and `comptime` used as variable names at the start of a
    continuation line inside brackets are names: `go + 1` was lowered to a
    task spawn spliced into the argument list (`tyc::go_outside_async`),
    and a column-0 `comptime * 3` was taken for a `comptime` declaration.
  - `tyc fmt` no longer writes the lowering back into the file: a one-line
    `enum Small: A; B` stays as written (it became
    `enum Small: A = enum.auto(); B = enum.auto()`), and a declaration-only
    `def area(self) -> float` keeps no `: ...`. A declaration-only `def`
    with a trailing comment now parses — the appended `: ...` landed inside
    the comment (`tyc::parse`).
  - A propagating `?` in a replacement field on a continuation line of a
    triple-quoted f-string lifts above the statement like one on a bracket
    continuation line; it was a `tyc::parse` error.
- **Inline `?`: the two W7-04 residuals are closed.** A name the operand
  can rebind — declared `global` / `nonlocal` anywhere in the file, or a
  walrus target of the statement — is read before the operand (`f(x, g()?)`
  where `g` does `global x; x = …` passed the new `x`). A dotted method
  receiver is evaluated before the arguments
  (`self.items.append(self.word()?)` appended to the list `word()` had just
  installed, not the one Python read); a receiver rooted at an eagerly
  imported module (`os.path.join(…)`) or a builtin `super()` stays in place.
  The method lookup moves with the receiver, as in Python, where the whole
  callable is evaluated before any argument: `p.handler(p.swap()?)` called
  the handler `swap()` had just installed, and a `@property` supplying the
  callable ran after the operand. A receiver — a plain name too — is
  hoisted into a temporary, which is what the checker reads (the call keeps
  its method-call shape, so signatures, overloads and keyword arguments are
  checked as written); after checking, both surfaces read `recv.method`
  into that temporary (extension-method calls on builtins excepted — their
  lookup is static). An augmented assignment whose
  value carries a propagated operand and whose target that operand could
  change — an attribute, a subscript, or a rebindable name — loads the
  target first: `self.pos += self.advance()?` lowers to
  `__typhon_ev_0__ = self.pos`, `__typhon_ev_0__ += …`,
  `self.pos = __typhon_ev_0__` (container and non-trivial index hoisted
  once; `+=` on the temporary keeps the in-place semantics). Both surfaces
  share the lowering; the new test checks each against the same program run
  as plain Python. `super()` and the empty builtin constructor calls
  (`list()`, `dict()`, …) stay in place only while the name is provably the
  builtin — bound nowhere in the file and not reachable through an
  `import *`; a user `def list()` / `def super()` is hoisted like any other
  call (it ran after the operand, and not at all when the operand failed).
- **`impl` methods that must stay in the class body: W7-06 residuals.** A
  method on a class whose only unseen bases are builtin exceptions
  (`class AppError(Exception)`) is now attached at its `impl` block too when
  the base does not define that name (`Exception` has a fixed member list),
  so `impl AppError: def describe(self, p: str = PREFIX)` with `PREFIX`
  bound after the class imports instead of raising `NameError`. A method
  that still has to stay merged — a special method, a private `__name`
  user, a `@property` / `@classmethod` / `@cached_property` /
  `@abstractmethod`, a method a base may define, a class subclassed before
  the block — and reads a name bound only after the class is a new
  check-time error, `tyc::impl_forward_reference`, naming the reason,
  instead of a `NameError` on import (the program already crashed on both
  surfaces). It stays silent when the name might be bound before the class
  after all: a star import above it, a `global NAME` in any function, or
  `globals()` / `exec` / `setattr` / `sys.modules` / `builtins` use. The
  placement planner moved from `tyc-desugar` to `tyc_syntax::impl_site`, so
  the desugarer and the resolver make the same decision.
- **Secondary diagnostic labels survive a `?` expansion.** Mapping a
  diagnostic from the expanded source back to the `.ty` file moved only its
  primary span; a second label (`first declared here`, `declared here`)
  kept its expanded-text offset, and the report printed
  "Failed to read contents for label … OutOfBounds" instead of the snippet
  — for example a `let m` re-declared below a line that uses `?`. Every
  label is now remapped, and `tyc::immutable_assign` /
  `tyc::pattern_shadows_outer` (two labels, no primary span) point at the
  original file instead of the expanded text.

#### PR #493 review follow-ups

Fixes for the Copilot and Codex review comments on the integration PR. Each
claim was reproduced before it was fixed; two VM claims (frozenset results of
set operators, frozenset dict keys) did not reproduce.

- **Checker false positives on valid code.** A call through a union of
  functions (`h = a if flag else b; h(x=1)`) no longer fails with
  `tyc::arg_count`. Keyword and `*` / `**` calls check only for too many
  positional arguments, plus the keyword values. A loop body that always
  exits (`break` / `return` / `continue` / `raise`) no longer feeds its dead
  tail into the loop head, so `while flag: break; x = None` does not make `x`
  nullable after the loop. `asyncio.create_task(coro=work())` is accepted.
- **Checker soundness.** `asyncio.TaskGroup(...)` arguments are checked and
  rejected with `tyc::arg_count`, since CPython raises `TypeError`, and the
  keyword values of `create_task` / `gather` are checked. A lambda inside a
  `try` is a deferred scope for the frozen-mutation handler scan. An
  exponent's sign is tracked through unary `-` / `+`, `**` and bool literals,
  so `2 ** -(2 ** 3)` is a `float`.
- **`?` evaluation order.** A `list()` / `dict()` / `set()` / `tuple()` /
  `frozenset()` / `super()` call stays in place only when the module never
  rebinds the name; otherwise it is hoisted like any call. A method's lookup
  (a property, a callable field) now happens before a later `?` operand, as in
  Python.
- **VM parity.**
  - `datetime` and `pathlib` shim instances refuse attribute writes and
    deletes with CPython's messages.
  - `frozenset | d.keys()` returns a set.
  - `s |= t` and the other in-place set operators update `s` in place, so
    aliases see the change.
  - `as!` resolves a rebound target name (`list = tuple`) before choosing its
    check.
  - A user class named `object` is no longer mistaken for the builtin.
- **Gates.**
  - `scripts/emitted-ast.py` and `tyc_syntax::ast_equiv` canonicalise
    generated names only in identifiers, never inside strings.
  - A partial-scope `vm-differential.sh --update` keeps the nobuild entries it
    did not cover.
  - The `perf-gate` CI job fetches tags, so it builds its same-run control.
- **Build-pipeline speed.** With its control restored, the perf gate measured
  `tyc build` of `examples/47-mini-app` at +44% against alpha.9 (26 ms vs
  18 ms). Three fixes bring it to +5.6% (19 ms vs 18 ms):
  - The `go`, `?` and with-chain passes skip their whole-source lexical
    scans when the file has no `go` line, no `?` or no `with`.
  - The `pub *` scan in `tyc build` no longer runs the whole sugar pipeline
    on files that contain neither `pub` nor `*`.
  - The shape pre-pass and the check share one expand-and-preprocess per
    file, where each used to run it.
  Output is unchanged; the corpus check is identical before and after.

### Third wave — the 2026-09-30 release-readiness review

**Seven ways a check-clean program could crash, closed.** Each of these
passed `tyc check` and raised on both execution surfaces; all are
conservative narrowings that fire only on code that already failed at
runtime. The nullable-operand check was gated on the receiver being a bare
name, so `find(k).upper()`, `find(k).n`, `find(k)[0]`, `R().get().upper()`
and `f"{find(k).upper()}"` on a `-> str?` all passed — every receiver shape
now reports, and a receiver that is *always* `None` (`None.attr`, a
`-> None` call's result) says so instead of rendering "`None | None`".
A `nonlocal` write from a nested `def`, a write through an alias, and a call
that takes the narrowed object as an argument now invalidate a narrowing they
could have made stale. Member access on a union whose members do not all
declare it (`u.n` on `type U = A | B`, `v.upper()` on `int | str`) and a
subscript on a union with a non-subscriptable member report; so do ordering
comparisons CPython refuses (`str < int`, a class with no `__lt__` family),
`in` on a non-container, a call through a `Callable[[…], R]` value with the
wrong arity (its parameters are all required), `await` on a provably sync
same-module call or a literal, a subclass redeclaring an inherited field with
an incompatible type, a positional-only parameter passed by keyword (its own
help text under `tyc::unknown_kwarg`), `for` over an instance with no
`__iter__`, a write to an undeclared attribute on a slots class (previously
read as a *declaration*, hiding every later read too), and `go` inside a sync
`def` reached transitively from module level.

**Fourteen false positives removed.** `return` in a `try`/`else`, `for`/`else`
or `while`/`else` counts as exiting (`tyc::missing_return` no longer fires).
`if b is not None and b.val is not None: b.val + 1` narrows both — the second
operand is now typed with the first in force, which was the warn-level false
positive behind the `fp25`/`t18` stress probes and a blocker for making the
field form an error. `case int() as n` binds `n: int`, not the whole subject
union (so a guard `n > 100` and a recursive `type IntTree = int |
list["IntTree"]` walk check). Variance is inferred through `impl[T] Name[T]:`
blocks and `frozen` fields (`tuple[T, ...]` covariant), so a frozen
`Producer[Dog]` flows into `Producer[Animal]`; a bare `@covariant` /
`@contravariant` still overrides and is now stripped from the emitted Python
for top-level classes too. A generic class annotated bare (`let b: Box =
Box(value=1)`) accepts any instantiation. `ClassVar` fields are no longer
mistaken for instance attributes, a `lazy let` lowering is not a "method in
class body", and the constants-namespace lint skips `class!` and subclasses
inheriting a required field. `{err}` on the continuation line of a
triple-quoted f-string in a with-chain `else err:` body was `unknown_name`
(the f-prefix did not travel across physical lines in the lexical mask).
`from .shapes import Kind` inside a package resolved against the wrong
module, so a relative import's sealed unions and newtypes never reached the
consumer; a `pub *` facade also dropped `newtype`, `frozen`, `enum`, alias
and variance tables, so a re-exported newtype behaved as a plain class and a
write to a re-exported frozen class's field passed. `rescue` outside a
`Result`-returning function now names `rescue` in its diagnostic, and a
typed tuple unpack accepts a single `*rest` capture. A `*args` / `**kwargs`
call through a `Callable` value is no longer arity-counted.

**`[strictness] nullable-use` defaults to `"error"`.** The attribute-rooted
`tyc::nullable_use` form landed at warn in alpha.7 as its introduction
severity; with the `and`-chain narrowing fixed it becomes the error Rule 3
promises. `"warn"` relaxes it during a migration.

**`extend BUILTIN` on an attribute, call, subscript or chained receiver is
lowered.** A call of an `extend str:` method on anything but a bare
annotated name — `self.title.slug()` on a class field, `make().slug()` on a
function's return value, `post.url().slug()` on an `impl` method,
`xs[0].slug()` on a `list[str]`, `t.slug().shout()` on another extension
call, `(a + " " + b).slug()`, a `for` / comprehension variable, an imported
class's field or an imported function's return — passed `tyc check` but was
never rewritten to the lifted free function, so both `tyc build` + CPython
and `tyc run` raised `AttributeError: 'str' object has no attribute 'slug'`
(the one miscompile class the review left open). The rewriter now types
receivers from declarations: every top-level `def`'s declared return (an
`async def`'s only once awaited), every class's fields, `@property` getters,
instance / static / async methods, PEP 695 type parameters and bases —
inherited members resolve and `Box[str].value` substitutes — plus the same
facts for imported names, assembled by `tyc build` from the project-wide
shape registry and by the VM from the sibling `.ty` files it scans. An
unannotated `let x = EXPR` refines to its initialiser's evident type, a
refinement made inside a branch or loop body is dropped where the checker
would widen it, and a `T?` receiver reads as `T`. A relative `from .provider
import …` inside a package now finds the provider's extensions too. Every
corpus unit emits byte-identical Python before and after; a receiver whose
type the pass cannot see (a `match` capture, an unannotated lambda
parameter, a `with … as` target, a stdlib call) is still left alone. Under
`tyc run` the same lowering now reaches an extension declared in a package
submodule (`from catalogue.text import describe`, or a relative `from .text
import …`) and an extension call inside an imported module itself — the VM
skipped dotted modules and never merged an imported module's own
cross-module extensions, so both raised `AttributeError` where the compiled
path ran. A new corpus app, `examples/apps/16-shape-catalogue`, pins the
multi-file shapes this review found gaps in: relative imports inside a
package, a `pub *` facade re-exporting a `newtype`, `frozen` classes and an
`enum`, cross-module sealed-union exhaustiveness, and `extend str` on call
receivers on both surfaces.

**`tyc run` closes the review's VM ↔ CPython divergences.** A plain dotted
import now binds each submodule on its package the way CPython's import
machinery does — `import shapes.ops` followed by `shapes.ops.area(...)`
raised `AttributeError: module 'shapes' has no attribute 'ops'` under the
VM while `import shapes.ops as ops` worked — with `os.path`-style native
submodules handed back as the very object the package exposes, and a
directory without `__init__.ty` importing as a PEP 420 namespace package.
`map(f, xs, ys, …)` zips its iterables and stops at the shortest instead of
calling `f` with one argument. `await` on a non-awaitable (`await 1`,
`await sync_call()`) is CPython's `TypeError: object int can't be used in
'await' expression` rather than the value; the VM's coroutine-function
stand-ins (`asyncio.sleep`, `Queue.get`, …) now hand back completed tasks so
every previously-working `await` still works. `go f()` reached from sync
code outside `asyncio.run` — and `asyncio.create_task` — raise
`RuntimeError: no running event loop` without running the coroutine,
exactly as `typhon_runtime.tasks.spawn` does under CPython; inside the loop
nothing changes, and a nested `asyncio.run` raises CPython's `RuntimeError`
too.

**Modelled modules fill their gaps, value-for-value against CPython 3.13.**
`math` is complete (`isclose` with `rel_tol` / `abs_tol`, `gamma` / `lgamma`
as a port of CPython's own Lanczos code, `erf` / `erfc` / the hyperbolics /
`cbrt` / `exp2` through the host libm, `sumprod` with CPython's
extended-precision accumulator, `fma`, `frexp`, `ldexp`, `modf`,
`nextafter(steps=)`, `ulp`); `re` gains `A I L M S U X`, `NOFLAG`,
`RegexFlag`, real `Pattern` / `Match` classes and `error` / `PatternError`,
and `IGNORECASE` / `MULTILINE` / `DOTALL` / `VERBOSE` are honoured instead
of silently ignored; `heapq` gains `heappushpop`, `heapreplace` and
`merge(key=, reverse=)`; `functools` gains `update_wrapper`,
`WRAPPER_ASSIGNMENTS` / `WRAPPER_UPDATES`, `partialmethod` and
`singledispatchmethod` (the descriptor protocol they rest on — an object's
`__get__` read through a class attribute — is new too); `contextlib` gains
`AbstractContextManager`, `AbstractAsyncContextManager`, `ContextDecorator`,
`AsyncContextDecorator`, `chdir`, `aclosing` and `AsyncExitStack`;
`operator` gains the in-place operators, `index`, `inv` and `call`;
`collections` gains `UserDict`, `UserList` and `UserString`; `hashlib`
gains SHA-3, `pbkdf2_hmac` and `file_digest`. Function objects now compare
and `is` by identity and carry `__doc__`; a class body's own names are
visible to its later statements. Known residuals: `re` flags are plain
ints (`print(re.I)` shows `2`), `re.error` messages are the Rust engine's,
and `pbkdf2_hmac` with an unknown digest raises `ValueError`.

**The pre-run scan now checks attributes, not just modules.** `tyc run`
asks the VM what each modelled module exports (the live module's own
`dir()` — no hand-written table) and sends a program that reads a
`module.attr` the VM lacks down the compiled path with a `note:` naming it
(`re.purge`), the way an unmodelled import already did. It only ever judges
a bare name bound by one `import`, never a `from` import, an attribute the
program sets itself, or a name rebound anywhere in the file;
`--no-fallback` still refuses.

**Review follow-ups on PR #488.** `from . import text` now carries the
submodule's extensions and type facts into the importing module under
`tyc run` (the scan resolved the package facade instead). A `go` inside a
*nested* `def` no longer makes the enclosing sync function a spawner (both
the direct and the transitive scan walked root-level nested definitions).
`Pattern.finditer(s, pos)` reports offsets in the original string. The
starred typed unpack lowers through a real starred assignment, so too few
elements raise Python's `ValueError` instead of binding both ends to the
same element. `UserDict.pop` rejects a second default; `ExitStack.push` /
`push_async_exit` accept a context manager. The pre-run attribute scan
exempts a program-defined attribute only for reads after the store, and
checks `from module import member` against the modelled exports. Go-to-
definition follows a relative import to the sibling package module. The
embedded skill copies under `tyc/crates/tyc/skill/` carry the same text as
the installed ones. `stress/round-2026-09-01/vm/p8.ty` is declared
nondeterministic (its `as_completed` start order is set-ordered) rather
than pinned as a divergence, and the `from pydantic import ValidationError`
stress unit leaves the divergence baseline because that scan now routes it
to the compiled path.

**Supply chain and tooling.** `salsa` 0.26.2 → 0.28.5 clears
RUSTSEC-2026-0308 (the only `cargo deny` failure). The perf gate's absolute
floor is 10 ms rather than 5: with a ~22 ms baseline the 20 % band was inside
a shared runner's process-start jitter and the gate tripped on a tree with
no compiler change. `OAUTH_TOKEN` / `OAUTH_SECRET` (and squashed forms) join
the `tyc::contains_secret_literal` keyword table, ordered ahead of
`AUTH_TOKEN`. The consolidated Sentinel batch grows the table to 165
entries (`PERSONAL_ACCESS_TOKEN`, `GITHUB_TOKEN`, `REFRESH_TOKEN`,
`SESSION_TOKEN`, `WEBHOOK_SECRET`, `APP_KEY` and the `*_PASSWORD` / `*_PASS` /
`*_PWD` / `*_KEY` / `*_TOKEN` / `*_SECRET` permutations), still longest-first
and duplicate-free; the docs page and both skill copies list the full table. Regression tests cover every item above; the docs, the skill
and the docs-site are updated to match.

**`tyc run` is a real drop-in for `tyc build` + CPython.** It scans a
program's imports *before* executing anything; an import the VM does not
model (`sqlite3`, `subprocess`, `numpy`, …) prints a `note:` naming it and
takes the compiled path, so a program never dies with `ModuleNotFoundError`
on code the compiled path runs fine, and never half-executes before
switching. `--no-fallback` refuses instead. Two bugs this surfaced are also
fixed: `tyc run --compile <file>` was broken outright (the single-file
scaffold and `--temp` produced two temp directories, and the build refused
to write outside the root it was handed), and `--python` defaulted to
whatever `python3` came first on `PATH` — 3.11 on many systems — so the
emitted PEP 695 syntax failed with a `SyntaxError`. It now resolves to the
project's `.venv`, then `python3.<minor>` for `[python] target`, then
`python3`. Build *progress* moved from stdout to stderr, as every
compiler's does.

**The VM's stdlib and object model.** `class X(NamedTuple)` is a real tuple
and `class X(TypedDict)` constructs a plain `dict` (both built an opaque
instance before, so `p[0]` and `u["k"]` raised). New shims for `string`,
`operator`, `bisect`, `base64`, `csv` and `__future__`, each checked
value-for-value against CPython 3.13; `contextlib` gains `suppress` /
`nullcontext` / `closing` / `redirect_stdout` / `redirect_stderr` /
`ExitStack`; `functools` gains `cmp_to_key` / `total_ordering` /
`singledispatch` and `partial` binds keyword arguments; `sys` gains
`modules` and `exc_info`; `typing` gains the narrowing / variadic /
`Supports*` names. `issubclass` was missing entirely. Added
`str.isascii` / `isidentifier` / `isprintable`, the `numbers` tower on
`int` / `float`, the classmethod `int.from_bytes`, and the unbound method
form of every builtin type (`str.upper(s)`, `dict.get(d, k)`). A function
object has its own `__dict__` and a class object is hashable by identity,
so decorator-published API and type-keyed registries work. `print`
resolves `sys.stdout` on every call, so `redirect_stdout` works. Every
module gets its own `__name__` / `__doc__` / `__file__` — an imported
sibling used to inherit the entry's `"__main__"`, so its main-guard block
ran under `tyc run` but not after `tyc build`. The filesystem surface
(`os`, `os.path`, `pathlib`, `io`, `shutil`, `tempfile`, `glob`,
`hashlib`, `random`) was rebuilt as Python shims over native primitives.
A second VM pass added `bytearray` (mutable, CPython `repr`, unhashable,
`fromhex`) and `x in b"…"` containment, which the VM rejected outright;
`float.hex()` and `as_integer_ratio()`; the `str.format` `!r` / `!s` /
`!a` conversions and `{0.attr}` / `{name[key]}` accessors; CPython's
`str.center` padding bias; `Cls.__doc__` / `Cls.__mro__` /
`fn.__type_params__`; `asyncio.to_thread` / `Lock` / `Semaphore` /
`Event`; and the rest of the builtin exception hierarchy. A third pass
took the async protocols — `async for` over a hand-written `__aiter__` /
`__anext__` iterator, and `@asynccontextmanager` actually driving its
generator rather than being the identity — which also made generator
bodies run lazily whether or not they are `async`, so a context
manager's teardown runs *after* the `with` body instead of at the call.
Alongside: set comparison as subset / superset, PEP 584 `d1 | d2`, and
value-mixin enum members behaving as their value under arithmetic,
`int()` and flag membership. A fourth closed the deferred-binding and
last-mile-builtin gaps: a module-level `lazy let` now defers to first
*use* (running its initialiser at the binding raised `NameError` when the
helper was defined lower in the file), `%(key)s` printf conversions read
a mapping, `sys.modules` always carries `__main__`, and `eval` of a
single expression exists. A fifth took decorators and exception chaining:
`functools.wraps` copies the wrapped function's `__name__` / `__qualname__`
/ `__doc__` / `__module__` and sets `__wrapped__`, a decorated *method* is
registered under the name it was declared with rather than the wrapper's
(so `@log def greet` stayed callable as `greet`), `x.__class__` reads as
the type object it is instead of a bound method, and PEP 3134 chaining is
real — `raise X from Y` records `__cause__` and `__suppress_context__`,
an exception leaving an `except` handler or raised by a `finally` records
the one it interrupted as `__context__`, and an unchained exception
answers `None` / `False` as CPython's does. A sixth went after the object
model and the messages: the builtin-value dunder table is per-type now, as
CPython's is (`hasattr(5, "__len__")` and `hasattr("s", "__int__")` were
both `True`), which is also what makes a `@runtime_checkable` Protocol
match structurally under `isinstance`; a parameter before `/` no longer
binds by keyword (with `**kwargs` the keyword lands there, without one the
call is rejected as CPython rejects it); `sys.modules["__main__"]` is the
running module's own namespace, so the `__all__` that `pub` synthesises
reads back; a frozen dict's `str()` is the mapping it wraps while its
`repr()` names the `mappingproxy`; a replacement field nested in a format
spec (`{n:>{w}}`) resolves; and a batch of conversions and messages came
into line — `float.fromhex`, `str.format_map`, signed `int.to_bytes` /
`int.from_bytes`, `issubclass(bool, int)`, `OSError` with a non-integer
errno, `defaultdict` equality with a plain dict, `isinstance` through a
builtin exception base (`json.JSONDecodeError` is a `ValueError`), and
CPython's exact wording for the `ZeroDivisionError` family, `round(nan)` /
`round(inf)`, `float("abc")`, `chr` / `ord`, `min` / `max` on an empty
iterable, and `list.pop`. A seventh closed the remaining crashes: a
value-mixin enum member now *is* its value everywhere (printf, `abs`,
indexing, `len`, `str.join`, and the mixin's own methods), an enum class is
sized and contains its members, `slice` and `Ellipsis` are first-class
values so a multi-axis subscript (`p[1:2, 3]`, `p[..., 0]`) reaches
`__getitem__`, a `range` matches a sequence pattern, `type(5)` and the
`int` constructor are one dict key (which is what makes
`functools.singledispatch` dispatch), `re.findall` returns groups rather
than whole matches, `round()` / `int()` / `float()` honour the conversion
dunders (so a `lazy let` proxy works), and the VM's lazy proxy gained the
seventeen dunders the emitted runtime already had. `tyc run`'s
unmodelled-import scan also ran the wrong preprocessing chain, so a file
using `as!`, `?`, `|>` or `gather:` failed to parse there and was skipped
— silently disabling the fall-back-to-CPython guarantee for exactly the
programs most likely to need it. An eighth wave took the last of the
cross-surface splits: a flat source root's `from .sibling import x` now
emits absolute, because `build/` is not a package and `python
build/main.py` (and `tyc run --compile`) died on the relative form while
the VM resolved it fine — a multi-file layout `tyc check` accepts could
not be run at all after building. Alongside it, a plain `enum.Flag`
combines into the composite pseudo-members CPython synthesises and
`auto()` in a flag enum numbers by bit, `model_validate` builds nested
models from nested mappings (and `model_validate_json` exists). A ninth
took the numeric surface: the shortest float repr breaks an exact tie
toward the even last digit as CPython's does (`1e15 + 0.3` printed
`…0.3` under `tyc run` and `…0.2` after `tyc build`) and picks
fixed-point notation from the true exponent rather than `log10`, which
rounds up at `9999999999999998.0`; `int()` / `float()` accept Unicode
decimal digits and digit-group underscores (and reject the misplaced
ones CPython rejects) and take a bytes-like; `bool` orders against
`float`; `pow(a, -e, m)` computes the modular inverse; and a complex
formats its components with the spec (`f"{1+2j:.1f}"` → `1.0+2.0j`).
A tenth took the `pathlib`
surface: a bound method reprs as CPython's does (the class it is *defined*
on, and the receiver through its own `__repr__`, so `Path("/t").iterdir`
reads `<bound method Path.iterdir of PosixPath('/t')>`), the shim gained
the `Path` / `PosixPath` split that name comes from, and an `OSError` from
an `os` call reports the filesystem path rather than `PosixPath('…')` —
while `shutil.rmtree` re-points its error at the argument it was given, as
CPython's does. **The
differential baseline falls from 167 entries to 13.**

**Shims that were quietly lax about the filesystem.** A read-through of the
VM's stdlib shims turned up a run of fidelity gaps with real consequences.
`tempfile.mkstemp` and `NamedTemporaryFile` created their file through an
exclusive-create that left the mode to the umask — 0644 under the usual
022, where CPython guarantees 0600 — and `os.mkdir(path, mode)` discarded
its mode outright, so `mkdtemp` and `TemporaryDirectory` were readable by
every local user too. Both apply the mode in the creating syscall now,
rather than for a window afterwards. A file opened `a` or `a+` seeked to
the end only once, so a `seek(0)` followed by a write overwrote the start
instead of appending; an append-mode write always lands at end-of-file now,
whatever the cursor says. `shutil.copytree(..., symlinks=True)` tested
`os.path.isdir` first, which resolves a link, so a symlink to a directory
was copied *through* and a cycle recursed forever, and `copystat` copied
permission bits only — leaving `copy2` with a fresh mtime — because
`os.utime` ignored the times it was given. `base64.b64decode(...,
validate=True)` never passed the flag on, so strict mode was the permissive
one. And an `argparse` positional with `nargs` of `*`, `?`, `+` or
`REMAINDER` swallowed everything in front of it, where CPython matches all
the positionals in one pass and hands back whatever the later ones still
need: `files` with `nargs="*"` ahead of a required `dest` failed on every
one-argument command line.

**Format specs that quietly rounded the wrong way.** An eleventh wave took
the PEP 3101 mini-language. A float with a precision but no presentation
type is not quite `g`: it reaches for an exponent one decade sooner, so
`f"{100.0:.3}"` is `1e+02` where `.3g` is `100` — the VM printed `100.0`.
The alternate form `#` was ignored on floats altogether, where CPython
always leaves a decimal point and stops `g` stripping trailing zeros
(`f"{3.0:#g}"` is `3.00000`, `f"{3:#.0e}"` is `3.e+00`); it is honoured now
for `e`, `f`, `g`, `%` and the printf-style `%#g` alike, and the non-finite
values print lower-case through the printf path as they already did
through the spec path. An `_` on a binary, octal or hex integer groups in
fours, not at all (`f"{1234567:_x}"` → `12_d687`). A nested replacement
field inside a spec restarted auto-numbering, so `"{:{}}".format(3, 5)`
took `3` as its own width; the counter is shared with the outer template
now. And `!a` in an f-string was a synonym for `!r`, leaving non-ASCII
unescaped — `f"{'ü'!a}"` is `'\xfc'`. **The differential baseline falls to
12.**

**Unicode properties Rust's std does not have.** A twelfth wave took the
string surface. `isdigit()`, `isdecimal()` and `isnumeric()` are three
different questions in Python — `"²"` is a digit but not a decimal, `"½"` is
numeric but neither — and the VM answered all three from Rust's
`char::is_numeric`. `isprintable()` was a hand-rolled approximation that let
the format and unassigned characters through, and `repr()` escapes exactly
what it rejects, so a zero-width space or a soft hyphen printed *invisibly*
where CPython writes `'\u200b'`. Python's whitespace is wider than the
White_Space property (it counts `\x1c`-`\x1f`), so `split()`, `strip()` and
`isspace()` disagreed on the separators. And there is no titlecase mapping in
std at all: `"ǆemal".title()` gave `Ǆemal` for `ǅemal`, `"ß".title()` gave
`SS` for `Ss`, while `swapcase()` took only the first character of a mapping
that expands — `"ß"` became `S` and `"İ"` lost its combining dot. The five
tables are generated from the hosting CPython by
`scripts/gen-unicode-props.py`, alongside the case-folding ones. A whitespace
`split()` with a `maxsplit` also trimmed the remainder CPython hands back
verbatim (`" a b ".split(None, 1)` is `["a", "b "]`).

**A bytes surface with a quarter of its methods missing.** `bytes` had 17 of
CPython's 40 methods, and the rest raised `AttributeError` rather than
falling back to anything: the `is*` predicates, `title`, `capitalize`,
`swapcase`, `partition`, `rpartition`, `ljust`, `rjust`, `center`, `zfill`,
`removeprefix`, `removesuffix`, `rfind`, `rindex`, `expandtabs` and
`splitlines` are all there now, ASCII-only as CPython's are, and `hex()`
takes its separator and group size. Alongside them the printf-style operator
grew `%u` and `%a`, learned that a precision on an integer conversion is a
minimum digit count (`"%.3d" % 5` is `005`), and gained the `cp1252` codec.

**Comparisons that raised where CPython answers False.** Every ordering
comparison went through a total order, so a NaN — which is unordered but
perfectly comparable — became a `TypeError`: `max(1, float("nan"))`,
`min(...)` and `sorted([3, float("nan"), 1])` all raised where CPython
returns `1`, `1` and the list. Two numbers can only come back unordered
because one is a NaN, so that case answers `False` now, and `min`/`max` ask
the operator the way CPython does rather than demanding a total order. Two
more `bool`-is-an-`int` gaps went with them: `divmod(True, 2)` returned the
float pair `(0.0, 1.0)`, and `round(True)` raised. **The differential
baseline falls to 9.**

**Two kinds of reflection the VM answered wrongly.** A class object reprs
with the module its body ran in — CPython writes `<class '__main__.User'>`
where the VM wrote `<class 'User'>`, so any program printing a class or a
`type(x)` disagreed. The module was already recorded (it is what
`object.__repr__` uses); the class repr consults it now, and a stdlib shim's
classes stay bare rather than claiming the caller's module. `BaseModel`,
`enum.auto` and `NewType` — three prelude names the VM models as
placeholders — print with the module and the *kind* CPython gives them
(`<class 'pydantic.main.BaseModel'>`, `<class 'enum.auto'>`,
`<class 'typing.NewType'>`).

PEP 695 type parameters were erased at definition time, so
`__type_params__` was the empty tuple for *every* function and class,
generic or not, and a PEP 696 default was unreachable. Each parameter is a
real object now — `TypeVar`, `ParamSpec` or `TypeVarTuple`, carrying its
`__name__`, `__bound__`, `__constraints__`, `__default__` and
`has_default()`, and reprs bare as an inferred-variance parameter does. A
non-generic function or class still reports `()`. **The differential
baseline falls to 7, and every entry left is an inherent design
limitation** — the sequential coroutine scheduler (3), the VM's
non-validating pydantic stand-in (3), and one line whose value depends on
which sort algorithm sees an all-false comparator.

**Docs that had fallen behind the VM.** `model_dump` did not recurse, so a
nested model came back as a model object where pydantic gives a nested dict;
it does now. The VM reference and the published site still listed
nested-model `model_validate` and `@contextmanager` bodies inside `with` as
unsupported, both of which have worked since earlier in this cycle — the
real remaining pydantic gap is *validation*, which the VM does not do at
all, and that is what they say now.

**A shim audit, twenty findings deep.** The last review sweep turned up a
long tail across the stdlib shims and the CLI, and closing it took the
`bytes`-and-`str` work of the previous waves down into the corners.
*Filesystem and permissions:* `os.umask` returned `0o022` without setting
anything, so a program hardening its mask before writing credentials got the
ambient one anyway; `shutil.copyfile(..., follow_symlinks=False)` copied
*through* a symlink instead of recreating it, which can drag files out of a
backup tree; and `shutil.which("./x")` reported a non-executable file as
runnable. *Streams:* a seek past end-of-file left no NUL gap, so writing at
offset 5 of a three-byte file gave `abcX` rather than `abc\0\0X`, and
`truncate` past the end grew neither a file nor its text wrapper (an
in-memory `BytesIO` correctly does not). *Parsers:* `csv` opened a quoted
field on a quote *anywhere*, merging `ab"c,d` into one column, and
`QUOTE_NONE` wrote a field containing the delimiter unescaped instead of
escaping it or refusing; `base64`'s permissive decode discarded only CR and
LF where CPython discards everything outside the alphabet, and its padding
errors named the wrong one of CPython's two messages; `argparse` ignored
`exit_on_error=False` for unrecognised arguments. *Collections:*
`ChainMap` inherited six mutators that reach for a `_data` it does not have,
so `pop` raised `AttributeError`; `bytearray.extend`, `insert` and slice
assignment skipped the 0-255 check `append` applies (and slice assignment
never reached the shim at all, because the interpreter dispatched a slice
key before consulting `__setitem__`). *Elsewhere:* `contextlib.ExitStack`
stopped unwinding at the first callback that raised, leaving outer files
open; `pathlib.glob` discarded both `case_sensitive` and `recurse_symlinks`;
and `hashlib` documented `sha224`, `sha384`, `blake2b` and `blake2s` without
implementing them — all four are implemented now rather than struck from the
docs. `base64.Error` is no longer exported, because CPython's `base64` has
no such name.

On the CLI side, `tyc build --check --out <new-dir>` created the directory it
promised not to touch; a `"BaseModel"` *string literal* pulled pydantic into
a project's dependencies, because the scan predated the shared lexical mask;
`--python python3` was indistinguishable from the default, so an explicitly
requested interpreter lost to the project venv; the venv probe hard-coded
the POSIX layout, so no Windows build could ever find one; and an adjacent
*package* was treated as local without being scanned, so a package importing
something the VM does not model took the VM anyway and died there instead of
compiling.

Three more in the same sweep: `hashlib` and `random.seed` rejected a
`bytearray` — the buffer protocol makes it bytes-like, and `random`'s own
error message already listed it — and `itertools.permutations` /
`combinations` / `combinations_with_replacement` accepted a negative `r`,
silently yielding plausible nonsense where CPython raises.

**`from pkg import submodule` never worked in the VM.** The most common way
to reach into a package raised `AttributeError: module 'pkg' has no attribute
'store'` under `tyc run` on a program `tyc build` compiles and runs — the VM
looked the name up on the package object and stopped there, where CPython
imports `pkg.store` when the attribute is absent. It imports it now, and
stamps it onto the package so a later `pkg.store` resolves without
re-importing. A name the package genuinely does not have raises `ImportError`
with CPython's message rather than `AttributeError`, which is the type an
`except ImportError` around an optional dependency is written to catch.

A last pass over the same shims: an append-mode stream seeked *past* the end
filled the gap with NULs before honouring the append, so `a+` plus
`seek(10)` plus `write("X")` grew the file instead of appending to it — the
`O_APPEND` reset now comes first, and the sparse-write padding applies only
where the cursor really is the write position. `PurePath.match` and
`full_match` discarded `case_sensitive` even after `glob` learned it.
`timezone.fromutc` relabelled a datetime belonging to another timezone
instead of refusing it. And `os.path` dropped `bytes` paths entirely
(`os.path.join(b"/tmp", b"x")` raised `TypeError`) — the pure path functions
round-trip them through latin-1 now, which is a byte-for-byte bijection over
the ASCII separators they inspect, and `join` refuses a str/bytes mixture as
CPython does.

**One accepted form added: `"Node"?`.** The nullable suffix is a type-level
operator, and a quoted forward reference is a type expression, but the
rewriter's tail test only recognised an identifier, `]` or `_` — so
`parent: "Node"?`, the way a self-referential model spells its optional
back-pointer, was a raw parse error naming an "unexpected token ?". It is
accepted now. This is purely additive: `"Node?"` (the `?` inside the quotes)
and `"Node" | None` already worked and are unchanged, and a `?` inside any
string literal is still just text. Two stress units in the corpus were
written against the form and had been sitting in the non-building baseline
because of it.

And four more shim corners: `b32decode` stripped padding without checking
it, so `b32decode(b"A")` returned `b""` and an unpadded `b"MY"` returned
`b"f"` where CPython raises — base32 is written in eight-character quanta
with five legal padding shapes, and anything else is malformed.
`itertools.groupby` compared keys by *identity* when the caller advanced the
outer iterator without draining a subgroup, so a key function returning a
fresh object per item (`key=lambda x: [x]`) split one group into several.
`itertools.product` accepted a negative `repeat`, yielding a single empty
tuple. And `Path.touch(mode=0o600)` discarded its mode, creating the file
`0644` under the usual umask — the mode now applies to a file the call
creates, leaving an existing one's permissions alone, as CPython does.

**The differential harness told a half-truth about its own coverage.** 134
units "agree" only because both sides fail with empty stdout, and the summary
called that "usually an uninstalled third-party import". Only 92 are. The
other 42 type-check, build, and then crash *the same way* under the VM and
under CPython — so the VM is a faithful drop-in there and the gate is right
not to flag them, but the accepted program is still wrong, and reading them
as a missing package hid that. The two populations are counted and explained
apart now (`vacuous` / `vacuous-runtime`). Auditing the second: 29 pass `tyc
check` with no diagnostic at all, three of those are harness artefacts (no
argv, no stdin, a traceback fixture), and every one of the remaining 26
reproduces a limitation the beta-readiness review already lists. Nothing
unknown was hiding there — but nothing was watching either.

**A diagnostic could be rendered against the wrong buffer.** Found by
sweeping `tyc check` over the corpus and asking, of every diagnostic, only
that its anchor line exist and not be blank. One unit failed
(`stress/…/07-sdk-client`), and behind it was a renderer bug rather than a
mapping one.

`tyc check` groups diagnostics by file and — for speed, since sanitising
the source listing is O(file) — sanitised the **first** diagnostic's source
and lent that buffer to every other diagnostic in the group. Diagnostics in
one file do not all carry the same buffer: most are remapped onto the
original `.ty` text, but any that isn't still carries the preprocessed one.
Lending that to a remapped diagnostic renders its original-coordinate span
against preprocessed text. Here it put a `tyc::type_mismatch` two lines
off, inside a comment, under a line reading `dict[str, object] | None`
where the source says `?` — the user is pointed at a line that shows
something else, and the lowering leaks into the listing. The cache is keyed
by the buffer a diagnostic actually carries now, which keeps the one
sanitise per file in the common case where they do all share one.

With that fixed, every diagnostic across the corpus anchors on a real,
non-blank line of the file it names.

**Three formatter bugs, found by auditing what `tyc fmt` does to the whole
corpus.** Nobody had run the formatter over `examples/` and `stress/` and
asked the three questions that matter — does it converge, does it accept
what the checker accepts, and does it preserve meaning. It did not.

*It wrote source it could not read back.* `freeze let BANNER = """…"""`
lowers to `let BANNER = __typhon_freeze__("""…` with the closing `)`
appended to the line that ends the string, and the restoration paired
that `)` by bracket depth alone — which a triple-quoted right-hand side
never opens. So the opener kept its `__typhon_freeze__(`, and the file
`tyc fmt` left behind no longer parsed. The pairing walk now tracks the
string literal alongside the brackets, and seeds the close line's scan
with the state it is entered in so a `)` *inside* the string is never
mistaken for the wrapper's.

*It rejected programs `tyc check` accepts.* The formatter validated a
throw-away copy built by running the sugar passes over the
already-preprocessed buffer — the reverse of the order every other
surface uses. `preprocess` rewrites nullable `T?` to `T | None`, so a
postfix `?` was eaten before `expand_with_chains` could see it and
`with x = a?,` arrived as `with x = a | None,`, which is not a chain.
Any multi-line `with`-chain using `?` was unformattable. The copy is
built from the original source through the shared `expand_sugar` chain
now, which also re-syncs it: the hand-rolled composition had fallen two
passes behind.

*One bad file stopped the walk.* `tyc fmt src/` bailed out at the first
file it could not parse, having already written every file before it —
a half-formatted tree, no record of what was skipped, and a
`--check` run in CI that surfaced one error per invocation. It reports
each failure and carries on now, exiting non-zero at the end with a
count, as every other formatter in the ecosystem does.

With those fixed the audit is clean: all 1,684 formattable corpus files
reach a fixed point in a single pass; the 8 the formatter rejects are
exactly the 8 `tyc check` rejects; and formatting changes no emitted
Python anywhere — 1,199 standalone units and all 19 buildable projects
build byte-identically before and after, with nine files differing only
in a `__typhon_guard_N` temporary whose number is derived from a line
that moved.

**A wrapped `def` signature could not carry a nullable parameter.** Found by
running `tyc migrate` over the hosting CPython's whole `lib/python3.13`
tree and asking whether the result parses. It didn't, 78 files out of
1,114 — and the largest cluster was not a migrator bug at all:

```typhon
def scroll(
    top: int, bottom: int, left: int? = None, right: int? = None
) -> None:
```

`tyc check` rejected that. The `?` classifier ran on the *physical* line,
and a continuation line's whole-line annotation span stops at the first
`=` — so every later `?` read as the propagation operator and the
signature lowered to a guard whose `return` sits mid-parameter-list. Three
narrowings fix it, all of them additive (they can only turn a `?` the
compiler called a value into a type, never the reverse). A `?` in a
comma-separated element of a **parenthesised** list is a parameter
annotation, scoped to that element rather than the line — parentheses only,
so `{"k": self.cache?}` in a dict display keeps propagating. A continuation
line now also reads the **head of its logical line**, which is where the
`type` / `def` keyword that settles the question lives (`type Provider =
Callable[` opens a type expression that runs for several lines). And at
**module level** a `?` inside a subscript is always nullable sugar, because
a propagation lowers to a `return` and there is no function there to return
from — `Provider = Callable[[str, int?], int]`, Python's legacy type-alias
form, used to *build* and then fail at import with a `return` outside a
function.

**`?` inside a wrapped call now works.** The same audit turned up the
converse of the signature bug: a propagation operator on the *continuation*
line of a multi-line call or list.

```typhon
let t: int = sum([
    parse(a)?,  # first
    parse(b)?,
])
```

That could not compile. The lift a `?` performs puts a guard statement
above the expression, and on a continuation line there is nowhere to put
one — an open bracket sits across the line's left edge — so the pass
spliced an `if` into the middle of an argument list and the user got
"Expected `else`, found `:`", naming neither the line nor the construct.
The lift now buffers a logical statement's physical lines and emits every
guard it raises above the statement's *first* line, at that line's
indentation. It is the same hoist the single-line path has always done, in
the same left-to-right order, so argument evaluation order is unchanged;
comments on the continuation lines survive, because the physical lines are
re-emitted rather than joined. A trailing `?` on a continuation line
(`sum([\n    parse(a)?\n])`) goes to the same lift, since the end-of-line
pass rewrites whole statements and that line does not end one.

**A traceback that says `.ty` now shows `.ty`.** The source maps were
audited the way the formatter was — every buildable unit built, every
`.py.map` checked against its source (mapped lines in range, the table
covering every emitted line, and each emitted `def` / `class` header
landing on a `.ty` row that names it). 1,203 of 1,208 pass; the five that
don't are synthesised constructors, which have no `.ty` line of their own
and honestly map to the last field. So the tables are right. What was
wrong was what surrounded them.

*The rows under a frame were still emitted Python.* Both the runtime
remapper and `tyc trace` rewrote the `File "…", line N` header and left
CPython's source row beneath it untouched — so a frame read

```
  File "src/main.ty", line 10, in total
    __typhon_qi_1__ = parse(b)
```

where line 10 of that file is `parse(b)?,`. Opening the line named in the
traceback showed something else, and a generated name leaked into the one
place the source maps exist to keep clean. Both now substitute the real
`.ty` row and drop the column anchors, whose columns no longer mean
anything; where the `.ty` file cannot be read (a build shipped without its
sources) the original row is kept rather than dropped.

*The knob did nothing for a script without a `__main__` guard.* The
installer was only ever injected into an existing `if __name__ ==
"__main__":` block, and most single-file programs just call `main()` at the
bottom. `[emit] traceback-remap = true` was silently inert for them. A
guard is synthesised now, placed after the module docstring and imports and
ahead of the first executable statement — inside a guard still, so
importing the module as a library never installs a hook.

*And a hoisted `?` guard maps to its own line.* The guards the new
wrapped-call lift raises are recorded against the physical line their `?`
came from rather than the head of the statement, so the frame points at
`parse(b)?` and not at the `sum([` three lines above it.

**Four more in `tyc migrate` itself, three of them corruption.** The
rewrite loop counted brackets but tracked no strings, so docstring prose
was read as code: a bullet whose item was `like:` on its own line came back
as `let like:` (CPython's `importlib.metadata` has one), and an unbalanced
bracket inside a docstring knocked the continuation flag out of step for
the rest of the file. The `impl`-relocation seeded its bracket depth from
an item's *first* line, so when the item began at a decorator the depth
stayed zero through `def discover(` and the `) -> T:` closing the signature
was read as the end of the item — the method's own body left orphaned in
the class body. The same scan treated a docstring line at column zero (a
backslash continuation puts one there) as the end of the item, splitting
the literal in two. Migrate now shares the crate's single lexical scanner
for all three, and its two private ones are gone. Separately,
`@dataclass(frozen=True)` on a class *with a base* emitted `class X(Base)
frozen:`, which is not the form the preprocessor accepts — the modifier
binds to the name, ahead of the bases. And when a rewrite deleted the only
statement of a block (a `Protocol` import that `interface` made dead), the
header was left with no suite; a repair pass puts `pass` under it.

1,110 of the 1,114 stdlib and site-packages files now migrate to source
that parses, up from 1,036. The four that don't are deeply
metaprogrammed (`typing_extensions`, `pkg_resources`, `yaml.resolver`).

**A prelude name that only the VM could resolve.** `BaseModel` and
`NewType` resolve without an import — the `model` and `newtype` lowerings
introduce them — so naming either directly passes `tyc check`. Their
imports were injected only when a lowering actually fired, so
`print(BaseModel)`, or a hand-written `class C(BaseModel)` in a module
with no `model` declaration, type-checked, built, and then raised
`NameError` under CPython while `tyc run` (which has both in scope) ran
it. The desugar injects the import for a bare reference now, and a source
naming `BaseModel` adds the pydantic dependency the same way a `model`
declaration does — otherwise the artefact would swap the `NameError` for a
`ModuleNotFoundError`.

**A staged script is reported as the script.** `tyc run --compile <file>`
(and the automatic fallback, which now fires whenever a program imports
something the VM does not model) stages the source into a temp project, so
every diagnostic named `/tmp/tyc-script-…/src/main.ty` and every traceback
named `/tmp/tyc-script-…/build/main.py`. Diagnostics now carry the path
the user gave, and the scaffold enables `traceback-remap`, so an uncaught
exception points at the user's own `.ty` file and lines.

**Checking a module is linear in its definitions again.** Every branch,
`try` and loop clones the whole `TypeEnv`, and each clone deep-copied every
binding in every scope, so a module was quadratic in its top-level
definitions. Scope maps are copy-on-write now and the narrowing merges skip
a scope neither side wrote. 4 000 one-`if` functions: 35.1 s → 0.49 s;
10 000: ~40 s → 1.8 s. The perf-gate baseline moves 27 ms → 22 ms.

**Two new gates**, both riding on the differential harness's existing build
pass. Every emitted `.py` is byte-compiled with `compileall` — running
`build/main.py` only exercises the modules it imports, so an emitter bug in
a module no code path reaches used to sail through; a failure here is an
*emitter* verdict and is never baselined. And units that do not survive
`tyc build` are pinned in `scripts/nobuild-baseline.txt`, failing in both
directions so a unit that stops building is caught as a regression and one
that starts building is caught as a diagnostic that stopped firing.

**`tyc::invalid_pattern` (new, error).** Found by that compile gate on its
first run: a `match` pattern the Python *grammar* accepts but the CPython
*compiler* rejects — two `*rest` captures in one sequence pattern, or the
same capture name bound twice — made `tyc build` report success and write a
`.py` that raises `SyntaxError` on import.

**Constructor argument order (`tyc-types`).** The *concrete*
constructor-argument check read `field_order` verbatim while the arity
check used the required-first order a synthesised `class!` constructor
actually has, so a `class! Grand(Child)` whose parent contributes a
defaulted field matched positional arguments against the wrong field.

**Mutable class-body defaults (`tyc-desugar`).** A default that names only
outer-scope symbols (`ys: list[int] = [f()]`) becomes a `default_factory`
lambda like every other unhashable default; `@dataclass` rejected it at
import time. Only a literal naming a *class-body* symbol stays put, since a
class-body lambda cannot see class scope.

**Tooling.** `tyc migrate` panicked on any non-ASCII character in a
triple-quoted string (the string scan advanced by bytes) and left a class
body holding only comments once its methods moved to `impl`, which is not a
suite — its own output failed to parse. Writing to a closed pipe
(`tyc explain --list | head -3`) exited 101 with a panic; `SIGPIPE` is
restored to its default disposition. `tyc explain --list` advertised
`tyc::freeze` / `tyc::pub`, which no diagnostic reports — they are listed
as language topics now. `tyc init 'a"b'` wrote an unparseable manifest; an
explicit name is validated against PEP 508 and an inferred one sanitised.
`tyc add` / `tyc remove` re-serialised the parsed config, expanding every
defaulted key and dropping every comment — they edit the dependency table
in place now, and add-then-remove round-trips to the original bytes.
`TYC_NO_INTROSPECT=1` made `unintrospectable-dependency = "error"` fail for
the introspection the user had just turned off; it downgrades to a warning
with a `note:` saying why. The language server no longer honours a
`[strictness]` severity the CLI rejects. The VS Code extension's
`typhon.server.path` / `arguments` are `machine-overridable`, so a cloned
workspace cannot choose the binary. The bundled `httpx` stub types
`Response.url` as `httpx.URL` (it was `str`), returns `str?` from
`Headers.get`, drops the removed-in-0.28 `proxies=` / `app=`, and models
the exception hierarchy so `except httpx.HTTPStatusError` checks.

### The alpha.9 release-readiness review remediation

A release-readiness review of alpha.9 (seven parallel audits + the five CI
gates run locally, all green) found and this change fixes a cluster of
**production-path miscompilations**, VM↔CPython parity gaps, a supply-chain /
path-safety hole, and doc drift. Every fix ships with a regression test.
Additive on correct programs: the emitter/preprocessor fixes only correct
output that was already wrong, and the type-checker change is a conservative
widening consistent with the alpha.2 attribute-narrowing rule.

A second remediation wave then closed the pre-existing backlog the review
had reported rather than fixed. The full example+stress corpus re-checks
clean (a false-positive net for the type-checker work) and the differential
gate is down to 124 (two burned down, none new):

- **Flow-narrowing soundness (`tyc-types`).** Narrowings no longer leak across
  a function boundary (`check_function` snapshots/restores enclosing-scope
  narrowings) — closing both a sibling-function unsound accept and a
  nested-`def`/`nonlocal` false positive. `finally` is checked against the
  intersection of the post-try join and the pre-try state; a call in a `match`
  subject / `case` guard / `elif` invalidates a global narrowing; a
  comprehension filter no longer leaks its narrowing; `del` invalidates both
  narrowing and definite-assignment; and the H5 guard degrades to permissive
  for an aliased-import base (`class Response(BaseResponse)` no longer
  false-rejects).
- **VM ↔ CPython parity.** Augmented assignment evaluates a subscript/attribute
  target's receiver and index once (was twice); `str.splitlines` honours the
  full Unicode boundary set and `keepends`; `str.casefold` folds `ß`/final
  sigma; `"s" * n` with an oversized count raises `OverflowError`;
  `startswith`/`endswith` accept a tuple of affixes (which let a permanent
  differential-baseline artefact, `123_unused_import`, be rewritten to compare
  equal and burned down). A seeded-`random` test pins the alpha.8 byte-for-byte
  contract.
- **Robustness / hardening.** `tyc fmt`'s atomic write uses `O_EXCL` so a
  pre-planted symlink can't redirect it; comptime string concatenation /
  replacement is charged against a 16 MiB budget (was OOM-able); both
  venv-introspection stdout drainers cap the read at 32 MiB; the generated
  `traceback.py` guards `install()`; the `TYC_NO_INTROSPECT` / `PYTHONPATH`
  env-var tests hold the repo's `lock_env()` mutex; and
  `vm-differential.sh --update` preflights its required runtime packages.
- **Docs.** The `rescue` exception-boundary sugar is documented on the
  docs-site Result reference page (it was absent from every docs-site
  error-handling page despite shipping in v1.0.0-alpha).

Deferred by design: VM `hash()` / set-repr ordering vs CPython (needs siphash +
`PYTHONHASHSEED` and an open-addressed table — arguably a documented carve-out),
the differential harness diffing stderr (needs a baseline re-record), `raise …
from` chaining on the VM (`Value::Exception` field surgery), and the remaining
additive docs-site pages / CLI-entrypoint smoke tests.

### Fixed — miscompilations (emitter / preprocessor / desugar)

- **`?` inside a PEP 701 nested same-quote f-string was rewritten**, corrupting
  the string. `print(f"{d["a?b"]}")` emitted `f"{d['a | Noneb']}"`. The
  `rewrite_optionals` preprocessor pass now classifies bytes through the shared
  PEP 701-aware `lexmask` scanner (`scan_line_kinds`) instead of a private
  string scanner that closed the f-string at the inner quote, so it only
  rewrites a `?` in structural code.
- **`await` was emitted with no precedence guard on its operand.**
  `await (f() if c else g())` emitted `await f() if c else g()`, which Python
  regroups as `(await f()) if c else g()` — a different program that parses
  cleanly (so the post-emit gate never caught it). The operand is now
  parenthesised unless it is a `primary`.
- **Comprehension `iter` / `if` operands were emitted without a precedence
  guard.** `[x for x in xs if (a if p else b)]` emitted a double-`if`
  `SyntaxError`; the iterable form dropped an `else`. Both slots are now guarded.
- **A raw `CR` in a triple-quoted string literal was deleted by CPython's
  universal-newline source decode.** `"\r\n"` (triple because it also holds
  `\n`) round-tripped to a one-character constant under `tyc build` while the VM
  kept both bytes. The `\r` is now escaped in the triple-quoted path.
- **`|>` inside a string / docstring was rewritten** by the pipe pass, which
  ignored the string state its own scanner tracked; it now skips in-string
  matches.
- **A `ClassVar[...]` field with a mutable default was rewritten to
  `dataclasses.field(default_factory=...)`**, which made `@dataclass` strip the
  class attribute, so a shared `registry: ClassVar[dict[str, int]] = {}` ceased
  to exist. `ClassVar` fields are now left untouched by the mutable-default
  rewrite (matching the existing `class!` path).

### Fixed — VM ↔ CPython parity (`tyc run`)

- **Float `//` and `%` and `divmod(float, float)`** now use CPython's
  fmod-based `float_divmod`; `floor(a / b)` rounds the intermediate quotient
  (`7.0 // 0.1` gave `70.0`, not `69.0`). A zero float remainder now carries the
  divisor's sign (`-3.0 % 3.0 == 0.0`, `7.0 % -7.0 == -0.0`).
- **`hex()` / `bin()` / `oct()` of a negative or `>i64` integer** printed the
  i64 two's-complement bit pattern (`hex(-42)` → `0xff…d6`) or overflowed; they
  now render CPython's `-0x2a` form through the arbitrary-precision `VmInt`.
- **`0 ** -1` / `0.0 ** -2.0`** now raise `ZeroDivisionError` instead of
  returning `inf`.
- **`HashKey::Float`** compared floats by bit pattern, so `0.0` and `-0.0` were
  distinct dict/set keys (and `Eq` was non-transitive against the integral-int
  arms). Zeros now collapse; NaN keeps its own identity.
- **`input()` at EOF** now raises `EOFError` instead of silently returning `""`
  (which turned a `while (line := input()) != "":` loop into a no-op). Clears a
  differential-baseline entry.
- **`str.startswith` / `str.endswith` now enforce CPython's argument typing.**
  A non-`str` first argument, or a non-`str` element reached in a prefix tuple,
  raises `TypeError` with CPython's exact message instead of being coerced via
  `str()` (which silently returned a wrong `bool`). Validation is lazy and in
  iteration order — `"a".startswith(("a", 1))` is `True`, but
  `"a".startswith((1, "a"))` raises — matching CPython byte-for-byte.
- **`str.casefold()` is now full Unicode case folding**, byte-exact with
  CPython across all 1,112,064 scalar values. The previous
  uppercase-then-lowercase approximation regressed characters whose uppercase
  mapping loses distinctions (dotless `ı` folded through `I` to `i`; Cherokee
  folded the wrong direction). The Unicode Character Database's C+F mappings are
  now embedded directly (`casefold_data.rs`, regenerated by
  `scripts/gen-casefold.py`) with no new dependency.
- **Over-long sequence repetition raises instead of panicking.** When the count
  fits an index-sized integer but `len * count` does not (`"aa" * (2 ** 62)`),
  the VM previously aborted with a Rust `capacity overflow` panic (exit 101); it
  now raises the same catchable exception CPython does before allocating —
  `OverflowError` ("repeated string/bytes … too long") for `str`/`bytes`,
  `MemoryError` for `list`/`tuple`.
- **`str.splitlines(keepends=…)` in keyword form** was ignored: the bound-method
  kwargs sentinel wasn't decoded, so `keepends=False` behaved like `keepends=True`
  (`"a\nb".splitlines(keepends=False)` returned `['a\n', 'b']`). It now decodes
  the sentinel like `str.split`, matching CPython.

### Fixed — type checker

- **An awaited method-call statement (`await self.reset()`) now invalidates the
  receiver's attribute narrowing**, matching the sync-call behaviour from
  alpha.2 (the fix had only matched the bare `Call`, not `Await(Call)`).
- **A `finally` block's assignments and narrowings now flow to the code after
  the `try`.** The flow-narrowing rework checked `finally` against the
  conservative all-paths state (correct — a mid-body raise reaches it too) but
  then restored the pre-`finally` state, discarding the block's own effects: a
  `finally: x = None` left a stale non-`None` narrowing downstream (an unsound
  accept), and a `finally` assignment that re-established a value was forgotten
  (a false positive). The block's deltas are now overlaid onto the post-`try`
  state, so downstream code sees them while the conservative view still governs
  diagnostics inside `finally`.

### Security / robustness

- **`[project] src` / `[project] out` are now validated**: only a plain
  in-tree relative path is accepted. An absolute path, a `..` component, or —
  on Windows — a drive-relative prefix (`C:out`) or driveless root (`\out`),
  both of which `is_absolute()` misses yet `Path::join` still treats as
  replacing the base, is rejected. A cloned untrusted project could otherwise
  set `out = "/…/site-packages"` (or `"../.."`, or `"C:out"`) and have
  `tyc build` write attacker-controlled `.py` outside the project directory.
- **`tyc fmt` now spawns the `$PATH`-resolved absolute `ruff`** instead of the
  bare name, closing a Windows current-directory search-order hole where a
  `ruff.exe` shipped in an untrusted checkout would run.
- **`auto-tag.yml`** now guards on
  `workflow_run.head_repository.full_name == github.repository` (a fork PR from
  a branch named `main` could otherwise reach the privileged tag/publish job)
  and passes the tag value through the environment rather than interpolating it
  into the `run:` shell. `ci.yml` and `vscode-extension.yml` gain a
  least-privilege `permissions: contents: read` block.

### Docs

- `SECRET_NAME_KEYWORDS` gains a `secret_keyword_table_is_longest_first` test
  (plus a duplicate check) so the longest-first ordering invariant — hand-
  maintained and mis-ordered twice before (alpha.4, alpha.9) — is now a
  compile-gate, and the `tyc build` scan's `secret_suffix` delegates to a single
  shared `tyc_analyse::secret_keyword_match` rather than a hand-synced copy of
  the boundary logic.
- `tyc::return_in_except_star` (shipped alpha.7) added to the bundled skill's
  `DIAGNOSTICS.md`; the diagnostic-count reference corrected 87 → 88.
- `unused-import`'s default is documented as `"warn"` (not `"error"`) in the
  skill, `docs/configuration.md`, and the docs-site config pages, matching the
  compiler default since v0.8.0.
- Example-corpus counts corrected (32 exercises / 259 `.ty` files); the skill's
  `[strictness]` reference gains the real `nullable-use` and `suggest-gather`
  keys; `docs/diagnostics/README.md`'s `freeze_not_freezable` link points at its
  own page; `CLAUDE.md` / `CONTRIBUTING.md` describe all five CI jobs.

### 2026-09-01 beta-readiness review — 35 verified defects fixed

A second, broader review (`docs/beta-readiness-review-2026-09-01.md`: the five
gates run locally, both corpora type-checked and executed both ways, six
parallel adversarial reviewers each required to reproduce every finding
against the release binary) found about 120 defects and this change fixes 35
of them, each with a regression test. The reproductions are committed as
`stress/round-2026-09-01/`. Nine long-standing differential-baseline entries
(three curated examples among them) stop diverging and are burned down; the
new probe round pins its still-open divergences in the same baseline, so the
list is now an honest picture of the VM's remaining gaps. Every fix below is
additive on correct programs except the one marked **narrowing**.

#### Fixed — miscompilations (`tyc build` exit 0, wrong program)

- **A one-line `guard … else: …` desynchronised every line-indexed side
  table.** The main preprocessor loop expanded it to three lines *after* the
  `class … frozen` / `unsafe:` / `lazy let` side tables had been keyed by line
  number, so a later `class P frozen:` silently lost `frozen`, `unsafe:` blocks
  stopped being recognised and `tyc fmt` rewrote the file. The one-liner is now
  lowered in the mapped `expand_multiline_guards` pre-pass, before any table is
  built, and the main-loop branch is gone.
- **`|>` pipelines:** a `# comment` on a continuation line swallowed every
  later step (comments are lifted out of the join and re-attached), and any
  pipe line containing a non-ASCII character was rewritten byte-by-byte
  (`"café"` → `CAFÃ©`); whole UTF-8 characters are copied now.
- **`yield` lost its parentheses as an operand** — `(yield t) + 1` emitted
  `yield (t + 1)`, and `yield` inside a tuple, call argument or `return` was
  regrouped the same way. It is emitted bare only as a whole statement or the
  right-hand side of an assignment, and parenthesised everywhere else.
- **`case (x,):` emitted as `case (x):`** — a one-element tuple pattern became
  a capture pattern that matched everything. The trailing comma is kept.
- **The default `[emit] format = true` spacing pass rewrote string contents:**
  a nested f-string format spec (`:.2f` → `: .2f`) and a PEP 701 same-quote
  field (`d["a:b"]` → `d["a: b"]`). The pass now masks string bytes through
  the shared PEP 701-aware `lexmask` scanner (comments stay unmasked).
- **`ClassVar` fields were cloned into every dataclass subclass**, forking a
  shared registry into one copy per class. They stay on the parent.
- **Non-finite float literals:** `1e400` emitted the bare name `inf`
  (`NameError` at import) and `1e400j` emitted `infj`; they emit
  `float("inf")` / `complex(...)`. A NUL (or any other C0 control except
  `\n` `\t` `\r`) inside a triple-quoted string was written raw (`SyntaxError`
  at import); it is escaped.
- **Valid programs rejected by the post-emit parse gate:** `[*(a or b)]`,
  `{**(a if c else b)}`, `case (A() as x) | (B() as x)` and a literal brace
  next to an f-string part (`"{" f"{x}"`). Precedence guards and brace
  doubling were added.
- **A non-empty mutable field default survived to `@dataclass`.** The
  mutable-default rewrite only recognised the empty forms (`[]`, `{}`,
  `set()`, …), but `@dataclass` rejects *every* unhashable default, so
  `xs: list[int] = [1, 2]` was a `ValueError` at import while `tyc run`
  happily ran the program. A non-empty `list` / `dict` / `set` display built
  only from constants is now rewritten to
  `dataclasses.field(default_factory=lambda: [1, 2])` — one fresh copy per
  instance on both surfaces. A display that names anything (`[SIZE]`,
  `[f()]`) is deliberately left alone: a class-body lambda cannot see
  class-scope names. A dataclass-*instance* default (`p: P = P(x=1)`) is
  still open and listed in the review.

#### Fixed — preprocessor robustness

- `unsafe:  # comment` was a parse error (the comment is stripped before the
  header check), and `pub *` on a final line with no trailing newline emitted
  `__all__` but no re-export — `tyc fmt` then produced an empty file. The
  marker's line is always kept.

#### Fixed — type checker and resolver

- **An un-awaited call to an `async def` inside another `async def` was typed
  as its return type** (`let s: str = fetch(3)` passed and crashed on
  `s.upper()`). It is now `Coroutine[T]`; `await` unwraps it and every
  coroutine-accepting API (`gather`, `create_task`, `go`) is untouched.
  Narrowing on already-crashing code.
- **The nullable-operand check was gated on a bare name.** `d.get(k) + 1`,
  `xs[0] * 2` and `lookup(x) < 3` passed silently and raised `TypeError` at
  runtime. Every operand shape is now reported, ordering comparisons included;
  an attribute-rooted operand reports at the `[strictness] nullable-use`
  level (warn by default), like the alpha.7 nullable-field check. Narrowing
  on already-crashing code.
- **`isinstance(x, (A, B))` narrowed to `Unknown`** on the positive branch
  (unsound) and did not narrow the negative branch at all (a false positive
  on the remainder). A tuple of classes is a union on both branches.
- **`sys.exit(...)`, `exit()`, `assert False` and a call to a `-> NoReturn`
  function are now exits** for `missing_return` — including inside the
  `NoReturn` body itself — so a function ending in one no longer needs a dead
  `return`. Relaxation.
- **A fresh comprehension is accepted against a wider annotation**
  (`let names: list[object] = [a.name for a in agents]`) exactly as the list
  literal already was: the comprehension adopts the annotated element type
  when every element fits. Relaxation.
- **`x += 1` bypassed the `let` contract** for locals, parameters and
  `global` / `nonlocal` writes: `let n = 0; n += 1` was accepted while
  `n = n + 1` was correctly rejected. Augmented assignment now goes through
  the same path. **Narrowing on code that ran correctly** — declare the
  binding `mut`, which is what the same program written as `n = n + 1` already
  required. One stress probe (`round-2026-05-23-drift-round-4/probes.ty`,
  `let x; x += 10`) now fails as intended.
- **`try` / `except` handlers are sibling arms** like `if` / `match` branches:
  two handlers declaring the same `let`, or a handler that initialises a
  declare-only `let`, are no longer `immutable_assign` false positives.
  Relaxation.
- **Class-body names were visible from methods and lambdas.** `return n <
  LIMIT` inside a method type-checked against the class attribute `LIMIT` and
  raised `NameError` at runtime (Python skips the class scope from a function
  body). Class scopes are now skipped for function-origin references; PEP 695
  type parameters declared on the class stay visible. Narrowing on
  already-crashing code.

#### Fixed — VM ↔ CPython parity (`tyc run`)

- **`json` rewritten to CPython's contract.** `json.loads` re-encoded each
  UTF-8 byte as its own character (`"héllo"` → `hÃ©llo`), rejected every `\u`
  escape, accepted raw control characters, rejected `NaN` / `Infinity`, and
  raised a bare `ValueError` with a private message — `except
  json.JSONDecodeError` never caught it. The decoder now produces CPython's
  messages and character positions, handles surrogate pairs, and raises a
  real `json.JSONDecodeError` (a `ValueError` subclass) exported from the
  module. `json.dumps` honours `ensure_ascii` (on by default), `separators`,
  `allow_nan` and `indent=0`, and raises `TypeError` for an unserialisable
  value instead of embedding its repr.
- **pydantic parity:** `model_dump_json()` is compact like pydantic's;
  `str(model)` / `repr(model)` no longer leak `model_config`.
- **`dataclasses` parity:** `asdict` iterated an unordered map (its output
  changed between runs) and did not recurse; `astuple`, `fields`,
  `is_dataclass` and `replace` were missing. All five are implemented in
  declaration order; `fields(...)` carries the annotation text as `Field.type`.
- **`except json.JSONDecodeError:` / `except asyncio.CancelledError:` — any
  attribute-qualified exception class — never matched.** Qualified handlers
  are resolved by class identity or native kind. `asyncio.TimeoutError`,
  `CancelledError`, `InvalidStateError`, `QueueEmpty` and `QueueFull` were
  missing; `CancelledError` escapes `except Exception` as in CPython.
- **`sys.exit` called `process::exit`** — no `finally`, no `except
  SystemExit`, and `sys.exit("msg")` exited 0 without printing. It raises
  `SystemExit`; an uncaught one maps to CPython's status (`None` → 0, an int →
  that code, anything else → printed to stderr, status 1). `exit()` / `quit()`
  exist.
- **Long-tail builtins:** `next(it, default)` ignored the default;
  `enumerate(xs, 1)` ignored the start; `list.index(x, start, stop)` ignored
  the bounds; `True & False` was `0` (bool bitwise ops stay `bool`);
  `KeyError` payloads (`e.args[0]` was the string `"'k'"`, `pop` reported
  `'Str("k")'`); `int("x")`'s message; `"%s" % obj` ignored a user
  `__repr__` / `__str__`; the `as!` failure message printed `int` where the
  compiled runtime prints `<class 'int'>`.
- **Format specs:** `f"{1.5:10}"` gave `1.500000` (a no-type float spec is
  `repr`), `f"{3.14159:.3}"` gave `3.142` (significant digits, not decimals),
  and `f"{'hello':.3}"` ignored the precision.
- **`3 * [0]` / `2 * (1, 2)` raised `TypeError`** — only `seq * n` was
  implemented — and so did `True * [1]`. Both operand orders and `bool`
  counts work. `[1] * (2 ** 63)` raised `MemoryError` where CPython raises
  `OverflowError` (the count is bounded by `isize::MAX`, not `usize::MAX`),
  and a repeat whose total fits an index but not the machine
  (`[1, 1] * (2 ** 40)`) aborted the process on allocation failure: the
  `list` / `tuple` allocation now goes through `try_reserve_exact` and
  surfaces as a catchable `MemoryError`.
- **`list(zip())` yielded `()` forever** until the process was OOM-killed —
  the loop over zero inner iterators was vacuously satisfied. It is exhausted
  immediately. `zip(..., strict=True)` reports CPython's wording (`zip()
  argument 2 is longer than argument 1`, `... shorter than arguments 1-2`)
  instead of a private message.

#### Security / robustness

- **`tyc build --no-sync` wrote through symlinks.** A pre-planted
  `build/main.py -> <victim>`, a symlinked `build/` or `.sourcemaps/`
  directory, or a symlinked `pyproject.toml` all received attacker-controlled
  bytes outside the project — under the exact flags `SECURITY.md` recommends
  for building untrusted code. `atomic_write` refuses a symlink target; every
  artifact destination is confined to the canonical project root before it is
  written; `pyproject.toml` merges are atomic and refuse links.
- **`tyc fmt src/` / `tyc check src/` followed symlinks out of the tree**
  (formatting the link targets in place; walking `/usr`). A link that
  resolves outside the walk root is skipped with a warning.
- **`tyc build --check` wrote `pyproject.toml`** and, without `--no-sync`,
  ran `uv sync`. The dry run skips the environment bootstrap entirely.
- **`tyc profile` → `[optimise] pgo-memoise` never promoted anything:** the
  profile records `__main__.fib`, the pass looked for `main.fib`. The entry
  module accepts both spellings.

#### Docs

- `SECURITY.md` / `CONTRIBUTING.md` no longer say "currently `v1.0.0-alpha`";
  the bundled skill's `[strictness] nullable-use` default is `"warn"`, its VM
  integer row says arbitrary precision (not `i64`), and two stale HKT lines
  are gone; the docs-site exit-code table had its rows inverted (1 is a
  compile / run failure, 2 an invocation error) and the installer pin syntax
  is `--version=`; cookbook example counts corrected; `docs/language.md`
  describes the widened mutable-default rewrite; the `nullable_use`,
  `missing_return`, `unknown_name` and `immutable_assign` diagnostic pages
  gained sections for the checker changes above.

Everything that review deferred is closed by the beta wave above, except
the VM's eager generator expressions and the thin `re` shim, which remain
in `scripts/differential-baseline.txt` — the 13 entries there are the
honest list of what the VM still gets wrong, and each one is a bug.

## 1.0.0-alpha.9 — 2026-08-21 — maintenance: secret-name lint expansion, allocation reductions & dependency wave

A maintenance release on top of alpha.8: a large widening of the **warn-level**
`tyc::contains_secret_literal` keyword table, three more allocation reductions
on compiler AST walks, the mid-August dependency wave (including one bump
reverted to keep `main` green), a reduction in the T0.2 differential gate's
memory footprint (which did not resolve that gate's intermittent runner
kills — see below), and docs-site accessibility polish. **No
language change** — no new syntax, no new error-level diagnostic, and no
change to any emitted Python.

### Changed

- **`tyc::contains_secret_literal`: the keyword table grows from 16 entries to
  55.** Seven separate PRs (#386, #397, #398, #409, #412, #415, #418) each
  proposed an overlapping set of additions; they are consolidated here as one
  deduplicated, correctly-ordered table (#421) rather than merged in sequence.
  Added: `AUTHORIZATION`, `CREDENTIALS` / `CREDENTIAL`, `WEBHOOK`, `SIGNING`,
  `COOKIE`, `DSN`; `DB_PASSWORD` / `DB_PASS` / `DB_PWD` / `DB_SECRET`, and
  `APP_SECRET` / `CLIENT_SECRET` / `JWT_SECRET` (only `DB_` carries the full
  password/pass/pwd set — the other prefixes are secret-only); the `ACCESS_` /
  `AUTH_` / `BEARER_` / `CSRF_` / `JWT_`-prefixed `TOKEN` variants; and
  `PRIVATE_KEY`, `PUBLIC_KEY`, `SSH_KEY`, `SECRET_KEY` — each with its
  squashed-acronym form
  (`ACCESSTOKEN`, `JWTSECRET`, `SSHKEY`, …), which the word-boundary heuristics
  cannot derive on their own. Placement preserves the longest-first invariant
  from alpha.4, so a name matching more than one keyword reports the most
  specific: `DB_PASSWORD` now reports `DB_PASSWORD`, not the bare `PASSWORD`.
  The lint stays **warn-level** — as with the additions in alpha.6 and alpha.8,
  a newly-flagged name warns, it does not fail the build — and both consumers
  (`tyc_analyse::is_secret_name` and the `tyc build` secret scan) still read the
  single shared `tyc_analyse::SECRET_NAME_KEYWORDS` table, so they cannot drift.
- **Ordering bug caught in review before it shipped.** `DB_PWD` / `DBPWD` /
  `DB_PASS` / `DBPASS` were first placed after the bare `PWD`, so an
  underscore-bounded `DB_PWD` matched `PWD` first and reported the less-specific
  word — the same longest-first violation alpha.4 fixed for `KEY_APIKEY`. All
  four now sit next to `DB_PASSWORD` / `DBPASSWORD`, ahead of every base word
  they contain.
- **One more name-word boundary: an uppercase keyword followed by a lowercase
  letter** (#407). alpha.8 recognised `…TOKENString` (an uppercase keyword
  followed by a TitleCase word) but not `…PASSWORDstring` or `TOKENs`, because
  the end-boundary test required the next character to be an underscore, a
  digit, or an uppercase letter. A lowercase character directly after an
  uppercase keyword character now also ends a word, in `is_secret_name`
  (`tyc-analyse`) and in `secret_suffix` (the `tyc` build scan) alike — the two
  are hand-synchronised, and both gained the clause in the same change.
  `MONKEY` still does not match `KEY` and `PASSPORT` still does not match
  `PASS`: their boundary failures are on the *start* side, which is unchanged.

### Performance

- **Three more allocation reductions on AST walks**, in the same vein as
  alpha.8's `parallel_lints` / desugarer pass. None changes behaviour.
  - `auto_gather`'s `Candidate` borrows its binding name, callee name, and
    argument / keyword slices straight from the AST — they were `String`,
    `Box<[Expr]>` and `Box<[Keyword]>` clones — and the run's
    binding-tracking set becomes `HashSet<&str>`, so scanning a straight-line
    run of awaits no longer clones a name or an argument list per statement.
    `OpportunityCandidate` borrows its binding name the same way; its `deps`
    expressions remain owned (#413).
  - `module_all_names` (`tyc-analyse/src/perf.rs`, feeding the
    `lazy_import_opportunity` lint) returns `HashSet<&str>` instead of copying
    every hand-written `__all__` entry onto the heap (#399).
  - `tyc build`'s per-file import scan collects `HashSet<&str>` and allocates
    only for the small subset of module names that match the builtin-extension
    registry, instead of one `String` per import statement (#411).

### Testing / CI

- **The T0.2 differential gate was running its host out of memory.** The job
  was intermittently killed mid-harness by `The runner has received a shutdown
  signal` (exit 143) — four times in an hour on 2026-08-09, and five times
  while preparing this release. alpha.8 added `df -h` / `free -m` snapshots
  around the harness to make the next occurrence diagnosable, and read the
  pattern as a transient hosted-runner incident. It was not. A killed runner
  never reaches the `always()` post-step, so the numbers only arrived from a
  run that *survived*: after a full harness at `--jobs 4`, available memory is
  down from 14.9 GB to 4.8 GB and swap is 3061 MB of 3071 MB — **99.7%
  exhausted**. Four concurrent `tyc` + `python3.13` pairs over 1130 units take
  a 16 GB runner to its ceiling. CI now runs the harness at **`--jobs 2`** to
  halve that peak, which is worth doing on its own.
  **It does not stop the kills, and the cause remains unknown.** The gate was
  killed again at `--jobs 2`, 59 s in, on the very commit that introduced the
  setting — while the twin run on that same commit passed. Four hypotheses are
  now falsified by direct evidence: disk (measured in alpha.8), duplicate
  concurrent runs (one kill happened with no twin; one duplicated run passed),
  memory pressure from `--jobs 4` (`--jobs 2` dies too, and earlier in the
  harness), and a corpus unit signalling its own process group (no unit in
  `examples/` or `stress/` sends a signal at all). The observed rate is roughly
  4 kills in 9 attempts, spanning both job counts, both trigger events, alone
  and duplicated, and independent of the diff. **Re-running the job clears it**,
  so the practical impact is a manual re-run — including on `main`, where
  auto-tag needs a green CI run before it will cut a tag. The snapshots stay:
  a killed runner leaves no post-mortem, so a surviving run's numbers are the
  only evidence anyone gets.

### Dependencies

- `serde_json` 1.0.150 → 1.0.151, `rustc-hash` 2.1.2 → 2.1.3, `aho-corasick`
  1.1.4 → 1.1.5. VS Code extension: `@types/node` 26.1.1 → 26.2.0 (dev-only).
- **`compact_str` is held at 0.9.1.** The 0.10.0 bump (#395) merged and was
  reverted (#420): the two vendored Ruff crates that depend on it also depend on
  `get-size2` 0.8.0, which pins `compact_str` 0.9.1 for its own `GetSize` impl.
  Two `compact_str` versions in one graph mean `get-size2`'s derive macro cannot
  find `GetSize` for the 0.10 `CompactString`, and `ruff_python_ast` fails to
  compile under its `get-size` feature (`error[E0277]` on
  `vendor/ruff_python_ast/src/name.rs`). `main` was red from #395 until the
  revert. The bump can land once `get-size2` ships a 0.10-compatible release.

### Documentation

- `docs/diagnostics/contains_secret_literal.md` — the page `tyc explain` reads —
  lists all 55 keywords instead of the 16 it carried through alpha.8, and its
  word-boundary table gains the two new alpha.9 rows (`dbPASSWORDstring`,
  `TOKENs`). One existing row is corrected while we are here: `dbPASSWORDString`
  is now reported as `DBPASSWORD`, not `PASSWORD`, because the more specific
  entry joined the table above it. The stale `is_secret_name` doc comment — it
  still described suffix-only matching with underscore-only boundaries, which
  alpha.8 superseded — is corrected too.
- docs-site: `<abbr>` expansions on the architecture page take `tabindex="0"`,
  putting them in the tab order for keyboard-only and screen-reader users
  (#405); and the reduced-motion `:target` rule adds `transition: none` beside
  its existing `animation: none`, since `animation: none` alone does not stop a
  transition on the same element (#419).
- `.jules/sentinel.md` carried two headings reading a literal
  `$(date +%Y-%m-%d)` from an unexpanded shell substitution; both are dated now.
- The bundled `typhon` skill is regenerated (`tyc install skill --force`), which
  also re-syncs the vendored `.claude/skills/typhon/DIAGNOSTICS.md` — the
  keyword-table update in #421 reached the embedded copy under
  `tyc/crates/tyc/skill/` but not the vendored one.

## 1.0.0-alpha.8 — 2026-08-08 — maintenance

A maintenance release on top of alpha.7: one VM ↔ CPython parity fix, a
widening of the warn-level secret-name lint, two allocation reductions in the
compiler, the early-August dependency wave, and a docs-site polish pass. **No
language change** — no new syntax, and no new error-level diagnostic.

### Fixed

- **VM: unseeded `random` is now non-deterministic, matching CPython.** The
  VM's CPython-compatible MT19937 was seeded with a fixed constant (`5489`) when
  a program never called `random.seed()`, so `tyc run` drew the *same* sequence
  on every run while `tyc build && python` drew a different one each time —
  CPython seeds from OS entropy at import. That is a VM ↔ CPython divergence in
  its own right (an unseeded program is deterministic under one execution
  surface and not the other), and it also intermittently flaked the T0.2
  differential gate: because the VM always agreed with *itself*, the harness's
  self-nondeterminism filter only excluded the unit when CPython happened to
  repeat itself across all three of its runs, and otherwise reported a spurious
  new divergence (observed on
  `examples/24-async-gather-and-go/async_gather_and_go.ty`, whose output
  includes a `random.randint(0, 9)` draw). The default now seeds from entropy,
  reusing the same source as the existing `random.seed()` / `random.seed(None)`
  path — the stdlib's hash-randomisation keys (OS-derived once per process, and
  distinct per instantiation, which matters because the RNG is a `thread_local`)
  XORed with wall-clock nanos, so a platform with a coarse clock cannot on its
  own make two runs collide. **Explicit integer seeding is unaffected** —
  `random.seed(42)` still
  produces a byte-identical sequence under the VM and under CPython, which the
  MT19937 implementation already guaranteed and this change preserves.

### Changed

- **`tyc::contains_secret_literal` recognises two more name boundaries.**
  `is_secret_name` (`tyc-analyse`) and `secret_suffix` (the `tyc` build crate)
  treated only string edges, underscores, and a lowercase→UPPERCASE junction as
  word boundaries, so a secret-shaped keyword flanked by digits (`myPASSWORD123`,
  `foo123TOKEN`) or followed by a TitleCase word (`dbPASSWORDString`) went
  unflagged. Digits now count as boundaries on both sides, and an UPPERCASE
  keyword followed by `Xx`-shaped TitleCase is recognised as ending a word.
  `MONKEY` still does not match `KEY`, and `PASSPORT` still does not match
  `PASS`. This lint is **warn-level**, so — as with the six keywords added in
  alpha.6 — a newly-flagged name warns, it does not fail the build.
- **`PRIVKEY` joins the secret-name keyword table.** `PRIVKEY`, `SSH_PRIVKEY`
  and `PRIVKEY_PEM` went unflagged because the `V`→`K` junction is not a word
  boundary, so the bare `KEY` never matched. It is ordered ahead of `KEY` so
  the specific word is the one reported. Also warn-level.

### Performance

- **Fewer allocations on two AST walks.** The `parallel_lints` shared-`mut`
  analysis (`module_level_mut_names`, `collect_globals`, `body_writes`, the
  `GoSpawn` callee, and the per-callee verdict cache) and the desugarer's
  `collect_multi_base_parents` / `collect_cached_property_targets_into` built
  `HashSet<String>` / `String` copies of identifiers that are only ever used for
  `contains` checks. Both now borrow `&'a str` directly from the AST. No
  behaviour change.

### Dependencies

- Cargo: `clap` 4.6.1 → 4.6.6, `thiserror` 2.0.18 → 2.0.20, `insta` 1.47.2 →
  1.48.0, `schemars` 1.2.1 → 1.2.2, `toml` 1.1.3+spec-1.1.0 → 1.1.4+spec-1.1.0.
  (The `clap` and `thiserror` pull requests were rebased onto the rest of the
  wave to regenerate `Cargo.lock`, which picked up a newer patch than each
  title names; the versions above are the ones actually locked.)
- GitHub Actions: `actions/cache` 4.3.0 → 6.1.0 and `actions/setup-python` 5.6.0
  → 7.0.0, both re-pinned by commit SHA.

### Testing / CI

- **The T0.2 differential gate can no longer be flaked by nondeterministic
  program output.** Its self-nondeterminism probe re-runs each side twice more
  and excludes a unit that disagrees with itself — but that is probabilistic,
  and a unit whose output is coarse enough to *repeat* slips through: a duration
  printed at `.3f` seconds, or an unseeded `randint(0, 9)`, is often identical
  across all three runs on each side while the two sides still differ, at which
  point the harness reports a new divergence that is not a VM bug. (Finer-
  grained output self-disagrees almost every time and is correctly excluded,
  which is why the failure looked sporadic.) Units whose output is
  nondeterministic *by construction* are now declared in
  `scripts/differential-nondeterministic.txt` and excluded outright. That file
  is deliberately **not** the baseline — a baseline line asserts "known VM bug",
  so recording a timing program there would record a false claim and retire the
  unit's coverage behind it. The gate hard-fails on structural rot (an entry
  whose path is gone, or an entry also present in the baseline — both checks are
  deterministic) and warns, without failing, when a listed unit looks
  reproducible, since a single agreeing run is not proof and failing on it would
  reintroduce the very flakiness the file removes.
- **Two stress units fixed rather than declared.** The `Timer` cases in
  `02-io-heavy/09-context-manager-custom.ty` and
  `08-meta-stress/23-context-mgr-impl.ty` printed a wall-clock duration that was
  never what they were testing; they now print `measured=<bool>`, which moves
  them from *excluded* to real differential coverage (`ok` 767 → 769). The rule:
  make the output deterministic when the nondeterministic value is incidental,
  declare it when the value is the point — as in `examples/58-context-managers`,
  which is left exactly as it is.
- **Scratch workdirs are removed per unit.** The harness kept one directory per
  unit (~190 KB, a few hundred MB over the corpus) until process exit, which
  made `--keep` — whose purpose is to hand you one workdir to inspect — bury it
  under a thousand others.
- **Resource snapshot around the differential step.** `df -h` / `free -m` before
  and after (the latter on `always()`), so the next occurrence of the
  runner-shutdown kills seen on 2026-08-09 is diagnosable from the log. Disk
  exhaustion was the obvious suspect and was measured and ruled out.

### Documentation

- **Corrected: `docs/differential-testing.md` claimed the gate could not be
  flaked by a clock-dependent program.** It said nondeterminism detection meant
  such a program "can never flake the gate red". That is false, and it is why
  the failure above was initially misread as a real regression. The section now
  explains why the probe is probabilistic, when it fails, and how declaring
  works.
- **Corrected: the VM's `random` is not an xorshift PRNG.** `docs/vm.md` and the
  bundled skill's `RUNTIME.md` had described the shim as "xorshift PRNG, not
  cryptographic" since before it was reimplemented as a CPython-compatible
  MT19937. That understated it in the way that matters: because the shim follows
  `random.py` / `_randommodule.c`, `random.seed(n)` produces a **byte-identical**
  sequence under `tyc run` and under `tyc build` + CPython. Both tables now say
  so, list the full exported surface (`getrandbits`, `randrange`, `uniform`,
  `gauss`, `choice`, `shuffle`, `sample` alongside `random` / `randint` / `seed`),
  and record the alpha.8 unseeded-default change. Still not cryptographic on
  either surface — that is `secrets`.
- **`tyc::contains_secret_literal` docs list the real keyword table.** The
  diagnostic page and the skill's `DIAGNOSTICS.md` entry both listed a
  seven-entry "secret-suffix heuristic" that predated alpha.6's `API_*` additions
  and `PASSPHRASE`. Both now name the full shared
  `tyc_analyse::SECRET_NAME_KEYWORDS` table, explain the longest-first ordering,
  and document the word-boundary rule — including the digit and
  UPPERCASE→TitleCase boundaries added in this release, and why `MONKEY` still
  does not match `KEY`.
- docs-site: `.card` and `.sl-link-card` gained the base `transition`
  declarations their custom `:hover` / `:focus-within` states were already
  animating against, so those states ease instead of snapping; the link-card
  icon transition is registered in the `prefers-reduced-motion: reduce` opt-out
  alongside the components it belongs to.

## 1.0.0-alpha.7 — 2026-07-29 — codebase-review remediation

Fixes driven by the [2026-07-28 full-codebase review](docs/codebase-review-2026-07-28.md).
All ten of the review's 1.0 blockers are addressed here, plus the Tier-0 gates
that make them verifiable and a batch of Tier-2/3 items.

Compatibility, using the review's own taxonomy:

- **Pure relaxations** (always safe): `Dog?` → `Animal?` assignability;
  `from module import *`; `as!` to an `interface`; recursive type aliases no
  longer abort.
- **Narrowings on already-crashing code** (the alpha.2 carve-out, each one only
  rejects a program that was guaranteed to fail at runtime): positional
  construction of a `model` (Pydantic's `__init__` is keyword-only, so the
  call raises).
- **Narrowings on code that relied on unsound typing** (the alpha.3/alpha.4
  precedent: the program can run, but only because nothing yet exercised the
  contract the annotation claims):
  - wrong-typed attribute assignment — `c.total = "nope"` into an `int` field
    *runs* under `@dataclass(slots=True)` (no runtime type check exists) and
    corrupts the field for every later reader;
  - positional construction against the wrong multiple-inheritance field
    order — without slots it constructs successfully with silently-swapped
    field values;
  - `set` / `frozenset` passed as a `Sequence` / `Reversible`, and a container
    passed as an `Iterator` — a callee that only iterates runs fine (`for`
    calls `iter()` first); one that indexes, reverses, or calls `next()`
    raises `TypeError`. The check enforces the declared contract, not the
    subset a particular callee happens to exercise;
  - a generic call binding one invariant type parameter to two different
    containers (`add_all(ints, strs)` against `dst: list[T], src: list[T]`) —
    runs until the callee's cross-writes are observed, corrupting the caller's
    collection. `unsafe:` is the escape.
  None of these has a severity knob; the escape is fixing the annotation (or
  `unsafe:` where noted). No file in the 1342-file example + stress corpus is
  affected by any of them.
- **Narrowings on code that may run correctly today**, each with an escape and
  each verified against the full example + stress corpus:
  - a `match` over a *parametric* sealed union (`type U[T] = A | B`) is now
    checked for exhaustiveness — it was skipped entirely, so such a match has
    never been checked. `case _:` and `[strictness] exhaustive-match` are the
    escapes;
  - dereferencing a nullable *field* (`self.conn.execute()`) is reported. This
    lands at **warn** level for one release because, unlike the narrowing
    fixes below, it can flag a field that happens always to be populated;
    promote it with `[strictness] nullable-use = "error"` (or silence it with
    `"off"`);
  - `let` immutability is enforced inside loop bodies and through
    `global` / `nonlocal`. Both were unenforced, so this rejects programs that
    ran — but only ones already violating Rule 2 as documented. One known
    limit: a module `let` declared only inside a nested block *textually
    after* the consuming function is not yet visible to the redirect, so that
    ordering still escapes enforcement (a false negative, never a false
    positive).

**Standing note on an alpha.2 narrowing that is *not* being reverted.** The
subscript-assignment check added in v1.0.0-alpha.2 rejects an `object`-typed
right-hand side, which makes the canonical `__setattr__(self, name: str, value:
object)` override unwritable when it stores into a narrower container
(`self._data[name] = value` with `_data: dict[str, int]`). The 2026-07-28 review
recorded this as an additive-compatibility violation, and it is one — the shape
checked clean and ran correctly before alpha.2. It stays, because the proposed
fix (suppress the diagnostic when the RHS is exactly `object`) would make
`d["k"] = v` *more* permissive than `let n: int = v` for the same `v`, which is
a real soundness hole rather than a leniency. The write genuinely can store a
non-`int`; Python's protocol just forces the `object` annotation. Migrate with
an explicit `as!` at the store, or widen the container's value type.
`stress/round-2026-06-21/repros/106-getattr-fallback.ty` is left failing on
purpose and is recorded in the corpus baseline as a known, deliberate rejection
rather than a silent one.
- **Miscompilation fixes** (only change programs that were already producing
  the wrong answer): `?` in an `elif` / `while` condition; string-literal
  corruption in four passes; emitter precedence.

### Gates

- **VM ↔ CPython differential gate** (`scripts/vm-differential.sh`, CI job
  `differential`). The VM is contractually a drop-in for `tyc build` + CPython,
  and nothing verified it. Every unit in `examples/` and `stress/` — 1130 of
  them, covering all 1342 `.ty` files — is now built and run under
  `python3.13`, run again through the VM, and its stdout and exit code
  compared. Known divergences are pinned in
  `scripts/differential-baseline.txt`; the gate fails both on a *new*
  divergence and on a baseline entry that has stopped diverging, so the file
  can only shrink. Full run ~75 s, network-free.

  **The first run records 126 divergences.** The review estimated ~37. They
  break down as 58 VM runtime errors, 32 missing stdlib shims, 9 unsupported
  features — and **27 cases where both sides exit 0 and the VM simply prints
  something different**, which is the class nothing else in the toolchain can
  catch. Among them: `raise X from Y` loses `__cause__`; `@cached_property`
  recomputes on every access; `functools.wraps` does not copy `__name__`;
  `re.findall` with groups returns whole matches instead of tuples; a
  module-level `lazy let` evaluates eagerly, reordering side effects;
  `model_dump_json()` uses the wrong separators and `model` instances leak a
  `model_config` field into their repr. Four of the sixteen multi-file example
  projects (fifteen under `examples/apps/` plus `examples/47-mini-app`)
  diverge.

  Two coverage limits are reported explicitly rather than folded into the pass
  count: 94 units "agree" only because both paths die on an uninstalled
  third-party import (counted as `vacuous`, never as passes — closing that
  needs a provisioned venv), and `stderr` is captured but not diffed, because
  VM tracebacks legitimately point at `.ty` where CPython points at `.py`.
  Documented in `docs/differential-testing.md`.
- **Opt-in knob codegen matrix** (`scripts/knob-matrix.sh`, `tests/knobs/`, CI
  job `knob-matrix`). `examples/` and `stress/` run entirely on default
  configuration, so every opt-in codegen path shipped with no end-to-end
  coverage at all. Twelve fixtures now cover `auto-memoise`, `auto-gather`,
  `auto-parallel`, `auto-parallel-reductions`, `parallel-backend =
  "interpreters"`, `pgo-memoise`, `[optimise] level = 1`,
  `[emit] traceback-remap`, `[emit] model-extra`,
  `[emit] skip-decoration-bases`, `[python] free-threaded`, and the PEP 810
  lazy-import lowering. Each builds with the knob **on and off** and asserts
  the rewrite fired, is absent from the control build, and leaves observable
  behaviour byte-identical — so the assertions are provably knob-sensitive
  rather than vacuously true.

  Building it surfaced a real bug: **`tyc profile` writes profile keys as
  `__main__.<fn>` while `pgo-memoise` looks them up as `main.<fn>`**, so a
  profile a user actually generates never promotes anything in the entry
  module. The fixture pins the codegen path with a hand-written profile; the
  round-trip itself is still broken and is not yet fixed.
- **Post-emit parse gate.** `tyc build` re-parses the Python it is about to
  write and fails if it does not parse, and no longer discards
  `format_source`'s `Err`. "Every `.ty` emits valid `.py`" was the central
  promise with nothing checking it.
- **CI runs the Python-executing tests.** 14 tests build a project and run the
  emitted Python; all skipped when no interpreter was present, and the test job
  never installed one. CI now installs Python 3.13 and sets
  `TYC_REQUIRE_PYTHON=1`, which turns the skip into a failure.
- **Source-map tests assert something.** Every assertion was `ty_line >= 1`,
  which a table of all 1s satisfies. Replaced with a monotonicity check — which
  immediately surfaced that the `.py.map` values were preprocessed-buffer
  lines, not `.ty` lines. That defect was then fixed on this branch (see the
  Source maps section below), and the test now asserts the real invariant:
  every value is a line of the `.ty` file itself.
- **Perf gate measures the compiler.** Venv introspection and `ruff format`
  were ~84% of the timed region (median 89 ms → 14 ms once excluded), so the
  nominal 20% threshold tolerated a far larger regression in the code under
  test. Re-baselined, with a 5 ms absolute floor so CI jitter cannot trip it.

### Type checker

- **Instance-attribute assignment is type-checked.** `self.field = v` — the
  mandated idiom — was never checked at all, so any wrong-typed value silently
  corrupted a declared field.
- **`Dog?` is assignable to `Animal?`.** `is_assignable` had no Union/Union arm.
- **Constructor field order follows reverse MRO**, matching `@dataclass`, so
  the checker, the emitter and CPython finally agree for multiple inheritance.
- **`model` constructors are keyword-only**, matching Pydantic's `__init__`.
- **Recursive type aliases terminate.** `type A = list[B]` / `type B = list[A]`
  aborted the process with SIGABRT on a five-line file.
- **`from module import *` no longer errors** on every star-imported name.
- **A function with a defaulted tail satisfies a narrower `Callable`.**
  `def scale(x: int, factor: int = 2)` was rejected where
  `Callable[[int], int]` was expected. The relaxation is scoped to genuinely
  omittable tails: a function with a *required keyword-only* parameter
  (`def tag(x: int, *, label: str)`) satisfies no positional `Callable` shape
  at all — every call the slot could make raises `TypeError` — and keeps
  exact-arity matching. (The first cut of this fix missed that and was itself
  a soundness regression, caught by the pre-PR review before shipping.)
- **A call in an assignment *target* invalidates a global narrowing.**
  `xs[clear()] = 5` runs the callee just as `x = clear()` does; the
  per-statement reset now walks targets for `=`, `+=`, and annotated
  assignment alongside the right-hand side.
- **The auto-parallel reduction refuses a loop inside a `with` body.** A
  context manager's `__exit__` can suppress the raise in the same frame
  (`contextlib.suppress` exists to do exactly that), after which the
  accumulator's partial state is observable — the same divergence the `try`
  guard exists to prevent. An arbitrary manager cannot be proven
  non-suppressing, so every `with` body counts as guarded.
- **`[strictness] nullable-use` exists.** The compatibility note above and the
  `nullable_use` doc page promise the promotion knob; the first cut of this
  branch documented it without implementing it, so following the tool's own
  guidance made `typhon.toml` fail validation. It is now a real knob
  (`"warn"` default / `"error"` / `"off"`), governs only the warn-emitted
  attribute-rooted form, and is documented in `docs/configuration.md` and the
  site's strictness page.
- **`global`-redirect initialisers are not reassignments.** The redirect that
  routes `global NAME` writes to the module binding consumed the
  uninitialised-`let` marker on the resolver's pre-collect pass, so the body
  walk's second visit of the *same statement* flagged the initialising write
  of a declare-only `let` as `tyc::immutable_assign`. The redirect now
  remembers which write was the initialiser, mirroring `declare_full`'s
  natural idempotence.
- **`List[int]` no longer also raises a hard mismatch** on top of the
  deprecation warning that already tells the user what to write.
- **`match` over a parametric sealed union is checked** for exhaustiveness.
- **The read-only-ABC lattice matches `collections.abc`.**
- **A call in *any* statement position invalidates a global narrowing.** The
  invalidation was wired into three statement arms by hand — assign, annotated
  assign, and a bare call — so `if refresh():`, `while poll():`,
  `for row in reload():`, `assert reconnect()`, `total += bump()` and
  `with hold():` all kept a narrowing the callee had just invalidated. Every
  statement that evaluates an expression now routes through one helper, so the
  arm list cannot drift out of sync with the reset again. Paired with a
  precision fix in the other direction: only globals some function in the
  module actually declares `global` are widened, where previously *every*
  global lost its narrowing to *any* intervening call — so the common case
  (a module with no `global` anywhere) now keeps narrowings it used to lose.
- **A loop body widens every channel it can carry a stale value through.** The
  iteration-2 fix covered bare-name assignment targets only, so
  `self.buffer = None` at the bottom of a drain loop, `(prev, cur) = (cur, None)`
  in a swap, and an in-body call that clears a global cache all left the
  top-of-body read checked against the pre-loop narrowing. The
  "body always leaves the loop" gate is unchanged, so single-pass bodies keep
  their narrowing.
- **A tuple unpack re-narrows its targets.** `(a, b) = (None, 2)` checked the
  assigned value against `a`'s *declared* type and then left its stale
  *narrowed* type in the environment, so an earlier `if a is None: return`
  guard survived a statement that had just assigned `None` — and `a.upper()`
  below it type-checked clean. The loop-body widening above closes the same
  shape across a back-edge; this is the straight-line case, which nothing
  covered. An unpack from an opaque right-hand side widens to the declared type
  rather than erasing it, and an attribute target (`(self.x, y) = …`) drops the
  narrowing on that path.
- **A nullable *field* receiver is reported.** The check was gated on the
  receiver being a bare name — not by design, but because the diagnostic wanted
  a name for its message — so `self.conn.execute()`, `cfg.db.host` and
  `resp.body.decode()` on a `T?` member had no check at all: not
  `tyc::nullable_use`, not `tyc::attribute_not_found`. Warn level for one
  release (see the compatibility note above).

### Resolver

- **`let` is single-assignment inside loop bodies.** A carve-out that lets a
  later *sibling* loop reuse a scratch name was keyed on the declaration span
  alone, so it could not distinguish that from a loop body reassigning its own
  `let` — and swallowed both. Rule 2 was therefore unenforced across the single
  most common code shape in the language. Loop bodies now carry an identity and
  the carve-out fires only when the declaring body has already exited; the
  sibling-loop pattern it exists for is unaffected.
- **`global` / `nonlocal` no longer defeats `let`.** `global CONFIG;
  CONFIG = "b"` used a scope-*local* lookup, found nothing, and declared a
  brand-new mutable binding in the function scope — so the module-level
  `let CONFIG` was never consulted and `tyc::immutable_assign` could never
  fire. The write now resolves to the binding the keyword actually names
  (module scope for `global`, nearest enclosing function scope for
  `nonlocal`), which also stops a phantom local from entering the binding graph
  that LSP go-to-definition and the unused-import pass read.

### Preprocessor internals

- **One shared lexical mask.** `preprocess.rs` is a line-oriented rewriter in
  which nearly every pass must answer the same three questions before it may
  touch anything: is this byte inside a string literal or a comment, how deep
  are the brackets, and does a new logical line start here. Each pass answered
  them with its own hand-rolled scanner, and the copies drifted. Every drift
  surfaced the same way — a rewrite firing inside a string literal, silently
  mutating a program constant. That corruption happens *upstream of the AST*,
  so it survives `tyc check`, `tyc build` and the new VM↔CPython gate alike:
  all three consume the already-corrupted text.

  A new `tyc-syntax::lexmask` module holds one scanner exposing
  `in_string` / `in_comment` / `bracket_depth` / logical-line-start at byte and
  line granularity, computed once per buffer. The enum-body rewrite, the
  `with`-chain collector and renderer, the sealed-union `impl` probe,
  `rename_whole_word` and the `gather:` dependency scan consult it, and the
  three near-duplicate line scanners plus seven fragment scanners are now thin
  wrappers over it — roughly 35 call sites on one state machine.

  Verified as a pure refactor the strong way: emitted `build/` trees
  (`main.py`, `typhon_runtime/`, `.sourcemaps/`) hashed per file across the
  whole 1342-file corpus and all 16 multi-file example projects, against a
  control binary differing only in these two files, are **byte-identical**.

  Converting the scanners exposed four latent bugs that the drift had been
  hiding:

- **`gather:` no longer serialises a block because a binding's name appears
  inside a string.** The dependency probe was a raw byte substring scan, so
  `posts = fetch_posts("user")` was judged to depend on an earlier `user`
  binding and the whole block fell back to sequential `await`s — the user asked
  for concurrency and silently got none. Under `strategy="best-effort"` it was
  worse than a missed optimisation: it discarded the requested strategy and
  re-armed the failure mode that strategy exists to avoid. A reference inside an
  f-string replacement field still counts as a real dependency, so nothing is
  newly parallelised that shouldn't be.
- **`with`-chain: string content can no longer be read as an `else` header, or
  renamed.** A line of string content reading `    else foo:` at the chain
  indent was consumed as a real `else err:` header, splitting the literal; and
  `else`-body lines beginning inside a triple-quoted string had the user's error
  binding renamed *inside* the literal.
- **`enum` body: a bare word on a bracket-continuation line is no longer
  rewritten as a member.** `RED = pick(\n    GREEN\n)` inside an `enum` body
  turned the argument into `GREEN = enum.auto()`.

  Roughly fourteen fragment scanners in the `?`-validation and pipe families are
  deliberately left unconverted — none is named by the review item, several are
  diagnostic validators where a semantic change would alter user-facing messages
  rather than emitted code, and converting them here would have traded the
  byte-identity guarantee for scope. Each is a `let mut in_str: Option<u8>`
  fragment and easy to find.

### Preprocessor / emitter

- **`?` in an `elif` or `while` condition no longer corrupts control flow.**
  The lifted guard reattached the `elif` to the generated `if`, and froze a
  `while` condition at its first value.
- **Four passes stop rewriting string-literal contents**: the `enum` body
  rewrite, the `with`-chain re-indent, indent-only block collection, and
  `tyc fmt`'s whitespace pass.
- **Emitter parenthesises comparison and conditional operands.**
- **A quote run at the tail of a triple-quoted string is escaped** — one
  trailing quote emitted unparseable Python, two silently deleted themselves.
- **An f-string interpolating a brace-opening expression** no longer collapses
  into the literal-brace escape `{{`.
- **`class!` keeps `ClassVar` out of the constructor** and keeps its value.
- **`Literal["?"]` is no longer rewritten** to `Literal[" | None"]`.
- **User-defined `pure` / `memo` / `gatherable` decorators survive.**

### VM

- **`ExceptionGroup` and `except*` are modelled.** The VM ignored
  `StmtTry.is_star` entirely, so `except* ValueError as e` bound the bare
  `ValueError` where CPython binds a group, and a failing `gather:` task raised
  its bare exception out of `create_task` — catchable by a plain
  `except ValueError:` under `tyc run` and fatal under `tyc build && python`,
  from the same clean `tyc check`. PEP 654 is now implemented: the
  `ExceptionGroup` / `BaseExceptionGroup` constructors with CPython's
  auto-downcast, `.exceptions` / `.message` / `str()` / `repr()`, and `except*`
  splitting — every matching handler runs once with its own recursively-split
  subgroup, the unmatched remainder is re-raised, an unmatched bare exception
  propagates unwrapped, handler-raised exceptions are collected and combined,
  and `except* ExceptionGroup` is the same runtime `TypeError`. `TaskGroup`
  accumulates child failures and raises
  `ExceptionGroup('unhandled errors in a TaskGroup', [...])` from `__aexit__`.
  Not modelled, and documented as such in `docs/vm.md`: `.split()` /
  `.subgroup()` / `.derive()` as user-callable methods, `__context__` chaining
  between collected exceptions, and CPython's nested exception-group traceback
  rendering. Sequential execution also means the VM cannot cancel siblings, so
  a multi-failure `gather:` may report more members than CPython would.
- **Five `except*` / string-search divergences found by the pre-PR review are
  fixed**, each verified against a CPython 3.13 probe battery first: a naked
  `raise` inside an `except*` handler reconstitutes the original group
  (CPython's `_PyExc_PrepReraiseStar` merging) instead of propagating
  `''`-wrapped fragments; `await` on a failed `TaskGroup` task re-raises the
  task's exception instead of silently yielding `None` and running the rest of
  the body; `KeyboardInterrupt` / `SystemExit` escape `TaskGroup.__aexit__`
  bare (CPython's `_is_base_error` precedence) rather than grouped; group
  splits and constructors apply `BaseExceptionGroup.__new__`'s downcast rule
  per derived side — fixing `isinstance(e, Exception)` inside `except*` over a
  mixed group — and reject a `BaseExceptionGroup` nested in an
  `ExceptionGroup`; and the `str` search family no longer clamps a start
  beyond the string's length, so empty-needle searches past the end answer
  `-1` / `False` / `0` exactly as CPython.
- Relative imports resolve against the importing module's package (example apps
  running under `tyc run`: 0/15 → 6/15 of the `examples/apps/` projects).
- `model` defaulted fields reach the constructor; `Ok(value=…)` / `Err(error=…)`
  accept their keyword form.
- Inline `?` is expanded (the VM's chain omitted the pass entirely).
- `float` → `int` conversions are exact rather than saturating at `i64::MAX`;
  `sum(xs, start)` honours a positional start; incomparable values raise
  instead of comparing equal; `bytes` are ordered; `isinstance(True, int)` and
  `isinstance(x, object)` are `True`; string search methods honour
  `start` / `end`.
- `from module import *` binds the module's public surface.

### New diagnostics

- **`tyc::return_in_except_star`** — `return` / `break` / `continue` inside an
  `except*` handler. CPython rejects all three at *compile* time, so Typhon
  previously reported a clean `tyc check`, a successful `tyc build`, and wrote a
  `build/main.py` that could not be imported. The rule is replicated exactly: a
  jump bound to a loop declared inside the handler is legal (a jump in that
  loop's `else:` clause is not), nested `def` / `class` bodies are exempt, and
  the `try` body / `else:` / `finally:` are not part of the block. It also
  catches the desugared form of `?` inside an `except*` handler. A narrowing on
  already-crashing code — every program it rejects emitted Python CPython
  refused to compile.

### Language server

- **The single-file check no longer diverges from `tyc check`.** `tyc-db`
  carried two check pipelines meant to be interchangeable that had silently
  drifted: the Salsa-tracked one — used by `tyc repl` and by the LSP for any
  file outside a discovered workspace — skipped the comptime-literal
  substitution the project pipeline applies, so a correct program using
  `comptime let T: type = int` drew two unactionable squiggles in the editor and
  was refused by `tyc repl` while `tyc check` accepted it. There is now one
  pipeline body both entry points call, with the cross-module shape registry as
  the only differing parameter, so they cannot drift again. Pure relaxation.
- **The editor type-checks unsaved buffers, not stale bytes on disk.** The
  cross-module shape registry read every project file from the filesystem,
  actively overwriting the live buffer-backed inputs the server already held for
  every other open document — so adding a field in module A lit module B up red
  until A was saved.
- **Salsa incrementality restored.** `Setter::to` stamps the input as written
  before it inspects the new value, so re-uploading every project file's text on
  each check invalidated the whole project on every keystroke — typing latency
  was O(total project source). Writes go through one guarded `set_source_text`
  that compares first, and the three doc comments asserting the false
  "no-op when the value matches" premise, which is what hid the bug, are
  corrected.

### Review follow-ups (PR #360)

- **The introspection scratch directory is created private, atomically.** It
  was created with `create_dir` and chmod'd to `0700` afterwards, so under a
  permissive umask it briefly carried group- or world-writable permissions —
  a window in which a local user could drop a `json.py` for the introspection
  subprocess to import — and the chmod's result was discarded, so a failure
  silently left a permissive directory in service. The mode now goes to
  `mkdir(2)` itself (umask can only remove bits, and `0700` has none to
  remove), and the directory is verified private before use or else refused
  and removed.
- **A missing runtime dependency can no longer make the knob matrix green.**
  Without pydantic the harness drops the `model-extra` fixture to build-only
  and still counts it a pass, and CI installed pydantic with
  `continue-on-error`. The install now fails the job, and
  `TYC_REQUIRE_PYTHON=1` makes *any* reduced-coverage fixture fatal whatever
  the cause — the same silent-skip class the python and ruff gates close.
- **The editor's config caches key on content, not mtime.** Two `typhon.toml`
  saves inside one filesystem timestamp tick share an mtime, so an editor that
  sends no watched-file notification kept serving stale `off`/`warn`/`error`
  settings until the next write or a restart — editor and CI disagreeing about
  severity, which is what wiring the knobs up was meant to stop. Both the
  severity cache and its pre-existing lint-options twin now hash the file.

### Tooling / security

- **`tyc lsp` no longer executes arbitrary modules.** It kept its own venv
  discovery that ignored `TYC_NO_INTROSPECT`, had no dependency allow-list, and
  ran in the project root. `SECURITY.md` corrected.
- **`tyc lsp` honours the `[strictness]` severity knobs**, through the same
  rules the CLI uses (hoisted into `tyc-diagnostics`).
- **"Remove unused import" can no longer delete the wrong line.** The
  diagnostic's line indexes the preprocessed buffer while the edit lands in the
  editor buffer; the quick-fix now verifies that the line it is about to delete
  actually imports the name the diagnostic gives, and offers no edit rather
  than a wrong one.
- **A workspace path containing a space no longer disables the language
  server's project mode** (cross-module checking, venv introspection and
  `[strictness]` were all silently skipped, because the path was used
  percent-encoded).
- **`unused-import = "off"` works.** It was validated and then ignored.
- **`[python] target = "3.13t"` produces a valid PEP 440 `requires-python`**,
  unbreaking `uv sync` for the three free-threaded targets.
- **`map_pure` has the documented GIL and minimum-size guards.**
- `tyc::contains_secret_literal` recognises `PASSPHRASE`.
- comptime `int(float)` raises on out-of-range / NaN / infinity instead of
  folding a saturated constant into the artifact.
- A deeply-nested generated expression no longer overflows the stack.
- Symlink cycles under `src/` no longer hang the file collector.
- **`tyc fmt` no longer splits an unparenthesised walrus** (`if n := len(xs):`
  became `if n : = len(xs):`, destroying a working program in place).
- **A hand-written `src/X.py` no longer overwrites the Python compiled from
  `src/X.ty`** — the compiled output wins and the collision is warned about, so
  the shipped program is the one `tyc check` validated.
- **Build artifacts are written atomically**, so an interrupted build cannot
  leave a persistent 0-byte `build/main.py` that CPython runs with exit 0.

### Docs that ship inside the binary

`docs/cheatsheet.md` is `include_str!`'d into `tyc cheatsheet`, so everything in
it is something the tool actively teaches — and three of those things were
wrong, with nothing checking any of it.

- **The `## Concurrency` block did not parse**: it spelled `gather:` bindings
  with `let` and `go`, neither of which the grammar accepts there. Corrected,
  and the module-level `lazy import` moved out of it into its own section.
- **`lazy import pandas` emitted an *eager* import.** Only the
  `lazy import ALIAS = MODULE` form was recognised, so the PEP 810 spellings
  (`lazy import M`, `lazy import M as A`) had the `lazy` marker silently
  dropped — including the exact line the cheatsheet taught. Both now defer.
- **Prefix `frozen class X:` was taught on five pages**, including the one
  `tyc explain frozen_assign` prints, where it was the only example. The
  modifier is postfix (`class X frozen:`); the prefix form is a parse error.
- **`gather:` now accepts a trailing comment.** `gather:  # run concurrently`
  was a hard `tyc::parse` error because the header was matched by exact string
  equality — found by the new guard below while checking the corrected
  cheatsheet.

A new `shipped_docs` test extracts every snippet from the cheatsheet and runs
it through the real front end, and scans the docs and bundled skill for the
prefix-`frozen` spelling. This is the gate that was missing (R9).

### `tyc migrate`

The migrator produced `.ty` files that do not parse for most real modules. On a
sample of 16 CPython stdlib modules it now produces parseable Typhon for
**16 of 16**; the review measured 3 of 10.

- **`let` was injected into continuation lines** of a multi-line signature or
  call, so `name: str,` — a *parameter* — became `let name: str,`. The
  migrator now tracks bracket depth and leaves continuations alone (annotation
  rewrites such as `Optional[T]` → `T?` still apply there).
- **The closing `) -> T:` of a multi-line `def` header popped the function
  scope** the header had just opened, so none of that function's locals got
  their `let` / `mut` keyword.
- **Synthesised fields were over-indented** for a class with a docstring: the
  injection anchor is the docstring's last line, and the indent was derived
  from the anchor rather than recorded with the fields.
- **`impl X:` blocks were emitted with empty bodies** when a class's only
  method stayed in place, which lowers to a class with no suite.
- **The class-body/method partition was blind to docstrings**, so an indented
  line starting with `@` inside a class docstring was hauled out as a
  decorator, and a method whose signature spans lines had its closing `):`
  left behind.

### Parser

- **A soft keyword is a valid binding name.** `let match = re.match(...)`,
  `let type = ...` and `let case = ...` failed to parse: the statement-start
  lookahead after `let` / `mut` accepted only `TokenKind::Name`, so `let` fell
  through as an identifier. These are valid Python identifiers and Typhon is a
  superset. (Found while fixing the migrator — it is what made CPython's
  `dataclasses` migrate to an unparseable file.)
- **`gather:` accepts a trailing comment.**

### Source maps

- **`.py.map` records `.ty` lines, not preprocessed-buffer lines.** `tyc-emit`
  produced an `(out_line → preprocessed_line)` table and nothing composed it
  with a `preprocessed_line → ty_line` map, because none of the text passes
  ahead of `preprocess` produced one. A three-line file yielded a table running
  to 7, and the four lines of a `?` expansion mapped to four consecutive buffer
  lines rather than the one source line they came from — so `tyc trace`,
  `tyc debug --break`, `tyc ty` re-attribution and `[emit] traceback-remap`
  were all wrong for any file using `?`, `gather:`, a `with`-chain, `rescue`,
  pipes or typed unpack, which is most idiomatic Typhon.

  Every line-count-changing pass now has a `*_mapped` sibling returning its own
  table, and `tyc build` folds them into one composed map. Existing entry
  points keep their signatures — each is a thin wrapper over its mapped
  variant — so the VM, `tyc check` and the REPL were untouched. Where it was
  cheap, provenance is *per statement* rather than collapsed onto a block
  header: each `gather:` binding, each `with`-chain binding plus its success
  and `else` bodies, and each copy of a method distributed across a sealed
  union's variants map back to the one line the user wrote.

  The map format is unchanged (v2, `line_strategy: "table"`).

  Note the table is no longer monotonic in general, and correctly so: a
  `with`-chain copies its `else` body into each binding's guard, so those lines
  legitimately point back "early".

- **The map is keyed to the file on disk, not to the emitter's buffer.** With
  `[emit] format = true` the sidecar was built from offsets recorded *before*
  formatting, so any reflow shifted every later entry — worse the further into
  the file. Both stages move lines: the in-process normaliser collapses 3+
  blank-line runs and inserts PEP 8 blanks before top-level `def`/`class`, and
  `ruff format` wraps long calls and signatures. `tyc build` now diffs the pre-
  and post-format text and re-keys the table through the result.

  The alignment is a patience diff — exact common prefix/suffix, then
  unique-and-equal lines as anchors via a longest increasing subsequence,
  recursing into the gaps. A gap with no anchors (two adjacent statements the
  formatter both wrapped) is resolved by walking the two sides' non-whitespace
  bytes in lockstep, since reflowing only moves whitespace and adds or drops
  `(`, `)` and the magic trailing `,`. Any divergence that cannot be explained
  aborts to a proportional split, so a future formatter change can lose
  precision but never desynchronise the table.

- **Emit-side granularity is per clause, not per statement.** Only `emit_stmt`
  ever set an offset, so a sub-statement line inherited the *preceding*
  statement's — `case Square(s):` resolved to the `return` above it. `match`
  cases, `elif`/`else` clauses, `except` handlers, each decorator in a stack,
  and the `def`/`class` header now each record their own. (Ruff's
  `StmtFunctionDef.range` starts at the first `@`, so the header recovers its
  line from the name's range.)

- **A newline inside a token no longer shifts the rest of the table.** A
  triple-quoted docstring — or any literal the printer re-emits verbatim —
  reaches the output through `write`, which pushed no entry for the newlines it
  carried. The table came out shorter than the file it described and every
  entry after the literal named a line one too early, for the rest of the
  module. Four corpus files were affected. Found while building the format
  diff, which needs a sound table to index.

  **Invariant now held corpus-wide:** turning `[emit] format` on or off does
  not change what the map says a given Python statement means.

### Known open

- **Sub-*expression* attribution inside a reflowed call.** When `ruff format`
  wraps one call across ten lines, all ten name the statement's start line
  rather than the individual argument's. This is the only answer the v2 format
  can express — `line_strategy: "table"` is line-granular and the emitter
  prints the whole call as one output line, so there is exactly one offset to
  record. Identical to what `format = false` produces. Per-argument attribution
  needs a column-aware format and a byte-offset table from the printer.
- **`for` / `while` / `try` `else:` and `finally:` headers** carry no AST node
  with a range, so they keep the preceding statement's offset. They are never
  traceback frames.
- **`tyc::` diagnostics still report preprocessed-buffer lines** in the known
  `impl Alias:` distribution case. The tables needed to fix it now exist but
  are not yet wired into the diagnostic path.

### Performance

- **The perf-gate baseline is re-recorded at 27 ms** (was 14 ms at the start of
  this branch, 23 ms after the first re-record). The final ~4 ms comes from the
  pre-PR review remediation: the shared lexical mask's f-string spec-mode
  tracking, the compound-header comment slicing, and per-clause source-map
  offset recording — each measured, linear in file size, and
  correctness-motivated. Recorded at idle; the +20% threshold and 5 ms
  absolute slack are unchanged.
- **The previous re-record, for the record:** The
  correctness work in this entry adds real per-module analysis: instance-attribute
  type checking on every assignment, reverse-MRO field ordering, the read-view
  lattice, the coinductive assignability cycle guard, the post-emit parse gate,
  `except*` control-flow validation, the invariant re-check on generic calls,
  and the source-map line tables. Measured attribution on the gate corpus:
  `except*` validation ~1 ms, the post-emit parse gate ~2 ms, the source-map
  tables ~1 ms, the narrowing invalidation ~0 ms (it short-circuits on the
  common module that declares no `global`), and the remainder spread across the
  type checker. Nothing quadratic was introduced — every addition is linear in
  file size.

## 1.0.0-alpha.6 — 2026-07-21 — maintenance: dependency wave, secret-lint keywords & release-pipeline hygiene

A maintenance release on top of alpha.5, driven by the
[2026-07-20 release-readiness review](docs/release-readiness-2026-07-20.md):
it carries the July Dependabot wave safely across the `toml` 0.8 → 1.x
major (fixing the one regression that bump introduced before it could
ship), widens the secret-name lint's keyword table, and lands a round of
release-pipeline, docs, and repo hygiene. **No new syntax, and no
previously-*correct* program changes behaviour** — the only
diagnostic-surface change is warn-level (`tyc::contains_secret_literal`
fires on six more secret-shaped name patterns).

- **Secret-name detection: six more high-risk keywords.** `API_TOKEN`,
  `APITOKEN`, `API_SECRET`, `APISECRET`, `API_PASSWORD`, and `APIPASSWORD`
  are explicitly registered in the `tyc::contains_secret_literal` keyword
  table (`tyc-analyse`) and the `tyc build` secret-suffix scan — placed
  ahead of their shorter substrings so alpha.4's longest-first matching is
  preserved. Squashed acronyms like `APITOKEN = "…"` no longer evade the
  case-boundary heuristics. The two consumers now share a single
  `tyc_analyse::SECRET_NAME_KEYWORDS` table (doc-commented with the
  longest-first invariant), closing off the copy drift that has bitten
  twice before.
- **toml 1.x compatibility: venv-introspection allow-list.** The
  `[dependencies]` / `[dev-dependencies]` allow-list reader in `tyc-venv`
  now parses `typhon.toml` through the serde document path
  (`toml::from_str`). With the toml 1.x crate, `str::parse::<toml::Value>()`
  parses a single TOML *value* rather than a document, which silently
  emptied the allow-list — caught by the crate's regression test during the
  0.8 → 1.1 dependency bump, before any release shipped with it.
- **Dependency refresh.** `toml` 0.8.23 → 1.1.3 (major), `bitflags`
  2.11.1 → 2.13.0, `memchr` 2.8.2 → 2.8.3, `bstr` 1.12.1 → 1.13.0; the
  SHA-pinned GitHub Actions move to their current majors (`checkout` /
  `setup-node` v7, `upload-pages-artifact` / `deploy-pages` v5) — every
  bumped pin verified against its upstream tag during the review.
- **Release workflow: artifact download re-pinned to the v4 line** (matching
  `upload-artifact@v4.6.2`) — a Dependabot bump had moved only the download
  half to v8, leaving the release pipeline on an unverified cross-major
  artifact pairing. Both halves should be bumped together, with a
  pre-release dry-run tag, in a deliberate follow-up.
- **Docs-site accessibility polish** (keyboard focus states,
  reduced-motion support) and a desugar-path allocation reduction
  (`module_level_bound_names` borrows instead of allocating owned strings).
- **Repo hygiene:** the case-colliding `.Jules/` directory (which broke
  fresh checkouts on case-insensitive filesystems — macOS and Windows) is
  merged into `.jules/`; `docs/diagnostics/README.md` now indexes all 87
  diagnostic pages (20 were missing, including the nine alpha.5 advice
  lints); the bundled skill's `DIAGNOSTICS.md` gains the four v0.13.0
  footgun lints it omitted (`mutable_default_param`, `is_literal_comparison`,
  `incompatible_override`, `loop_closure_capture`) and its stale
  "current release" strings are refreshed to alpha.5.

## 1.0.0-alpha.5 — 2026-07-09 — VM performance Tier 1, `[optimise]` profile, perf-advice lints & free-threading wave

A performance-focused release on top of alpha.4, landing the first tier of
the VM performance plan alongside a project-wide `[optimise]` dial, a new
`tyc::perf_*` advice-lint family, a free-threading parallelisation wave, and
native PEP 810 lazy imports on 3.15 targets. **No new syntax, and no
previously-*correct* program changes behaviour** — every rewrite here is
opt-in (`[optimise]`, `auto-parallel`, `auto-parallel-reductions`,
`parallel-backend`) or advice-only (the seven new lints), and the VM's
representation change preserves CPython's exact arbitrary-precision integer
semantics.

- **VM performance: Tier 1 representation and dispatch tuning (`tyc run`).**
  `Value::Int` now wraps a `VmInt` two-representation integer — any value
  that fits `i64` is stored inline (`Small`), only overflowing to a
  reference-counted `BigInt` (`Big`) — so integer arithmetic on the common
  path no longer allocates, while CPython's exact arbitrary-precision
  semantics (floor-div/mod sign rules, `2 ** 100`, big-int↔float
  comparison, numeric int/float/bool dict-key collapse) are preserved
  exactly. A per-class resolved-method cache (negative results included)
  means repeated `find_method` misses don't re-walk the base chain, and a
  direct `obj.method(args)` dispatch path for user instances skips the
  intermediate `BoundMethod` allocation (Tier 1a). Functions with no
  `global`/`nonlocal` declarations and no captured closure variables now
  resolve locals to a fixed slot computed once at function-definition time
  instead of a `HashMap` lookup on every read/write (Tier 1b). Measured
  cumulative effect on the VM performance plan's corpus: a 3M-iteration
  `while`-accumulator loop drops 2168ms → ~670ms, object-construction- and
  method-call-heavy code 733ms → ~575ms, `fib(27)` 569ms → ~430ms, and
  dict-writes-plus-list-comprehension 387ms → ~240ms (`tyc build` +
  CPython 3.13 on the same benchmarks: 273ms / 189ms / 68ms / 85ms
  respectively, unchanged). The VM still wins on startup (~21ms vs
  ~38ms). VM↔CPython output parity is unchanged throughout.
- **`[optimise]` config section + `tyc build -O`.** A single project-wide
  dial: `[optimise] level = 0` (default) leaves every optimisation knob at
  its own default; `level = 1` flips the *default* of `auto-memoise`,
  `auto-gather`, `auto-parallel`, and `pgo-memoise` to `true`. An explicit
  `[strictness]` entry for any of those four always wins over the
  level-derived default, so a project can opt into `level = 1` and still
  keep one knob off deliberately. `tyc build -O` / `--optimise` (alias
  `--optimize`) applies `level = 1` for a single invocation without
  editing `typhon.toml`; it overrides a config `level = 0` but, like the
  file-level `level` itself, never overrides an explicit `[strictness]`
  setting.
- **New performance-advice lint family.** Six advice-level `tyc::perf_*`
  lints plus `tyc::lazy_import_opportunity` — all on by default, gated by
  `[strictness] suggest-perf`, surfaced by `tyc check` / `tyc build` and
  live in the editor (the LSP), exactly like `tyc::gather_opportunity`:
  `perf_membership_in_loop` (a linear `in` scan of a loop-invariant `list`
  in an `if`/`while` condition → build a `set` once outside the loop),
  `perf_list_shift_in_loop` (`list.insert(0, …)` / `list.pop(0)` in a loop
  → `collections.deque`), `perf_str_concat_in_loop` (`s += …` on a `str`
  in a loop → collect a `list[str]` and `"".join(...)`),
  `perf_sort_in_loop` (`sorted(x)` / `x.sort()` of a loop-invariant `x` in
  a loop → sort once, or `heapq`), `perf_sorted_first` (`sorted(...)[0]` /
  `[-1]` → `min` / `max`), `perf_keys_membership` (`k in d.keys()` →
  `k in d`), and `lazy_import_opportunity` (a module-level `import X` used
  only inside function bodies → `lazy import`). Detectors live in the new
  `tyc-analyse/src/perf.rs`; each fires only on unambiguous local AST
  evidence (annotated receiver types, loop-invariance proofs) so the
  example/stress corpus stays advice-noise-free. Advice only — the
  accepted surface is unchanged. Each code ships a
  `docs/diagnostics/<code>.md` page and a `tyc explain` entry. The Python
  3.13 stdlib top-level module table now lives once in `tyc-analyse`
  (`is_stdlib_top_level`), shared by `tyc::stdlib_module_shadow` and
  `tyc::lazy_import_opportunity` so the two checks can't drift.
- **Free-threading parallelisation wave.** For projects that target
  free-threaded Python (`[python] free-threaded = true`):
  - **Widened `auto-parallel` comprehension shapes** (semantics-preserving).
    The `[strictness] auto-parallel` rewrite now handles, in addition to the
    baseline `[f(x) for x in xs]`: **filters** `[f(x) for x in xs if COND]`
    (a pure `COND` runs sequentially in the map's source list, the pure
    element map runs in parallel); **multi-argument calls**
    `[f(x, k) for x in xs]` where the extra arguments are literals or
    `let`-bound loop invariants (a `mut`-bound name is never captured); and
    **nested pure calls** `[g(f(x)) for x in xs]`. Applies to list, set, and
    dict comprehensions. Every widening is sound because the element, its
    captured arguments, and the filters are all side-effect-free.
    (Cross-module pure callees are **deferred** — see the type-system
    frontier.)
  - **Integer accumulator-loop reductions** (`[strictness]
    auto-parallel-reductions = true`, which also requires `auto-parallel`). A
    `for x in ITER: total += EXPR` loop with a **`mut total: int`** accumulator,
    a pure `EXPR`, and an invariant `ITER` folds into `total +=
    sum(typhon_runtime.parallel.map_pure(lambda x: EXPR, ITER))`. Integers only
    — integer addition is associative/commutative and Python ints are exact, so
    parallel partial sums are identical; **floats are never rewritten**
    (reordering IEEE-754 addition changes the result). The accumulator's
    `mut NAME: int` declaration is resolved **within the loop's own scope**
    (the enclosing function, or module scope), never against a same-named
    binding in another function — so an `int` accumulator in one function can
    never make a same-named `float` accumulator elsewhere eligible. The
    rewrite also suppresses itself when user code binds the name `sum`
    anywhere visible to the loop (module scope or the enclosing function,
    parameters included), since the emitted bare `sum(...)` call would
    otherwise resolve to the user binding instead of the builtin. And because
    `map_pure` materialises `list(ITER)` before evaluating a single element,
    the iterable must be provably bounded and effect-free to materialise — a
    `list`/`tuple`/`set` literal, a bare name annotated `list[...]` /
    `tuple[...]` / `set[...]` / `frozenset[...]` in the loop's scope, or a
    direct builtin `range(...)` call (parallelising a `range` loop
    materialises the range, an inherent cost of the map-based design); call
    results, unannotated names, and generators never rewrite, so an unbounded
    iterator can't turn a first-element exception into a hang, and a stateful
    iterator's side effects can't run past where the sequential loop stopped.
    The `tyc::parallel_opportunity` advice mirrors every one of these
    conditions, so it only ever names loops the rewrite would actually
    transform.
  - **`tyc::parallel_opportunity`** — new advice lint (severity Advice, on by
    default, gated by `[strictness] suggest-parallel`). Fires only under
    `free-threaded = true` on a comprehension / integer accumulator loop that
    *would* be rewritten if the relevant knob were on, or a `float` accumulator
    loop that matches every reduction condition except the required `int`
    annotation.
  - **`tyc::shared_mut_across_tasks`** — new advice lint (same gating). Flags a
    `go`-spawned same-module function that writes module-level mutable state (a
    `global` assignment or a write to a module-level `mut` binding), which under
    free-threaded Python races with the spawner.
  - **Interpreters backend** — `[strictness] parallel-backend = "interpreters"`
    bakes a `_BACKEND` constant into the generated `typhon_runtime/parallel.py`
    and makes `map_pure` try a PEP 734 `concurrent.futures.InterpreterPoolExecutor`
    (Python 3.14+), falling back **transparently** to the thread pool on
    `ImportError` / `AttributeError` (older runtimes) or when the mapped
    function can't be pickled across the interpreter boundary: the helper
    probes `pickle.dumps(fn)` *before* creating a pool, so an unshareable
    callable — whose pickling raises `PicklingError` / `AttributeError`, not
    just `TypeError` — falls back cleanly instead of crashing, while
    exceptions raised *by* the mapped function inside a worker still
    propagate exactly as the thread path propagates them. The lambdas the
    auto-parallel rewrites emit never pickle, so rewritten call sites always
    run on the thread pool under this backend today; the interpreters pool
    benefits hand-written `map_pure` calls passing top-level named functions.
    Order is preserved on every path; the default `"threads"` backend is
    behaviourally unchanged.
  - Wiring mirrors the `tyc::perf_*` family: diagnostics registration + doc
    pages (`docs/diagnostics/parallel_opportunity.md`,
    `shared_mut_across_tasks.md`) + `tyc explain` entries + `LintOptions` fields
    + `tyc check` / `tyc build` / LSP surfacing. The two lints are silent across
    the example / stress corpus by construction (it never sets `free-threaded`).
    New rewrites live in `tyc-analyse/src/parallel.rs` (widened) and
    `tyc-analyse/src/reductions.rs` (new); the lints in
    `tyc-analyse/src/parallel_lints.rs` (new).
- **Native PEP 810 lazy imports on Python 3.15 targets.** `3.15` and
  `3.15t` become accepted `[python] target` values. When a project targets
  one, `tyc build` lowers `lazy import ALIAS = MODULE` to the native
  `lazy import MODULE as ALIAS` statement CPython 3.15 ships (PEP 810),
  instead of the `typhon_runtime.lazy.lazy_import` helper call. The
  lowering reuses the same `import MODULE as ALIAS` rewrite the VM /
  check paths already run (`expand_lazy_lets` + the main preprocessor),
  then stamps the `lazy ` keyword onto the emitted line as a post-emit
  pass that runs *after* the formatter (the vendored/`$PATH` ruff can't
  parse the native keyword yet). A project whose only runtime-touching
  feature was `lazy import` no longer ships a generated `typhon_runtime/`
  package on a 3.15+ target. **3.13 / 3.14 output is byte-for-byte
  unchanged** (the helper-call lowering is retained below the 3.15 gate),
  and `tyc check` / `tyc run` / the REPL are unaffected. `lazy from …
  import` stays rejected (Typhon keeps the single `lazy import` surface
  for now). If `[checker] external = "ty"` is enabled on a 3.15 target,
  run it with a PEP 810-aware `ty`.
- **Docs corrections.** `docs/vm.md`'s Performance section no longer
  claims the VM "hits roughly CPython 3.13 speed" — it now states the
  measured reality against `tyc build` + CPython 3.13: **~5–18× slower**
  (startup-adjusted) before this release's Tier 1 work, **~3–14×
  startup-adjusted / ~2.7–6× end-to-end** after it, with the VM winning
  on startup latency throughout. A new `docs/vm-performance-plan.md`
  documents the measured baseline and Tier 1 outcome tables, the four
  architectural cost centres, and the tiered plan (Tier 1
  representation/dispatch tuning — landed above; Tier 2 bytecode
  compilation; Tier 3 type-directed specialization) driving future work.

## 1.0.0-alpha.4 — 2026-07-08 — post-alpha.3 hardening: H5 soundness, secret-detection correctness & supply-chain hygiene

A focused hardening release on top of alpha.3. It closes the **one HIGH
finding the release-readiness review deferred** (H5 — scope-blind class
unification), corrects the secret-name diagnostic's longest-first matching,
and finishes the release-engineering hygiene the alpha.3 review opened
(SHA-pinned GitHub Actions, a pre-release-aware installer), on top of a
round of dependency and security-advisory bumps. **No new syntax, and no
previously-*correct* program changes behaviour** — like the alpha.2
diagnostics, the H5 fix is a conservative narrowing that only rejects
programs passing a provably-different-shaped class across a module boundary.

### Fixed

- **H5 — scope-blind class unification closed at the declaration boundary.**
  The v0.15.0 qualified ↔ bare tail-unification let a *locally declared*
  class satisfy a same-named class from another module (a user
  `class Response:` type-checked into an `httpx.Response`-typed slot, and
  vice versa) — the one HIGH finding `RELEASE_READINESS_REVIEW.md` deferred.
  `is_assignable` now refuses that unification when the bare side names a
  class declared in the module being checked and the qualified side's
  declaration — resolved through its **exact** module key, never the
  ambiguous reverse scan that sank the first fix attempt — has a different
  shape. The guard is evidence-gated and degrades to the previous permissive
  unification on any uncertainty (unresolvable module, unknown shape,
  facade re-export with an equivalent shape, interfaces, bare names of
  unknown provenance such as provider return types), so the
  example/stress corpus is byte-identically unchanged (49 example targets
  green / 132 intentional-negative stress fixtures). Four regression tests
  cover both rejection directions, the facade-equivalence carve-out, and
  the unknown-provenance carve-out. Like the alpha.2 diagnostics, this is
  a conservative narrowing: it only rejects programs that pass a
  provably-different-shaped class across the boundary.

- **Secret-name diagnostics match longest-first.** The keyword tables
  behind the `contains_secret_literal` / secret-name checks (in both
  `tyc-analyse` and the `tyc build` secret-suffix scan) ordered the bare
  `KEY` ahead of `APIKEY`, so a name like `KEY_APIKEY` matched the shorter
  `KEY` and reported the less-specific suffix. `APIKEY` now precedes `KEY`,
  restoring the intended longest-first heuristic; regression tests assert
  `secret_suffix("KEY_APIKEY") == "APIKEY"`.

- **GitHub Actions are SHA-pinned.** Every third-party action across the
  five workflows is pinned to a full commit SHA (version noted in a
  trailing comment; Dependabot's `github-actions` ecosystem keeps the pins
  fresh), closing the remaining supply-chain item from the alpha.3 review.
  A new dispatch-only `normalize-release-flags` workflow retro-flags
  hyphenated release tags (v1.0.0-alpha, v1.0.0-alpha.2) as pre-releases —
  to be run once after the installer fix below is on `main`.

- **Installers resolve the newest release including pre-releases.** `install.sh` and
  `install.ps1` resolved "latest" via GitHub's `/releases/latest` API, which excludes
  pre-releases — so once v1.0.0-alpha.3 (correctly) shipped with `prerelease: true`, a
  default install silently fetched the older v1.0.0-alpha.2 binaries. Both scripts now
  query the release list (`/releases?per_page=1`, newest first, pre-releases included).
  This completes the installer leg of the alpha.3 release-process fix pair
  (`RELEASE_READINESS_REVIEW.md`). The manual-download links in `docs/install.md` and
  the docs-site installation page now point at the full releases list for the same
  reason.

### Changed

- **Docs-site container components gain equitable focus-within styling.** The
  Starlight custom CSS now renders a consistent focus ring on container
  components when a descendant is focused (`:focus-within`), matching the
  keyboard-focus treatment introduced in v0.15.1. Presentation-only; no
  language, compiler, or emitted-runtime change.

### Security

- **Dependency & advisory bumps.** Compiler crates: `crossbeam-epoch`
  0.9.18 → 0.9.20 (RUSTSEC-2026-0204), `regex` 1.12.3 → 1.12.4, `memchr`
  2.8.0 → 2.8.2, `compact_str` 0.9.0 → 0.9.1. Docs-site: `astro`
  5.18.1 → 5.18.2, `eslint` 10.4.1 → 10.6.0. No source changes accompany
  these; `cargo-deny` (advisories / licences / sources) stays green.

## 1.0.0-alpha.3 — 2026-07-03 — release-readiness remediation: licensing, packaging & robustness

A full-codebase release-readiness review (`RELEASE_READINESS_REVIEW.md`) and the
fixes it drove — the release-engineering and robustness counterpart to alpha.2's
soundness sweep. **Licensing & packaging** close the gaps that would block a
clean public release: a repository-root MIT `LICENSE`, the upstream Ruff MIT
notice vendored alongside the fork, `SECURITY.md` / `CONTRIBUTING.md` /
Dependabot, and release-workflow hygiene (pre-release tags are flagged as such;
auto-tag is gated on green CI). **Compiler & VM** fixes remove three
diagnostic-reporting and complexity bugs — identical errors at distinct
locations are all reported now, nested-generic assignability is linear again
(not O(2^depth)), and four more flow-narrowing invalidation holes are closed —
plus six VM ↔ CPython parity gaps (cyclic-value comparison, `str.find`
character offsets, in-place list `+=`, float `%` / `//` sign & zero-division,
broken-pipe `print`, `json.dumps` key coercion). **Tooling** hardens the LSP
(256 MiB stack) and formatter (atomic writes), adds a `TYC_NO_INTROSPECT`
kill-switch and Windows venv discovery, and finally wires up the
`[strictness] exhaustive-match` knob. **No new syntax.** The four flow-narrowing
fixes are conservative widenings that only affect programs relying on a
previously-*unsound* narrowing; the positive corpus (`examples/`) stays clean
and the `stress/` negative-fixture counts are unchanged, so no
previously-*correct* program changes behaviour.

### Licensing / packaging

- **Added the missing licenses.** A repository-root MIT `LICENSE`, the upstream
  Ruff MIT notice at `tyc/vendor/LICENSE` (© 2022 Charlie Marsh), and a copy under
  `editors/vscode/`. Release archives now pack both `LICENSE` and `LICENSE-ruff`
  unconditionally (a missing file fails the release instead of being skipped).
- **Community/security scaffolding.** New `SECURITY.md` (with the trust model),
  `CONTRIBUTING.md`, and `.github/dependabot.yml` (github-actions / cargo / npm).
- **Release hygiene.** Alpha/pre-release tags are now published with
  `prerelease: true` (derived from a `-` in the tag) instead of carrying the
  "Latest" badge, and auto-tag only fires after CI succeeds on the commit
  (`workflow_run` gate) so an untested merge can't auto-publish binaries.

### Compiler / VM fixes

- **Type checker: identical errors on different lines are all reported.** The
  module-level diagnostic dedupe keyed on `(code, message)` only, so the second
  (and every later) occurrence of an identical mistake at a *different* source
  location was silently swallowed — e.g. two `add(1)` calls each missing the
  same required argument produced a single error, and the survivor's location
  was the only one shown (`tyc check` and the LSP both under-reported). The
  dedupe key now includes every label span. The one case identical messages at
  different offsets must still collapse — sealed-union `impl Alias:`
  distribution, which byte-duplicates a method body once per variant (B24) —
  is preserved by remapping spans inside a synthetic distributed copy onto the
  first block before keying (the preprocessor's recorded
  `impl_distributed_lines` is now threaded through
  `check_module_with[_imports]`), so a 10-variant union still reports one
  diagnostic, not ten. The same hole existed in the resolver/CLI dedup
  (`dedup_vec`), which keyed on the *first* label only — a multi-label
  diagnostic like `immutable_assign` shares its first label (the declaration)
  across every offending site, so `x = 2` and `x = 3` against one `let x`
  reported a single error; it now keys on every label span. Corpus counts are
  unchanged (`examples/` 48/48 clean, `stress/` 951 pass / 132 intentional
  negatives).
- **Type checker: nested-generic assignability is no longer exponential.** The
  invariant-container check used `assignable(a,b) && assignable(b,a)`, doubling
  the recursion at every level (O(2^depth)); a deeply-nested annotation like
  `list[list[…list[int]]]` could hang `tyc check` / the LSP. A single-pass
  `types_equivalent` with identical semantics makes it linear (depth-28 check:
  5.4 s → 7 ms).
- **VM: cyclic values no longer abort the process.** `Value::py_eq` / `py_cmp`
  recursed without bound on self-referential containers, overflowing the native
  stack (`a=[]; a.append(a); b=[]; b.append(b); a == b`). They are now
  depth-guarded with an `Rc::ptr_eq` identity fast-path.
- **VM: `str.find` / `rfind` / `index` / `rindex` return character offsets**, not
  byte offsets — so `s[s.find(x):]` is correct on non-ASCII text.
- **VM: augmented assignment on a list mutates in place** (`b = a; b += [x]` and
  `self.items += [x]` now match CPython's `list.__iadd__`).
- **VM: float `%` follows the divisor's sign**, and float `//` / `%` by `0.0`
  raise `ZeroDivisionError` instead of returning `inf` / `nan`.
- **VM: `print` tolerates a broken pipe** (clean exit on `tyc run app | head`
  instead of a Rust panic).
- **VM: `json.dumps` coerces scalar dict keys to strings** (valid JSON;
  `{1: "a"}` → `{"1": "a"}`).
- **Type checker: flow-narrowing invalidation holes closed.** Four cases where a
  narrowing was unsoundly carried past the point it could still hold: (1) an
  `except` handler is now checked with narrowings widened to declared types (the
  `try` body may have raised before establishing them); (2) a variable
  reassigned inside a loop body is widened before the body is checked, so a read
  at the top of a later iteration isn't treated with the stale pre-loop type;
  (3) a call in an assignment RHS (not just a bare-call statement) invalidates a
  narrowing on a module global it may reassign via `global`; (4) a bare
  method-call statement (`self.reset()`) invalidates attribute narrowings rooted
  at its receiver. Each is a conservative widening that only affects programs
  relying on the previously-unsound narrowing; the example corpus is unchanged.

### Tooling / LSP

- **LSP reserves a 256 MiB stack** (matching the CLI), so deeply-nested input
  can't overflow the tokio blocking-pool stack and kill the language server.
- **`tyc fmt` writes atomically** (temp file + rename), so a crash mid-write can
  no longer truncate a source file.
- **`TYC_NO_INTROSPECT`** disables venv dependency introspection in the CLI and
  LSP — a kill-switch for the "opening a project imports its dependencies" trust
  boundary (documented in `SECURITY.md`).
- **Windows venv discovery** now probes `.venv\Scripts\python.exe` and
  `python` / `py`, not just the Unix `.venv/bin/python` and `python3`.
- **`[strictness] exhaustive-match`** is now actually applied — `"warn"` demotes
  `tyc::non_exhaustive_match` to a warning and `"off"` drops it (previously the
  validated knob silently did nothing).

### Diagnostics / docs

- **Diagnostic doc URLs** point at resolvable GitHub docs paths
  (`github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/<code>.md`) instead
  of the never-deployed `typhon.dev` — the compiler's miette `url(...)`
  deep-links, every `docs/diagnostics/*.md` footer, the docs-site pages, and the
  bundled `typhon` skill now all use the resolvable path.
- **Four diagnostics gained doc pages + `tyc explain` entries**
  (`empty_collection_no_annotation`, `freeze_not_freezable`,
  `newtype_invalid_base`, `typing_alias_in_annotation`), completing the catalog.
- **Bundled skill + reference docs refreshed for v1.0.0-alpha.3** — the embedded
  `typhon` skill (and its vendored `.claude/skills/typhon/` copy) carry the
  alpha.3 release banner, the `TYC_NO_INTROSPECT` env-var kill-switch, and the
  repointed diagnostic URLs; `docs/configuration.md` documents `TYC_NO_INTROSPECT`.
- **Docs corrections:** stale "current release" pointers (`docs/install.md`,
  `docs/long-term-plan.md`), the README quickstart (`cd myapp`), the docs-site
  install page (pre-built-binary path + correct Rust floor), the emit config page
  (`class-default = "pydantic"` is rejected, not accepted), examples index
  (`60-rescue-boundaries`), and the VS Code grammar (dropped the non-existent
  `val` / `var` / `Option` / `Some` keywords; corrected constant and
  keyword-argument highlighting so kwargs are only styled inside call parens;
  added an Install section).

## 1.0.0-alpha.2 — 2026-06-29 — type-checker soundness sweep + VM parity

The remediation of the [2026-06-28 adversarial pre-release review](docs/adversarial-review-2026-06-28.md):
a sweep of type-checker **soundness** holes, **false positives** on idiomatic
code, **VM ↔ CPython** parity gaps, and parser / config / crash robustness — plus
three new conservative diagnostics (`tyc::not_a_context_manager`,
`tyc::raise_non_exception`, `tyc::frozen_inheritance_conflict`). The headline
soundness fixes close two silent-wrong clusters on everyday code: flow narrowing
of a **non-local** place (global / instance field) is now invalidated across an
intervening call or alias write, and short-circuit narrowing (`x is not None and
x.method()`) no longer false-positives on the canonical Python null-check idiom.
**No new syntax, and no previously-*correct* program changes behaviour.** Unlike
the purely-additive releases before it, this one does narrow the accepted surface
in one direction: the three new diagnostics reject programs that already crashed
at runtime — `raise 42` / raising a plain dataclass, an invalid local `with`
subject, and mixed frozen/non-frozen dataclass inheritance type-checked clean
before but raised at import/run, and now surface as build-time errors instead. A
program that type-checked clean *and ran correctly* on `v1.0.0-alpha` is
unaffected; if you have code that relied on one of those runtime-crashing shapes,
expect a new (correct) diagnostic. The full positive corpus (`examples/` +
`examples/apps/`) type-checks clean and emits runnable Python (the `stress/`
tree includes deliberately-negative cases and is not a clean-build gate);
`cargo test --workspace`, `cargo clippy -D warnings`, and `cargo fmt --check` all
pass. As an alpha, the surface syntax remains *not yet frozen*.

### Added

- **`tyc::not_a_context_manager`** — a `with` / `async with` whose subject is a
  local class lacking the protocol (`__enter__`/`__exit__`, or
  `__aenter__`/`__aexit__`) is rejected at check time instead of crashing.
  Stdlib/third-party CMs and `@contextmanager` factories stay permissive.

### Fixed

- **Calling an instance with a user `__call__` is typed as that method's
  return type**, not the class — closing a soundness hole (`let r: Adder =
  a(5)` accepted) and a false positive (the correct `let r: int = a(5)`
  rejected).
- **Nested `def` references are checked against a declared `Callable`.** A
  closure returned/assigned where a `Callable[[int], str]` was promised is now
  rejected when its real signature differs (was typed `Unknown`).

### Docs

- Clarified the `as!` checked-cast contract: `Callable` signatures,
  user-defined generic classes, and abstract collection types
  (`Sequence[X]`, …) verify only the erased origin at runtime (generics are
  erased in CPython); the VM enforces the same recursive check as the build
  path (no longer an identity pass-through).

- **`match` or-pattern captures are typed as the union of alternatives.**
  `case A(n) | B(n)` over `A | B` bound `n` from the first arm only; it now
  yields `A.x | B.x`, so a value matching a later arm can't be used at the
  wrong type.
- **`list[T] += rhs` checks the RHS element type** (`xs: list[int]; xs +=
  ["bad"]` is rejected), and **dict-comprehension key/value expressions are
  checked** against the annotated `dict[K, V]`.

- **Tuple-unpack targets are typed.** `for k, v in d.items()` and
  `let a, b = pair()` bound each slot to `Unknown`; they now destructure the
  element `tuple[K, V]`, so passing a `str` key into an `int` parameter is
  caught instead of crashing at runtime.
- **`match` star/double-star captures are typed.** `case [a, *rest]` binds
  `rest` to `list[T]` and `case {"k": v, **rest}` binds `rest` to `dict[K, V]`
  (were `Unknown`), so `rest.upper()` is now rejected.
- **Slice reads are typed as their container** (`list[T][a:b]` → `list[T]`,
  `str[a:b]` → `str`), and **subscript assignments are checked** against the
  element/value type (`data[0] = "x"` / `data[0:1] = ["x"]` into a `list[int]`,
  `d[k] = "x"` into a `dict[str, int]` are rejected). All were silent
  corruptions before.

- **`raise <non-exception>` is rejected at check time** (new
  `tyc::raise_non_exception`). `raise 42` and `raise Problem(...)` (a plain
  dataclass) type-checked clean and then crashed with CPython's
  `TypeError: exceptions must derive from BaseException`. The check is
  conservative — only literals and locally-defined classes with a fully-known
  non-exception ancestry fire; builtin/imported/venv-introspected exceptions
  (e.g. `fastapi.HTTPException`) and `Exception` subclasses stay permissive.
- **Parameter default values are type-checked against their annotation.**
  `def f(n: int = None)` / `= "z"` crashed at runtime; now rejected, while
  `int? = None`, `int | None = None`, and `float = 0` stay valid.
- **`ClassVar` fields are excluded from the constructor signature.** Passing
  one as a kwarg (`Config(DEFAULT_PORT=…)`) crashed at runtime; it's now
  rejected, and the field stays accessible as a class attribute.
- **Over-deep relative imports are flagged correctly** (off-by-one fix): a
  depth-0 `from .x` and a depth-2 `from ...x` reach above the package root and
  crash the emitted Python; both are now caught while in-bounds `from .sibling`
  still passes.

- **`bytes %`-formatting (PEP 461) is accepted and runs.** `b"%d items" % 5`
  and `b"%d-%s" % (5, b"x")` were rejected at check time as
  `operator_type_mismatch`; the `%` carve-out now covers `bytes` (result
  `bytes`) like `str`, and the VM implements `bytes.__mod__` so `tyc run`,
  compiled CPython, and reference CPython all agree.
- **`isinstance()` now narrows an attribute target.** `if isinstance(b.v, int):
  return b.v` was wrongly rejected — only bare names narrowed. Attribute paths
  now narrow through the same machinery as `is None`, which already resets on
  reassignment.
- **Exhaustive `match` with an or-pattern over a literal union / bool no longer
  fires a spurious `missing_return`.** `case "red" | "green":` /
  `case True | False:` are recognised as covering their alternatives.
- **Bare `Final` / `ClassVar` annotations (PEP 591) infer their type from the
  value** instead of failing with `type_mismatch`.
- **`frozen` / non-`frozen` dataclass inheritance is rejected at check time**
  (new `tyc::frozen_inheritance_conflict`). The combination type-checked clean
  but the emitted module crashed on import with CPython's `TypeError: cannot
  inherit frozen dataclass from a non-frozen one` (both directions). Only
  in-module dataclass bases are compared, so external/non-dataclass bases are
  unaffected.
- **Module-level `lazy let` of a primitive is transparent under all
  operators.** The emitted `_LazyValue` proxy only forwarded attribute access,
  so `VALUE + 1`, `VALUE > 10`, `range(VALUE)`, `NAME + " world"` crashed the
  compiled program (while the VM ran). The proxy now forwards arithmetic,
  reflected, comparison, bitwise, unary, conversion, index and membership
  dunders; laziness is preserved.
- **`await` inside a `gather:` binding (and `go await …`) no longer emits
  crashing CPython.** `a = await fa()` lowered to `create_task(await fa())`,
  raising `TypeError: a coroutine was expected`; the redundant leading `await`
  is now stripped before wrapping.
- **`class!` subclass of an in-module field-bearing base constructs
  correctly.** Its synthesised `__init__` accepted only its own fields and
  opened with a no-arg `super().__init__()` that hit the base's field-requiring
  constructor and raised `TypeError`; the constructor now accepts and assigns
  the inherited fields directly.
- **Emitted `.pyi` stubs keep the `@dataclass` decorator** so consumers'
  type-checkers synthesise `__init__` and accept correct keyword construction
  (previously stripped, which made every stubbed dataclass reject
  `Cls(field=…)`).
- **`typhon.toml` rejects unknown keys and invalid `[checker] external`.** A
  typo'd section/key (`[pyhton]`, `taget`) silently reverted to defaults (e.g.
  a default-3.13 build); config structs now `deny_unknown_fields`, and
  `[checker] external` is validated against `none`/`ty`.
- **`tyc` no longer aborts (SIGABRT) on deeply-nested or very long
  expressions.** A long flat `a + b + c + …` chain (plausible generated code)
  or deeply nested brackets built a deep AST that overflowed the default
  ~8 MB stack during the recursive type-check / VM walk. The CLI now runs on a
  256 MiB worker stack (lazily committed), pushing the ceiling far past any
  realistic program.
- **Multi-line `freeze let` with a `#` inside a string no longer fails to
  parse.** A continuation line like `"list": ["a#b"],` made the bracket-depth
  scanner treat the in-string `#` as a comment and miss the following `]`, so
  the synthesised `__typhon_freeze__(` was left unterminated and `tyc check` /
  `run` / `fmt` all rejected a valid program. The scanner now tracks single-
  and triple-quoted string state.
- **`tyc explain` now resolves every shipped diagnostic.**
  `field_default_ordering`, `use_of_uninitialised`, `pub_name_collision`,
  `missing_field_init`, `pub_star_outside_init`, and `kind_mismatch` (the last
  with a new doc page) were emitted by the compiler and documented but returned
  "unknown diagnostic code"; they're now registered in the catalog and
  `tyc explain --list`.
- **VM dict/set keys collapse numerically-equal `int` / `float` / `bool`**, matching
  CPython (`{1: a, 1.0: b, True: c}` is one entry; `1 in {1.0}`; `hash(1) ==
  hash(1.0)`; `frozenset({1, 2.0}) == frozenset({1.0, 2})`). The `HashKey`
  equality, hashing, and canonical ordering now treat an integral float like the
  equal int; non-integral floats keep their own identity. Closes a silent VM/
  CPython data divergence.
- **VM now enforces the `as!` checked cast** (was an identity passthrough). The
  in-process VM interprets the `as!` type descriptor and runs the same recursive
  structural check as the compiled path's `typhon_runtime/cast.py`, so a
  wrong-shaped value raises `TypeError` under `tyc run` exactly as it does under
  `tyc build && python` — closing a VM/CPython divergence on the boundary-cast
  enforcement path (`tyc run` is the default execution mode). Scalars (with
  `int→float` / `bool→int` widening), `list`/`set`/`frozenset`/`dict`/`tuple`
  (fixed and variadic), `Optional`/unions, and user classes are all checked;
  anything unmodellable stays permissive.
- **Type checker: flow narrowing of a module global is invalidated by an
  intervening call.** `if g is not None: clear(); use(g)` (where `clear()`
  reassigns the global via `global g`) no longer keeps the stale non-`None`
  narrowing — a silent soundness hole that checked clean and raised at runtime.
  Local-variable narrowing is unchanged (a call can't rebind a caller's local).
- **Type checker: short-circuit narrowing reaches later bool-op operands.**
  `x is not None and x.method()` (and the De Morgan `x is None or x.method()`)
  no longer false-positive with `tyc::nullable_use` on the method receiver — the
  canonical Python null-check idiom now type-checks. The narrowing is contained
  to the expression (it doesn't leak to later uses, and a walrus binding an
  operand introduces is preserved).

## 1.0.0-alpha — 2026-06-22 — first feature-complete alpha

**Typhon's first tagged alpha.** This release rolls up milestones **M1**
("Tidy & deepen") and **M2** ("Type-system frontier") of the
[alpha release plan](docs/alpha-release-plan.md), plus the early M3 items
(formatter idempotence, the performance-regression CI gate) and the `rescue`
exception-boundary sugar. It is **additive on the accepted surface** since
v0.15.7 — every previously-accepted program type-checks identically.

**Compatibility & stability statement.** The production path
(`tyc build` → CPython 3.13+) is stable: emitted Python is valid, idiomatic,
and carries **no runtime dependency** on the Typhon toolchain (only a small
generated `typhon_runtime/` package when you use `Result` / `go` / `freeze let`
/ `lazy let` / auto-parallel / `as!`). The full `examples/` + `examples/apps/`
+ `stress/round-2026-06-21/` corpus builds to runnable Python and checks clean.
As an **alpha**, the *surface syntax is not yet frozen* — it may still change
before `1.0.0` with a documented migration note (per the plan's explicit
non-goals). There is no semver stability guarantee on the language surface yet.

**Known limitations deferred to beta** (tracked in
[`TYPE_SYSTEM_FRONTIER.md`](TYPE_SYSTEM_FRONTIER.md) and the alpha plan's M3 tail):

- **Embedded `ty` (Phase 2)** is not shipped — the Phase 1 subprocess path
  (`[checker] external = "ty"` / `--with-ty`) ships and is the supported way to
  get typeshed-backed checking. Phase 2 is perf-only (blocked on vendoring a git
  source past `cargo deny`).
- **Typeshed-backed checking for pure-extension libraries** (numpy/pandas
  `.pyi`-only public APIs) is not yet automatic; use an authored `.dty` stub or
  the `ty` subprocess pass.
- **`tyc migrate` hardening** on the full curated PyPI set (B2) is ongoing; the
  `mut else:` defect (B1) is fixed.
- **Function-level HKT params** (`def f[F[_]]`), non-class constructor
  application, and constructor composition remain deferred (class-level HKT
  unification ships).

### Alpha prep — milestone M1 ("Tidy & deepen") of the [alpha release plan](docs/alpha-release-plan.md)

First batch toward the feature-complete `v1.0.0-alpha`. See
`docs/alpha-release-plan.md` for the full plan, milestones, and release gates.

- **Added — `Annotated[T, …]` is type-checked through third-party introspection
  (A1).** `tyc-venv`'s annotation mapper had no `Annotated` arm, so dependencies
  typed as `Annotated[str, FieldInfo(...)]` (FastAPI / Typer / Pydantic) degraded
  to `Unknown` and wrong-typed kwargs slipped past the checker. The mapper now
  strips the optional `typing` / `typing_extensions` qualifier and resolves the
  first type argument (metadata `repr`s with commas handled), degrading to
  `Unknown` only when the inner type is unresolvable. Relaxing/strengthening
  only — no new false positives on the corpus.
- **Added — `tyc::stdlib_module_shadow` now fires on `tyc build` (B3).** The
  diagnostic existed but was `tyc check`-only; a top-level `types.ty` / `ast.ty`
  / `parser.ty` that silently shadows a stdlib module is now warned about when
  building too (non-fatal). `parser` and `this` added to the curated stdlib list.
- **Added — cross-file go-to-definition for import aliases and `.py` siblings
  (E1).** `tyc lsp` go-to-definition now resolves `import foo as f` then `f.Bar`
  to `Bar`'s definition in `foo`, splices dotted receivers (`pkg.sub.Thing`),
  and resolves `.py` / `__init__.py` siblings (with `.ty` winning). A missing
  named member now falls back to the local declaration site instead of jumping
  to the wrong file top.
- **Fixed — `tyc migrate` no longer emits invalid `mut else:` / `let else:`
  (B1).** Keyword-led compound headers (`else:`, `try:`, `finally:`, …) were
  misclassified as annotated-assignment targets and prefixed with a binding
  marker. The migrate pass now skips Python reserved words, so only genuine
  (re)assignments get `let` / `mut`.
- **Docs — `roadmap.md` refreshed to v0.15.7** (per-release summaries through the
  0.14.x / 0.15.x line); `examples/apps/TYPHON_FEEDBACK.md` banner-stamped as
  historical (captured at v0.5.2 — most findings since resolved). CI gate audit
  confirmed `fmt` / `clippy -D warnings` / `test --workspace` / corpus
  round-trip are all already enforced.

### Alpha prep — milestone M2 ("Type-system frontier")

- **Added — higher-kinded type unification (C1).** `Type::TypeConstructor` is now
  wired through the unifier. A class type parameter used as a generic head
  (`fa: F[A]`, `-> F[B]`) is recognised as a constructor variable; binding a
  formal `F[A]` against a concrete `list[int]` binds `F → list, A → int` and
  substitutes consistently in the return type, so `class Functor[F[_]]` /
  `map` type-checks over builtins (`list`) and user generics (`Box[T]`). Wrong
  arity (`F[A, B]` vs `list[int]`) and conflicting constructor binding (`F` to
  both `list` and `set` in one call) now emit the new `tyc::kind_mismatch`
  diagnostic instead of silently producing `Unknown`. Function-level HKT params
  (`def f[F[_]]`), non-class constructor application, constructor composition,
  and cross-module HKT arity propagation are deferred and degrade to prior
  behavior (no new false positives).
- **Added — variance inference for user-declared generics (C2).** Each user
  generic class's type parameters are now classified by usage: appearing only
  in output positions (method return types, read-only `@property`) infers
  covariant; only in input positions (method params, settable fields) infers
  contravariant; appearing in both, behind a mutable container/field, or in any
  unprovable position stays `Invariant` (the safe default). A covariant
  `Producer[Dog]` now flows into a `Producer[Animal]` slot while an invariant
  `Box[Dog]` still does not; the builtin variance table is unchanged. A bare
  `@covariant` / `@contravariant` class decorator overrides inference.
  Cross-module variance (carrying inferred variance through `ModuleShapes`) is
  deferred and stays at the invariant default — sound, never unsound widening.
- **Fixed — sound variance through generic interface bounds (C4).** A generic
  interface bound (`def f[X: Producer[Animal]]`) checked the implementer with
  the interface's type parameter left unbound (treated as `Any`), so the type
  argument was discarded and every class spuriously conformed — a soundness
  hole that accepted covariant-return and contravariant-parameter violations.
  Conformance now substitutes the interface's type arguments into each member's
  return / parameter / field types before the assignability check, so returns
  flow covariantly and parameters contravariantly. Non-generic interface bounds
  were already correct; un-introspected third-party generic interfaces degrade
  to the prior permissive check — no false positives. A sound tightening.
- **Added — small non-nullable unions are type-checked through introspection
  (A2).** The tyc-types AST path and `is_assignable` already handled N-ary
  `Type::Union`; the leak was the `tyc-venv` string parser, which degraded any
  non-`None` pipe union to `Unknown`. It now emits a real 2-member union
  (`split_top_level_pipes` for true arity, plus a `Union[A, B, …]` branch) with
  soundness guards: `X | None` reduces to the nullable form, a redundant member
  collapses, exactly two distinct concrete members become a real union, and any
  `Unknown`/`Any` member — or 3+ members, or `X | Y | None` — degrades the whole
  union back to `Unknown`. So `Union[str, bytes]` (jinja2) and
  `Union[str, os.PathLike]` (Flask) now reject an `int` argument while per-member
  numeric widening (`int → float`, `bool → int`) is preserved. 3+ member unions
  are deferred. Zero corpus false positives.
- **Added — inter-procedural field-init audit (C3).** The `tyc::missing_field_init`
  audit (which catches `X.__new__(X)` partial instances escaping with required
  fields unassigned) now tracks partial instances across helper chains via a
  sound, dependency-ordered, cycle-safe per-function summary, replacing the two
  trivial-factory special cases. A `let c = make()` whose callee returns a
  partially-initialised instance fires at the caller's escape, across silent
  passthrough (`return X.__new__(X)`) and multi-hop chains (`make2 → make1`).
  Every uncertainty drops to not-partial and never invents a missing field:
  `setattr`, `obj.method(...)`, passing the instance into any call, any compound
  control-flow, rebinds to unknown values, and arg-bearing call shapes; the
  `unsafe:` posture is unchanged. Cross-module helper chains, branch-merge/SSA
  unification, and parameter-based partial tracking remain deferred (sound).
  Zero corpus false positives.
- **Added — cross-module variance + HKT propagation (C1/C2 cross-module).** The
  deferred cross-module halves of HKT and variance inference now flow through the
  existing `ModuleShapes` / `ExternalShapes` mechanism: a generic class imported
  from a sibling module carries its inferred type-parameter variance and its HKT
  constructor-variable identity, so `user_generic_param_variance` and the HKT arm
  consult imported generics exactly as local ones. An imported covariant
  `Producer[Dog]` now widens into a `Producer[Animal]` slot (previously stuck at
  the invariant default across module boundaries), invariant imports still
  reject, and `Functor[F[_]]`-shape HKT binds across the boundary. Variance is a
  pure relaxation (missing entry → invariant default, never a false positive);
  HKT degrades to pre-HKT permissive when an imported class's identity is
  unavailable.

- **Added — performance regression CI gate (F2).** `scripts/perf-gate.sh` times
  the full build pipeline over a real multi-module example, takes the median of
  9 runs (after 2 warmups), and fails CI when it exceeds the committed
  `perf-baseline.json` by >20%. Methodology and re-baselining are documented in
  `docs/performance-baseline.md`. Designed to be non-flaky (median, warmup,
  generous threshold) and dependency-light (bash + python3 + jq, no network).
- **Fixed — `impl Alias:`-over-sealed-union diagnostics point at real source
  (B15).** Distributing one `impl Alias:` block into one block per variant
  byte-duplicates the method body, appending later blocks past EOF of the real
  file, so a diagnostic inside a duplicated body rendered a line number beyond
  the file's length (the length-preserving `sanitize_synthetic_source` restored
  the header text but kept the duplicated lines — its `TODO(#32)`). A new
  `BlockRemap` at the existing diagnostic-sanitisation chokepoint detects the
  signature (a run of 2+ same-indent `impl <Name>:` blocks with byte-identical
  bodies) and remaps each label's span per-line back onto the first
  real-source-aligned block (per-line deltas keep columns correct across uneven
  variant-name lengths). Body diagnostics now resolve to the exact authored
  member line; no diagnostic can exceed the real line count. Files without a
  distributed impl group are untouched. Closes the long-standing B15 limitation
  with no invasive source-map plumbing.

- **Fixed — `tyc fmt` is now idempotent and semantics-preserving (E2).** Two
  source-corrupting bugs are fixed: `extend BUILTIN:` (e.g. `extend str:`) was
  rewritten to the internal lowering `extend class
  __typhon_builtin_ext_str(object):`, and generic `impl[T] Name[T]:` / generic
  `extend` headers were mangled to `impl Name:` across two passes. Both headers
  are now restored verbatim (line-map-aware) while their bodies are still
  formatted, so `tyc fmt --check` is a clean no-op across the whole corpus and
  formatting never changes program meaning. Bracket-depth-aware `:` / `->` / `=`
  spacing confirmed (annotation/dict spaced, slice colons tight, kwarg/default
  `=` tight, statement `=` spaced). The B15 synthetic-line-number leakage is
  deferred — a correct fix needs a source-span remap threaded through
  `tyc-syntax` / `tyc-resolve` / `tyc-types`, outside the formatter's scope.

### Added — `rescue`: lambda-free, `try`/`except`-free exception boundaries

Two new forms — a postfix operator and a block prefix — lift a throwing boundary
into a `Result` with no lambdas, no `try`, and no `except` in source.

**Postfix** (`EXPR rescue NAME: ERR_EXPR`) catches an exception from a single
expression, maps it, and propagates the `Err` to the enclosing `Result`-returning
function like `?`:

```python
def load_port(raw: str) -> Result[int, str]:
    let n: int = int(raw) rescue e: f"bad port: {e}"
    return Ok(n)
```

**Block** (`rescue NAME: ERR_EXPR:` over a suite) maps any exception raised
anywhere in the suite — the apples-to-apples replacement for a `try/except` shim:

```python
def load_config(text: str) -> Result[Config, str]:
    rescue e: f"bad config: {e}":
        let data: dict[str, str] = json.loads(text) as! dict[str, str]
        return Ok(Config(host=data["host"], port=int(data["port"])))
```

Both are pure surface sugar (in `tyc-syntax`, folded into `expand_question_ops`
so they reach every pipeline including the VM): the postfix form lowers to
`try_result(lambda: EXPR, lambda NAME: ERR_EXPR)?`; the block form lowers to a
`try` / `except Exception as NAME: return Err(ERR_EXPR)`. They work identically
under `tyc check`, `tyc run` (VM), and `tyc build` + CPython, compose with `as!`,
and `tyc fmt` round-trips them. The block form runs to a fixpoint, so nested
`rescue` blocks expand.

This replaces the hand-written `try: return Ok(…) except E as e: return Err(…)`
shim and the lambda-heavy `try_result(lambda: …, lambda e: …)` call. See
`docs/design/error-boundary-sugar.md` and `docs/guides/06-error-handling.md`.

The mapped error type **is** checked against the enclosing function's declared
error type: a postfix `rescue`/`try_result` whose mapper type doesn't match fires
`tyc::result_error_mismatch` (see the f-string fix below, which closed the last
hole here), and a block `rescue` emits a real `Err(...)` so the existing
`return Err(...)` error-type check covers it.

**Scope (v1):** postfix `rescue` lowers in **statement-tail** position (the last
thing on the logical line — the `…)?` shape every pipeline's end-of-line `?` pass
handles); an inline/mid-expression postfix `rescue`, or one whose right side
isn't `NAME: EXPR`, is left for the parser.

### Fixed — f-strings now infer as `str` (closing a type-checking hole)

`infer_expr_ctx` had no `Expr::FString` arm, so every f-string fell through to
`Unknown`, silently disabling type-checking of f-string values: `let x: int =
f"{n}"` was accepted, and a `try_result`/`rescue` error mapper written as
`lambda e: f"bad: {e}"` inferred `Result[T, Unknown]`, so a mismatched error type
slipped past the `?` propagation check. F-strings now infer as `str` (and their
interpolated expressions are walked so their own diagnostics surface), so those
cases are caught. Verified against the full `examples/` + `examples/apps/` corpus
with zero regressions.

## 0.15.7 — 2026-06-21 — third-party introspection depth + stress-round robustness

A robustness release that deepens compile-time checking of third-party code and
clears a fresh batch of type-checker false positives surfaced by the 2026-06-21
stress round (~130-program breadth sweep) and a wide third-party introspection
audit (43 libraries). The headline is that **third-party *method* calls are now
arity-checked** — a missing required argument to `PCA(...).fit()` or
`df.merge()` is caught at `tyc check` / `tyc build` time, the same way
constructor and free-function calls already were. Three introspection-robustness
fixes (a proxy member that raises from `inspect.signature` no longer silently
disables a whole module's checks; the implicit-Optional `x: T = None` idiom no
longer false-positives; `pkg.sub.Thing()` multi-segment attribute calls are now
checked like the `from`-import form) plus three pure type-checker false-positive
fixes (`Counter +/- Counter`, a `plain class` / `class!` with a hand-written
`__init__`, and a `__call__`-bearing instance passed where a `Callable` is
expected) remove build-blockers on valid, idiomatic code. A VM correctness fix
(`str.isupper()` / `str.islower()` on uncased strings) closes a silent-wrong-output
gap under `tyc run`. Rounding out the release: three compiler-perf passes (fewer
heap allocations in type narrowing, VM `repr`, source-map generation, and Path
handling), a hardened hardcoded-secret lint (now catches embedded secret terms),
and a docs-site styling refresh. All changes are backward-compatible —
previously-accepted programs type-check identically.

### Added — third-party **method** calls are now arity-checked (missing required arguments caught)

- **`tyc-venv` now introspects the public methods of every third-party class,
  not just its constructor**, so a missing required argument to a *method* call
  is caught at `tyc check` / `tyc build` time — the same way constructor and
  free-function calls already were. The motivating case: a typed ML pipeline
  where `PCA(n_components=2).fit()` (sklearn `fit(self, X, y=None)`) silently
  compiled despite the missing `X`. It now fails with
  `tyc::missing_argument: supply ``X`` when calling ``fit```, and likewise for
  `scaler.transform()` (→ `X`), `df.merge()` (→ `right`), etc.
  - The introspection script (`inspect.getattr_static` + `inspect.signature`)
    captures instance methods, `@classmethod`s, and `@staticmethod`s, stripping
    the implicit `self` / `cls` only when it is a genuine leading positional
    (a decorator-wrapped `(*args, **kwargs)` method, common in scikit-learn, is
    left fully permissive rather than having its `*args` mis-stripped).
  - Each captured method becomes a `MethodSig` on the class's `InterfaceShape`,
    so the existing `method_arity_info_for_attribute` path arity-checks the
    call. Methods whose signature can't be recovered (C-extension slots, e.g.
    most `numpy.ndarray` methods) are simply absent and stay lenient — the
    shape remains `partial`, so no false `attribute_not_found` / arity errors.
  - **Conservative by design / verified false-positive-free:** a realistic
    numpy + pandas + scikit-learn pipeline (PCA, StandardScaler, KMeans,
    LogisticRegression, RandomForestClassifier, `train_test_split`,
    `accuracy_score`, DataFrame `groupby`/`merge`/`sort_values`, ndarray
    `reshape`/`sum`/`astype`, …) type-checks clean and the emitted Python runs
    against the real libraries; the missing-argument cases above all fail with
    a named parameter. Requires the dependency installed in the project `.venv`
    (the dist→import-name resolution — `scikit-learn` → `sklearn` — already
    works via `.dist-info` metadata).

### Fixed — third-party introspection no longer silently disabled by a proxy member that raises from `inspect.signature`

- **A single module-level object that raised a non-`(TypeError|ValueError)`
  exception from `inspect.signature` (or `callable()`) crashed the introspection
  of the *entire* module**, silently skipping every third-party check for that
  library — the worst failure mode for this feature, since a skipped check looks
  identical to a clean pass. The canonical trigger is a re-exported proxy: Flask
  exposes werkzeug `LocalProxy` objects (`current_app`, `g`, `request`,
  `session`) at module scope; `callable(proxy)` is `True`, so the script probed
  them as functions and `inspect.signature` raised
  `RuntimeError: Working outside of application context`. Django's
  `django.conf.settings` (`LazySettings`) trips the same path via `callable()`.
  As a result `flask.Flask()` (missing the required `import_name`), a wrong-typed
  arg, and unknown kwargs all compiled clean.
  - **`tyc-venv`** (`INTROSPECT_SCRIPT`): `params_of` / `returns_of` now catch any
    `Exception` from `inspect.signature` (treated as "no signature recoverable" →
    the member is skipped, stays lenient), and `introspect_one` wraps each
    member's shape computation in `try/except BaseException` so one pathological
    member can only lose itself, never the whole module. Strictly widens
    robustness — recovered shapes are the same `inspect`-derived,
    conservatively-modelled ones already trusted for jinja2/sklearn, so the
    change can only *add* true positives. Regression test
    `introspection_survives_a_member_that_raises_on_signature`.

### Fixed — the implicit-Optional idiom (`x: T = None`) no longer false-positives a third-party argument

- **A third-party parameter annotated as a bare scalar but defaulted to
  `None` — the ubiquitous "implicit Optional" idiom `def f(x: int = None)` /
  `Cls(x: str = None)` — was type-checked against the *non-nullable* scalar,
  so passing `None` (or any nullable value) failed with
  `tyc::type_mismatch: expected ``str``, found ``None```.** This is a real
  false positive (a build-blocker on valid code), observed on real installed
  libraries: `redis.exceptions.AskError` / `MovedError` / `ClusterDownError`
  / `MasterDownError` (`status_code: str = None`) and `pydantic.v1.confloat`
  / `conlist` / `parse_file_as` / `parse_raw_as`.
  - **`tyc-venv`**: `INTROSPECT_SCRIPT` now captures `default_is_none` per
    parameter, and the new `param_type_from` helper widens a None-default
    param's concrete type to nullable (`str → str | None`). Only concrete,
    non-nullable types are widened — an already-`Optional[X]` annotation,
    `Unknown`, or `None` is left untouched. The widening only ever *adds*
    accepted values, so it can only remove false positives, never introduce
    one; a genuinely wrong-typed argument (`status_code=123`) still fails
    against `str | None`. Regression test
    `implicit_optional_default_none_widens_param_to_nullable`.

### Fixed — multi-segment attribute calls (`pkg.sub.Thing()`) now arity/type-checked like the `from`-import form

- **A nested-module attribute call — `sklearn.pipeline.Pipeline()`,
  `django.conf.Settings()`, `dateutil.parser.parse()`, `rich.console.Console(...)`,
  `starlette.applications.Starlette(...)` — silently skipped the
  arity/type/unknown-kwarg check** that `from pkg.sub import Thing; Thing()` and a
  single-segment `jinja2.Template()` already got. `import pkg.sub` binds the
  *top* name `pkg` (Python semantics), but venv enrichment only registers the
  introspected *leaf* `pkg.sub`, so `pkg` never became a `Type::Module` and the
  whole chain degraded to `Unknown`.
  - **`tyc-types`**: the `BindingKind::Import` arm now treats `pkg` as a module
    when it is a registry key *or the parent of one*; the `Type::Module` arm of
    both `infer_attribute` and the side-effect-free `infer_expr_readonly` (used
    to compute the call-site function name) now chain a nested submodule
    attribute to `Type::Module("pkg.sub")` instead of returning `Unknown`.
    Regression test `nested_submodule_attribute_constructor_arity_checks`.
- Found by the 2026-06-21 wide third-party audit
  (`stress/round-2026-06-21/third-party-wide/`, 43 libraries): pre-fix the
  corpus missed 7/16 must_fail cases **and false-positive-rejected a valid
  must_pass** (`redis.exceptions.AskError(status_code=None)`); post-fix it
  catches 16/16 and is clean across **44 idiomatic must_pass programs (0 false
  positives)**.

### Fixed — `Counter + Counter` / `Counter - Counter` no longer false-fire `tyc::operator_type_mismatch`

- **`collections.Counter` multiset addition (`+`) and subtraction (`-`) were
  rejected** (`tyc-types`, `tyc::operator_type_mismatch`: "unsupported operand
  types for `+`: `Counter[str]` and `Counter[str]`"), **blocking the build**,
  even though `Counter` overloads both (and the set-style `&` / `|` already
  passed via the permissive bitwise arm). `operator_operands_compatible` now
  accepts `Counter + Counter` (alongside `list`/`tuple`) and `Counter - Counter`
  (alongside the set-difference carve-out). `Counter + int` (and other
  cross-type mixes) still correctly errors. Found by the 2026-06-21 stress round
  (`stress/round-2026-06-21/`, repro `117`).

### Fixed — `plain class` / `class!` with a hand-written `__init__` no longer false-fires `tyc::unknown_kwarg`

- **A `plain class` (or `class!`) carrying a hand-written `__init__` whose
  parameter names differ from the declared fields was rejected at the
  constructor call site** (`tyc-types`, `tyc::unknown_kwarg`). e.g.
  `plain class Box: _data: dict[...]` with `def __init__(self, data): self._data = data`
  constructed as `Box(data={...})` reported "unknown keyword argument 'data'
  (did you mean `_data`?)" and **blocked the build**, even though the custom
  constructor accepts `data`. The constructor **arity** check already exempted
  `plain class` / `class!` (they may carry an `__init__` not reflected in the
  fields), but the adjacent **unknown-kwarg** loop did not. It now applies the
  same exemption. A normal `class` / `model` / `frozen` (whose constructor is
  auto-generated from its fields) still reports a misspelled kwarg. Found by the
  2026-06-21 stress round (`stress/round-2026-06-21/`, repro `106`).

### Fixed — a `__call__`-bearing instance now satisfies a `Callable` parameter

- **An instance of a class defining `__call__` was rejected where a
  `Callable[...]` was expected** (`tyc-types`, `tyc::type_mismatch`). Passing a
  callable instance — `apply(fn=my_multiplier, x=5)` where
  `my_multiplier.__call__(self, x: int) -> int` — is a standard Python pattern
  (typeshed treats such an instance as structurally callable), but the nominal
  assignability check reported `expected (int) -> int, found Multiplier` and
  **blocked the build** on code that runs correctly. `Checker::is_assignable`
  now, when the expected type is a function type and the actual is a class,
  looks up `__call__` in the class hierarchy, rebuilds its signature as a
  function type (its stored `param_types` / `return_type` already exclude
  `self`), and re-runs the contravariant-param / covariant-return function
  check. A class *without* `__call__` is still correctly rejected, so the
  change only relaxes assignability and cannot introduce a false positive.
  Found by the 2026-06-21 stress round (`stress/round-2026-06-21/`, repro `95`).

### Fixed — VM `str.isupper()` / `str.islower()` on uncased strings

- **The tree-walking VM (`tyc run`) returned `True` from `str.isupper()` /
  `str.islower()` for strings with no cased characters** (`tyc-vm`). The
  predicates were computed as "non-empty and no lowercase/uppercase char", so
  `",".isupper()`, `" ".isupper()`, `"5".isupper()`, and `",".islower()` all
  returned `True` where CPython returns `False` (the predicate requires *at
  least one cased character*). This produced silently wrong output under
  `tyc run` — e.g. a Caesar cipher that branches on `c.isupper()` / `c.islower()`
  mangled punctuation and spaces. The compiled path (`tyc build` → CPython) was
  always correct. Both predicates now require a cased character of the matching
  case and none of the opposite case. Found by the 2026-06-21 stress round
  (`stress/round-2026-06-21/`, repro `29`).

### Changed — compiler performance: fewer heap allocations on hot paths

- **`tyc-types` exhaustiveness / narrowing** (`cases_cover_type`): now compares
  type names by `&str` reference instead of allocating an owned `String` per
  type-check match, removing a dynamic `.to_string()` per case in match
  exhaustiveness and `isinstance` narrowing (#210).
- **`tyc-vm` Python `repr`** (`python_repr_str` / `python_repr_bytes`): replaces
  `write!` / `format!` (`std::fmt`) with direct string/byte assembly in these
  tight loops; **source-map generation** (`build_source_map_v2`) stringifies
  line/column integers through an `itoa` buffer instead of `format!` (#213).
- **Path handling across the compiler** (`tyc`, `tyc-vm`, `tyc-lsp`,
  `tyc-format`): `display().to_string()` is replaced with
  `to_string_lossy().into_owned()` for `std::path::Path`, dropping the
  `std::fmt` formatting machinery on a frequently-hit path (#215).
- All three are internal refactors with no behavioural change.

### Changed — the hardcoded-secret lint catches *embedded* secret terms

- **`tyc-analyse` / `tyc build`** secret-literal detection (`is_secret_name` /
  `secret_suffix`) now searches for secret terms *anywhere* within an
  identifier rather than only as a suffix, with word-boundary checks so it
  flags `API_KEY_FOO` and `myTokenValue` while still ignoring false positives
  like `MONKEY` and `PASSPORT`. New unit tests cover the camelCase and embedded
  cases (#205).

### Changed — docs-site styling refresh

- The Starlight docs theme gains elevated markdown blockquotes (subtle
  background, thicker accent border, rounded corners) and adds tab-hover and
  table focus-within styling for clearer visual hierarchy and keyboard
  navigation (#204, #212). Docs-site only — no compiler or language change.

## 0.15.6 — 2026-06-16 — stress-test robustness sweep

An ~198-program adversarial sweep ("if you can write it in Python, you can use
Typhon") spanning the breadth of what production Python apps do. Several
type-checker false positives (several of them build-blockers) and a cluster of
VM parity gaps were fixed; the compiled output (`tyc build` → CPython 3.13) is
now correct on the entire corpus. The largest cluster was around custom
exception classes (`class FooError(Exception):` + `raise FooError("msg")`).
Two small additive features also landed: flow-sensitive attribute narrowing
(`if self.x is None: return …`) and a VM `abc` module shim. All changes are
backward-compatible — previously-accepted programs type-check identically.

### Fixed — nested class patterns no longer block the build

- **An exhaustive `match` with a nested class pattern no longer false-fires
  `tyc::missing_return` (`tyc-types`).** A case like
  `case Circle(center=Point(x=cx, y=cy), radius=r):` (where `center: Point`)
  was treated as refutable because its nested `Point(...)` sub-pattern wasn't
  a bare capture, so the checker demanded a fall-through arm and **blocked the
  build** on valid, idiomatic code. A sub-pattern is now recognised as total
  when it's a nested class pattern against a field of that exact class and the
  nested pattern itself totally covers that class. A nested *value* filter
  (`x=0`) stays correctly refutable, so genuine fall-throughs still fire.

### Fixed — list `match` with a non-tail star is recognised exhaustive

- **`case [first, *middle, last]:` no longer leaves a length-coverage gap.**
  The list-length exhaustiveness check only accepted a *tail* star
  (`[a, *rest]`); a star in the middle or head (`[first, *mid, last]`,
  `[*init, last]`) was ignored, so an otherwise-complete match
  (`[]` / `[x]` / `[x, y]` / `[first, *mid, last]`) false-fired
  `tyc::missing_return`. A single star anywhere with capture/wildcard
  non-star elements now contributes its `≥ len-1` length coverage; a genuine
  gap (e.g. `[]` + `[a, *m, b]` leaving length 1) still fires.

### Fixed — `isinstance`-narrowed container is usable parametrically

- **`if isinstance(x, dict): use(x)`** where `use` wants `dict[str, object]`
  (and the `list` / `set` / `frozenset` / `tuple` analogues) no longer
  false-fires `tyc::type_mismatch`. Python's `isinstance` can't take a
  parametric type, so a container narrowed this way has unconstrained element
  types; a bare container is now assignable to its parametric form (matching
  mypy's `dict[Any, Any]`). A genuine parametric mismatch
  (`dict[str, int]` → `dict[str, str]`) still fires.

### Fixed — iterator-protocol classes conform to `Iterator[T]`

- **`def __iter__(self) -> Iterator[int]: return self`** (the standard
  custom-iterator shape, with a `__next__(self) -> int`) no longer false-fires
  `tyc::type_mismatch` on `return self`. `is_assignable` now recognises a class
  implementing `__next__(self) -> T` (or `__iter__(self) -> Iterator[T]`) as
  structurally conforming to `Iterator[T]` / `Iterable[T]` / `Collection[T]` /
  `Reversible[T]`. A class without those methods still fails.

### Added — flow-sensitive attribute narrowing

- **`if self.value is None: return …` now narrows `self.value` to non-`None`
  for the rest of the block** (and the `is not None` / `if/return` forms),
  matching how local variables already narrow. Previously every optional
  *attribute* access stayed `T?`, so the ubiquitous "check an optional field,
  then use it" pattern false-fired `tyc::nullable_use` /
  `operator_type_mismatch` / `type_mismatch` and blocked the build — even
  though both mypy and pyright accept it. Narrowing is keyed by access path
  (`self.value`, `cfg.db.host`), snapshot/restored around branches (so it
  never leaks past a non-diverging `if`), invalidated when the path is
  reassigned, and reset at each function boundary. An un-narrowed nullable
  attribute still fires.

### Fixed — `match` on a narrowed nullable subject is recognised exhaustive

- **`match s:` after `if s is None: return …` no longer false-fires
  `tyc::missing_return` (production blocker).** The exhaustiveness pass keyed
  off the *declared* subject type (`Shape?`), so it thought `None` was an
  uncovered case even though the earlier guard had narrowed `s` to `Shape`.
  `match_subject_type` now uses the *narrowed* type (falling back to declared),
  so flow-sensitive narrowing before the match is respected. An un-narrowed
  nullable subject still fires (None genuinely uncovered).

### Fixed — exhaustive tuple-of-union `match` no longer blocks the build

- **`match (state, event):` over a `tuple[Union, T]` no longer false-fires
  `tyc::missing_return` (production blocker).** The idiomatic state-machine
  dispatch where each sealed-union variant is paired with a capture/wildcard
  for the other column is exhaustive, but the checker had no product-coverage
  analysis for tuple subjects, so it demanded a fall-through arm and blocked
  the build. A sound column-wise coverage check (`tuple_cases_cover`) now
  proves these exhaustive; it stays conservative (any arm shape it can't model
  bails to "not covered"), so non-exhaustive tuple matches — a variant left
  out, or a scalar column with no capture — still fire. `infer_expr_readonly`
  also learned to type a tuple subject so the exhaustiveness pass can see it.

### Fixed — `**kwargs` preserves call order (`tyc-vm`)

- The VM collected a `**kwargs` parameter into a `HashMap`, so the resulting
  dict's iteration / `repr` / serialisation order was nondeterministic.
  CPython preserves keyword-argument order; the VM now uses an insertion-
  ordered map (`IndexMap` + `shift_remove`) to match.

### Fixed — set operations on `dict` views (`tyc-types` + `tyc-vm`)

- **`d1.keys() - d2.keys()` no longer false-fires `tyc::operator_type_mismatch`
  (production blocker).** `dict.keys()` / `dict.items()` are set-like views
  that support `& | - ^`; the checker's set-difference carve-out only allowed
  `set`/`frozenset`, so `KeysView`/`ItemsView` operands were rejected and the
  build blocked. (`&`/`|`/`^` already type-checked.) The VM now also evaluates
  these (it previously raised `unsupported operand type(s)`), so `tyc run`
  matches the compiled path. `dict.values()` stays non-set-like, as in CPython.

### Added — VM `abc` module shim (`tyc-vm`)

- **`from abc import ABC, abstractmethod`** now works under `tyc run` (the
  default VM): `ABC` / `ABCMeta` are no-op bases and the `abstractmethod`
  family are identity decorators, so `class H(ABC): @abstractmethod def …`
  plus concrete subclasses run without falling back to `--compile`.

### Fixed — more VM parity (`tyc-vm`)

- **`del lst[i:j]` / `del lst[::k]`** (slice deletion) now works under
  `tyc run` instead of raising `slice expression outside subscript`.
- **User `__format__(self, spec)` is dispatched** by `f"{x:spec}"`,
  `"{:spec}".format(x)`, and `format(x, spec)` (previously the VM fell back to
  `__str__` and ignored the spec).
- **`str(KeyError("k"))` is `"'k'"`** (repr of the key) to match CPython's
  one builtin whose `str()` quotes its argument.

### Fixed — `bytes` operators in the VM (`tyc-vm`)

- `b"a" + b"b"` (concatenation) and `b"a" * 3` / `3 * b"a"` (repetition) now
  work under `tyc run` instead of raising `unsupported operand type(s)`.

The largest cluster was around the most common Python idiom the corpus
exercised that Typhon got wrong: **custom exception classes**.

### Fixed — `class FooError(Exception):` no longer breaks `raise FooError("msg")`

- **Exception subclasses are no longer auto-decorated with `@dataclass`
  (`tyc-desugar`).** A `class FooError(Exception): pass` emitted
  `@dataclasses.dataclass(slots=True)`, whose synthesised no-argument
  `__init__` shadows `BaseException.__init__`. The ubiquitous
  `raise FooError("message")` then died at runtime with
  `TypeError: FooError.__init__() takes 1 positional argument but 2 were
  given` — on both the compiled output *and* the VM. This affected every
  exception subclass: builtin bases (`Exception`, `ValueError`, `KeyError`,
  `Warning`, …) and user hierarchies (`AppError` → `NotFoundError`).

  Exception subclasses are now detected by base name (segment ending in
  `Error`/`Exception`/`Warning`, or an exact non-suffixed builtin like
  `BaseException`/`KeyboardInterrupt`) and lowered like `class!`: no
  `@dataclass`, and a `super().__init__(...)`-calling constructor synthesised
  **only** when the body declares fields. A field-less exception stays a bare
  `class FooError(Exception): pass` and inherits `BaseException.__init__`.
  Error-named classes with **no base** (Result error *variants*) are
  unaffected and keep their dataclass shape.

- **VM exception parity (`tyc-vm`).** The VM independently mis-modelled
  exception subclasses; `tyc run` now matches the compiled path:
  - field-less exception construction accepts positional args
    (`BaseException`-style, stashed as `.args`) instead of "takes 0 arguments";
  - `str(e)` / `repr(e)` render from `.args` (`str(FooError("x")) == "x"`,
    `repr == "FooError('x')"`) rather than the dataclass field form;
  - `except KeyError` catches a user `class MyKeyError(KeyError):` (builtin
    exception bases are recorded on the class, since the VM has no
    `Value::Class` for them);
  - a hand-written `super().__init__(msg)` in an exception `__init__` is
    captured so `str(e)` reflects the custom message;
  - missing builtin exceptions registered: `BaseException`, `Warning`
    (+ subclasses), `NameError`, `ImportError`, `UnicodeError`,
    `ConnectionError`, `IOError`, `KeyboardInterrupt`/`SystemExit`/
    `GeneratorExit`, and more.

  Known remaining VM-only limitations (compiled path is correct): `__cause__`
  is not tracked for `raise X from Y`, and CPython's `KeyError`-specific
  repr-quoting in `str()` is not reproduced.

Stress corpus and methodology: `stress/round-2026-06-16/`.

## 0.15.5 — 2026-06-15 — cross-module `extend BUILTIN:` propagation

A bugfix release that makes `extend BUILTIN:` work across module boundaries.
Previously, builtin extension methods (e.g. `extend str: def slug(...)`) only
rewrote call sites inside the declaring module — importing the module did not
carry the extension, so `title.slug()` in a consumer would fire
`tyc::attribute_not_found`. This release fixes the issue end-to-end across the
type checker, build/codegen, and VM runtime layers.

### Fixed — `extend BUILTIN:` now crosses module boundaries (#202)

- **A builtin extension declared in one module is now available to importers.**
  Previously `extend str: def slug(self) -> str: ...` in `textutil.ty` only
  rewrote `x.slug()` call sites *within* `textutil.ty`. Importing `textutil`
  from another module did nothing — `title.slug()` would fire
  `tyc::attribute_not_found` on `str`. The fix spans three layers:

  1. **Type checker (`tyc-db`):** `build_external_shapes` now seeds
     `__typhon_builtin_ext_*` sentinel class shapes from imported modules into
     the consumer's `ExternalShapes`, so `is_user_builtin_extension` recognises
     cross-module extension methods and suppresses `attribute_not_found`.

  2. **Build/codegen (`build.rs`):** After extracting local extensions, the
     build pass merges cross-module extension registries (keyed off
     `project_shapes`) before rewriting call sites. A new tracking variant
     (`rewrite_builtin_extension_calls_tracking`) reports which cross-module
     free functions were actually used, and explicit
     `from <module> import __typhon_ext_<TYPE>__<METHOD>` statements are
     injected so the emitted Python resolves at runtime.

  3. **VM runtime (`tyc-vm`):** The entry module is now pre-scanned for imports
     before builtin-extension rewriting. Sibling `.ty` files are parsed for
     their extension registries, which are merged into the local registry so
     `tyc run` rewrites cross-module call sites identically to `tyc build`.

- **New public API:** `rewrite_builtin_extension_calls_tracking` in
  `tyc-analyse` returns both the rewrite count and a `HashSet<String>` of used
  free-function names, enabling callers to inject only the required imports.

### Notes

- Full workspace suite green; new integration tests in `build_features`
  (`build_cross_module_extend_str_rewrites_consumer_call_site` and
  `check_cross_module_extend_str_no_attribute_not_found`). Clippy clean under
  `-D warnings`. No previously-accepted program changes behaviour — the fix is
  purely additive (call sites that previously errored now resolve).

## 0.15.4 — 2026-06-15 — cross-module interface conformance + `pub comptime let`

A bugfix release driven by a field report from building a layered FastAPI-style
app. It closes the cross-module structural-conformance gap the reviewer called
"the single biggest gap", fixes a `pub` modifier-stacking parse error, and
documents the module-local scope of `extend BUILTIN:`. Additive — every
previously-accepted program still type-checks identically, and `tyc build` /
`tyc run` output is byte-for-byte unchanged.

### Fixed — cross-module structural interface conformance

- **A concrete class that reaches a consumer module only *indirectly* now
  satisfies its interface.** When you "depend on abstractions across your
  package" you import the interface and a provider, never the concrete — so the
  concrete arrives as an imported provider's return type (`let r: Repo =
  get_repo()`) or behind a module-qualified annotation (`import m; r:
  m.Repo`), and was never seeded into the consumer's local `class_shapes`.
  Structural conformance then saw zero members and wrongly fired
  `tyc::interface_not_conforming` ("all members missing"), while the qualified
  form fell through to a nominal `tyc::type_mismatch`. The checker now resolves
  a class/interface shape through the project-wide module registry
  (`resolve_class_shape` / `interface_shape_for`) when it isn't locally seeded,
  so cross-module conformance matches same-module behaviour. Both the bare and
  the `mod.Iface`-qualified forms are recognised. (`tyc-types`.)
- **Soundness preserved:** the registry fallback genuinely checks members — a
  *non*-conforming concrete reached the same way still fires
  `tyc::interface_not_conforming`. Three regression tests cover the conforming
  bare path, the qualified path, and the non-conforming guard.

### Fixed — `pub comptime let` / `pub comptime def` parse error

- **`pub` now stacks with `comptime`.** The docs promise `pub` combines with
  every modifier, but `strip_pub_prefixes` didn't recognise the `comptime`
  forms, so the leading `pub ` survived, the comptime handler (which matches a
  line-start `comptime `) never fired, and the Python parser rejected
  `pub comptime let PORT: int = …`. `pub_decl_name` now recognises
  `comptime let` / `comptime mut` / `comptime def`, so the public name lands in
  `__all__` and the binding still inlines to a literal at build time.
  (`tyc-syntax`.) `pub lazy let` stays a clean parse error for now — its
  lowering runs in a separate text pass that would silently drop the laziness
  under a `pub ` prefix, so it is intentionally left unsupported rather than
  half-working.

### Documented — `extend BUILTIN:` is module-local

- **Clarified that a built-in extension only rewrites call sites inside its
  declaring module.** Unlike `extend ClassName:` (which merges into a user
  class and crosses module boundaries), `extend str:` is a purely static
  call-site rewrite keyed off the local block — importing the module does not
  carry the extension, so `title.slug()` in a consumer fires
  `tyc::attribute_not_found` on `str`. The guide, the bundled skill, and this
  changelog now spell this out and point at the free-function workaround
  (`pub def to_slug(s: str) -> str: …`, imported by name). No code change.

### Notes

- Full workspace suite green; new regression tests in `tyc-syntax`
  (`pub comptime let`) and `tyc-types` (cross-module conformance). No `.ty`
  program changes behaviour.

## 0.15.3 — 2026-06-15 — `tyc install skill` + bundled-skill refresh

A tooling release with no language, type-checker, VM, or emitted-runtime
change. It ships the `typhon` Claude skill *inside the compiler* and adds a
command to vendor it into any project, and brings the bundled skill current
with the v0.14.1 → v0.15.2 surface.

### Added — `tyc install skill`

- **A new `tyc install` subcommand materialises embedded tooling assets into
  a project; its first target is `skill`.** `tyc install skill` writes the
  whole `typhon` Claude skill tree — `SKILL.md`, the seven sibling reference
  docs (`REFERENCE.md`, `CLI.md`, `PITFALLS.md`, `DIAGNOSTICS.md`,
  `COOKBOOK.md`, `RUNTIME.md`, `PACKAGING.md`), and a new `references/` folder
  of 20 compile-clean example programs plus an index — into
  `.claude/skills/typhon/` of the current project.
- **The skill is embedded in the `tyc` binary at build time** via
  `include_str!` (manifest in `tyc/crates/tyc/src/commands/install.rs`), so the command
  works from any directory with no network access and no dependency on the
  Typhon source checkout. `tyc --version` identifies which snapshot you get.
- **Flags:** `--force` overwrites an existing copy (without it the command
  refuses when `.claude/skills/typhon/SKILL.md` already exists, so a
  customised copy is never clobbered); `--dir PATH` targets another project
  root; `--list` prints the files that would be written and exits without
  touching disk. Documented in `docs/cli.md` and the skill's own `CLI.md`.

### Added — `references/` examples in the bundled skill

- **20 curated, compile-clean single-file `.ty` programs** (one feature area
  each, hello-world through `as!`/`try_result` boundary casts), lifted
  verbatim from the `examples/` corpus, plus an index `README.md`. Each one
  type-checks under `tyc check` on this release.

### Changed — bundled skill brought current to v0.15.2

- **The bundled skill was stale at v0.14.0 and mislabelled later features.**
  The headline and additive-line range are updated to v0.15.2; phantom
  version tags (`v0.14.5` / `.6` / `.7` — releases that never existed) are
  corrected to **v0.15.0**, where `as!`-everywhere, `try_result`, and the
  compiler-bundled `.dty` stubs actually landed. Release-highlights
  subsections for v0.14.1 → v0.15.2 were added, and `tyc::gather_opportunity`,
  the `async_without_await` async-contract exemption, and `try_result` are now
  documented in the diagnostics and runtime references.

### Notes

- Full workspace suite green; `cargo fmt --check` and `cargo clippy` clean.
  No `.ty` program changes behaviour — `tyc build` / `tyc run` output is
  byte-for-byte unchanged from v0.15.2.

## 0.15.2 — 2026-06-14 — `as!` comment-awareness fix

A bugfix release with no language or API surface change.

### Fixed — quote in a comment no longer breaks a following `as!` / `?`

- **The `as!` checked-cast preprocessor mis-scanned a quote inside a `#`
  comment as a string opener.** `compute_code_skip_mask` (which marks the
  string/comment bytes the cast scanner skips) computed the string mask first —
  comment-blind — and only layered comment masking on afterwards. An apostrophe
  in a comment (`# assert each field's shape`) therefore opened a *phantom*
  string that ran to the next quote, swallowing an `as!` (or `?`) on a following
  line and surfacing as a spurious `tyc::parse` "Expected a statement" error.
  Multi-byte characters in such a comment (an em-dash `—`, a bullet `•`) shifted
  byte offsets the same way. The mask is now built in a **single unified pass**:
  a `#` outside a string starts a comment that runs to the newline, and quotes
  inside that comment are inert — so apostrophes, em-dashes, and `#` characters
  inside string literals all behave correctly. Three regression tests added in
  `tyc-syntax::preprocess`.

## 0.15.1 — 2026-06-14 — Compiler performance and docs-site accessibility

A performance and polish release with no language or API changes.

### Improved — Compiler performance

- **Source map generation now runs in O(N log N) instead of O(N²).** `build_source_map_v2`
  previously re-scanned the preprocessed source from the start for every token offset it
  needed to map to a line number. On a 10,000-line file this degraded to ~31 s; after
  precomputing newline positions in a single O(N) pass and resolving each offset with a
  binary search (`partition_point`), the same workload takes ~64 ms. The now-redundant
  `offset_to_line` helper has been removed.
- **Type-checker `cases_cover_type` no longer allocates on the heap for `Result` variant
  names.** The `["Ok".to_string(), "Err".to_string()]` array was replaced with `["Ok", "Err"]`
  (`&'static str`), eliminating two heap allocations per call in the exhaustiveness hot path.

### Improved — Docs-site accessibility

- **Keyboard focus is now visible on scrollable code blocks.** Starlight assigns
  `tabindex="0"` to horizontally-scrollable `<pre>` elements; those elements now receive the
  same 2 px accent-coloured focus ring as other interactive elements via
  `[tabindex="0"]:focus-visible` in `custom.css`.
- **Anchor-link navigation is now spatially oriented.** Clicking a Table of Contents entry
  briefly flashes the destination heading with a faded accent-colour halo
  (`@keyframes highlight-target`, 1.5 s ease-out). A `prefers-reduced-motion` fallback uses a
  static accent left-border instead of the animation.

## 0.15.0 — 2026-06-13 — `as!` everywhere, `try_result`, and compiler-bundled library stubs

A feature release sharpening Typhon at the library boundary, driven by a field
report from building a real async app. Four threads land together: the `as!`
checked cast now composes in any expression position, a `try_result` combinator
collapses the exception→`Result` boilerplate, the compiler ships curated `.dty`
stubs for the most-imported third-party libraries, and `async_without_await`
stops firing on methods that are async only to honour a contract. A cross-module
class-identity fix and a round of automated-review hardening round it out.

### Added — `try_result(thunk[, on_err])` exception→Result combinator

- **`try_result` bridges a library boundary into a `Result` in one expression**
  instead of a hand-written `try: return Ok(x) except E as e: return Err(...)`.
  It runs `thunk()` and returns `Ok(result)`; on any exception it returns
  `Err(on_err(exc))`, or `Err(exc)` (the raw exception) when no mapper is given:

  ```ty
  def load(path: str) -> Result[dict[str, str], str]:
      return try_result(lambda: read_json(path), lambda e: f"invalid JSON: {e}")
  ```

- A **prelude name** (no import in source, like `Ok`/`Err`/`Result`), typed as
  `Result[T, E]` — `T` from the thunk body, `E` from the mapper body
  (`Exception` when omitted). Special-cased in `infer_expr` like `as!`, so a
  wrong return annotation still fires `type_mismatch` (it's a real `Result`, not
  an `Any` escape hatch). `tyc build` auto-injects `from typhon_runtime import
  try_result`; the VM registers it as a prelude native that materialises the
  caught exception exactly as an `except E as e:` handler would (so
  `lambda e: str(e)` works under `tyc run`) and enforces its 1–2-arg arity.

### Added — compiler-bundled `.dty` stubs (httpx, requests)

- **`tyc` ships curated, embedded `.dty` stubs** for popular libraries whose
  packaging defeats venv introspection (httpx, requests to start), seeded into
  the project shape map by `tyc check` / `tyc build` / the LSP **before** venv
  enrichment — so an imported bundled library is shaped out of the box, its
  construction is type-checked, and its `unintrospectable-dependency` warning is
  suppressed, with no `.venv` or `tyc sync` required.
- **Gap-fill, not override**: an authored project `.dty`/`.ty` for the same
  module wins; the bundle in turn takes precedence over venv introspection.
  Class shapes are marked `partial` so members the stub omits stay lenient (no
  false `attribute_not_found`). Request methods take `**kwargs: object` and
  client constructors enumerate the common kwargs as optional fields. The long
  tail of dependencies stays best-effort; this is just the head. Lives in
  `tyc-db::seed_bundled_stubs` with the `.dty` text under `tyc-db/src/bundled/`.

### Changed — `as!` checked cast composes in any expression position

- **`EXPR as! TYPE` now lowers structurally** (a fixpoint rewrite with bracket-,
  string-, and comment-awareness) instead of line by line, so it composes
  wherever an expression can appear: nested in call arguments
  (`save(row[0] as! int, label)`), inside comprehensions / collection literals,
  across a multi-line value expression, and in statement conditions
  (`if raw as! bool:`). The left operand is the current syntactic slot (back to
  an enclosing bracket, a top-level `,`/`;`/`:`, an assignment, a
  `return`/`yield`/`if`/`while`/`assert` keyword, or the line start); the right
  operand is parsed as a type expression (dotted name, optional `[...]`
  subscript, `|`-union), so trailing code after the type stays outside the cast.
  A non-type right side is left for the parser to reject cleanly.
- The **VM intercepts `__typhon_checked_cast__` before argument evaluation** and
  evaluates only the value operand, so a cast to a union / parametric type
  (`x as! int | None`, `d as! dict[str, int]`) runs under `tyc run`.

### Changed — `async_without_await` understands async contracts

- An awaitless `async def` is **no longer warned when it is async only to honour
  a contract it can't opt out of** — implementing an async `interface` method
  (structural conformance) or overriding an async base-class method. A trivial
  `impl ConsoleSink: async def deliver(...)` satisfying `interface Sink: async
  def deliver(...)` now checks clean, removing the dead `await asyncio.sleep(0)`
  no-ops the diagnostic used to force. Gated on the *interface* method being
  async, so an `async` impl of a *sync* method — or any awaitless `async def`
  with no contract — still warns. (`MethodSig` gained an `is_async` flag;
  `method_satisfies_async_contract` does the check.)

### Fixed — qualified cross-module class references unify with their bare form

- **`import httpx; let r: httpx.Response = client.get(...)` no longer
  mismatches** the method's bare `Response` return (same for any project module:
  `import lib; let x: lib.Foo = lib.make()`). `Checker::is_assignable` unifies
  two class types whose final `.`-separated segments match **when at least one
  side is bare** — so a qualified reference unifies with the module's bare class,
  while two *different* qualified classes stay distinct (`httpx.Response` is not
  assignable to `requests.Response`; the bundled stubs additionally qualify
  their own return types so a cross-module mix-up is still caught). The
  relaxation only ever *adds* assignability between differently-spelled names —
  a genuine mismatch (`Response` vs `int`) is still caught.

### Notes

- The in-process VM already runs `async def` / `await` / `gather:` /
  `asyncio.run` via its cooperative-sequential scheduler (added earlier and
  documented in `docs/vm.md`); the skill reference's stale "synchronous-only"
  note was corrected.
- Hardening from the PR #195 automated review (Gemini / Codex / Copilot):
  statement-keyword handling for condition `as!` casts, lambda-default
  reference detection for runtime-import injection, `try_result` arity
  enforcement, the qualified↔bare bare-side guard, and cross-module stub
  identity — each with regression tests. Full workspace suite green; rustfmt +
  clippy clean.

## 0.14.3 — 2026-06-12 — LSP: live config refresh + committed end-to-end coverage

Follow-ups to the 0.14.2 editor work, both flagged in the 0.14.2 PR review.

### Changed — `typhon.toml` edits refresh editor diagnostics live

- **The language server now handles `workspace/didChangeWatchedFiles`.** The
  VS Code client already watches `**/typhon.toml` / `**/*.ty` / `**/*.dty`,
  but the server ignored the notification — so toggling `[strictness]
  suggest-gather` (or any knob) didn't take effect until you re-touched a
  source file. The server now invalidates its config cache on a
  `typhon.toml` change and re-checks every open document, so the editor
  reflects the new settings immediately. No VS Code extension change is
  needed — the existing file watcher already sends the notification.
- **The `[strictness]` lint knobs are now cached per project root**, keyed by
  the `typhon.toml` modification time, instead of re-parsed on every
  keystroke — closing the per-check disk-I/O concern from review. Because the
  cache is mtime-validated, the knobs stay fresh on an edit even for an editor
  that never sends `didChangeWatchedFiles`; the watcher just makes the refresh
  immediate for those that do.

### Added — committed end-to-end LSP tests

- Two `#[tokio::test]`s drive the real server over an in-memory pipe: one
  asserts `didOpen` of a file with an independent-await run publishes
  `tyc::gather_opportunity` at LSP severity `Hint`; the other asserts the
  watcher re-publishes the hint after a `typhon.toml` `suggest-gather`
  flip. The `didOpen → publishDiagnostics` path was previously only covered
  by unit tests plus a manual check.

## 0.14.2 — 2026-06-12 — Async concurrency: `gather_opportunity` advice + cross-module auto-gather

The single biggest "compile to the faster way" lever for async code is
concurrency: independent `await`s that run sequentially could run together.
Typhon could already *do* this (`gather:` / `auto-gather`), but `auto-gather`
is opt-in, requires a `@gatherable` decorator on every callee, and only
considered same-module `async def`s — so the most common real
missed-concurrency shape, two awaited method calls on an imported client,
was never surfaced. This release closes both gaps: the compiler now points
the opportunity out by default, and the `auto-gather` rewrite folds runs
that call `@gatherable` functions imported from another module.

### Added — `tyc::gather_opportunity` (advice, on by default)

- **`tyc check` and `tyc build` flag every run of 2+ adjacent independent
  awaited calls** inside an `async def` and suggest wrapping them in an
  explicit `gather:` block so they run concurrently in an `asyncio.TaskGroup`:

  ```ty
  async def load(client: Client, uid: int) -> tuple[User, list[Post]]:
      let user = await client.get_user(uid)        # advice: these 2 awaits
      let posts = await client.get_posts(uid)      # could run concurrently
      return (user, posts)
  ```

- **Callee-agnostic**, unlike `tyc::auto_gather_missed`: it fires for awaited
  **method calls on imported clients** (`await client.get_user(...)`), the
  shape `auto-gather` never touches, because the suggested fix — an explicit
  `gather:` block — works for any awaitable with no `@gatherable` decorator
  or `auto-gather` opt-in.
- **Sound and conservative.** Independence is decided by static data flow:
  a run breaks the moment a later await references a name bound earlier —
  including through the callee's *receiver* (`b = await a.next()`), keyword
  args, comprehensions, walrus, slices, and f-strings (all reused from the
  `auto-gather` independence analysis). A single non-matching statement
  between two awaits ends the run. It **never rewrites** — concurrency is a
  behaviour change the author opts into, since data-flow independence does
  not rule out ordering side effects — and it is **advice-level**, so it
  never blocks a build. Verified to fire zero times across the 15-app
  example corpus (which already gathers where appropriate), so default-on
  adds no noise.
- **Knob:** `[strictness] suggest-gather` (default `true`). Set `false` to
  silence the nudge project-wide. When `auto-gather` is also on, runs it
  folds into a `TaskGroup` are gone before this pass runs, so they aren't
  double-reported. `tyc explain gather_opportunity` documents it offline.

### Changed — `auto-gather` now folds imported `@gatherable` callees

- **`[strictness] auto-gather` extends across module boundaries.** A run of
  independent awaits whose callees are `@gatherable` async functions
  **imported from another project module** now folds into an
  `asyncio.TaskGroup`, exactly like a same-module run:

  ```ty
  # services.ty
  @gatherable
  pub async def fetch_user(uid: int) -> User: ...
  @gatherable
  pub async def fetch_posts(uid: int) -> list[Post]: ...

  # main.ty
  from services import fetch_user, fetch_posts
  async def load(uid: int) -> Dashboard:
      let u = await fetch_user(uid)     # folded into one TaskGroup …
      let p = await fetch_posts(uid)    # … because both are @gatherable in `services`
      return Dashboard(u, p)
  ```

- Each module's set of `@gatherable` async functions is published on
  `ModuleShapes` (the same cross-module registry that carries class shapes,
  newtypes, enums, …); the build pass resolves every `from M import name`
  through the resolver's `import_info` (correct relative / absolute / alias
  handling, shared with the type checker) and seeds the imported local name
  into the auto-gather eligibility set.
- **The safety boundary holds across modules:** the `@gatherable` decorator
  is still required — an imported async callee *without* it is never folded,
  so the author's concurrency attestation is respected regardless of which
  module the function lives in. Mis-resolution can only ever *fail* to fold
  (a missed optimisation), never fold something un-attested.

### Added — advisory lints surface live in the editor (LSP)

- **The advisory lints now appear as you type, not just in CI.** The pure-AST
  advisories — `gather_opportunity`, `mutable_default_param`,
  `empty_collection_no_annotation`, `typing_alias_in_annotation`,
  `is`-literal, loop-closure-capture, and the inline secret-literal lint —
  previously only ran inside the `tyc check` / `tyc build` commands, so they
  were invisible in the editor. They now flow through the language server too.
- A single shared `editor_lint_diagnostics` is the source of truth for the
  advisory set, called by both `tyc check` and the LSP, so the editor and CI
  can never drift. The LSP reads `[strictness] suggest-gather` /
  `allow-secret-comptime` from the project's `typhon.toml`, so silencing a
  lint silences it in the editor as well.
- Advice-severity diagnostics render as unobtrusive **hints** (the editor's
  faint underline) rather than warnings, matching the terminal's `☞` badge.
- No editor-side change is required: the VS Code extension is a thin
  pass-through language client, so updating the `tyc` binary is enough to
  light the hints up.

## 0.14.1 — 2026-06-12 — Cross-module shape propagation completeness

A dogfooding round — a self-hosted API budget tracker built end-to-end on
v0.14.0 — surfaced a class of defect: several per-module checker tables were
never threaded through the cross-module shape registry, so type information
the in-module checker relies on silently went missing once a declaration was
consumed from another module. Four maps had the gap — `newtypes`,
transparent `type_aliases`, `enums`, and `frozen_classes` — all now carried
through the same path that already propagated `sealed_unions`, `interfaces`,
and `class_shapes`. Additive — every previously-accepted program type-checks
identically, the full workspace suite stays green, and all 15 example apps
(which declare newtypes/enums/frozen classes in a `domain/` module and import
them widely) check clean.

The shared fix threads each map through the four-stage cross-module path
(`extract_module_shapes` → `ModuleShapes` → `build_external_shapes` →
`check_module_with_imports`), seeding the consumer both when the name is
imported directly (alias-aware) and when it's reached *only* through an
imported class field / function parameter / return type (the case that
actually bit in each instance). A local declaration always wins on a name
collision with an imported one.

### Fixed — newtype escape-upward across module boundaries

- **An imported `newtype` now widens to its base type.** `newtype
  ProjectTag = str` in `models.ty` plus `let key: str = spend.project`
  (where `spend.project: ProjectTag`) in a consumer wrongly fired
  `tyc::type_mismatch` — the consumer's `newtypes` table had no imported
  base to unwrap to. The reverse direction stays sound and is now *more*
  precise: a bare base into an imported-newtype slot surfaces the dedicated
  `tyc::newtype_violation` ("wrap with `ProjectTag(...)`") instead of a
  generic mismatch, matching the in-module diagnostic.

### Fixed — transparent type aliases across module boundaries

- **An imported `type Report = ReportData` now unwraps in the consumer.**
  A `ReportData` value flowing into a `Report`-typed slot (or vice-versa)
  wrongly fired `tyc::type_mismatch` because the consumer's `type_aliases`
  table never received the imported alias, so `unwrap_alias` had nothing to
  resolve `Report` through. Sealed-union aliases are excluded (they already
  ride `sealed_unions`); only transparent aliases are published.

### Fixed — enum exhaustiveness across module boundaries

- **An exhaustive `match` over an imported `enum` no longer fires a false
  `tyc::missing_return`.** The consumer never saw the enum's closed member
  set, so it couldn't prove a complete `case Color.RED / GREEN / BLUE:`
  match exhaustive and assumed a fall-through. The enum's ordered member
  list is now published and seeded.

### Fixed — frozen-class writes across module boundaries (soundness)

- **A field write on an *imported* `frozen` class now trips
  `tyc::frozen_assign`.** Previously the consumer silently accepted
  `c.port = 9999` on an imported `class Config frozen:`, which raises
  `FrozenInstanceError` at runtime — a cross-module soundness gap.
  Frozen-ness is preprocessor line-based (the `frozen` modifier is stripped
  before parsing), so it's filled into `ModuleShapes` by the callers that
  hold the preprocess metadata via a new `tyc_types::frozen_class_names`
  helper, rather than from the AST-only `extract_module_shapes`.

### Tests

- `tyc-types`: `cross_module_newtype_widens_to_base`,
  `cross_module_bare_base_into_newtype_still_rejected`.
- `tyc-db` (full-pipeline, via the project shape registry):
  `cross_module_newtype_field_widens_without_importing_newtype`,
  `cross_module_imported_newtype_name_widens_to_base`,
  `cross_module_transparent_type_alias_unwraps`,
  `cross_module_enum_exhaustive_match_no_false_missing_return`,
  `cross_module_frozen_class_field_write_errors`.

## 0.14.0 — 2026-06-12 — `as!` checked boundary cast + auto traceback remap

Two ergonomics features motivated by a playground retrospective: the
`unsafe:`-block-plus-re-assertion dance at every untyped boundary was the
sharpest remaining ceremony, and runtime tracebacks pointing at emitted
`.py` (rather than `.ty`) source was the sharpest debugging tax. Both are
additive — every previously-accepted program type-checks identically — and
the full workspace suite plus the example corpus stay green.

### Added — `as!` checked boundary cast

- **`EXPR as! TYPE`** is the one-line, *sound* replacement for the
  `unsafe:` + re-assert idiom at an untyped boundary:

  ```python
  let data = resp.json() as! dict[str, int]   # was: unsafe: … then re-assert
  let uid  = row[0] as! int
  ```

  The checker types the expression as `TYPE` (so the boundary value — which
  may be `Any` — is accepted *without* an `unsafe:` block), and the cast
  lowers to a runtime guard `checked_cast(EXPR, TYPE)` in the generated
  `typhon_runtime/cast.py` that verifies the value's shape against `TYPE`
  and raises `TypeError` on a mismatch. Unlike a static-only re-assertion
  (which trusts the boundary blindly) or TypeScript's unchecked `as`, this
  is genuinely *checked* — the structural check recurses through
  parameterised containers (`list[int]`, `dict[str, int]`, `tuple[int, ...]`,
  unions, `Optional`), so a JSON payload that is a `list` where you claimed
  `dict[str, int]`, or a `dict[str, str]` where you claimed `dict[str, int]`,
  is rejected at the boundary. `Any` / `object` targets and shapes the guard
  can't model fall back to acceptance, so an `as!` can only reject values it
  can prove wrong.
- v1 scope: `as!` casts the entire preceding value expression on a single
  physical line, in a value position (after `=` / `return` / `yield`, or as
  a bare expression). It rides the existing `tyc-syntax` lowering pipeline
  (`tyc-types` reads the target via the same path as `type[T]` inference, so
  no special generic machinery was needed), the in-process VM treats it as
  an identity passthrough (the authoritative structural check runs on the
  `tyc build && python` path), and `tyc fmt` preserves the surface syntax.
  A nested-in-call-arguments or multi-line `as!` is left for the AST-based
  lowering migration; until then the parser surfaces a clean error.

### Added — `[emit] traceback-remap`

- **`[emit] traceback-remap = true`** (default `false`) injects a
  `typhon_runtime.traceback.install()` call into the entry module's
  `if __name__ == "__main__":` block. The installed `sys.excepthook` reads
  the emitted `.py.map` sidecars and rewrites an uncaught exception's
  traceback to point at `.ty` source — the same mapping `tyc trace` applies,
  but automatically and with no manual step. It only touches the entry
  script (library imports never trip the `__main__` guard) and falls back to
  the previous hook on any failure, so it can only improve a traceback,
  never suppress one. Default-off keeps existing projects and runtime-free
  entry points byte-for-byte unchanged.

## 0.13.2 — 2026-06-12 — playground stress round (method-call `match`, multi-line `?`, `gather:`-in-`match` import, `fmt` round-trips)

### Fixed — playground stress round (method-call `match`, multi-line `?`, `gather:` import injection, `fmt` round-trips)

A round of app-building against v0.13.1 surfaced four defects, all fixed
here. The full workspace suite and the example corpus stay green.

- **`tyc::missing_return` false-fired on a `match` over a direct
  impl-method call returning `Result[T, E]`.** `match b.fetch(): case
  Ok(v): … case Err(e): …` (with every arm returning or raising) tripped
  `missing_return`, while the same match over a free-function call or a
  bound `let` name passed. The read-only inference that feeds the
  exhaustiveness pass typed a non-`@property` bound-method *value*
  (`b.fetch`) as `Unknown`, so the wrapping call's `Result` return type
  never reached the coverage check. A bound method accessed as a value is
  now modelled as a `Function` carrying the method's return type, so a
  call expression (`b.fetch()`) recovers it — bringing method-call match
  subjects to parity with free-function-call subjects.
- **`?` after a multi-line call expression failed to parse.** A
  propagation `?` on the physical line that closes a multi-line call —
  `let total: int = add(` / `    1, 2` / `)?` — lowered the lone `)?` line
  to `__typhon_q_0__ = )` and surfaced a spurious `tyc::parse`
  ("Expected `,`, found name"). The `?` lowering now collapses a statement
  whose trailing `?` sits on a later physical line than the start of its
  expression onto one logical line first (joining with single spaces so
  adjacent tokens never fuse, and blanking the consumed continuation lines
  to keep line indices stable), so the existing single-line logic handles
  it. Single-line `?`, plain multi-line calls, and `T?` annotations
  (including multi-line ones) are untouched.
- **`gather:` inside a `case` arm emitted `asyncio.TaskGroup()` without
  injecting `import asyncio`.** The desugar pass that decides whether to
  inject `import asyncio` walked `if` / `for` / `while` / `with` / `try`
  bodies but not `match` arms, so a `gather:` nested in a `case` produced a
  module that `NameError`ed at runtime. The asyncio-usage walker now
  descends into `match` subjects, guards, and arm bodies (and, while there,
  into the `except` handlers of a `try`, which it had also skipped).
  Top-level and `if`-nested `gather:` were already correct, and the
  de-dupe against an existing `import asyncio` is unchanged (no
  double-injection).
- **`tyc fmt` diverged from `tyc check`'s grammar and corrupted multi-line
  `freeze let`.** Two formatter defects: (1) the validation parse rejected
  the typed tuple-unpack form `let (a: float, b: float) = pair()` that
  `tyc check` / `tyc build` accept, because the formatter's validation
  pipeline omitted `expand_typed_let_unpack`; (2) reformatting a
  **multi-line** `freeze let X = {` … `}` baked the internal
  `__typhon_freeze__(` lowering wrapper into the `.ty` source — the
  single-line restorer couldn't reverse the unclosed opener, and the `)`
  appended to the closing line was never removed. The validation pipeline
  now expands typed tuple-unpack, and the keyword-restoration pass reverses
  the multi-line wrapper (stripping the `__typhon_freeze__(` opener and the
  matching appended `)`, located by a bracket-depth walk). Single-line
  `freeze let` round-trips and the build/freeze lowering are unchanged.

## 0.13.1 — 2026-06-11 — playground stress round (async await-propagation, Task await-unwrap, VM project run, fmt, pub enum)

### Fixed — playground stress round (async `?`, await-unwrap, VM project run, `fmt`, `pub enum`)

A round of app-building against v0.13.0 surfaced six defects, all fixed
here; a follow-up PR review hardened two of them (see the `await`-unwrap
and `type`-alias bullets). The full workspace suite and the example corpus
stay green.

- **`?` on a bare `async` call silently miscompiled instead of erroring.**
  Applying `?` directly to an un-awaited `async def` call
  (`let v: int = inner(n)?`) desugared to a `.value` read off the
  *coroutine* — `tyc check` passed, then the program crashed at runtime
  with `AttributeError: 'coroutine' object has no attribute 'value'`. The
  checker now fires `tyc::missing_await` on a `?`-propagation temporary
  whose operand is an un-awaited async call, even inside an `async def`
  body, steering the user to the documented `await inner(n)?` idiom (which
  was, and stays, correct). The check is scoped to `?` / with-chain
  propagation temporaries and exempts anything already inside `await`, so
  `gather:` / `go` / `asyncio.create_task` patterns are unaffected.
- **`await` didn't unwrap a stored `asyncio.Task[T]` / `Future[T]`.** A
  `go work() -> t` handle parked in an explicitly-annotated
  `list[asyncio.Task[int]]` and awaited in a loop typed `await t` as
  `Task[int]`, firing a false `tyc::type_mismatch`. The await-unwrap table
  now covers `Task[T]` and `Future[T]` alongside `Awaitable` / `Coroutine`.
  The unwrap is keyed on the bare generic name, so it's **suppressed when
  the project defines its own class of that name** — a non-awaitable user
  `Task` / `Future` is left untouched (PR #187 review).
- **`tyc run` (VM) gating check treated the entry file as standalone.**
  The pre-run `tyc check` ran on `main.ty` alone, so every
  `from sibling import …` fired `tyc::unknown_module` plus knock-on false
  errors (e.g. an exhaustive `match` over an imported sealed union
  degrading to `tyc::missing_return`) that blocked execution even when
  `tyc check src/` was green. The pre-run check now resolves the whole
  project `src` tree when the entry lives inside it.
- **VM didn't bind a `type` sealed-union alias as a module attribute.**
  `from mod import Event` for `pub type Event = A | B | C` raised
  `AttributeError: module '…' has no attribute 'Event'` under `tyc run`
  (the build path emits the alias and CPython binds it lazily, so
  `tyc run --compile` already worked). The VM now binds the alias name: a
  union RHS lowers to a tuple of its member types (a valid `isinstance`
  argument); other shapes evaluate directly; an unevaluable RHS falls
  back to a name placeholder, mirroring CPython's deferred evaluation.
  **Forward-declared aliases** (written above their variant classes) are
  re-resolved after the module body runs — so a cross-module
  `from mod import AB` reads the real value — and forced on demand in
  `isinstance`, so same-module runtime use during body execution resolves
  correctly too, matching CPython's lazy `TypeAliasType` (PR #187 review).
- **`tyc fmt` left desugar syntax in a `freeze let` whose value held a
  `#`.** Restoring `freeze let X = […]` split the line on the first `#`
  without string-awareness, so a `#` *inside a string literal* in the
  value was mistaken for a comment and the `__typhon_freeze__(...)`
  wrapper failed to strip — leaving non-source syntax in the formatted
  file (a regression of the 0.9.x `fmt` corruption class). The
  originally-suspected non-ASCII trigger was a mis-attribution; the
  operative trigger is the in-string `#`. The reverse comment scan is now
  string-aware, matching the forward wrap path.
- **`pub enum` did not parse.** `pub` stacked with every declaration form
  except `enum` (`pub enum Species:` errored with "Simple statements must
  be separated by newlines or semicolons"). `enum` is now recognised by
  the `pub` pre-pass, so `pub enum` parses, contributes to `__all__`, and
  round-trips through `tyc fmt` like every other `pub`-prefixed form.

## 0.13.0 — 2026-06-11 — stress-round fixes + post-release code review: cross-module extend, dict-literal lowering, enum exhaustiveness, Result API

A fresh adversarial sweep (~35 programs across scripts, IO, data
structures, async, ML, AI/agents, APIs, and SDKs, each run through both
`tyc run` and `tyc build` + CPython with output diffing) surfaced two
silent-wrong-output defects on documented features, several type-system
blind spots, and a batch of VM coverage gaps. All fixed below; the full
workspace suite and the 254-file example corpus stay green.

### Fixed — post-release code review

A line-by-line review of everything that landed since v0.12.0 turned up
ten issues, all fixed here:

- **`random.sample` diverged from CPython for seeded runs.** The
  selection-set-vs-pool threshold computed `4 ** ceil(log3(k))` instead
  of CPython's `4 ** ceil(log(k*3, 4))` (log base 4 of `3·k`), so for a
  broad range of `(n, k)` the two implementations took different
  branches and consumed the MT19937 stream differently — breaking the
  seeded-reproducibility guarantee against `tyc build` + CPython. Now
  exact.
- **`incompatible_override` false-positived on valid LSP widening.** The
  check compared total parameter counts, so an override that added an
  *optional* parameter (`def handle(self, event)` →
  `def handle(self, event, retries=3)`) was wrongly flagged. It now
  compares required-vs-accepted argument ranges: an override is flagged
  only when it requires more arguments than the base, accepts fewer, or
  adds a required keyword-only parameter.
- **VM injected `self` into `@staticmethod` / `@classmethod` read
  through an instance.** Static/class methods reaching a class via a
  cross-module `extend` block (lowered to `Cls.m = fn`) were bound as
  ordinary instance methods, prepending the instance as a spurious first
  argument. The `@staticmethod` / `@classmethod` markers are now carried
  on the function value itself and honoured wherever the function is
  read, which also fixes the pre-existing case of a static method called
  through an instance.
- **`incompatible_override` warnings on nested classes anchored at the
  start of the file.** The class-name span map only scanned top-level
  statements; a subclass defined inside a function or another class fell
  back to byte offset `(0, 1)`. The span scan now recurses through
  nested bodies.
- **Quoted literal-singleton union members that collide with a builtin
  type name lost their meaning.** With quoted annotations now resolved
  as forward references, `type Mode = "int" | "str"` resolved its
  members to the structural types `int` / `str`. Bare quoted scalar
  builtin names (`"int"`, `"str"`, `"None"`, …) now stay literal
  singletons; class-name and subscripted forms still resolve as forward
  references, matching standard Python.
- **`sys.stdout.write()` / `Path.write_text()` returned the UTF-8 byte
  length** instead of CPython's character count, so the return value
  diverged for non-ASCII text. Both now return `chars().count()`.
- **`random.randrange()` rejected descending ranges.** `randrange(10, 0,
  -1)` raised "empty range" instead of selecting from `10, 9, …, 1`.
  Negative steps now follow CPython's width computation; a zero step
  raises "zero step".
- **`loop_closure_capture` missed late-binding captures in `try`/`else`/
  `finally` and `match` blocks** nested in a loop. The lint's statement
  walkers now recurse through those bodies (and loop `else` clauses) too.
- **The sequential-loop `let` carve-out suppressed legitimate post-loop
  shadows.** A `let` declared in a loop body was marked loop-origin
  permanently, so re-declaring the name *after* the loop slipped past
  `no_block_shadow`. The carve-out now only applies while resolving
  inside a loop body; the "next loop reuses the scratch name" pattern
  stays silent as before.
- **`OrderedDict.move_to_end(key, last=False)` rebuilt the whole map.**
  Each front-move reallocated and re-inserted every entry (O(n) per
  call, O(n²) over an LRU loop). It now uses an in-place
  `shift_insert(0, …)`.

### Fixed — silent wrong output

- **Cross-module `extend ClassName:` silently dropped its methods.** The
  desugar merge only handled same-file targets; an imported target's
  pseudo-class was removed and the methods discarded, so a clean build
  crashed with `AttributeError` at first call. Foreign-target blocks now
  lower in place to module-level functions plus class-attribute patches
  (`Record.label = __typhon_extend_Record__label`, decorators
  preserved), which work on `slots=True` / frozen dataclasses and
  third-party classes alike. The three front-ends also agree again:
  `check` no longer mislabels the import unused, `run` no longer fires
  `impl_unknown_class` on imported targets, and the VM binds
  function-valued class attributes as methods (descriptor semantics).
- **TypedDict-style dict literals against `class` / `model` annotations
  never lowered.** `let u: User = {"id": 1, "name": "ada"}` has
  type-checked since v0.3.0 but emitted the raw dict — `u.name` then
  crashed at runtime in both modes. A new early desugar pass rewrites
  the literal to `User(id=1, name="ada")` for local classes/models,
  recursing into class-typed fields for nested initialisation.
- **`class! X(enum.StrEnum):` emitted a corrupted enum** (synthesised
  `__init__` + member definitions stripped as field defaults →
  import-time `TypeError`). `class!` now skips constructor synthesis
  for enum-family bases.
- **VM: `StrEnum` / `IntEnum` members now behave as their value**
  (CPython 3.11+ semantics): `Status.ACTIVE == "active"` is `True`,
  ordering/arithmetic unwrap, `str()` renders the value, and dict/set
  hashing flows through the value. Previously equality was silently
  `False`.
- **VM: `@memo` was a no-op** — the desugar pass that lowers it to
  `@functools.cache` only ran on the build path, so memoised recursion
  ran exponentially under `tyc run` (`fib(60)` effectively hung; it now
  returns instantly). Sibling-module loading also now threads the
  class-kind markers (`frozen` / `plain` / `class!`) and `pub` names.

### Added — language / checker

- **Enum match exhaustiveness.** An enum's member set is a closed set:
  covering every member with `case Enum.MEMBER:` arms (or `|`
  or-patterns) satisfies the return-path analysis, and a missing member
  fires `tyc::non_exhaustive_match` naming it — previously both shapes
  collapsed into a generic `missing_return`.
- **Quoted annotations resolve as forward references.** `next: "Node"`,
  `-> "Tree[T]"`, `"list[Node]"` — the reflexive Python idiom — now
  parse and resolve (including a trailing `?`); previously they became
  string-literal singleton types with baffling mismatches. The
  literal-union form `type Color = "red" | "green"` is unchanged.
- **Generic interface conformance.** `MemRepo[int]` now structurally
  satisfies `interface Repo[T]` as `Repo[int]` (pairwise-assignable
  type arguments; mixed bare/generic arities conform at head level).
- **Match-arm scrutinee narrowing.** `case Action(_, _):` narrows the
  subject variable to `Action` inside the arm (or-patterns narrow to
  the union; builtin patterns to the builtin type), gated on the
  narrowed type provably flowing back into the declared type.
- **Exhaustiveness for expression scrutinees.** `match items[-1]:` over
  a sealed union now runs the same analysis as a plain-name subject
  (subscript element types resolve through `infer_expr_readonly`).
- **`Result` unwrap family.** `unwrap()`, `expect(msg)`,
  `unwrap_or(default)`, `unwrap_or_else(f)`, `ok()` (→ `T?`), `err()`
  (→ `E?`), `is_ok()`, `is_err()` on `Ok` / `Err` / `Result` — runtime
  template, VM natives, and receiver-narrowed checker signatures. The
  Result method surface is now *closed*: an unknown method fires
  `attribute_not_found` at check time (previously `.unwrap()` passed
  the checker and crashed at runtime).
- **Lambda arity checking.** Lambdas infer as `Type::Function` carrying
  their arity, so `apply(lambda x: x)` against `Callable[[int, int],
  int]` is a check-time mismatch; defaults / `*args` mark the lambda
  variadic.
- **Recursive-type groundwork: sequential-loop `let` carve-out.** Two
  sibling `for` / `while` loops can re-use the same body-scoped `let`
  scratch name (mirrors the sibling `if`-arm / `case`-arm carve-outs);
  shadowing a live outer `let` still errors.
- **New lint `tyc::mutable_default_param`** (warn): a mutable literal /
  constructor as a function parameter default is created once and
  shared across calls — class fields already got the `default_factory`
  rewrite, parameters now get the warning.
- **New lint `tyc::is_literal_comparison`** (warn): `s is "x"` compares
  identity against a literal (CPython itself SyntaxWarns).
- **Builtin exception table completed.** `TimeoutError`, `EOFError`,
  `ConnectionResetError`, `BrokenPipeError`, `BlockingIOError`,
  `IsADirectoryError`, `BufferError`, `ReferenceError`, the warning
  categories, and friends no longer fire `unknown_name` in `except`
  clauses.

### Added — second sweep (closing the remaining items)

- **VM cooperative asyncio.** `async def` calls produce coroutine thunks
  (the body runs when driven, matching CPython's contract); `await` /
  `asyncio.run` / `gather` (incl. `return_exceptions=True`) /
  `TaskGroup.create_task` / `wait_for` / `spawn` (the `go` lowering)
  force them in program order. `gather:` fan-out, `go ... -> task` +
  `await task`, `async for` / async comprehensions, `async with`,
  `asyncio.sleep`, `asyncio.timeout` (wall-clock-checked at scope exit),
  and `asyncio.Queue` all run — with output identical to CPython unless
  correctness depends on task *interleaving*, in which case `Queue`
  operations raise a `RuntimeError` naming `tyc run --compile` instead
  of deadlocking.
- **VM traceback frames.** Runtime errors under `tyc run` now render a
  CPython-style frame chain (`File "x.ty", line N, in fn` + source
  line) pointing directly at the `.ty` file — previously the traceback
  carried no frames at all. `//` / `%` by zero match CPython's message.
- **CPython-exact `random`.** The VM's `random` module is now a faithful
  MT19937 (CPython seeding, `random()`, `getrandbits` / `_randbelow`,
  and the exact `gauss` / `shuffle` / `sample` / `choice` algorithms) —
  seeded programs produce byte-identical sequences across `tyc run` and
  `tyc build` + CPython.
- **Recursive type aliases.** `type Json = None | bool | int | float |
  str | list[Json] | dict[str, Json]` is now legal — `cyclic_type_alias`
  only fires for cycles with no type constructor anywhere (no base
  case). Container literals resolve their element expectations through
  aliases and unions, so nested `Json` literals check.
- **`tyc::incompatible_override`** (warn): a subclass method overriding
  a base method with different arity, a narrower parameter, or an
  unassignable return — the LSP violation mypy/pyright flag.
- **`tyc::loop_closure_capture`** (warn): a closure created in a loop
  referencing the loop variable observes the *final* value at call time
  (`[lambda: i ...]` → `[2, 2, 2]`); the `lambda i=i:` idiom and
  immediately-invoked closures are exempt.
- **`tyc migrate`** now relocates class-body methods into `impl` blocks,
  rewrites `class X(Enum):` to the `enum` keyword, simplifies
  `field(default_factory=...)` to bare-literal sugar, and prunes the
  imports those rewrites orphan — migrated output checks with zero
  errors *and zero warnings*.
- **`?`-in-f-string** parse failures now carry a targeted hint (bind
  with `let v = fallible()?` first); `.dty` stubs count as project
  modules for import vetting; the no-arg `tyc trace` test can no longer
  hang on an inherited stdin pipe.

### Added — CLI / emit / VM

- **`tyc run --compile script.ty`** synthesises a throwaway scaffold
  (src/main.ty + minimal typhon.toml, `--temp` semantics, `uv sync`
  skipped) so single-file scripts build-and-execute without `tyc init`;
  `tyc build script.ty` now errors actionably instead of reporting
  "'script.ty/src' does not exist".
- **Emitted Python now imports `collections.abc` names it uses.**
  Annotations using checker-prelude names (`Iterator`, `Sequence`,
  `Callable`, …) previously only survived via `from __future__ import
  annotations`; runtime annotation resolution (`typing.get_type_hints`,
  FastAPI DI, pydantic) raised `NameError`. The VM also gained a
  `collections.abc` shim, so the idiomatic import no longer breaks
  `tyc run`.
- **VM stdlib fills:** `print(sep= / end= / file=sys.stderr / flush=)`
  with real `sys.stdout` / `sys.stderr` stream objects; `sum(start=)`;
  `random.uniform / gauss / randrange / choice / shuffle / sample`;
  `os.getcwd / remove / unlink / rmdir / mkdir / makedirs / rename /
  listdir` and `os.path.join / basename / dirname` (IO errors map to
  the matching Python exception types); `pathlib.Path.iterdir / glob /
  mkdir(parents=, exist_ok=) / unlink / read_bytes / write_bytes`;
  `dict.popitem(last=)` and `OrderedDict.move_to_end`; unary dunders
  (`__neg__` / `__pos__` / `__invert__`, `abs()` → `__abs__`).

## 0.12.0 — 2026-06-07 — VM `__lt__` parity, dict/str builtins, and deep library introspection

Adversarial stress-round follow-up against v0.11.0. A fresh sweep across
simple scripts, file/JSON I/O, ML-shaped numerics, agent/tool-dispatch
loops, SDK patterns, and multi-file projects surfaced six defects where
`tyc run` (the VM) silently diverged from `tyc build` + CPython, plus one
type-checker resolution gap. The build path and the type checker were
otherwise solid across the sweep (soundness probes for nullable misuse,
list invariance, newtype bypass, frozen reassignment, Result error-type
mismatch, and interface conformance were all correctly rejected).

A follow-up VM-vs-CPython differential review found four more parity
defects — `sorted` / `min` / `max` ignoring a user `__lt__` (silent wrong
output), and missing `dict.popitem` / `dict.fromkeys` / `str.translate` /
`str.maketrans` — all fixed below. The same pass widened the third-party
introspection used by `tyc check` / `tyc build` to capture parameter and
return *annotations*, so fully-typed pure-Python dependencies now get
argument-*type* checking (not just arity) at the call site. (The
remaining VM coroutine-generator limit and the introspection scope are
now documented rather than fixed — see `docs/vm.md` and
`docs/diagnostics/missing_argument.md`.)

### Fixed — VM / CPython parity

- **`str.replace(old, new, count)` honours the third `count` argument.**
  The VM ignored it entirely, so `"aaaa".replace("a", "b", 2)` returned
  `"bbbb"` instead of `"bbaa"` (and `count=0` was not the documented
  no-op). A negative count means "replace all", matching CPython.
- **`sorted(..., reverse=True)` and `list.sort(reverse=True)` are stable.**
  Both lowered to a stable ascending sort followed by an unconditional
  `.reverse()`, which flips the order of equal-key elements. They now
  reverse the *comparator* instead of the list, so equal keys keep their
  original relative order as CPython guarantees.
- **`json.dumps(obj, sort_keys=True)` sorts keys.** The kwarg was parsed
  and discarded; output stayed in insertion order. `sort_keys` now
  threads through both the compact and `indent=` serialisers recursively.
- **`math.isnan` / `math.isinf` / `math.isfinite` exist.** They were
  absent from the VM's `math` shim and raised `AttributeError`.
- **Float-presentation format types coerce int/bool operands.** `f"{42:.2f}"`
  printed `42` (the spec was dropped); `f"{n:e}"` on an int printed the
  bare integer. `e`/`E`/`f`/`F`/`g`/`G` now promote an int/bool operand to
  float before formatting, matching CPython.

### Fixed — VM comparison protocol (`sorted` / `min` / `max`)

- **`sorted()` / `min()` / `max()` honour a user `__lt__`.** They compared
  via the dunder-blind `Value::py_cmp`, which returns "equal" for class
  instances — so `sorted([R(1), R(3), R(2)])` with a custom `__lt__`
  returned the list *unsorted* and `min` returned the first element rather
  than the smallest. They now route through `Interpreter::value_cmp` (the
  same path `list.sort()` already used), so a user comparison dunder takes
  effect and the VM matches CPython. This was a silent-wrong-output defect
  in the same class as the `sorted(reverse=True)` stability bug fixed
  earlier this cycle. Covers both the no-kwarg native path and the
  `key=` / `reverse=` / `default=` keyword path.

### Added — VM builtin methods (`dict` / `str`)

- **`dict.popitem()`** removes and returns the last inserted `(key, value)`
  pair (LIFO, matching CPython 3.7+); raises `KeyError` on an empty dict.
  Previously `AttributeError: dict has no method 'popitem'`.
- **`dict.fromkeys(iterable[, value])`** builds a new dict with each key
  from `iterable` mapped to `value` (default `None`). Previously crashed.
- **`str.maketrans(x[, y[, z]])`** and **`str.translate(table)`** build and
  apply a translation table (dict / two-string / delete-string forms).
  Previously `AttributeError: 'str' object has no attribute 'translate'`.

### Added — third-party argument-*type* checking (annotation capture)

- **Venv introspection now captures parameter and return annotations.** The
  `inspect.signature` pass previously recorded only each parameter's name /
  kind / has-default, so every third-party parameter became `Type::Unknown`
  and only *arity* was checked. It now also reads `p.annotation` (and the
  return annotation) and maps the unambiguous scalar builtins (`int` /
  `str` / `bool` / `float` / `bytes` / `None`), the nullable forms
  `Optional[X]` / `X | None`, the parametric containers
  `list[X]` / `set[X]` / `frozenset[X]` / `dict[K, V]`, and fixed-arity
  `tuple[...]` (mapped recursively; a container whose element doesn't
  resolve degrades to a permissive `Unknown` rather than `list[Unknown]`)
  to Typhon types. A
  fully-typed pure-Python dependency now gets argument-*type* checking for
  both **free-function** and **constructor** calls through the same
  `tyc::type_mismatch` machinery project functions use — e.g. calling a
  `def fetch(url: str, ...)` with an `int`, or constructing a
  `Client(host: str, port: int)` with `port="oops"`, is rejected at compile
  time. Conservative by design: containers, `Optional`/unions, typing
  constructs, and foreign classes all degrade to a permissive `Unknown`, so
  the change can only *add* true positives, never reject valid code on a
  shape it can't model. Verified against the full 256-file example corpus
  with zero false positives.
- **Constructor arguments are now type-checked (closes an in-project
  soundness hole too).** The non-generic constructor path previously
  validated only arity, so `C(host="x", port="not-an-int")` for a project
  `class C: host: str; port: int` passed `tyc check` and crashed at
  runtime. A new `check_concrete_constructor_args` validates each
  positional / keyword argument against its concrete field type (the
  type-parameter fields of a generic class stay the job of the existing
  `check_generic_constructor_args`, so the two never double-report).
- **Too-many-positional is now caught for zero-field constructors** when the
  shape is authoritative for the constructor — a venv-introspected class
  (`requests.Session(1)` → "expected 0, got 1") or a normal project class
  with a fully-known hierarchy. `plain class` / `class!` (which may carry a
  hand-written `__init__` not reflected in the fields) are deliberately
  exempt, so the change adds no false positives (verified across the
  256-file corpus).
- **Scope / limits** (documented in `docs/diagnostics/missing_argument.md`):
  C-extension callables and typeshed-only (non-inline) annotations remain
  out of scope for the runtime-introspection path — those are covered by the
  new `ty` typeshed integration below.

### Added — `ty` typeshed integration (`[checker] external = "ty"`)

- **`tyc build` can run Astral's `ty` as a second-stage checker over the
  emitted Python**, gated by a new `[checker] external = "ty"` config key
  (`"none"` by default). This is Phase 1 of the long-documented plan in
  `docs/ty-integration.md`, and it's the genuine "works for every library"
  answer: `ty` checks against **typeshed**, so it catches misuse of
  C-extension and stdlib APIs that runtime venv introspection fundamentally
  can't see. Example: `os.path.join(1, 2)` passes `tyc check` (no inline
  signature) but is now caught at build time —
  `error[no-matching-overload]: No overload of function 'join' matches` —
  with the diagnostic re-attributed to the originating `.ty` line via the
  existing `.py.map` source maps. `ty` errors fail the build (CI-gating).
- The shared `run_ty_check` helper is factored out of the `tyc ty` command
  so the standalone command and the build-time hook use one code path.
  `[checker] external-args = [...]` forwards extra flags to `ty` verbatim.
- **`--with-ty` flag on `tyc build` and `tyc check`** — runs the `ty` pass
  for a single invocation without editing `typhon.toml`. `tyc build
  --with-ty` checks the emitted output directly; `tyc check --with-ty`
  (normally emit-free) builds to a throwaway directory first.

### `ty` Phase 2 (embedded) — prototyped and proven feasible, **not shipped**

- The embedded, in-process `ty` checker (calling `ProjectDatabase::check()`
  directly instead of spawning the CLI) was prototyped end-to-end and works.
  It is **not shipped**: it requires a git dependency on `astral-sh/ruff`,
  which the repo's `cargo deny` policy disallows (`[sources] unknown-git =
  "deny"`), and it offers **no capability** the subprocess path lacks (it's a
  perf optimisation). The subprocess integration (`[checker] external = "ty"`
  / `--with-ty`) remains the shipped path.
- **Correction worth recording:** `docs/ty-integration.md` (and earlier
  notes) claimed Phase 2 was blocked until Typhon migrated off its vendored
  Ruff fork, because `ty` consumes `ruff_python_ast`. That's **not** true —
  proven empirically: Typhon's vendored `ruff_python_ast`
  (`0.0.0-typhon-vendor`) and `ty`'s upstream `ruff_python_ast` (`0.0.0`)
  coexist in one dependency graph, kept apart by version. The real gate is
  the git-source supply-chain policy, not a crate-name conflict. Vendoring
  `ty` into `tyc/vendor/` (a path dep, no git source) is the path to shipping
  it later.
- A `.py.map` resolver fix landed alongside and is kept: `load_map_for` now
  resolves **build-relative** `.py` references (`main.py`, `pkg/mod.py`)
  against `<map_dir>/.sourcemaps/<rel>.py.map`, not just the absolute-path /
  adjacent layouts.

### Added — live third-party arg/type diagnostics in the editor (LSP)

- **`tyc lsp` now runs the venv signature introspection**, so a wrong-typed
  or wrong-arity call to an installed third-party dependency shows up as you
  type — not only on `tyc check` / `tyc build`. Previously the LSP checked
  project `.ty`/`.dty` shapes only; `enrich_project_shapes_with_venv` ran
  exclusively on the CLI, so `requests.get(12345)` had no editor squiggle.
- The introspection logic moved to a new shared crate **`tyc-venv`** (it was
  private to the `tyc` binary), now consumed by both the binary and
  `tyc-lsp`. The LSP holds a **persistent per-project `VenvSignatures` cache**
  (mirroring the completion-introspection cache), so a keystroke only shells
  to Python when a genuinely new dependency module appears; the cache
  invalidates itself on `.venv/pyvenv.cfg` mtime change (a `uv sync`). The
  allow-list is refreshed from `typhon.toml` each check via the new
  `allowed_top_level_from_project`. Verified end-to-end by driving the real
  `tyc lsp` server: `api.fetch(12345)` for `fetch(url: str, …)` publishes
  `tyc::type_mismatch: expected str, found int`.

### Added — `unintrospectable-dependency` warning (no more silent misses)

- **A declared dependency that's imported but can't be introspected now
  surfaces a warning** instead of silently skipping its third-party checks —
  the most dangerous failure mode for this feature (a skipped check looked
  identical to a clean pass). Fires when there's no reachable `.venv` /
  `python3`, or the package isn't installed, or it exposes no introspectable
  signatures. New `[strictness] unintrospectable-dependency` knob:
  `"warn"` (default) surfaces it, `"error"` fails the build/check (CI-gating),
  `"off"` restores the old silent behaviour. Per-top-level success tracking
  means a package whose root introspects fine isn't flagged just because one
  submodule failed; an installed, introspectable dependency produces no
  warning.

### Fixed — resolver

- **Dict comprehensions bind tuple-unpack targets.** `{k: v for k, v in
  d.items()}` reported `k` and `v` as unknown names — the dict-comp arm
  only declared single-`Name` targets, while list/set comps used the
  recursive `declare_loop_target`. Dict comps now use the same helper.

### Fixed — second stress round (sub-agent sweep across text/regex, numerics, and the object model)

- **`enum` keyword VM runtime.** `repr(Color.RED)` now renders
  `<Color.RED: 1>` (and enum members inside a container repr the same way,
  not as their backing dataclass fields). Value lookup `Color(2)` and name
  lookup `Color["RED"]` work, returning the singleton member and raising
  `ValueError` / `KeyError` on a miss, matching CPython.
- **`round(int, ndigits)` with negative `ndigits`** rounds to
  tens/hundreds/… (banker's rounding, staying an int) instead of returning
  the integer unchanged. `round(123456, -2)` → `123500`.
- **f-string `:c`** converts an int to its Unicode character (`f"{65:c}"` →
  `"A"`).
- **`!=` derives from a user `__eq__`** when the class defines no `__ne__`,
  instead of falling back to identity.
- **`hash()` dispatches a user `__hash__`** method on instances.
- **`math.prod`** added to the VM `math` shim.
- **`range(...)[i]`** integer indexing (with Python negative indexing).
- **bytes / bytearray are iterable** — `list(b"\x01\x02")` → `[1, 2]`, and
  `sum`/comprehensions over bytes work.
- **`enumerate(iterable, start=N)`** and **`zip(*iterables, strict=True)`**
  honour their keyword arguments (the VM previously rejected both).

### Fixed — emit path

- **Method/attribute access on an integer literal** is now parenthesised:
  `(255).to_bytes(4, "big")` instead of the invalid `255.to_bytes(...)`,
  which CPython rejects as a `SyntaxError` (`255.` parses as a float).
  Applies to attribute access and subscript.

### Fixed — third stress round (`re` module + container repr)

- **`re.sub` / `Pattern.sub` honour a callable replacement.** The VM
  previously stringified the function (`<function repl>`) instead of
  calling it per match. Callable replacements now receive a real Match
  object and their return value is substituted.
- **`re.sub` replacement templates use Python syntax.** `\1`…`\9`,
  `\g<name>`, `\g<N>`, and `\\` are expanded against the captures (the VM
  previously passed the template through Rust's `$1` engine, so `\g<name>`
  came out literally).
- **`re.split` with a capturing group includes the captured text**
  (`re.split(r"(\d)", "a1b2")` → `['a', '1', 'b', '2', '']`), matching
  CPython.
- **`Match.group("name")` and `Match.groupdict()`** resolve named groups
  (the VM previously `int()`-cast every group argument and crashed on a
  name).
- **`re.finditer` / `Pattern.finditer` and `re.subn` / `Pattern.subn`**
  added.
- **`count` / `maxsplit` arguments** on `re.sub` / `re.split` are honoured.
- **Container elements dispatch user `__repr__` / `__str__`.** Objects with
  a custom `__repr__` inside a list/tuple/set/frozenset/dict now render via
  that method (`[<1>, <2>]`) instead of the default dataclass repr. Enum
  members (`[<Color.RED: 1>]`), `Ok`/`Err`, frozensets-of-frozensets, and
  mappingproxy frozen dicts all render correctly; a depth cap guards
  self-referential containers.

### Fixed — fourth stress round (bytes / int / complex stdlib gaps)

- **bytes / bytearray methods** `split`, `rsplit`, `strip`, `lstrip`,
  `rstrip`, `startswith`, `endswith`, `find`, `index`, `replace`, `join`
  added to the VM (previously `AttributeError`).
- **`int.to_bytes(length, byteorder)`** and **`int.bit_count()`** added.
- **`complex("1+2j")`** (and `"3j"`, `"-1"`, `"2-3j"`, `"j"`) string parsing.

### Fixed — power operator complex results

- **A negative base raised to a non-integer power returns a complex number**
  (`(-8) ** (1/3)` → ~`1+1.732j`) instead of `nan`, matching CPython.
- **A complex base raised to a non-negative integer power** is computed by
  repeated multiplication for an exact result (`(1j) ** 2` → `-1+0j`).

### Fixed — checker soundness + a false-reject (third batch)

- **`**kwargs: T` value typing.** Keyword-argument values absorbed by a
  `**kwargs: T` parameter are checked against `T` — `f(a=1, b="oops")` for
  `def f(**kwargs: int)` is now rejected (was unchecked; crashed at
  runtime). `**kwargs: object` accepts anything. (Covers free/local
  functions; method/cross-module `**kwargs` value-checking is still open.)
- **Contravariant `Callable` parameters.** Passing a function with a
  more-general parameter type where a more-specific one is expected is sound
  and now accepted: `Callable[[Animal], str]` is assignable to
  `Callable[[Dog], str]` (params contravariant via the inheritance-aware
  `is_assignable`); the unsound reverse stays rejected.
- **`unsafe:` value leak into an annotated assignment.** A value produced
  inside an `unsafe:` block that flows into a concrete-typed `let n: T = v`
  now fires `tyc::unsafe_value_leak` (previously only audited on `return`);
  re-asserting inside the block or targeting `object`/`T?` is exempt.

### Fixed — VM nested-package `pub *`

- **`pub *` in a package's `__init__.ty` is aggregated under `tyc run`.**
  The VM module loader now scans the package directory when an `__init__.ty`
  contains `pub *`, loading each sibling module / sub-package and
  re-exporting its `pub` names — so `from pkg import f` resolves in the VM
  the same way it does after `tyc build` (previously `AttributeError:
  module 'pkg' has no attribute 'f'`).

### Fixed — type-checker soundness (union member access)

- **Operations on a union type must be valid for every member.** The
  checker previously accepted an operation if *any* member supported it, so
  `let x: int | str = "two"; x + 1` type-checked clean then crashed with a
  runtime `TypeError`. Now binary operators, attribute/method access, and
  `len()` are checked against *all* members of a union (`x + 1` on `int |
  str` → `operator_type_mismatch`; `x.upper()` → `attribute_not_found` on
  `int`). Conservative: members that are user classes with unknown
  hierarchy, `__getattr__`, `Unknown`, `TypeVar`, or `Any` stay permissive,
  so legitimate duck-typed unions and narrowed uses still pass. Corpus
  unchanged; no example needed a fix.

### Fixed — VM exception args

- **Builtin exceptions keep all constructor arguments.** `Value::Exception`
  gained an `args` tuple, so `ValueError("a", "b", 3).args` is `('a', 'b',
  3)` (was `('a',)`), `str(e)` of a multi-arg exception is the tuple form,
  and the args survive through `raise` into an `except ... as e` handler.
  `e.__cause__` / `e.__context__` read as `None` (exception chaining storage
  is still a backlog item).

### Fixed — comptime operators

- **`comptime` now supports `//`, `%`, and `**`** (floor-division, modulo,
  power), matching the documented arithmetic surface and Python semantics
  (`-7 // 2 == -4`, `-7 % 2 == 1`, `2 ** 10 == 1024`, `2 ** -2 == 0.25`).
  Division/modulo by a zero divisor produces a clean comptime error.

### Fixed — VM property setters and `dir`

- **`@<prop>.setter`** is honoured: `obj.prop = v` invokes the setter
  (previously the `@c.setter` decorator crashed with `NameError` and the
  assignment bypassed the setter).
- **`dir(x)`** returns the sorted attribute names of an instance / class /
  module (was `NameError`).

### Fixed — VM parity with the checker false-reject fixes

- **`__getattr__` resolves missing attributes** under `tyc run` (was
  `AttributeError`), matching the build path.
- **A walrus binding in a comprehension leaks its last value** to the
  enclosing scope under `tyc run` (was `NameError`).

### Fixed — type-checker false-rejects (valid code wrongly rejected)

- **`plain class` and `class!` may define a hand-written `__init__`.**
  `tyc::manual_init` no longer fires on them (a `plain class` generates no
  constructor and `class!` preserves the user's `__init__` verbatim). It
  still fires for a normal `class` / `model`. (The `class!` half also
  needed the resolver to recognise raw classes in the `tyc check` path,
  which doesn't thread the `ClassKind::Raw` line markers — `class!` names
  are now scraped from source like `plain class` names.)
- **`tyc::class_attr_shadows_slot` no longer fires on `plain class`** (its
  class-level defaults are real class attributes, not slot descriptors).
- **A class defining `__getattr__`** suppresses `tyc::attribute_not_found`
  for attribute access on its instances.
- **Attributes assigned via `self.x = ...` in a method** are tracked, so
  `self.d[k]` no longer false-positives `attribute_not_found`.
- **A walrus binding in a comprehension** (`[y for x in xs if (y := f(x))]`)
  leaks to the enclosing scope, matching Python.

### Fixed — sixth stress round (VM data model, part 2)

- **List slice assignment** `xs[1:3] = [...]` (contiguous and extended-step).
- **`__index__`** is honoured for subscripting (`xs[idx]` / `xs[idx] = v`).
- **`del obj[key]`** dispatches `__delitem__`; **`del obj.attr`** removes an
  instance attribute.
- **`@cached_property`** is invoked on read (returns the value, not the bound
  method); class-level `lazy let` rides on the same path.
- **`__iter__` returning `self`** (the standard iterator idiom) no longer
  stack-overflows — the VM drives `__next__` to `StopIteration`.
- **Function `__name__` / `__qualname__`** (also on natives and bound
  methods).
- **Set literal star-unpack** `{*xs, 9}`.
- **Bare-class `raise`** (`raise StopIteration` / `raise SomeError`)
  instantiates the exception, matching Python.

### Fixed — sixth stress round (VM exception model)

- **Builtin exception hierarchy catching.** `except ArithmeticError` now
  catches `ZeroDivisionError`, `except LookupError` catches
  `KeyError`/`IndexError`, `except OSError` catches `FileNotFoundError`,
  etc. Previously only the exact type and `Exception`/`BaseException`
  matched, so intermediate-base handlers silently let exceptions escape.
- **Bare `raise` (re-raise)** inside an `except` handler re-raises the
  active exception instead of erroring with "No active exception".
- **An exception raised in a `finally` replaces the in-flight exception**
  (CPython semantics) instead of being discarded.
- **`type(exc).__name__`** reports the concrete kind (`TypeError`) instead
  of the generic `Exception`.
- **`__exit__` receives `(exc_type, exc_value, None)`** when the `with`
  body raised, and **a truthy return value suppresses the exception**.
  Previously `__exit__` always got `(None, None, None)` and could not
  suppress.

### Fixed — fifth stress round (VM data model + a second soundness hole)

VM:
- **`__bool__` / `__len__` are consulted for truthiness** (`bool(x)`, `if x`,
  `and`/`or`/`not`, ternaries, comprehension filters, match guards, `assert`).
  An empty `__len__` object is now falsy.
- **Dynamic-attribute builtins** `getattr` (with default), `setattr`,
  `hasattr`, `delattr`, `vars` added to the VM.
- **Class-level attribute access** — `ClassVar[T]` fields and `plain class`
  constants are readable as `Cls.X` and `instance.X` (the VM was treating
  every annotated class-body assignment as an instance slot). Root cause:
  the VM's `run` path never passed the preprocessor's plain/raw/frozen
  class-kind markers to the desugarer, so `plain class` / `class!` /
  `class … frozen` were desugared differently from `tyc build`; the markers
  are now threaded through.

Type-checker soundness:
- **Optional element types are preserved on extraction.** Indexing,
  iterating, or comprehending a `list[T?]` / `dict[K, V?]` / set yields `T?`,
  not `T`. Previously every extraction dropped the `?`, so `let a: Animal =
  src[0]` (with `src: list[Animal?]`) type-checked clean then crashed with
  `AttributeError: 'NoneType'`. Comprehensions are now type-checked at all
  (they previously inferred `Unknown`). The fix surfaced and corrected one
  genuine latent unsoundness in `examples/68-json-rpc-builder`.

### Fixed — type-checker soundness

- **Generic-class constructor arguments are validated against the bound
  type parameters.** `let b: Box[int] = Box("hello")` (and `Box[int](...)`
  / `Pair[int, str](...)`) now raise `tyc::type_mismatch` instead of
  type-checking clean and crashing at runtime. The check is conservative —
  pure inference (`Box(5)`), `int`→`float` widening, and `None` into a `T?`
  field still pass.

### Known gaps documented (not yet fixed)

- `@contextmanager` generators used as `with` context managers still raise
  `NotImplementedError` under `tyc run` (the tree-walking VM materialises
  generators eagerly). Use `tyc build` + CPython.
- The VM's seeded `random` does not reproduce CPython's Mersenne Twister.
- `set`/`dict` keying still uses a structural hash key rather than a user
  `__hash__`/`__eq__` (the `hash()` builtin and `!=` were fixed; the keying
  path is deeper). Regex backreferences-in-pattern (`(\w+) \1`) and
  lookaround remain unsupported by the underlying finite-automaton engine.
  Counter/defaultdict/OrderedDict repr, `Path.parent` returning a `Path`,
  `float.hex()`, and `decimal`/`fractions`/`statistics` modules remain on
  the backlog.

## 0.11.0 — 2026-06-04

VM parity sweep + `enum` keyword. A fresh adversarial stress round
against v0.10.0 surfaced 22 findings — almost entirely in the VM, with
a handful of type-checker coherence gaps. The language frontend and
the build path (`tyc build` → CPython) held up; this release closes
every finding from the round, lands the proposed `enum` keyword as a
first-class declaration form, and introduces two new VM value kinds
(`Value::Complex` for native complex arithmetic, and a dict-view kind
behind `dict.keys()` / `.values()` / `.items()` so they repr and
behave like CPython).

### Added — `enum` keyword

`enum Name:` is now a first-class declaration that sugars over
`enum.Enum`, mirroring how `model` sugars over `pydantic.BaseModel`
and `class!` sugars over a framework base. Bare members (`CIRCLE`,
`SQUARE`) auto-fill with `enum.auto()`; explicit `RED = 1` is
preserved. `tyc-syntax` preprocesses the header / body, `tyc-emit`
injects `import enum` when an `enum.*` base is present, `tyc-resolve`
adds `enum` to the builtin prelude so `tyc check` accepts it before
the import is injected, and `tyc fmt` round-trips the header and
members. Mixed forms work too — `enum.auto()` continues numbering
from the last explicit value.

```typhon
enum Shape:
    CIRCLE
    SQUARE
    TRIANGLE

enum Color:
    RED = 1
    GREEN = 2
    BLUE = 4
```

### Added — VM `Value::Complex` and dict-view kind

- **`Value::Complex(f64, f64)`** is a real VM value. `complex(re, im)`
  / `complex("1+2j")` construct it, the `complex` literal form parses,
  arithmetic between complex / int / float promotes correctly, the
  reflected dunders (`__radd__` / `__rmul__` / …) dispatch, and
  `complex` instances are hashable for dict / set keys. Previously
  every complex-typed expression panicked at the VM boundary.
- **`Value::DictView`** backs the iterators returned by `dict.keys()`
  / `.values()` / `.items()`. They repr as
  `dict_keys([...])` / `dict_values([...])` / `dict_items([...])`,
  iterate, support `len`, are membership-testable with `in`, and are
  re-iterable. Previously each method materialised a fresh list, so
  `d.keys() == d.keys()` was identity-false and `repr(d.keys())`
  printed `[...]`.

### Added — VM enum runtime and bare-`super()` rewrite

- **`enum` module is native.** `enum.Enum` / `enum.auto()` resolve under
  `tyc run`, members materialise on first class-body execution, the
  class iterates in declaration order, and `ClassName.MEMBER` repr
  matches CPython (`<Shape.CIRCLE: 1>`). A `loading_modules` recursion
  guard prevents the enum module from re-entering itself.
- **Bare `super()` rewritten to two-arg form** in `tyc-desugar`. The
  zero-arg `super()` crashed emitted code under
  `@dataclass(slots=True)` (which orphans the `__class__` cell). A new
  `rewrite_bare_super` pass runs after the impl / extend merge and
  rewrites every bare `super()` inside a method body to the explicit
  `super(EnclosingClass, self)` form, stopping at nested def / class
  scopes. Explicit `super(X, y)` calls are left untouched.
- **`__call__` dispatch on callable instances.** `inst(args)` for a
  class that defines `__call__` now dispatches the dunder instead of
  raising `TypeError: object is not callable`.
- **`__post_init__` invoked after auto-generated construction.** The
  build path already did this; the VM was silently skipping it, so a
  dataclass with `__post_init__` produced a half-initialised instance.
- **Multi-level inheritance field accumulation.** A subclass three or
  more levels deep now accumulates fields from every ancestor in MRO
  order, not just the immediate base.

### Added — instance operator dunders + subscript `__missing__`

Builds on v0.10.0's dunder dispatch. The generic operator handler in
`binop` now reaches every numeric / bitwise / matmul slot
(`__add__` / `__sub__` / `__mul__` / `__truediv__` / `__floordiv__` /
`__mod__` / `__pow__` / `__matmul__` / `__lshift__` / `__rshift__` /
`__and__` / `__or__` / `__xor__`) with reflected fallback, on every
instance pair regardless of class — this is what unblocks
`pathlib._Path / "subdir"` and the new datetime arithmetic shims.
Subscript `__missing__` fires when `__getitem__` doesn't find the key,
which is what backs the new `defaultdict` factory.

### Added — VM stdlib expansion

- **`collections.defaultdict(factory)`** materialises as an
  Instance-backed dict that consults `factory()` on missing-key
  access (`subscript __missing__`). `dd[k] += 1` works.
- **`datetime` module shim.** `datetime.datetime(y, mo, d, ...)`,
  `.now()`, `.fromisoformat(...)`, `.isoformat()`, `+ timedelta`,
  comparisons, and `timedelta(seconds=...)` arithmetic resolve
  natively. Naïve / UTC only; tz-aware arithmetic still needs
  `--compile`.
- **`pathlib` module shim.** `Path("a") / "b"` joins via `__truediv__`,
  `.parent` / `.name` / `.stem` / `.suffix` / `.suffixes` / `.parts`
  resolve, and `str(Path(...))` / `repr(Path(...))` match CPython.
  `.read_text` / `.write_text` are already wired through v0.10.0's
  `open()` plumbing.
- **`bytes` methods** (`decode` / `hex` / `fromhex` / `count` / `find` /
  `rfind` / `startswith` / `endswith` / `split` / `strip`),
  **`itertools.groupby`**
  honours `key=` instead of grouping by identity, **`re.Match.group(n)` /
  `.groups()` / `.groupdict()`** return the real capture groups (the
  prior shim returned the whole match for every group index),
  **`str.split(maxsplit=…)`** as a pure-keyword arg, **f-string
  `{x=}`** debug conversion renders `x=<repr>`, and **`str %`** /
  **f-string `%`** percent format types work at runtime.
- **`builtins.round`** uses banker's rounding (half-to-even) instead of
  away-from-zero, matching CPython.

### Changed — VM value semantics align with CPython

These were silent-wrong outcomes under v0.10.0 (`tyc run` returned a
different value than `tyc build` + `python`) and are now fixed in
`tyc-vm/src/value.rs`. Programs that relied on the old behaviour will
see different (correct) results:

- **Dataclass instance equality is value-based** (same class + all
  fields equal recursively) instead of identity. The class identity
  test uses the underlying `Class` pointer, not the name, so distinct
  same-named classes from different modules no longer collide.
- **Dataclass instance `repr` is `Name(field=value, ...)`** in declared
  field order. Previously printed `<Name instance>` for every
  dataclass.
- **Dataclass instances are hashable** via a new `HashKey::Instance`
  variant (class identity + fields sorted by name), so frozen-dataclass
  dict / set keys work and equal-field instances collide as keys.
- **Set / frozenset equality is order-independent**, matching CPython
  set semantics. Two sets with the same members in different insertion
  order now compare equal.
- **Set / frozenset repr** sorts elements by a canonical key for
  deterministic, CPython-matching order.
- **Float `repr`** matches CPython's `repr(float)` — shortest
  round-tripping form, scientific notation for exp < -4 or ≥ 16
  (`e+NN` / `e-NN`, ≥ 2 exponent digits), `-0.0` preserved.

### Added — type checker tightening

- **`None` flows into `object`.** A `None`-valued expression now
  satisfies an `object` parameter / annotation, matching CPython's
  `None: object` invariant. The prior rejection blocked common
  defaulting patterns (`def log(msg: object = None)`).
- **`str %` is type-checked.** `"x=%d" % "not an int"` now fires
  `tyc::operator_type_mismatch` against the inferred conversion-spec
  shape, matching the existing `str.format` check.
- **Builtin scalar attribute / subscript / iteration validated.**
  `(5).items()`, `5["a"]`, and `for x in 5:` now fire the appropriate
  diagnostic at check time instead of crashing at run time.

### Fixed — instance equality / hashing key on class identity

`__eq__` / `__hash__` on user instances were keyed on the class name,
so two distinct classes named `Point` from different modules compared
equal and shared a hash bucket. The dispatch now keys on the
underlying `Class` pointer (identity-equal in the VM's interned class
registry), so cross-module same-name collisions are gone.

### Fixed — generated `typhon.toml` includes `allow-secret-comptime`

`tyc init` now seeds `allow-secret-comptime = false` in the generated
`typhon.toml` under `[strict]`, matching the documented default and
making the escape hatch self-discoverable. Existing projects are
unaffected; the knob continues to be opt-in by setting it to `true`.

### Fixed — docs-site high-contrast / card-hover a11y

High-contrast mode lifts card text contrast, normalises focus rings on
hover transitions, and keeps card interactivity legible when
`prefers-contrast: more` is set. Card-hover animations remain wrapped
by `prefers-reduced-motion`.

### Fixed — venv batch introspection retries transient fork failures

`tyc-introspect` retries up to 4 times with exponential backoff
(2s / 4s / 8s / 16s) when a venv-introspection subprocess fails with a
transient fork / clone error, so CI environments with constrained
process tables don't see spurious `tyc::attribute_not_found` cascades.

### Changed — emit hot path: decorator matching + complex emission

`tyc-desugar`'s decorator-list matching no longer heap-allocates per
visited decorator, and complex-number literal emission in `tyc-emit`
shares a stack buffer with the `itoa` / `ryu` paths. Continues the
v0.10.0 emit hot-path effort.

### Known limitations carried forward from v0.10.0

- Lazy / unbounded VM generators still need `tyc build` (eager
  collection caps at 1M items).
- `@contextmanager` generators inside `with` blocks still need
  `tyc build` under the VM.
- Nested-model `pydantic.model_validate` is not type-directed in the
  VM; deeply-nested models still need `tyc build`.
- Tz-aware `datetime` arithmetic still needs `tyc build` (the native
  shim is naïve / UTC only).
- Preprocess line-number leakage (B15) for `impl Alias:` distribution
  over sealed unions — unchanged from v0.9.0.

## 0.10.0 — 2026-06-01

VM completeness release. Stress-testing the tree-walking VM past v0.9.2
surfaced a large batch of correctness and coverage gaps that prevented
`tyc run` from being a drop-in replacement for `tyc build && python`
on real-world programs. This release closes the biggest of them — the
VM now dispatches dunders / rich-comparisons on user classes, runs
finite generators, models `type(x)` as a real type object, and ships
the long-tail of missing string / set / math / json / time builtins.
The type checker also picks up three exhaustiveness / augmented-assign
false-positive fixes, and `tyc-emit` shaves heap allocations out of
the literal-emission hot path.

### Added — VM dunder dispatch and rich comparisons

- **Operator overloading on instances.** `__add__` / `__sub__` /
  `__mul__` / `__truediv__` / `__floordiv__` / `__mod__` / `__pow__` /
  `__matmul__` / `__lshift__` / `__rshift__` / `__and__` / `__or__` /
  `__xor__` plus the reflected `__radd__` / `__rmul__` / … forms now
  dispatch on user-class instances. Previously `a + b` for two user
  instances raised `TypeError: unsupported operand type`.
- **Rich comparisons on instances.** `__eq__` / `__ne__` / `__lt__` /
  `__le__` / `__gt__` / `__ge__` now dispatch. The `in` operator and
  `list.index` / `list.count` / `list.remove` / list-tuple membership
  now use `__eq__`-aware comparison instead of identity, so they work
  on instances that define equality.
- **`__str__` / `__repr__`** honoured by `print` / `str` / `repr` /
  f-strings. `__len__` / `__getitem__` / `__contains__` dispatch on
  the matching builtin call.
- **`@property` getters** invoked on attribute read. **`@classmethod`**
  binds the class as `cls`. Both inherited through bases.
- **Inherited `@property` / `@classmethod` markers cleared on
  override.** A subclass plain method shadowing an inherited property
  no longer carries the descriptor marker.

### Added — VM generator support

- **`yield` / `yield from` finally work under `tyc run`.** A tree-walk
  can't suspend a frame and `Rc` values aren't `Send` (ruling out
  thread-based coroutines), so generators are eagerly materialised: a
  yield-bearing function runs to completion with each yielded value
  pushed onto a per-call buffer, and the call returns an iterator over
  the collected values. Detected via `body_is_generator` (scans for
  `yield` without crossing nested function / lambda boundaries); nested
  / recursive generators get a stack of buffers.
- **`GENERATOR_CAP = 1_000_000`** bounds the worst case (`while True:
  yield`) to a clear `RuntimeError` instead of an unbounded hang. Lazy /
  unbounded generators still need `tyc build`.
- **`@contextmanager` generators in `with`** get a clear "use `tyc
  build`" message — eager collection runs setup + teardown at call
  time, so the `with` body can't run between them.

### Added — VM `type(x)` as a real type object

`type(x)` previously returned a plain string, so two common idioms
were silently broken: `type(x).__name__` produced a bound method, and
`type(x) == int` was always false. It now returns a type object —
user instances map to their declaring `Class`, builtins map to a
lightweight named class object. `type(x).__name__` / `Cls.__name__`
resolve to the type name, `str(type(x))` renders `<class 'int'>`, and
equality holds across all the expected cases: `type(a) == type(b)`,
`type(inst) == SomeClass`, `type(5) == int` (matched against the
builtin constructor's name), `type(5) == type(6)`. Native==Native
stays identity-only so distinct bound methods don't compare equal,
and builtin type objects are cached singletons so `Class` equality is
identity-based (no cross-module same-name collisions).

### Added — VM pydantic `model_validate` / `model_dump`

`Model.model_validate(mapping)` constructs a model instance from a
dict (maps fields to constructor kwargs); `inst.model_dump()` returns
a dict of the instance's fields in declaration order, and
`model_dump_json()` the JSON form. Flat `model` classes are now
usable under `tyc run`. Nested-model validation is not type-directed
yet — a nested dict stays a dict; use `tyc build` for deeply-nested
models.

### Added — VM keyword args to builtin methods

- `max()` / `min()` accept `key=` and `default=` keyword arguments.
- `list.sort()` accepts `reverse=` and `key=` (previously rejected all
  kwargs). `list.sort` honours user `__lt__` / `__eq__` via
  `interp.value_cmp` for both the keyed and unkeyed paths.
- Implemented via a kwargs sentinel (`make_kwargs_sentinel` /
  `split_kwargs`) since native fns have no kwargs slot. The dispatcher
  unpacks the trailing sentinel before invoking the builtin.

### Added — VM missing string / set / numeric / time / json builtins

- **String methods**: `index`, `rindex`, `center`, `ljust`, `rjust`,
  `zfill`, `rsplit`, `partition`, `rpartition`, `removeprefix`,
  `removesuffix`, `casefold`, `isnumeric`, `istitle`, `expandtabs`.
  `strip` / `lstrip` / `rstrip` now honour their `chars` argument
  (previously ignored, silent wrong results). `str.format`
  stringifies values through `str_of` so a user `__str__` is
  honoured.
- **Set algebra**: `union`, `intersection`, `difference`,
  `symmetric_difference`, `issubset`, `issuperset`, `isdisjoint`,
  `update`. `frozenset.union` / `intersection` / `difference` /
  `symmetric_difference` preserve the frozen sentinel; `update` is
  rejected on frozensets.
- **`dict(other_dict)`** shallow-copies; **`dict(**kwargs)`** keyword
  form works.
- **`divmod`**: raises `ZeroDivisionError` (not `ValueError`) for int
  and float divide-by-zero, with CPython messages.
- **`pow`**: 2-arg and 3-arg modular pow.
- **`format`** / **`ascii`** added. **`ascii`** also registered as a
  known builtin in the resolver.
- **`int(str, base)`**: now supports `base=0` (autodetect 0x / 0o /
  0b radix) and validates the base is an integer.
- **`math.gcd` / `lcm` / `factorial` / `isqrt` / `comb` / `perm`**
  reject non-integer args (a float cannot be interpreted as an
  integer).
- **`len(obj)`**: a user `__len__` must return a non-negative int.
- **`str_of` / `repr_of`**: a user `__str__` / `__repr__` returning a
  non-`str` raises `TypeError`.
- **`json.dumps(indent=…)`** pretty-prints.
- **`time.perf_counter`** and **`process_time`** added.
  **`time.monotonic`** fixed (was always returning ~0).
- **Unbound builtin-type methods** (e.g. `str.lower(x)`) work,
  unblocking the documented pipe idiom that lowers to
  `str.lower(x)`.

### Fixed — VM iterator-adapter panic

`enumerate` / `zip` / `map` / `filter` panicked with
`RefCell already borrowed` the instant they were iterated. The match
scrutinee in `iter_next` held a borrow that the matched arm
re-borrowed when it recursed. The borrow is now released before the
recursive call.

### Fixed — `Path.read_text` / `write_text` / `open` tolerate
`encoding=` / `errors=`

The VM doesn't model these kwargs (it is always UTF-8), but the
builtins now accept and ignore them instead of rejecting the call.

### Added — type checker exhaustiveness fixes

- **Exhaustive `match` on `bool` and string-literal unions.**
  `match b: case True / case False` and `match s` over a `type C =
  "a" | "b"` union matched on every member no longer false-positive
  `tyc::missing_return`. `cases_cover_type` now certifies a `bool`
  subject when both arms (or a wildcard) are present, and a `LitStr`
  subject when a guardless `case "literal":` covers each variant.
- **Irrefutable fixed-arity tuple patterns recognised as exhaustive.**
  A `match` on a `tuple[int, int]` ending in a guardless
  `case (x, y):` covers every inhabitant (the tuple's length is
  statically known), but the missing-return analysis only certified
  sequence coverage when a tail-star arm was present. Variadic
  `tuple[int, ...]` is intentionally excluded; non-exhaustive tuples,
  fixed-length patterns over variable-length lists, and wrong-arity
  patterns all still fire.
- **Augmented assignment on scalar targets is type-checked.**
  `s += 5` (str + int) now fires `operator_type_mismatch`, matching
  the existing check on `s = s + 5`. Restricted to scalars
  (int / float / bool / str / bytes); mutable containers keep their
  looser in-place semantics (`list += any_iterable`) to avoid false
  positives.

### Fixed — strictness knob plumbing

`allow_secret_comptime` was documented in `typhon.toml` strictness
config but never threaded into `analyse_secret_literal_bindings`, so
the user-facing escape hatch had no effect. Now wired through.

### Changed — emit hot path heap allocations

- Integer and float literal emission switched from heap-allocating
  `.to_string()` / `format!` to stack-allocated `itoa` / `ryu`
  buffers in the AST emitter. Falls back to `to_string()` for
  bigints outside `i64`/`u64`; handles `NaN` / `inf` explicitly
  since `ryu` doesn't support them.
- Char and string emission in `tyc-emit` no longer allocates per
  call.

### Fixed — examples / docs-site polish

- `examples/apps/13-vector-db` dropped invalid explicit type args on
  function calls (`new_collection[int](...)`) that the v0.9.0 checker
  correctly rejects. The brackets are gone; inference deduces the
  type parameter at every call site.
- docs-site a11y: alt text on the hero image, `<kbd>` tags around
  keyboard shortcuts, `:focus-visible` extended to inputs and
  textareas, `prefers-reduced-motion` wrapping on card hover
  animations, table-row hover background transition.

### Known limitations carried forward

- Lazy / unbounded VM generators still need `tyc build` (eager
  collection caps at 1M items).
- `@contextmanager` generators inside `with` blocks still need
  `tyc build` under the VM (eager collection runs setup + teardown
  at call time).
- Nested-model `pydantic.model_validate` is not type-directed in the
  VM; deeply-nested models still need `tyc build`.
- Preprocess line-number leakage (B15) for `impl Alias:` distribution
  over sealed unions — unchanged from v0.9.0.

## 0.9.2 — 2026-05-27

Bugfix point release closing a cross-module regression surfaced by the
v0.9.1 MNIST CNN stress sweep. No language, runtime, or
diagnostic-surface changes.

### Fixed — cross-module `tyc::attribute_not_found` on `class!` subclasses of foreign bases

A `class! Sub(Foreign):` (e.g. `class! HttpError(Exception): code: int`)
declared in one module and imported by another false-positived
`tyc::attribute_not_found` on every inherited / framework-provided
attribute access. The same access pattern stayed (correctly) lenient
in-module — the regression only fired across module boundaries.

The root cause was in cross-module shape ingestion. When the consumer
checker seeds external `class_shapes` (from a sibling module's
`extract_module_shapes`), it never seeded the companion `class_parents`
map. The four hierarchy walkers
(`class_hierarchy_fully_known`, `find_method`, `find_field`,
`class_inherits_from`) all consult `class_parents` to traverse the
inheritance chain — so for an imported `HttpError`, the walks stopped
at `HttpError` itself, never saw `Exception`, and
`class_hierarchy_fully_known` reported the chain as "fully known". The
v0.8.0 attribute-existence check then fired on every attribute that
HttpError didn't declare directly, even though the v0.7.1 foreign-base
suppression should have kicked in.

The fix seeds `class_parents` from `InterfaceShape.bases` during the
external-shape ingestion (`check_module_with_imports`).
`InterfaceShape.bases` already crosses the module boundary as part of
the shape; it just wasn't being unpacked into the parents map. The
in-module `collect_classes_and_functions` pass continues to insert into
`class_parents` later in the same checker run; we use
`entry(..).or_insert_with(..)` so a local declaration of the same name
still wins on collision.

After the fix, the four hierarchy walks see the same parent chain for
cross-module classes that they see for in-module ones, the v0.7.1
foreign-base leniency kicks in correctly, and downstream code that
imports `class! HttpError(Exception):` (or `class! M(nn.Module):`,
`class! ParseError(ValueError):`, etc.) no longer needs an `unsafe:`
shim or per-attribute annotations. Two new tests guard against
regression: one asserts the cross-module bogus access is lenient when
the hierarchy includes a foreign base, the other asserts a bogus
access on a fully-known cross-module class (no foreign base) still
fires the diagnostic — guarding against an over-broad fix.

## 0.9.1 — 2026-05-27

Bugfix point release closing two issues surfaced by a v0.9.0 stress
sweep on a six-package PyTorch MNIST CNN. No language, runtime, or
diagnostic-surface changes.

### Fixed — `tyc fmt` round-trip corruption

`tyc fmt` could rewrite valid source into invalid (and in one case
silently-empty) output. Four corruption modes all stemmed from the
same underlying gap — the formatter ran the desugar pipeline's
preprocess pass (which expands `impl Alias:` for sealed-union aliases
into one synthetic `impl Variant:` block per variant, and which
records line-shifting strips against the pre-normalisation source),
then applied PEP-8 blank-line insertion that shifted line indices the
postprocess restoration step still used unshifted:

- **`impl <SealedUnionAlias>:` no longer mangled.** A header like
  `impl AppError:` on a `type AppError = ParseErr | NetErr` no longer
  expands into `class __typhon_impl_AppError(object):` plus a bare
  leftover `impl` token on a separate line. The formatter now runs a
  format-mode preprocess that skips the sealed-union expansion
  entirely (the new `PreprocessOptions.expand_impl_sealed_unions =
  false`); the desugar / build / check pipelines all continue to
  expand as before.
- **`frozen` modifier preserved.** `class P frozen:` used to come back
  as `class P:` after formatting, silently downgrading a frozen
  dataclass to a mutable one. The preprocessor now records a
  `TyphonKeyword::Frozen` entry on every strip site and the
  postprocess pass reinserts the modifier after the class name and
  type-param list, before the base list and trailing colon.
- **`pub *` no longer deleted.** A standalone `pub *` line in
  `__init__.ty` used to come back as an empty file (so every package
  facade silently became empty and downstream callers got
  confusing `ImportError: cannot import name …` failures). The
  preprocessor now records a `TyphonKeyword::PubStar` entry and the
  postprocess pass restores the marker.
- **Multi-line kwarg `=` no longer respaced.** `P(a=3, b=4)` on a
  single line was kept tight (PEP-8), but the same call spread over
  multiple lines came back as `a = 3, b = 4` because the per-line
  spacing rule tracked paren depth line-locally. The depth now carries
  across lines via the file-level normaliser, so continuation lines
  inside an open `(` keep kwargs tight too.
- **Line-index translation across blank-line insertion.** PEP-8
  blank-line insertion before top-level `def`/`class` shifted line
  indices for the entire tail of the file; keyword restoration then
  applied `Pub`/`Frozen`/`Impl`/etc. prefixes to the wrong lines.
  `normalise_whitespace_with_map` now returns an input→output line
  index map that the formatter applies to the stripped / optional /
  lazy-import lists before postprocess walks them.

### Fixed — sealed-union flow through `pub *` package facades

An exhaustive `match` over a sealed-union variant imported through a
`pub *` package facade fired `tyc::missing_return` on every arm-
terminated function, even though the exhaustiveness checker accepted
the match (no `tyc::non_exhaustive_match` diagnostic). The two
analyses disagreed because the consumer's `sealed_unions` registry
was seeded from the package's `__init__.ty` shape — which is empty
when the file is just `pub *` — and the reachability/return pass
falls through to "not a sealed union" when the variant list is
missing.

The fix aggregates the `pub *` facade at the shape-map level, mirroring
what the build pipeline already does at the source level (synthesising
`from .sibling import …` lines). A new
`tyc::commands::util::aggregate_pub_star_shapes` runs after
`collect_project_shapes` and before the per-file check loop in both
`tyc check` and `tyc build`: every `__init__.ty` carrying `pub *`
gets its sibling modules' `pub` surface and every direct sub-package's
effective surface merged into the package's shape entry. Sub-packages
are processed deepest-first so a parent picks up the already-
aggregated child surface. First-write-wins on collisions (cross-
sibling name conflicts are independently surfaced by
`detect_pub_star_diagnostics`).

After this fix, `from <pkg> import Command` in a downstream module
sees `Command` as the same sealed-union alias the source module
declared, with the same variant list — so an exhaustive arm-
terminated match on `Command` no longer surfaces `missing_return`,
and the user no longer needs the `mut result: …` sentinel
workaround.

## 0.9.0 — 2026-05-27

Stress-test cleanup release. v0.8.1 stress testing surfaced 36
findings spanning the type checker, VM, parser, lowering passes,
diagnostics, and CLI. This release closes 32 of them — the VM is now
usable as the daily-driver runner the docs always advertised, the
type checker plugs several silent-correctness gaps, and the
diagnostic surface gets a polish pass.

### Added — VM coverage (closing the gap between `tyc run` and `tyc build && python build/main.py`)

- **`Result` combinators** (`.map` / `.map_err` / `.and_then` /
  `.or_else`) now work in the VM via bound `NativeFn` wrappers that
  capture the receiver. Previously a typecheck-clean program crashed
  at run-time with `AttributeError: Ok has no attribute 'and_then'`.
- **`open()` honours write / append / binary modes.** `open(p, "w")` /
  `open(p, "a")` / `open(p, "wb")` / `open(p, "r+")` and friends now
  all work. `with`-blocks honour `__enter__` / `__exit__` on the
  resulting file. `json.load` / `json.dump` ride on top.
- **Match against built-in class patterns.** `match x: case str() as
  s:` / `case int() as n:` / etc. now matches; the exhaustiveness
  pass also recognises `case None:` + `case str() as s:` as covering
  `str?`.
- **`frozenset(...)` is hashable as a dict key** (new
  `HashKey::FrozenSet` variant with insertion-order-independent
  hashing).
- **f-string `_` thousands separator** emits the same way `,` does.
- **`bytes` repr matches CPython.** `b'hi'` (single quotes by
  default), `b"with 'embedded'"` fallback, `\xNN` for non-printable.
- **Native shims for `collections.deque`, `heapq`, `contextlib`,
  `pydantic`.** Graph / queue / heap algorithms, `@contextmanager`
  identity decorators, and `model` class declarations all run
  cleanly. `deque` rides on `Value::List` via new
  `popleft` / `appendleft` / `extendleft` / `rotate` list methods.
- **`@property` / `@classmethod` / `@staticmethod` / `super()`
  builtins** are present as identity-ish stubs so decorated methods
  no longer crash on import.
- **`lazy import np = numpy`** uses the simpler `import M as N`
  rewrite in VM mode (the descriptor-based proxy class the build
  path emits has nothing to bind against in a tree-walking VM).
- **Multi-file projects run under both `tyc run` modes.** The VM
  loads sibling `.ty` modules from the project source root, honours
  relative imports (`from .repo import x`), and caches each module's
  bindings as a `Value::Module`. `tyc run --compile` now spawns
  `python -m <pkg>.main` instead of `python build/main.py` so
  relative imports in the entry point resolve correctly.
- **`dataclasses.field(default_factory=list)` actually invokes the
  factory per instance.** The mutable-default rewrite no longer
  shares one list across every instance.
- **`class!` synthesised `__init__` runs.** `except HttpError as e:
  print(e.code)` works against `class! HttpError(Exception): code:
  int; message: str` — the handler binds the user Instance, and
  exception-type matching walks the MRO.
- **`freeze let CFG = {...}` actually freezes** (list → tuple, dict →
  mappingproxy-tagged dict, recursive). Mutators on a frozen dict
  raise the same `TypeError` CPython's MappingProxy does.
- **`comptime let X = ...` inlines in the VM** via the substitution
  pass shared with `tyc build`. `comptime let PORT = int(env(...))`
  no longer crashes with `NameError: env is not defined`.
- **Typed tuple unpack `let (a: int, b: str) = pair()` parses in the
  VM** (parity with `tyc check`).

### Added — type checker

- **Sequence / Iterable / Iterator / Collection / Container /
  Reversible are covariant for built-in containers.** `list[Dog]`
  flows into `Sequence[Animal]` when `Dog` inherits `Animal`.
  Mapping / MutableMapping cover `dict[K, V]` (K invariant, V
  covariant).
- **Variant → parametric sealed union assignability.** `Cons[T]` /
  `Cons` (where `type LL[T] = Cons[T] | Nil`) is assignable into
  `LL[T]`. Required for recursive ADT walks like
  `mut cur: LL[T] = self`.
- **`while True:` reachability.** A loop whose body always returns /
  raises on every branch and contains no `break` is recognised as
  exiting; the post-loop point is unreachable and `missing_return`
  doesn't fire.
- **Post-while-loop narrowing.** After `while y is None: y =
  load()` (no `break`), the post-loop `y` is narrowed to non-None.
  Matches pyright / mypy / pyrefly.
- **`assert x is not None` narrows.** The standard Python static-
  checker idiom now works.
- **`*args` / `**kwargs` require annotations** (Rule 1).
  Canonical idiom is `*args: object` / `**kwargs: object`.
- **`extend list:` dispatches on `list[T]`-annotated receivers.**
  The synthetic `__typhon_builtin_ext_list` class shape is consulted
  before attribute_not_found fires.
- **Exhaustive `match` on `T?` recognises built-in class patterns.**
  `case None: ...; case str() as s: ...` against `str?` no longer
  surfaces `missing_return`.
- **`with`-chain explicit `else err: return Err(err)` validates the
  error type** against the function's declared return. Previously
  the check was gated on the synthetic `?`-op temp shape, so a
  `with`-chain could silently return the wrong error class.
- **`func[T](args)` explicit type instantiation** now fires a clear
  check-time error (was: runtime `'function' object is not
  subscriptable`).
- **`comptime let T: type = int`** lowers to a PEP 695 `type T = int`
  alias statement so `T` is substitutable wherever a type is
  expected. tyc-db also runs the substitution before parsing the
  resolved module so check mode sees the same shape as build.
- **`freeze let X = <expr>` validates the freezability of the RHS at
  check time.** New `tyc::freeze_not_freezable` fires when the RHS
  constructs a non-`frozen` user class, instead of letting the
  failure surface as a runtime TypeError at first import.
- **`pub *` name collisions surface in `tyc check`** (B28). The
  detection logic from `tyc build` is exposed as
  `detect_pub_star_diagnostics` and called from the check command
  before the per-file loop so CI catches collisions before they
  reach build.

### Added — diagnostics polish

- **`interface_not_conforming` arity message** now reads "got N
  non-self parameter(s), expected M" instead of the ambiguous
  "arity N; expected M".
- **`invalid_question_op` help text** mentions both the
  Result-return cause AND the comprehension carve-out.
- **Sealed-union impl distribution dedupe.** `impl Alias:` over a
  sealed union duplicates each method body across every variant; the
  type-checker dedupes diagnostics by `(code, rendered message)` so
  a 10-variant union no longer reports 10 identical errors.
- **`class_attr_shadows_slot` no longer false-positives** on a class
  whose only annotated defaults are mutable literals (`list[str] =
  []` etc.). Those become `default_factory` per-instance fields, not
  shared constants.
- **`MissingAnnotation` text** drops double-backtick wrapping
  (was rendered as `` `parameter `x`` ``).

### Added — language docs

- Cheat sheet documents `class X frozen(Base):` (the modifier comes
  BETWEEN the class name and the base list) and the `*args: object`
  / `**kwargs: object` idiom for genuinely variadic functions.

### Known limitations carried forward

- Preprocess line-number leakage (B15): diagnostics still report
  preprocessed-buffer line numbers for `impl Alias:` distribution
  over sealed unions. The dedupe pass above cuts the *count* of
  noise diagnostics, but each surviving diagnostic still points at
  a synthetic line index past EOF of the original source. Tracked
  for the next release — needs a proper source-map rewrite through
  the diagnostic constructors.

## 0.8.1 — 2026-05-26

Point release: fixes a v0.8.0 regression where the widened
`tyc::attribute_not_found` rule false-positived on venv-introspected
third-party Python classes. Strictly a bugfix; no language, runtime,
or stdlib changes beyond the diagnostic carve-out.

### Fixed — type system

- **`tyc::attribute_not_found` no longer fires on venv-introspected
  third-party classes.** The v0.8.0 firing-site widening incorrectly
  trusted shapes built by runtime introspection
  (`inspect.signature(Cls)`) to be method-complete, so
  `obj.method(...)` against any third-party Python class with a known
  `__init__` flagged the call as missing the attribute
  (`uvicorn.Server.serve(...)`, `httpx.AsyncClient.aclose(...)`,
  `fastapi.Request.body(...)`, …). `InterfaceShape` now carries a
  `partial` flag that `class_shape_from_params` sets on every
  venv-derived shape; `class_hierarchy_fully_known` returns `false`
  whenever any class in the inheritance chain is partial, so
  attribute access stays permissive on third-party APIs whose method
  surface we can't see. All fifteen apps under `examples/apps/`
  build clean again.

## 0.8.0 — 2026-05-26

Stress-test sweep: closes 41 findings from a multi-file v0.7.1 stress
report (`stress/v0.7.1-findings.md`) spanning the type checker, VM,
parser, lowering passes, diagnostics, and CLI. The static surface picks
up several long-missing guarantees (attribute access on class instances,
interface parameter conformance, string-literal singleton types), the
tree-walking VM gains arbitrary-precision integers + insertion-ordered
dicts + a much larger native stdlib, and the parser learns five
language-feature scaffolds the docs already advertised.

### Added — type system

- **`tyc::attribute_not_found` now fires on class instances and generic
  classes**, not just `TypeVar`-bounded parameters. Was a documented
  diagnostic with no firing site for the most common case. Foreign
  base classes (any base not in the project shape registry) keep the
  permissive degrade-to-`Unknown` behaviour so adapters around external
  libraries don't get false positives. Skipped in `unsafe:` regions and
  for `__dunder__` / leading-underscore names.
- **Interface parameter type conformance.** `interface_missing_members`
  now compares parameter types position-by-position (contravariant on
  params) in addition to arity, so a `class BadRepo` claiming to
  implement `interface Repo: def save(self, item: str) -> bool` with a
  `def save(self, item: int) -> bool` impl is rejected at conformance
  time.
- **`Type::LitStr(String)` — string-literal singleton types.**
  `type Color = "red" | "green" | "blue"` and `Literal["a", "b"]`
  produce `LitStr` slots in the resulting `Union`, and assignability
  rejects `paint("orange")` against `Color`. Bidirectional inference at
  the call site widens string literals to `LitStr` only when the
  expected type carries one, so unannotated `let s = "hi"` still
  infers plain `str`.
- **`?` propagation inside `with`-chains.** `result_error_mismatch`
  now fires when the implicit return form of `with x = f()?: …`
  routes a mismatching error type through the chain.
- **`tyc::pattern_shadows_outer` fires** when a `match` capture binds
  a name that already exists in the outer scope.
- **`field_default_ordering` skips `ClassVar` fields.** `ClassVar` is
  excluded from the synthesised `__init__`, so the
  "non-default-after-default" rule shouldn't have penalised it.
- **`newtype Foo = "literal"` is rejected** with the new
  `tyc::newtype_invalid_base` diagnostic.
- **Exhaustive-match-with-guards no longer fires `missing_return`**
  when every variant has at least one (possibly-guarded) case. Pragmatic
  heuristic — pathologically-incomplete guard cascades will no longer
  be flagged.
- **Function parameter rebinding requires `mut`**, matching the
  `let`/`mut` rule everywhere else.

### Added — parser & lowering

- **HKT scaffold `class Functor[F[_]]:`** parses (the `[_]` marker
  declares `F` as a 1-arg type constructor; the VM doesn't enforce
  kind structure but the surface compiles).
- **`impl[T] SealedUnionAlias[T]:` distributes the methods** across
  every variant of the sealed-union alias. The synthetic
  `__typhon_impl_*` class name no longer leaks into diagnostics.
- **`class X[T] frozen:`** (generic + frozen) parses cleanly.
- **`async def` in `interface`** bodies auto-completes the `: ...`
  body (sync `def` already did).
- **Outer-annotation tuple unpack** `let (a, b): tuple[int, str] = …`
  is accepted (the per-element form `let (a: int, b: str) = …` was
  the only form previously).

### Added — VM (tree-walking interpreter)

- **Arbitrary-precision integers.** `Value::Int` is now backed by
  `num_bigint::BigInt` everywhere. `2 ** 100` and `fib(99)` no longer
  overflow. **Behaviour change:** programs that relied on the VM's
  silent i64 wrap-around will now produce mathematically-correct
  results.
- **Dict insertion order is preserved.** `RcDict` is now an
  `indexmap::IndexMap`; `del d[k]` / `dict.pop` use `shift_remove`
  to keep ordering stable. **Behaviour change:** the same `.ty` file
  no longer prints dicts in a different order under `tyc run` vs
  `tyc build && python build/main.py`.
- **f-string format flags fully wired.** `0` zero-pad, `#`
  alternate-form (`0x` / `0o` / `0b`), `[fill]align`, sign, width,
  comma, precision, and type all match CPython output.
- **Mapping match patterns** (`case {"type": "circle"}`, `case {…,
  **rest}`) and sequence-with-star patterns (`case [x, *rest, y]`)
  are implemented.
- **Recursion limit raised to 1000** (was 256) to match CPython's
  default.
- **`yield` and `async def`** now emit a clear
  `NotImplementedError` pointing at `tyc build && python` as the
  fallback instead of crashing the interpreter.
- **Extend-builtin rewrites apply in VM mode.** The VM pipeline now
  runs the desugar pass + `rewrite_builtin_extension_calls` before
  interpretation, so `extend str: def slug(...)` works under
  `tyc run`.
- **Subclass constructors inherit fields.** `class Dog(Animal):
  breed: str` accepts `Dog(name=…, age=…, breed=…)`. Implemented in
  desugar so the parent fields are propagated into the subclass body
  before the synthesised `__init__` is generated.
- **`freeze let` and `newtype` shims** (`__typhon_freeze__`,
  `NewType`) are now native builtins so VM mode no longer crashes
  with `NameError` on the lowered call.
- **Larger native stdlib.** Adds `re`, `typing`, `collections`
  (`OrderedDict`, `defaultdict`, `Counter`, `namedtuple`),
  `functools` (`lru_cache`, `cache`, `cached_property`, `reduce`,
  `partial`), `itertools` (`chain`, `count`, `cycle`, `accumulate`,
  `combinations`, `permutations`, `product`, `islice`,
  `takewhile`, `dropwhile`, `groupby`), `dataclasses`, and
  `pathlib`. Caveats documented inline (some `re` flags accepted
  but ignored; `defaultdict` has no auto-default; `count`/`cycle`
  materialise bounded prefixes).
- **`from typing import Callable`** no longer crashes — VM-mode
  lowering strips pure-type imports.

### Added — diagnostics & CLI

- **Synthetic preprocess lines no longer leak into source listings.**
  `SanitisedDiagnostic` wraps every emitted diagnostic and hides the
  `class __typhon_impl_Foo(object):` / `from typhon_runtime import …`
  / `?`-scaffolding lines, restoring the original text for the user.
  Sanitisation is performed once per file, not once per diagnostic.
- **Dedicated parse-error hints** for multi-line `|>` chains (wrap
  in parens) and `freeze let` at non-module scope.
- **`wrong_arg_count` rephrasing** for kw-only mismatches — the
  self-contradictory "expected 2, got 2" message is replaced with
  a "pass them by name" help block.
- **Collection variance hint** suggests `Sequence[Animal]` /
  `Mapping[K, V]` / `frozenset[T]` instead of the previously-unhelpful
  "widen to `list[Animal] | list[Dog]`".
- **Dict-to-model mismatch** points users at the constructor form
  (`UserCreate(name=…, age=…, email=…)`).
- **`tyc check lib.dty`** now accepts a single `.dty` file
  directly and emits a meaningful "no checkable files" message.
- **`tyc run --compile`** rejects single-file inputs up-front with
  an actionable error.
- **`tyc migrate`** strips trivial `__init__` methods and emits the
  resulting class as plain `class` (not `class!`), preserving any
  leading class docstring so CPython still sets `__doc__`.
- **New lint warnings:**
  - `tyc::empty_collection_no_annotation` for `let xs = []`,
    `{}`, `set()` without an annotation or expected type.
  - `tyc::typing_alias_in_annotation` for bare `List[…]`,
    `Optional[…]`, `Dict[…]`, `Union[…]` in annotations
    (consistent with the existing
    `typing_alias_deprecated` import-level diagnostic).
  - `tyc::contains_secret_literal` fires on inline string
    literals named `*_(TOKEN|SECRET|PASSWORD|PWD|KEY|API_KEY)`.

### Changed

- **`unused_import` default severity is now `warn`** (was `error`).
  Most linters treat unused imports as warnings; the previous default
  required a cleanup pass on virtually every test. Set
  `[strictness] unused-import = "error"` in `typhon.toml` to restore
  the old default.
- **`tyc-vm` external dependencies** (`indexmap`, `num-bigint`,
  `num-integer`, `num-traits`, `regex`) are now declared in
  `[workspace.dependencies]` to keep versions aligned across crates.

### Fixed

- **`re.match`** now anchors at the start of the string (was using
  `Regex::find`, which matched anywhere).
- **`bigint_cmp_f64`** compares `BigInt ↔ f64` without precision
  loss for very large operands — previously routed through `f64`
  and could return wrong-direction orderings near the f64 mantissa
  boundary.
- **`import typhon_runtime.freeze` binds the root module** to
  `typhon_runtime` (per Python semantics), restoring access to
  `typhon_runtime.Ok` / `.Err` after dotted imports.
- **`HashKey` equality for `bool ↔ int`** no longer allocates a
  fresh `BigInt` per lookup.
- **`expand_impl_sealed_unions`** correctly emits a blank-line
  separator between duplicated `impl` blocks and stops capturing
  trailing top-level blank lines into the body.

### Known limitations

- **Numeric / bool literal singleton types** (`Literal[1, 2]`,
  `Literal[True]`) still widen to `int` / `bool`. The `Type::LitStr`
  variant covers strings only — numeric singletons are tracked
  separately for a future round.
- **VM `lazy let` inside a class** uses an identity decorator;
  callers must use the method-call form `obj.x()`.
- **Generators (`yield`) and `async def`** are still not executable
  in the VM; the error message now points at `tyc build` as the
  fallback.

## 0.7.1 — 2026-05-26

Point release: fixes a long-standing semantic-tokens misalignment in
the VS Code language server. Strictly a bugfix; no language, runtime,
or stdlib changes.

### Fixed — LSP

- **Semantic-token positions now line up with the original `.ty`
  source instead of the preprocessed Python view.** The LSP computed
  token coordinates against the post-preprocess source (with `pub`,
  `comptime`, `freeze`, `lazy`, `newtype` line-prefix modifiers
  stripped) but the editor applied those coordinates to the original
  file, so every identifier landed a few characters early — inside
  the stripped keyword instead of on the binding name. Visible
  symptom: `comptime let X` painted `comp` blue + `time let `
  variable-coloured, `pub class Foo` painted `cl` red + `ass Foo`
  class-coloured, `pub newtype TaskId = int` split `newtype` into a
  `TaskId`-coloured prefix and a synthetic-`NewType`-coloured suffix.
  The remap pass now translates token spans into original-source
  coordinates and validates each one by string match, dropping
  synthetic identifiers the preprocessor injects (the `NewType` call
  inside the `newtype` rewrite, the `__typhon_freeze__` wrapper
  around `freeze let` RHS) so the TextMate grammar paints the
  keyword instead of leaking a wrong colour into it. Tokens whose
  preprocessed line index drifted past the original line count
  (from `expand_with_chains`, `expand_gather_blocks`,
  `expand_multiline_guards`) are recovered via a whole-document
  whole-word search, preferring the closest-line occurrence.

## 0.7.0 — 2026-05-25

Carry-over sweep from the Round-3 apps-feedback campaign. Closes the
ergonomics and correctness gaps that survived v0.6.0 / v0.6.1, and
ships the third stress round's findings as compiler features rather
than open issues. Strictly additive: every previously-accepted program
keeps compiling to the same Python.

### Added — language & runtime

- **`pub *` wildcard re-export aggregation in `__init__.ty`,
  including transitive aggregation through sub-packages.** A package
  facade can now write a single `pub *` statement at the top of its
  `__init__.ty` to re-export every direct-sibling module's
  `pub`-marked surface. The build orchestrator collects each
  sibling's top-level `pub` declarations, synthesises a `from
  .sibling import name1, name2; …` block at the `pub *` marker, and
  appends every aggregated name to the synthesised `__all__` —
  matching the surface a hand-written `__init__.ty` would produce
  without the user having to maintain the re-export list as siblings
  evolve.

  Sub-packages are included transitively: when a direct
  sub-directory contains its own `__init__.ty`, the sub-package's
  effective public surface (its own `pub`-marked names, plus
  whatever its own `pub *` aggregates one level deeper) is
  re-exported here. The recursion is cycle-safe via a `visited` set
  keyed on each package directory.

  The marker is preserved on a single line so source maps stay
  byte-aligned.

  Two diagnostics back the feature:

  - **`tyc::pub_name_collision`.** If two siblings both `pub`-export
    the same name, the aggregation would silently shadow one with the
    other in import order. The diagnostic names both sibling modules
    and the colliding name so the user can rename, drop the `pub`, or
    replace `pub *` with an explicit `from .module import …` list.
  - **`tyc::pub_star_outside_init`.** (Advice.) A `pub *` statement
    in a non-`__init__.ty` module is a no-op with confusing intent;
    the diagnostic fires from both `tyc check` and `tyc build` so CI
    surfaces the dead marker.

### Fixed — compiler

- **`tyc-resolve`: declare-only `let NAME: T` (no initialiser) is now
  allowed and integrates with sibling-arm assignment (R3-8 /
  supersedes FINDINGS #91 for the `let` shape).** The
  declare-then-assign-in-arms idiom — `let loaded: Cfg; match _load():
  case Ok(v): loaded = v; case Err(e): return Err(e); …` — previously
  fired `tyc::missing_initialiser`, forcing the user to either
  declare-as-`mut` (losing immutability) or extract a `_load_or_default`
  helper purely to give the binding an initialiser at the declaration
  site. The resolver now tracks each uninitialised `let`-declaration's
  span; the FIRST subsequent assignment to that name silently succeeds
  (it IS the initialiser), and the standard `tyc::immutable_assign`
  fires on any SECOND assignment.
  Sibling `match` arms and sibling `if` / `elif` / `else` bodies each
  count as a separate first-assignment path — the resolver snapshots
  the uninit-span set per arm and unions the initialisations
  afterwards, so the natural `case Ok(v): loaded = v / case Err(_):
  loaded = default()` and `if cond: x = a / else: x = b` shapes check
  clean while retaining `let` immutability outside the branching
  region.
  `mut NAME: T` without an initialiser is also accepted, and follows
  the usual `mut` semantics (any number of subsequent assignments are
  legal).
- **`tyc-types`: definite-assignment analysis for `let NAME: T`
  declare-only bindings (`tyc::use_of_uninitialised`).** Companion to
  the resolver relaxation above. The DA pass walks each function body
  once, tracking the "definitely-assigned" set at every control-flow
  point: `if` / `match` branches intersect (only assignments that
  happen on EVERY non-diverging arm propagate out), `return` /
  `raise` / `continue` / `break` mark a branch as diverging (excluded
  from the intersection), and loops do not propagate assignments out
  (the body may execute zero times). `match` over a sealed union or
  `Result[T, E]` is treated as exhaustive when every variant is
  covered by a class pattern; the canonical
  `case Ok(v): loaded = v / case Err(e): return Err(e)` shape works
  without a `case _:` wildcard. Reads on a path where the binding
  hasn't been assigned fire `tyc::use_of_uninitialised` with labels
  on both the use site and the declaration.
- **`tyc-types`: `with cm() as r:` yield-local resolution (R3-3
  follow-up).** The earlier landing only resolved literal /
  `Class(...)` / `None` yield payloads. The pre-scan now also
  collects every annotated-local declaration in the contextmanager
  factory's body (`let s: Session = …`) and consults that map when
  the yield is a bare name. The canonical "open into a local then
  yield" shape (`let s: Session = …; yield s`) now types `r` as
  `Session` instead of falling through to `Unknown`. Bareword-bound
  locals without annotations still leave `r` as Unknown (a full fix
  would need to thread the inner env through the consumer site;
  authors can add an explicit annotation as the durable workaround).
- **`tyc-types`: `with cm() as r:` / `async with cm() as r:` now types
  `r` from `__enter__` / `__aenter__` methods and from
  `@contextmanager` / `@asynccontextmanager`-decorated generator
  factories (R3-3).** Previously `r` was bound to `Type::Unknown` in
  every shape, so `r.no_such_attr` and `r` flowing into a typed slot
  both slipped past the checker (Unknown is assignable to anything).
  Three lookup paths in priority order:
  1. **Decorator-aware yield-type inference** — a function decorated
     with `@contextmanager` or `@asynccontextmanager` is pre-scanned
     for its first `yield` expression; calling that function in a
     `with` / `async with` head binds the as-target to the yield
     type. Covers the canonical
     `@asynccontextmanager async def session() -> AsyncIterator[Session]:
     yield Session(...)` factory shape that all five Round-3 apps
     wanted to use but had to type-erase to keep checking.
  2. **Concrete-class `__enter__` / `__aenter__`** — a user-defined
     `class Lock:` with `def __enter__(self) -> Lock: return self`
     now propagates the method's return type to `r`.
  3. **Fall-through to `Unknown`** when neither path resolves, so the
     stdlib `with open(p) as f:` shape (whose `__enter__` lives behind
     a stub layer that doesn't carry annotations today) keeps its
     permissive behaviour. No regressions in the apps.

  The decorator pre-scan only resolves literal / `Class(...)`
  constructor / `None` yield payloads — yielding a local binding
  (`s = Session(); yield s`) still leaves `r` as Unknown because the
  pre-scan runs before the body's local-typing pass. Authors can work
  around with a re-annotation inside the body
  (`let typed: Session = r`); a full fix would re-infer the yield at
  the consumer site with the factory's local env.
- **`tyc-types`: `await` on a `Callable[..., Awaitable[T]]` /
  `Callable[..., Coroutine[Y, S, T]]` call now unwraps to `T`
  (R3-1).** The canonical async-middleware shape across
  FastAPI / Starlette / aiohttp is `next: Callable[[Req],
  Awaitable[Resp]]`; calling `next(req)` infers to `Awaitable[Resp]`
  from the `Callable` return position, and `await next(req)` should
  consume the awaitable and produce `Resp`. Without the unwrap, the
  natural shape `let r: Resp = await next(req)` failed with a spurious
  `tyc::type_mismatch: expected Resp, found Awaitable[Resp]` even
  though the runtime behaviour is correct — and the 14-api-gateway
  app had to abandon the recursive `next`-style middleware chain in
  favour of a sync `pre_hook` / `post_hook` pipeline, losing the
  ability to wrap async sections around inner handlers. The single
  biggest Round-3 finding. The canonical `async def f() -> T:` path
  is unaffected: the checker already tracks async functions as
  returning `T` directly (not `Awaitable[T]`), so the new
  unwrap-on-await arms only fire when the wrapper actually appears.
- **`tyc-types`: same-newtype arithmetic preserves the newtype, and
  one-sided literal arithmetic likewise (R2-12).** `newtype LogIndex
  = int` previously inferred `last_idx + 1` and `LogIndex + LogIndex`
  to `Type::Unknown` because the conservative numeric arm of `BinOp`
  inference only matched `(Int, Int)` / `(Float, Float)` — every
  newtype operand fell through and the result silently widened away
  the nominal tag. Raft commit-index advance, ELO updates, watermark
  math, byte offsets, and log indices all paid the same 5–10% LoC tax
  in `int(...) → Wrap(...)` round-trips just to get the types back.
  The new carve-out preserves `LogIndex` across `+ - * // % **` for
  `LogIndex + LogIndex` and `LogIndex + <literal of base>`; `/` keeps
  the existing widening to `float` because Python's `/` is always true
  division. Two **distinct** newtypes with the same numeric base
  (`LogIndex + Term`) fire the existing `tyc::operator_type_mismatch`
  diagnostic — the whole point of `newtype` is that cross-axis math
  must be opted in to. Six new `newtype_arith_*` regression tests
  guard the rule.

### Fixed — checker (also from main's Round-3 sweep)

- **R3-9: ternary `body if test else orelse` now narrows just like
  `if`/`else`.** `isinstance(x, T)` and `x is not None` refine `x`
  on the truthy side (and the negated form on the falsy side) inside
  the expression form, matching the statement-level behaviour.
- **R3-11: class field defaults must order non-default fields before
  defaulted ones.** The synthesised `__init__` follows declaration
  order, and Python rejects a non-default parameter after a default
  one — left unchecked, the class definition blew up at *import*
  time with a misleading `TypeError`. New diagnostic
  `tyc::field_default_ordering` catches this at check time.
- **R3-15: cross-module generic method dispatch propagates class
  TypeVars.** `s: Stream[int].map(f)` now records
  `Callable[[int], U]` as the expected parameter and returns
  `Stream[U]` bound at the call site via the existing PEP 695
  inference. Same fix benefits field access — `let r:
  RecordEnv[int]; r.payload` is now `int`, not the bare `T`.

### Fixed — resolver (from main's Round-3 sweep)

- **R3-4: `from X import Y` inside `if`/`for`/`while`/`with`/`try`/
  `match` arms now binds.** The parser already accepted it; the
  resolver silently skipped nested imports.
- **R3-5: sibling `if` / `elif` branches no longer trip
  `no_block_shadow` for same-named `let` bindings.** The
  per-branch drain/restore that already worked for `case` arms now
  applies to `if` clauses too.

### Fixed — syntax (from main's Round-3 sweep)

- **R3-2: multi-line `go expr(...)` calls now parse.** Implicit line
  continuation inside parens works everywhere else in Typhon.

### Docs (from main's Round-3 sweep)

- **R3-7: argparse-with-typed-dataclass-adapter pattern documented.**
- **R3-10: parametric sealed unions documented.**
- **R3-12: nested `def` and nested `from X import Y` sanctioned.**
- **R3-13: nullary sealed-union variants documented as
  `class Foo frozen: pass` with `case Foo():` matching.**

### Fixed — formatter

- **`tyc fmt`: scientific-notation literals (`1e-12`, `2.5E+7`,
  `1.0e-12`) stop being split into a syntax error.** The in-process
  whitespace pass already inserted PEP 8 spaces around binary `+` /
  `-` when the previous and next characters both looked like
  expression operands; the `e` in `1e-12` is alphanumeric, so the
  heuristic fired on every scientific literal and produced
  `u = 1e - 12` (Python rejects with `SyntaxError: invalid decimal
  literal`). Adds a carve-out that recognises an exponent sign by
  walking back over the trailing digit-run (`<digit>+e` or
  `<digit>+.<digit>+e`, including PEP 515 `_` separators) and
  verifying token-boundary preconditions before classifying the
  trailing `e`/`E` as an exponent marker: the mantissa run must
  contain at least one digit, must not start with `_` (which would
  make it an identifier like `_1e-12`), and must not be preceded by
  an identifier-continuation byte (alphanumeric / `_` / non-ASCII —
  so `value1e-3` correctly keeps the binary-minus spacing). Five
  regression cases in `tyc-format` cover `1e-12`, `2.5E+7`,
  `1.0e-12`, `1_000e-3`, the bare-identifier case (`e - 1`), the
  `<ident>e-N` case (`abc1e - 12`), and the `_<digit>e-N` case
  (`_1e - 12`). Surfaced by the v0.7.0 reorganisation of
  `examples/apps/13-vector-db/` — the `1.0e-12` clamp in HNSW's
  `_random_level` would otherwise emit as `1e - 12` and crash at
  import time.

### Fixed — checker

- **`tyc::stdlib_module_shadow` no longer fires for files nested in a
  sub-package.** A `src/indexer/tokenize.ty` lowers to
  `build/indexer/tokenize.py`, which is *not* on `sys.path` when
  `python build/main.py` runs — the file cannot intercept stdlib
  `import tokenize` from anywhere. The warning now only fires when
  the file sits AT the top of the configured source directory, gated
  via a canonicalised-path comparison: the caller pre-canonicalises
  `project_root.join(config.project.src)` once, and the per-file
  check canonicalises `path.parent()` and compares for equality. The
  canonical-path form correctly handles both edge cases the original
  basename comparison missed: `[project] src = "."` projects fire
  the warning for top-level `.ty` files (which the basename form
  silently suppressed because `parent.file_name()` resolves to the
  project directory name, never `"."`); and a nested
  `src/indexer/src/tokenize.ty` does NOT false-positive against
  the configured src root just because its parent dir happens to
  be named `src`. Three new regression tests guard the nested-file
  case, the `src = "."` case, and the false-positive same-named-
  nested-dir case.

### Added — examples & tooling

- **Every `examples/apps/` project re-organised into grouped
  subdirectories.** The flat-`src/` layout used by all fifteen apps
  through v0.6.x is replaced with 2–6 grouped subdirectories per app
  (`domain/`, `runtime/`, `storage/`, `transport/`, `middleware/`,
  `consensus/`, …) keyed on responsibility, with each package opting
  into `pub *` re-export aggregation via a one-line `__init__.ty`.
  Cross-package imports stay short (`from domain import EntityId`),
  intra-package imports use the relative form (`from .ids import
  EntityId`), and the underlying file count per app is unchanged.
  Every reorganised app still `tyc check`s clean, `tyc build`s, and
  exercises end-to-end through CPython 3.13.
- **VS Code extension `0.1.9 → 0.2.0`.** Grammar catches up to the
  v0.7.0 language surface:
  - `pub def` / `pub async def` now highlight `pub` as
    `storage.modifier.pub.typhon` and the function name as
    `entity.name.function.typhon`; previously `pub` fell through to a
    generic keyword fallback and the `def` rule started one token
    later, producing a different colour for `pub def foo` vs `def
    foo` in some themes.
  - `pub *` at module level (in `__init__.ty`) is now recognised as a
    single re-export construct — the `pub` paints as the visibility
    modifier and the `*` as `keyword.operator.wildcard.typhon`, so
    the marker pops visually instead of falling through to two
    independent keywords.
  - `editors/vscode/README.md` adds `pub` to the modifier list and
    documents the `pub *` re-export and `newtype` constructs.

## 0.6.1 — 2026-05-25

Polish release on top of v0.6.0. Tightens the VS Code TextMate grammar
around `let`-binding annotations and reorganises the build output
directory so emitted `.py` artefacts no longer interleave with their
`.py.map` sidecars.

No previously-accepted program changes behaviour. Existing build dirs
written by v0.6.0 keep working — every map-consumer (`tyc trace`,
`tyc debug`, `tyc ty`) falls back to the legacy adjacent layout when
no `.sourcemaps/` subtree is present.

### Fixed — vscode (`editors/vscode` 0.1.8 → 0.1.9)

- **`let name: lowercase_type = …` now highlights as a type annotation.**
  The standalone `binding-declaration` rule was a one-shot `match` that
  stopped at the binding name, leaving the `:` and the type to fall
  through to the shared `type-annotation` rule. That rule rejects bare
  lowercase identifiers on purpose (to avoid mis-scoping `if cond:`
  and `case Foo(x):`), so `let now: datetime = datetime.now()` painted
  the colon as a generic separator and `datetime` as `variable.other`
  — visibly inconsistent with `let cfg: SchedulerConfig` (uppercase →
  correct), `let n: int` (builtin → correct), and `let c:
  sqlite3.Connection` (dotted → correct). `binding-declaration` is now
  a `begin`/`end` rule that owns the `: Type` slot, routing the
  right-hand side through `type-expression`. A new Unicode-aware
  lowercase fallback in `type-expression` paints `datetime`, `asyncio`,
  and user-defined aliases as `entity.name.type.typhon`.

### Changed — build output layout

- **`.py.map` sidecars now live under `<out>/.sourcemaps/`.** Mirrors
  the emitted Python tree (`build/foo.py` → `build/.sourcemaps/foo.py.map`,
  `build/pkg/bar.py` → `build/.sourcemaps/pkg/bar.py.map`), so the
  build directory is no longer cluttered by interleaved map files.
  Map resolvers in `tyc trace`, `tyc debug`, and `tyc ty` discover the
  new location by walking up from the `.py` and explicitly prefer
  `.sourcemaps/` over the legacy adjacent layout so a stale sidecar
  left over from an upgrade can't shadow a fresh map.

## 0.6.0 — 2026-05-25

Apps-feedback minor release. A two-round stress campaign that built
ten multi-file production-shaped apps on top of v0.5.2 (event-sourced
banking, distributed key-value store, mini-compiler, search engine,
GraphQL server, game ECS, trading engine, ML orchestrator, web
crawler, task scheduler — under `examples/apps/`) surfaced a batch of
correctness and ergonomics gaps. This release closes every issue from
that campaign, adds three additive features (Result method API on
`Ok` / `Err`, `impl` distribution on sealed-union aliases, and a new
`tyc::stdlib_module_shadow` warning), and ships the apps themselves
as canonical multi-file reference programs.

No previously-accepted program changes behaviour. The new features
are strictly additive: existing free-function `result.map(...)` calls
keep working alongside the new `ok.map(...)` method form, and the
new warning is non-fatal.

### Added — language & runtime

- **`Ok` / `Err` expose the standard Result combinators as methods
  (R2-6).** `map`, `map_err`, `and_then`, `or_else` are now bound on
  the runtime classes, not just the free functions in
  `typhon_runtime/result.py`. Heterogeneous-error pipelines that
  previously had to materialise a 4-deep `match` tower with `raise
  RuntimeError("unreachable")` trailers can now normalise per stage in
  chain form:

  ```ty
  let toks = tokenize(src).map_err(_lex_to_pipeline)?
  let ast  = parse(toks).map_err(_parse_to_pipeline)?
  let ty   = check(ast).map_err(_type_to_pipeline)?
  ```

  Semantics match the standard algebra: `Ok.map` transforms the value
  while `Ok.map_err` is identity (and vice versa for `Err`);
  `and_then` chains a `Result`-returning op on `Ok`; `or_else`
  recovers from `Err`. A `build_features` integration test verifies
  the methods land in the emitted runtime and the full algebra
  round-trips through Python.
- **`impl` on a sealed-union alias distributes to every variant
  (R2-3).** `impl Event:` where `Event = A | B | …` used to fire
  `tyc::impl_unknown_class` because the impl-merger only looked for a
  single target class. The desugar pass now collects sealed-union
  type aliases and replicates the impl block's methods on every
  variant class, and the type checker mirrors the same fold so method
  lookup resolves without dropping to free functions. Replicated
  bodies retain any `match self:` patterns; per-variant dispatch is
  automatic because the runtime class on `self` only matches its own
  arm. The duplicate-method check from the concrete-class branch is
  mirrored into the union branch, so a method declared on both `impl
  Union:` and `impl Variant:` still fires `tyc::duplicate_method`.
- **`tyc::stdlib_module_shadow` warning (R2-4).** A project `.ty` file
  whose stem matches a Python 3.13 stdlib top-level module (`types`,
  `ast`, `string`, `io`, `json`, `dataclasses`, `logging`, `random`,
  `time`, …) emits `build/<name>.py`, which the default `python
  build/main.py` entry point puts on `sys.path` ahead of the stdlib.
  Transitive imports (e.g. `dataclasses` → `types`) then resolve to
  the project module instead of the standard library, producing
  baffling `ImportError`s blamed on innocent stdlib packages. The new
  warning fires per-file in `tyc check`, points at the rename pattern
  (`lang_types.ty`, `records.ty`, …), and is gated on
  `typhon.toml` — standalone-file checks skip it. Severity is `warn`
  (non-fatal); `tyc explain stdlib_module_shadow` and
  `docs/diagnostics/stdlib_module_shadow.md` are wired up.

### Fixed — compiler

- **`tyc-types`: variant→sealed-union flow now works across module
  boundaries.** A `pub type Event = A | B` declared in `lib.ty` would
  let a variant `A(...)` flow into an `Event`-typed slot within
  `lib.ty`, but a consumer module that imported both the variants and
  the alias hit `tyc::type_mismatch` on the same construction.
  Sealed-union variant tables, like interface declarations, weren't
  included in the cross-module shape extractor. Both `ModuleShapes`
  and `ExternalShapes` now carry `sealed_unions` and `interfaces`
  maps; the CLI / LSP re-key them under each local import name
  (including alias renames) so the consumer's checker sees the same
  union→variant relationship the source module sees.
- **`tyc-types`: cross-module function signatures preserve parameter
  and return types.** Functions imported via `from foo import f` were
  registered with `Type::Unknown` placeholders for every parameter
  and the return type — the `ArityInfo` sidecar carried names +
  counts but no types. A nullable parameter `def takes(p: Price?) ->
  int:` consumed from another module would render in
  `tyc::nullable_use` diagnostics as the literal placeholder `?`
  ("value is `? | None`, where `?` is required"), and silently accept
  any value the caller passed. `ArityInfo` now records `param_types`,
  `kwonly_types`, and `return_type`; the cross-module binding seed
  reads them so an imported function looks identical to a local `def`
  at call sites.
- **`tyc-types`: nullable-use diagnostic no longer renders `?` as the
  expected type (R1#11).** A companion fix to the cross-module
  signature seed: where the bound was still `Type::Unknown`, the
  formatter used to print a bare `?` for the expected type, producing
  the surreal "value is `? | None`, where `?` is required". The
  formatter now substitutes the resolved bound or, if still unknown,
  falls back to a clearer phrasing.
- **`tyc-types`: exhaustive `match` on a sealed union now satisfies
  missing-return analysis for any subject expression.** `match
  get_state(): case A(): ...; case B(): ...` against a sealed union
  returned by a function fired a false-positive `tyc::missing_return`
  because the analyser only inferred match subject types for bare
  names and attribute access. It now falls back to expression
  inference for any subject shape, so function calls, subscript
  expressions, and arbitrary expressions all flow through the
  exhaustiveness path.
- **`tyc-types`: partial keyword pattern satisfies match exhaustiveness
  (R1#9).** `case Foo(field=x):` (which binds only `field` and ignores
  the rest) was treated as non-exhaustive against the variant even
  though Python's `match` accepts it as a structural match on the
  class. Keyword patterns are now folded into the per-variant
  coverage tally the same way positional patterns are.
- **`tyc-resolve`: `let` declarations in sibling `case` arms no longer
  shadow each other.** `case A(): let key = ...; case B(): let key
  = ...` fired `tyc::no_block_shadow` even though at most one arm
  runs at runtime. The resolver now drains arm-local bindings into a
  side buffer between cases (and splices them back after the match
  for `report_unknown_names`), mirroring the per-arm `env.enter()` /
  `env.leave()` the type checker already does.
- **`tyc-resolve`: for-target no longer silently rebinds prior `let`
  bindings (R2-17).** Python's for-target is an assignment, not a
  fresh declaration, so the iteration value overwrites whatever was
  previously bound. The resolver used to trip `tyc::immutable_assign`
  against a prior `let` in the enclosing scope, even when the prior
  let was inside an unrelated sibling for-loop body. The
  sibling-for-loop case was already silenced; this release extends
  the same silencing to any prior binding when the *new* binding is a
  for / with / except / comprehension target. Manual body-level
  assignment (`i = i + 1`) is unaffected — that path goes through
  bareword-assignment resolution, not the loop-target declaration
  path.
- **`tyc-syntax`: `pub freeze let X = …` now parses.** `pub` stacks
  with every other module-level binding modifier per the diagnostic
  docs, but the `pub`-prefix stripper didn't recognise `freeze let`
  as a multi-word keyword form. `pub freeze let DEFAULT: dict[str,
  int] = {...}` now lowers correctly and round-trips through `tyc
  fmt`.
- **`tyc-syntax`: `pub def` is now visible to the `?` operator
  validator (R2-1).** The `?` propagation pass walked function
  declarations to check that the enclosing return type accepted
  `Result`, but the `pub`-prefix stripper ran after the walk so
  `pub def f() -> Result[T, E]:` looked like a bare `def` with no
  return type and the validator gave up. The stripper now runs
  upstream of the validator.
- **`tyc-types`: `loop.run_until_complete(coro())` no longer fires
  `tyc::missing_await`.** The asyncio event-loop method is a
  legitimate consumer of coroutines — same family as `asyncio.run(...)`,
  which the analyser already excluded. Added to the coro-acceptor
  whitelist; the receiver shape is unconstrained because the method
  name itself is the carve-out.
- **`tyc-types`: `@contextmanager` factory bodies are exempt from
  `tyc::resource_not_managed`.** A `@contextmanager`-decorated
  function whose body opens a file or socket *is* the resource
  manager — flagging `let f = open(path)` inside is a false
  positive. The check now skips function bodies carrying
  `@contextmanager` or `@asynccontextmanager` (bare or dotted-module
  form).

### Improved — diagnostics

- **`tyc::type_mismatch` help text now suggests widening the
  annotation, not narrowing it to the found type.** The previous help
  text — "change the value, or update the annotation to `<found>`" —
  implicitly suggested dropping the expected type, which is almost
  never what the user wants. Now reads "change the value so it
  produces `<expected>`, or widen the annotation to `<expected> |
  <found>` if both are intended", which matches typed Python's
  culture and the way users actually fix the error.

### Improved — docs

- **`docs/diagnostics/stdlib_module_shadow.md`** ships as a new
  catalog page covering the rationale, the `ImportError` cascade it
  prevents, and a rename table for the most common collisions
  (`types.ty → lang_types.ty`, `dataclasses.ty → records.ty`, etc.).
- **`docs/diagnostics/class_attr_shadows_slot.md`** gains a new
  "Alternative: nullary sealed-union variants" section pointing at
  the `pub class TyInt frozen: pass` idiom instead of the
  `placeholder: int = 0` workaround.
- **`docs/guides/07-sealed-unions-and-match.md`** now documents
  keyword patterns (`case TaskStarted(task_id=tid):`) as the
  recommended form for variants with more than two or three fields —
  positional patterns must match field count exactly, keyword
  patterns don't, and Python's `match` supports the latter natively.
- **`docs/cli.md`** documents `tyc explain --list` (which the
  diagnostic hint footers have always advertised but the command
  table never mentioned).

### Added — examples

- **`examples/apps/` — ten production-shaped multi-file apps** built
  on top of v0.5.2 as a stress harness: task scheduler, trading
  engine, ML orchestrator, event-sourced banking, web crawler,
  GraphQL server, game ECS, mini-compiler, search engine, distributed
  KV. Each ships under a `typhon.toml`, `tyc check`s clean, `tyc
  build`s, and runs through CPython. Every app carries a
  `FRICTION.md` or per-app README noting which compiler / ergonomics
  gaps the build surfaced — those gaps are the source list for the
  fixes and features above. `examples/apps/TYPHON_FEEDBACK.md`
  aggregates the campaign findings.

### Changed — VS Code extension

- **Version `0.1.7 → 0.1.8`.** No new keywords or grammar surface in
  this batch (the deep grammar audit in v0.5.1 already covers
  `pub freeze let`, sealed-union impls, the `?` operator, and the
  `lazy_let` runtime helper). The bump tracks the new tyc release.

### Fixed — LSP semantic tokens

- **`newtype` declarations now paint as `class` everywhere.** `newtype
  DocId = int` desugars to `DocId = NewType("DocId", int)`, which the
  resolver registers as a `BindingKind::Value` — same kind a plain
  `let x = 1` gets. Every reference site (`def f(id: DocId) -> DocId:`)
  was therefore emitted as the generic `variable` semantic-token type
  and rendered as the local-variable colour (light blue in Dark+,
  plain text in most user themes) while real classes like `Document`
  defined right next to them rendered as `class`. The user's
  screenshot of `examples/apps/09-search-engine/src/index.ty`
  surfaced exactly this asymmetry. `tyc-lsp::semantic` now walks the
  module for `NAME = NewType("NAME", BASE)` shapes and promotes both
  the declaration and every reference to the `class` token, matching
  how `pub class X:` declarations already paint.
- **Class-body field declarations now paint as `property` instead of
  `variable`.** `pub class Document: id: int` used to emit `id` as a
  local-variable token even though it's a dataclass slot, which made
  field names render with the local-binding colour rather than the
  property colour Pylance gives Python `@dataclass` fields. The token
  type now derives from the binding's enclosing scope kind so
  class-body Value bindings emit as `property` and function/module
  Value bindings stay as `variable`. Keeps the in-class declaration
  consistent with the `obj.field` access elsewhere in the file.

## 0.5.2

A correctness + documentation point release on top of v0.5.1. Two
compiler bugs surfaced during a comprehensive audit of the
`docs-site/` example corpus are fixed; the docs site itself gets a
~40-file sweep adding side-by-side Typhon / Emitted-Python tabs to
every complete-program example; and a re-runnable audit harness lands
under `docs-site/scripts/` so the same sweep can run in CI.

No language semantics change beyond accepting two previously-rejected
forms (`set - set` and `<ident>?` propagation), and no
previously-accepted program changes behaviour.

### Fixed — compiler

- **`tyc-syntax`: `<ident>?` in value position now lowers to the standard `__typhon_q_N__` ladder.**
  `let x: T = a?` after a `gather:` block (or any time the operand
  was a bare identifier rather than a paren-prefixed call `f()?`)
  used to be silently rewritten as `x: T = a | None`, then crash at
  runtime with `TypeError: unsupported operand type(s) for |: 'Ok'
  and 'NoneType'`. The propagation pass only recognised `f()?`
  because it required the character before `?` to be `)`. It now
  disambiguates by RHS position: when the line has an `=` and the
  identifier-then-`?` sits on the RHS, treat the trailing `?` as
  propagation and emit the standard `__typhon_q_N__` ladder. Pure
  annotation forms (`let x: int?`, `let x: list[int]?`) and type
  aliases (`type X = T?`, `newtype Y = T?`) are unchanged. Unblocks
  the natural `gather:` → `?` → `Ok(...)` shape used across the
  tour, first-program, and recipes docs.
- **`tyc-types`: `set - set` and `frozenset - frozenset` now type-check as Python set difference.**
  The operator-compatibility check for `-` accepted only numeric
  operands; the Python set-difference form (`{1, 2, 3} - {2, 3, 4}`)
  fired `tyc::operator_type_mismatch` even though the sibling bitwise
  operators `&`, `|`, `^` (which fall through to the permissive arm)
  worked. Added an explicit carve-out for `Operator::Sub` between two
  `set` / `frozenset` operands, matching the existing carve-outs for
  `+` on `list` / `list` and `tuple` / `tuple`. Closes the
  `types/collections.mdx` set-operations example.

### Changed — documentation

A comprehensive audit of the `docs-site/` example corpus rolled out
across roughly 40 `.mdx` files. Every complete, runnable Typhon
example in the tour, types, reference, recipes, getting-started, and
lowering sections is now presented as a side-by-side
`<Tabs><TabItem label="Typhon"/><TabItem label="Emitted Python"/></Tabs>`
pair, with the Python side produced by running the example through
the actual `tyc build` pipeline rather than written by hand. Partial
illustrative snippets and intentional negative examples are left as
plain `python` fences.

Stale or incorrect doc claims that the audit surfaced were also
fixed:

- **`lazy let X: T:` colon-block form (`reference/lazy.mdx`,
  `lowering/lazy.mdx`)** was shown for class-level `lazy let` but
  doesn't parse. The correct form is `lazy let X: T = expr`. The
  generator-style `lazy[T]` return-type form is documented as
  designed-but-not-yet-implemented, since the parser doesn't
  recognise `lazy` in return-type position today.
- **Multi-line `|>` pipes without wrapping parens
  (`reference/pipes.mdx`)** fail parsing the same way any multi-line
  Python expression does. Updated to use the working
  `let slug: str = (...)` parens-wrapped shape and noted the
  requirement.
- **`model X frozen:` (`interop/pydantic.mdx`)** isn't parsed — the
  `frozen` modifier is recognised on `class` only. Replaced with a
  `.py` escape-hatch example and a roadmap note.
- **`let`-shadowing (`reference/let-mut.mdx`,
  `diagnostics/binding-errors.mdx`, `tour/five-rules.mdx`)** was
  documented in two places as a supported fix for `tyc::no_block_shadow`,
  but the checker rejects every form of `let`-shadowing because
  Python is function-scoped and a nested `let x` would silently
  rebind the outer binding. Corrected to recommend `mut` or a fresh
  name.
- **`tour/control-flow.mdx`** said static fall-through analysis was
  "reserved for a future release". It isn't — the checker enforces
  `tyc::missing_return` today. Converted the example to a clearly-
  marked negative case.
- **`lowering/runtime.mdx`** was rewritten to show the exact
  emitted-runtime source as of this release: `__init__.py`,
  `tasks.py`, `lazy.py`, `freeze.py`, plus the `parallel.py` /
  `stdlib.py` / `result.py` siblings. The earlier excerpts were
  simplified and out of date.
- **`diagnostics/compile-errors.mdx`**: the lazy-let example was
  written inside the `class` body (which fires
  `tyc::method_in_class_body`); moved into an `impl` block where the
  feature actually belongs.

### Added — tooling

`docs-site/scripts/verify_examples.py` walks every `.mdx` under
`src/content/docs/`, extracts python / typhon / ty code blocks,
classifies each one (partial snippet / intentional negative /
complete program / emitted-Python block), and tries to compile every
complete-program block via `tyc build` in a temporary project.
`--real-only` filters out the partial-snippet noise that fires when a
small example references a class defined earlier on the same page.
Exits non-zero when real issues remain so this can wire into CI.

## 0.5.1

A correctness + tooling point release on top of v0.5.0. Two compiler
bugs that PR #120 reviewers caught on the new examples corpus are
fixed; the VS Code TextMate grammar gets a deep audit (PRs #119, #121)
that closes ~18 miscolorings across real Typhon code; and the
examples directory grows by 22 stdlib-only exercises (47–68) plus
emitted `.py` companions for every example shipped to date.

No language semantics change — every previously-accepted program
still compiles, and the three compiler fixes only narrow the set of
*emitted-Python* bugs the toolchain produces.

### Fixed — compiler

- **`tyc-format`: triple-quote tracker desync (PR #120).** The
  in-process whitespace pass treated `"""` as three independent
  toggles of its single-quote tracker. On a line like
  `""", encoding="utf-8")` (which `ruff format` produces when it
  reflows `"\n".join(xs) + "\n"` into triple-quoted form), the
  tracker came out of sync and rewrote `"utf-8"` as `"utf - 8"` —
  an encoding name Python rejects with `LookupError` at runtime.
  Added a triple-quote state machine that consumes everything up to
  the matching `qqq` closer verbatim, plus a regression test. Two
  PR reviewers flagged this on examples 16 and 21.
- **`tyc-desugar`: pattern-walk skipped `case Ok(...)` / `case Err(...)`
  (PR #120).** `stmts_use_result_names` walked match-case bodies and
  guards but skipped the patterns themselves, so a file that only
  ever pattern-matched on `Ok` / `Err` (without returning or
  constructing a `Result` anywhere) didn't trigger the
  `from typhon_runtime import Ok, Err, Result` auto-injection. The
  emitted `.py` then `NameError`'d at runtime — caught on
  `examples/47-mini-app/src/api.py` and previously worked around in
  `examples/testing/test_calculator.ty`. Added
  `pattern_uses_result_names` that walks every `Pattern` variant
  (`MatchValue`, `MatchSequence`, `MatchMapping`, `MatchClass`,
  `MatchAs`, `MatchOr`, `MatchStar`, `MatchSingleton`).
- **`tyc-syntax`: duplicate `__typhon_Err__` alias imports (PR #120).**
  `prepend_typhon_err_alias_import` runs once per pipeline pass that
  introduces `?` propagation or `with`-chain lowering, with a
  header-scan check meant to suppress duplicates when an earlier pass
  already injected the alias. The check compared `trimmed` (still
  carrying its trailing newline) against `IMPORT_LINE.trim_end()` (no
  newline), so equality never matched and pass 2 injected a second
  copy directly above pass 1's. Strip the trailing newline before
  comparing; added a regression test; rebuilt
  `examples/07-error-handling/error_handling.py` to confirm only one
  alias line ships.

### Changed — VS Code extension (PRs #119, #121)

The TextMate grammar got a deep audit against ~19k lines of real
Typhon code from `examples/` and `stress/` plus a hand-built corpus
exercising every language construct. Tokenisation was driven through
`vscode-textmate` + `vscode-oniguruma` and every flagged span fixed.
The extension version bumps `0.1.5 → 0.1.7`.

- **Split `expression` into `expression` + `expression-inner`.**
  Subscripts `[...]`, dict / set literals `{...}`, and lambda bodies
  now route through `expression-inner` and handle their own `:` so it
  stops being eaten as a spurious type annotation. Fixes
  `xs[1:4:2]`, `{k: v for k, v in xs}` (the comprehension `for` was
  being scoped as a type-expression identifier), and
  `lambda x: x + 1` (the body was parsed as a type).
- **Balanced `#parens` matcher in expression-inner** so nested parens
  in parameter defaults (`s: T = Depends(get_store)`) consume their
  own `)` instead of letting it close the outer parameter list.
- **Tightened type-annotation lookahead.** The colon in single-line
  statements like `if isinstance(...): return left + right` and
  `case Foo(x): bar()` no longer fires as a type annotation. The
  check now requires an uppercase identifier, a builtin type name, a
  dotted lowercase name (`pd.DataFrame`), or a type-shaping
  punctuation (`[`, `(`, quote, …) to follow.
- **~18 additional miscoloring fixes** across keyword spans
  (`pub` / `freeze` / `extend` / `unsafe`), f-string nesting, regex
  literals, `match` arms, and decorator argument lists. See PR #121
  for the full list.

### Added — examples (PRs #119, #120)

- **22 new stdlib-only exercises (examples 47–68).** Practical Typhon
  programs that emit valid Python without any third-party
  dependencies: a mini-app (47), `newtype` IDs (48), Fibonacci memo
  (49), linked list (50), BST (51), stack & queue (52), sorting (53),
  graph traversal (54), word frequency (55), state machine (56),
  iterators / generators (57), context managers (58), matrix ops
  (59), Caesar cipher (60), tic-tac-toe (61), priority queue (62),
  event bus (63), URL router (64), INI parser (65), rate limiter
  (66), trie (67), JSON-RPC builder (68).
- **Emitted `.py` companions** for every example 01–46 so readers can
  see the lowering without running `tyc build`.
- **`examples/testing/`** gains a calculator + pytest companion that
  exercises the `Result`-in-tests pattern.

## 0.5.0

The post-v0.4 roadmap-sweep release. v0.5.0 lands the seven Phase
4+ items shipped on `claude/typhon-roadmap-items-nCs4K` (PR #105)
plus four follow-up epics that close the open frontier work flagged
during that sweep (PRs #110, #111, #112, #113):

1. The Salsa boundary now caches the parse + resolve pair behind a
   single `preprocessed_full` query and `check_source_file_with_imports`
   reuses the cached diagnostics instead of double-resolving (PR #112).
2. The auto-parallel comprehension rewriter grew dict-comp support
   alongside the existing list-comp + set-comp coverage, and the
   `tyc debug` wrapper now reads in full Typhon coordinates (`where`,
   `list`, prompt, frame summary) instead of just the post-pause
   banner. `tyc ty`'s diagnostic remapper handles paths with spaces
   by walking left until a candidate path resolves to a real
   `.py.map` (PR #111).
3. `Type::TypeConstructor` and `ComptimeValue::Type` give the type
   system a foothold for higher-kinded types and types-as-comptime-
   values without committing to the full HKT surface — the parser
   accepts `F[_]` parameter syntax in class generics, and
   `comptime let T: type = int` round-trips through emit (PR #113).
4. Corpus coverage gains the PyPI sweep harness (3+ third-party
   packages round-tripped through `tyc migrate` + `tyc build` with
   semantic-diff against `python -m foo.bar`), a fourth
   `python_semantic_drift` audit round (17 fresh probes, all green),
   and a design doc for the general inter-procedural field-init
   audit that PR #105's trivial-factory work intentionally scoped
   out (PR #110).

This is a minor release because the type-system additions in (3)
expand the accepted surface — programs that previously failed parse
or type-check on `F[_]` / `comptime let T: type = ...` will now
compile. No previously-rejected runtime semantic is newly accepted.

### Added — incremental compilation

- **Salsa cache shared across `check_file_with_imports` (PR #105).**
  New `preprocessed_full` tracked query returns the full
  `PreprocessResult` so `preprocessed_text`, `resolved_module`,
  `module_decl_names`, and the new `check_source_file_with_imports`
  entry point all share one preprocess pass per revision. The LSP
  now calls the SourceFile-backed entry directly so a per-keystroke
  cross-module check hits the cached parse + resolve on every
  unchanged sibling; only the type-check (which depends on the
  per-invocation cross-module shape registry) actually re-runs.
- **Eliminated double-resolve in `check_source_file_with_imports`
  (PR #112).** `ArcResolvedModule` now carries the resolver
  diagnostics alongside the resolved module (both behind `Arc` for
  pointer-equality `salsa::Update`), so the second
  `resolve_module_with` call that previously ran just to harvest
  diagnostics is gone. Every consumer of `resolved_module` (LSP
  hover, definition, the multi-import check path) shares the same
  cached output.

### Added — `tyc ty` integration

- **Diagnostic attribution for `ty` output (PR #105).** `tyc ty` now
  captures the `ty` subprocess output and rewrites every
  `path.py:LINE[:COL]:` reference to the originating Typhon source
  via the adjacent `.py.map` sidecars. Pass `--raw` to forward
  output verbatim. The shared `commands/source_map.rs` module is
  consumed by both `tyc trace` and `tyc ty`.
- **Path-with-spaces handling in the diagnostic remapper (PR #111).**
  `parse_py_ref` now walks left from each `.py:` occurrence and
  yields successively longer candidate prefixes, taking the longest
  match that corresponds to a real `.py.map` sidecar. The lookup is
  cached per-line so the candidate enumeration stays O(1) amortised.

### Added — `tyc debug`

- **Typhon-aware pdb wrapper (PR #105).** `tyc debug` writes a
  one-shot Python wrapper that subclasses `pdb.Pdb` and prints
  `[ty] <src>:<line>` after every pause (entry, breakpoint, step,
  exception). The wrapper loads every `.py.map` sidecar under the
  build directory at startup so per-pause lookup is a dict + list
  dereference. Default-on; pass `--raw-pdb` to launch
  `python -m pdb` directly.
- **Full UI translation: `where`, `list`, prompt, stack summary
  (PR #111).** The pdb subclass now overrides `do_list`,
  `do_where`, `format_stack_entry`, and the `prompt` property so
  the entire debugger surface reads `.ty` coordinates instead of
  the emitted `.py` paths. Source-snippet rendering (`list`) reads
  the `.ty` file slice when a `.py.map` resolves the source path.

### Added — `tyc migrate`

- **Three new line-level rewrites (PR #105).**
  - `@dataclass(frozen=True[, ...])` (and `@dataclasses.dataclass`)
    drops the decorator and the following class header gains a
    trailing `frozen` modifier (`class Vec frozen:`).
  - `class X(Protocol):` and `class X(Protocol[T]):` become
    `interface X:` / `interface X[T]:`. Multi-base forms are left
    untouched.
  - `NAME = NewType("NAME", BASE)` at module level becomes
    `newtype NAME = BASE`. The matching `Protocol` and `NewType`
    `from typing import …` entries are pruned alongside.

### Added — type checker

- **Cross-function field-init audit (PR #105).** A pre-scan
  recognises the trivial factory-helper shape `def make(): return
  X.__new__(X)` (and the two-statement `obj = X.__new__(X); return
  obj` variant). Call sites `let c = make()` register the LHS as a
  tracked uninit instance using the helper's missing field set, so
  a downstream escape fires `tyc::missing_field_init` exactly as if
  the user had constructed the partial instance inline. Helpers
  that do any intervening field assignment are treated as
  initialising the instance properly and are not recorded.
- **Variance table expansion (PR #105).** `generic_param_variance`
  gains `AsyncContextManager`, `KeysView`, `ValuesView`,
  `ItemsView`, `Type` / `type`, and `Counter`.
- **Higher-Kinded Types foundation (PR #113).** New
  `Type::TypeConstructor { name, arity }` variant represents type
  constructors with unbound parameters. `type_from_annotation`
  recognises `F[_]` parameter syntax inside class / function
  generic parameter lists (e.g. `class Functor[F[_]]:`) and
  `walk_typevars` traverses the new variant. The full surface
  (`def map[F[_], A, B](fa: F[A], f: A -> B) -> F[B]`) is staged on
  this scaffold; the design doc `TYPE_SYSTEM_FRONTIER.md` records
  the deferred unification work.

### Added — analyser

- **Parallel comprehensions: set-comp support (PR #105).**
  `{f(x) for x in xs}` now rewrites to
  `set(typhon_runtime.parallel.map_pure(lambda x: f(x), xs))` under
  `[strictness] auto-parallel`. Same eligibility rules as the
  list-comp path; the `set(...)` wrapper preserves the runtime set
  semantics (uniqueness + unordered).
- **Parallel comprehensions: dict-comp support (PR #111).**
  `{k_expr: f(v) for k, v in items}` rewrites to a dict-literal
  unpack form (`{**dict(typhon_runtime.parallel.map_pure(...))}`)
  that avoids the `dict` shadowing concern from the set-comp path.
  Only fires when exactly one of `{key_expr, value_expr}` is a
  pure-call eligible side.
- **`comptime` types-as-values (PR #113).** New
  `ComptimeValue::Type(String)` variant lets `comptime let T: type
  = int` (and any in-scope type name) round-trip through the
  comptime evaluator. The bare-name resolution covers the eight
  primitive heads (`int`, `str`, `bool`, `float`, `bytes`, `None`,
  `type`, `object`); `Any` is intentionally rejected unless
  imported because the emitter cannot synthesise the import.

### Added — test infrastructure

- **Third-party Python corpus round-trip sweep (PR #105).** New
  `stress/third-party-py-corpus/` ships six representative Python
  fixtures (dataclass, frozen dataclass, Protocol, NewType, PEP 695
  generic, legacy `Generic[T]`) and the integration test
  `third_party_corpus_round_trips_cleanly` exercises the full
  `tyc migrate` → `tyc check` chain on each. Failures are collected
  so a single run surfaces the complete regression list.
- **PyPI sweep harness (PR #110).** `stress/pypi-sweep/` ships
  `sweep.py`, a CLI that pip-installs a configured set of typed
  Python packages into a tempdir, runs `tyc migrate` + `tyc build`,
  and compares smoke-script output against the original package.
  The default config covers `attrs`, `click`, and a small
  Pydantic-using package; results land in `findings.md` so
  regressions are tracked across runs. Opt-in nightly job; not
  wired into per-PR CI because the pip install dominates the
  budget.
- **`python_semantic_drift` audit round 4 (PR #110).** Fresh
  17-probe sweep in `stress/round-2026-05-23-drift-round-4/`
  covering walrus-in-comprehension, augmented-assignment narrowing,
  `yield from` generator delegation, match-pattern `*` capture,
  string multiplication, `raise X from Y` typing, and `f(*args,
  **kwargs)` unpacking. All probes accept under `tyc check`; the
  pre-existing closed set carries forward unchanged.
- **Inter-procedural field-init audit design
  (`stress/interprocedural-audit-design.md`, PR #110).** Records
  the summary-IR sketch for generalising PR #105's trivial-factory
  audit to multi-step factories that finish initialisation across a
  call chain. No code change yet — the IR design is the prerequisite.

### Docs

- **`docs/roadmap.md`** updated to mark every Phase 4+ item shipped
  in this release as ✅ complete. The HKT row records the staged
  surface (`Type::TypeConstructor` + `F[_]` param syntax) and
  references the deferred unification work in
  `TYPE_SYSTEM_FRONTIER.md`.
- **`TYPE_SYSTEM_FRONTIER.md`** (new) catalogues the type-system
  work that remains beyond v0.5.0: full HKT unification, variance
  inference on user-declared generics (currently invariant by
  default), and the broader comptime types-as-values story.
- **`stress/EPIC_SUMMARY.md`** (new) summarises the PR #110 epic
  scope — what shipped, what's still open in the inter-procedural
  audit design, and the next-round drift candidates.

## 0.4.0

A correctness sweep on the v0.3.0 surface (PR #103) plus a focused
`tyc::python_semantic_drift` audit catches the highest-impact silent
under-checks left over from the May 2026 round: `bool` is now treated
as a subtype of `int` in assignment / arithmetic / unary contexts,
fixed-arity tuples are covariant on every slot (not just slot 0),
subclass constructors finally see inherited fields, and
`tyc::missing_field_init` no longer loses tracking when a partially-
initialised instance escapes via a container literal or annotated
alias. Emit gains triple-quoted-string preservation so multi-line
docstrings stop round-tripping into single-line `\n`-escaped blobs;
types gains De Morgan narrowing so `not (A or B)` refines both names
in the post-`if` branch. Rounded out by a corpus round-trip CI gate
(every `.ty` under `examples/` must `tyc check` clean on every PR),
re-enabled upstream Ruff insta tests (266 vendored tests back online),
and a guide-10 backfill that finally documents `newtype`, `freeze let`,
and `pub` end-to-end.

This is a minor release because the type-checker behavioural changes
(bool ⊆ int, fixed-arity tuple covariance) are observable from user
code — programs that previously failed will now compile. No
intentionally-rejected program is newly accepted that would change
runtime semantics.

### Added — language

- **`bool ⊆ int` subtype widening.** CPython defines `bool` as a
  strict subclass of `int`, but the v0.3 checker rejected
  `let x: int = True`, `let x: int = 1 + True`, and `let y: int = -True`
  as `tyc::type_mismatch`. New `(Int, Bool)` and `(Float, Bool)` arms
  in `assignable`; the `BinOp` arithmetic case folds `Int | Bool`
  operands into `Int`; unary arithmetic / bitwise on bool yields
  `Int`. One-way only — `let b: bool = 1` still rejects. This was the
  canonical case `tyc::python_semantic_drift` was created to flag.
- **De Morgan narrowing on `not (A or B)`.** `collect_narrowings_inner`
  grows an `Expr::BoolOp` arm: in `if A and B:` both operands narrow
  in the true branch; in `if not (A or B): return` both operands
  narrow in the post-`if` branch (the early-exit refinement). The two
  ambiguous shapes (a bare `or`, `not (and)`) stay conservative since
  no single name can be safely refined. Closes the long-standing gap
  where `if not (x is None or y is None): use(x, y)` still rejected
  the `Optional` unwrap.

### Fixed — type checker

- **Fixed-arity tuple covariance on every slot.**
  `generic_param_variance` only declared `("tuple", 0) => Covariant`,
  so `tuple[int, int]` widened slot 0 to float but rejected slot 1.
  Promoted `tuple` / `Tuple` to a head-level early return so every
  slot is uniformly covariant; soundness preserved because tuples
  are immutable (same reason `tuple[T, ...]` was covariant already).
  Mutable-container invariance for `list` / `dict` / `set` is
  intentionally unchanged — the static rule guards the mutation
  hazard CPython's duck-typing can't see.
- **Subclass constructors accept inherited fields.**
  `class Dog(Animal):` previously rejected `Dog(name="Rex",
  breed="Husky")` with `tyc::unknown_kwarg 'name'` because the arity
  check only saw `Dog`'s direct field surface. Adds `bases:
  Vec<String>` on `InterfaceShape` and an `effective_class_shape()`
  helper that walks the inheritance chain (parent fields first, child
  overrides on collision, cycle guard); used at the constructor call
  site for both the kwarg validator and `class_constructor_arity`.
  Dotted base classes (`class Sub(pkg.Base):`) are recorded too —
  `effective_class_shape` silently skips bases with no shape entry,
  so foreign / unresolved bases are harmless.
- **Dotted-attribute annotations resolve to the foreign class shape.**
  `let c: foo.ApiClient = ...` used to land as `Type::Unknown`,
  silently dropping every downstream method-arity / kwarg check on
  `c`. New `Expr::Attribute` arm in `type_from_annotation` produces
  `Class("{module}.{attr}")` matching the call-site convention; carves
  out the permissive `typing.<X>` surface (`Any`, `Self`, `List`,
  `Dict`, `Tuple`, `Set`, `FrozenSet`, `Sequence`, `Iterable`,
  `Iterator`, `Mapping`, `Callable`, `Optional`, `Union`, `Final`,
  `ClassVar`, `Annotated`, `Literal`, `Type`, `TypeVar`) so a
  `-> typing.Self: return self` fluent-builder doesn't trip
  `type_mismatch`. Multi-segment paths (`a.b.Cls`) still fall back to
  `Unknown` pending full module-registry resolution.
- **`import foo as f; let c: f.Cls` canonicalises against `foo.Cls`.**
  The dotted-annotation arm produced `Class("f.Cls")` while the call
  site `f.Cls(...)` produced `Class("foo.Cls")` because the env
  resolves `f` to `Type::Module("foo")`, causing a spurious
  `type_mismatch` on every aliased-import handoff. Added
  `Checker::canonicalize_module_aliases` (walks `Class` / `Union` /
  `Generic` / `Function` recursively) as a second-chance comparison
  inside `is_assignable`.
- **`tyc::missing_field_init` catches container-literal + alias
  escapes.** A partially-initialised instance flowing into the RHS of
  an annotated assignment used to slip past the audit silently
  because the only tracked escape sites were `return` and call
  arguments. New hook runs `audit_check_escape` on the RHS of every
  `Stmt::AnnAssign` whose value mentions a tracked binding, covering
  `let configs: list[Config] = [c]` (container-literal escape) and
  `let alias: Config = c` (outer-scope alias escape). Self-reference
  in container literals (`let xs: list[T] = [c, c]`) also fires
  correctly. Bare `Stmt::Assign` stays intra-function aliasing and
  is intentionally not audited.
- **`BinOp` no longer over-promotes to float when one operand is a
  foreign class.** The previous `(Float, _) | (_, Float) => Float`
  arm caught `(Float, Class("torch.Tensor"))` and rejected
  `let y: torch.Tensor = 4.0 * x.sum()` despite the runtime
  `__rmul__` returning a Tensor. Now only fires when both sides are
  numeric primitives; otherwise falls through to `Unknown` so the
  surrounding annotation drives. Surfaced organically by the new
  corpus sweep against `examples/33-pytorch-tensors/`.

### Fixed — emit / VM correctness

- **Triple-quoted strings round-trip as triple-quoted.**
  `Expr::StringLiteral` in `tyc-emit` now emits triple quotes when
  the source used triple quotes or when the literal contains a real
  newline, instead of `\n`-escaping multi-line docstrings into
  single-line blobs that every formatter then fights with on save.
  New `escape_triple_quoted_string` helper breaks any internal
  3-quote run so the literal can't close prematurely. Skipped inside
  f-string interpolation (outer is `Some`) since nested triple quotes
  are almost always wrong.

### Internal / chore

- **Corpus round-trip CI sweep (`tests/pipeline.rs`).**
  `corpus_examples_all_check_clean` walks every `.ty` under
  `examples/` (excluding intentional-failure probes in
  `examples/testing/`) and asserts `tyc check` exits 0 on each. Any
  change to the type checker that breaks a previously-working example
  is caught in CI rather than discovered in a manual sweep. Closes
  the long-standing roadmap concrete-next-step #1.
- **Vendored Ruff insta tests re-enabled.** Flipped `[lib] test =
  true` on `ruff_python_parser`, `ruff_python_ast`, `ruff_text_size`;
  brings 266 upstream tests back online (217 + 49 + 0) with zero
  regressions against the Typhon `Mutability` extension. Closes the
  second of the two `tyc/vendor/README.md` deferred follow-ups.
- **`stress/round-2026-05-23-drift/` — three audit rounds.**
  Round 1: 15 probes targeting numeric / container variance under
  `int → float` widening. Round 2: inheritance + dotted-attr
  limitations. Round 3 (`45-probes-round-2-and-3.ty`): protocols,
  decorators, async, generics, exception flow, slicing, star-args,
  optional chaining — 30 probes, all green against the fixed
  checker. Documented per-case in
  `docs/diagnostics/python_semantic_drift.md`.

### Docs

- **Guide 10 — v0.3.0 language additions backfill.** Guide jumped
  straight from `.dty` stubs to "Putting it together" with no
  coverage of `newtype`, `freeze let`, or `pub`. Three new sections
  with emitted-Python comparisons and a `comptime` vs `freeze let`
  decision table. Salvaged from closed PR #102.
- **Roadmap reconciled with shipped reality.** Concrete-next-steps
  list updated: corpus round-trip sweep marked landed, loop
  parallelisation marked shipped (`tyc-analyse/src/parallel.rs`,
  opt-in via `[strictness] auto-parallel`), Salsa boundary entry
  notes that `preprocessed_text` / `resolved_module` /
  `check_diagnostics` / `module_shapes_query` are all
  `#[salsa::tracked]` (`check_file_with_imports` remains the
  multi-module bypass), `python_semantic_drift` "closed" set
  expanded with this release's work, native debugger remains
  unchanged-open.
- **`docs/diagnostics/arg_count.md` — inheritance section.**
  Rewrites the Limitations section to reflect the subclass-
  constructor fix; adds an Inheritance section recording the new
  walks-the-chain behaviour.
- **`docs/diagnostics/missing_field_init.md` — escapes-covered
  section.** Replaces the open-ended Limitations note with an
  explicit "Escapes covered" enumeration (return, call arg, container
  literal via annotated `let`, outer-scope alias via annotated
  `let`); intra-procedural + subclass caveats carried forward.
- **`examples/README.md`** gains a Language-additions row;
  `examples/48-...` comment corrected to reference
  `tyc::newtype_violation` (the dedicated diagnostic with wrap-fix
  help) instead of the generic `tyc::type_mismatch`.

## 0.3.1

A second stress campaign (`stress/round-2026-05-22/`, 93 fresh `.ty`
programs across nine domain buckets) filed thirteen new findings
(N1–N13, three of them silent-wrong-output CRITICAL). Every one of
them is closed in this release. Alongside that sweep: a new
`tyc::duplicate_method` diagnostic, typed tuple-unpacking on `let`,
a `tyc migrate` rewrite for the pre-PEP-695 `Generic[T]` idiom, a
`tyc run` correctness fix that gates VM execution behind a real
static check, and an LSP / `tyc check` polish pass.

This is a correctness-focused point release. No new headline language
features; the three CRITICAL fixes (N5, N6 emit parens, N9 VM `match`
scope) are the reason every adopter on 0.3.0 should upgrade.

### Added — language

- **Typed tuple-unpacking `let` (N4).**
  `let (a: int, b: str) = func(x, y)` now parses and desugars into a
  hidden `__typhon_unpack_N__` temp plus per-element `let` lines
  carrying the user-supplied annotations. Compound annotations
  (`list[int]`, `dict[str, int]`, `tuple[float, ...]`) survive the
  top-level-comma split, mixed captures (`let (a: int, b) = pair()`)
  emit the un-annotated leg with no type so inference fills it in,
  and the existing un-annotated `let (a, b) = pair()` form flows
  through unchanged.

### Added — diagnostics

- **`tyc::duplicate_method` (N8).** Two `impl Foo:` / `extend Foo:`
  blocks both defining `def get(self) -> …` used to merge silently,
  with Python keeping whichever definition desugar visited last. The
  new diagnostic anchors the second `def`, suggests rename / delete /
  merge, and runs after the type checker's class-shape merge so it
  doesn't double-report against `tyc::impl_unknown_class` for
  spurious `__typhon_impl_X` pseudo-classes.

### Fixed — emit / VM correctness (the three silent-wrong-output
finds)

- **`UnaryOp` paren wrap (N5, N6).** `not (a or b)` and
  `not (x if c else y)` no longer round-trip to the
  De-Morgan-violating `not a or b` / `not x if c else y` shapes.
  The `Expr::UnaryOp` printer arm now consults `expr_precedence` on
  the operand and wraps when the operand is lower-precedence
  (`Not` = 5, `Or` = 3, `And` = 4, `If` = 2, etc.). Surfaced
  organically against `05-agents/01-react-agent.ty` — a calculator-
  tool guard `not (ch.isdigit() or ch in " +-*/()")` was being
  emitted wrong.
- **VM `match` arm writes propagate to the outer scope (N9).** The
  tree-walking VM in `tyc-vm` ran each `case` arm in a fresh
  environment frame and discarded writes when the arm exited. Any
  `match` + accumulator pattern — every Result walker, every sealed-
  union aggregator, every state machine — saw `total = 0` from the
  VM and `total = 42` from `tyc run --compile`. The arm body now
  executes against the parent env, and pattern captures (`case
  Ok(v):` introducing `v`) are lifted into the parent env once the
  pattern + guard accept — matching CPython's `match` semantics,
  where bindings escape the arm. A failed pattern still discards
  any tentative captures so a partial bind on a non-matching arm
  never leaks.

### Fixed — `tyc run` / `tyc migrate`

- **`tyc run` gates the VM behind a static check (N10).** Previously
  the VM would happily evaluate a program with an unresolved name and
  crash with a Python-style `NameError`, hiding what would have been
  a clean `tyc::unknown_name` diagnostic. `tyc run` now runs
  `tyc check` first; only programs that type-check clean reach the
  VM.
- **`tyc migrate` rewrites `Generic[T]` → PEP 695 (N11).**
  Pre-3.12 generic idiom (`from typing import TypeVar, Generic`,
  `T = TypeVar("T")`, `class Box(Generic[T]):`) used to land in the
  output `.ty` unchanged, then trip
  `tyc::typevar_import_rejected` and the `Generic[T]` rejection on
  the very next `tyc build`. The rewriter now drops module-level
  `T = TypeVar(...)` declarations (including bounded /
  `constraints=` forms), rewrites `class X(Generic[T]):` into
  `class X[T]:` (multi-parameter, mixed-base, and qualified
  `typing.Generic` forms covered), and elides the now-dead `TypeVar`
  / `Generic` imports.

### Fixed — type-checker / desugar / emit

- **`freeze let` multi-line RHS (N1).** Multi-line dict and list
  literals on a `freeze let` no longer leak out of the synthesised
  `__typhon_freeze__(...)` call; the wrap now happens at the AST
  level, not as a text-level fix-up on the binding's first line.
- **`?` inside a comprehension fires a targeted diagnostic (N2).**
  `[parse(s)? for s in items]` used to silently hoist past the
  `for`-binding into a top-level `try`/early-return — semantics that
  no user wanted. The pre-pass now rejects `?` inside any kind of
  comprehension with a dedicated message ("`?` cannot be lifted out
  of a comprehension — rebind the result and unwrap it"); the
  outside-comprehension inline-`?` work (O17) keeps working.
- **Exhaustiveness on `match self.<field>:` (N13).** The
  exhaustiveness pass only inspected `Expr::Name` subjects when
  resolving the static type of a `match` subject. A class with a
  sealed-union field doing `match self.state:` therefore landed in
  the "subject type unknown" branch and the missing-return analysis
  treated the whole match as a potential fall-through (false-
  positive `tyc::missing_return` over a total match). The subject-
  type resolver now delegates `Expr::Attribute` to
  `infer_expr_readonly`. Non-exhaustive variants still surface both
  `tyc::non_exhaustive_match` and `tyc::missing_return`, as before.
- **`tyc::newtype_violation` covers boundary mismatches (N7).** A
  bare `int` flowing into a `UserId`-typed parameter used to fire
  `tyc::type_mismatch` with help text saying "expected UserId, found
  int" — the wrong-direction advice for a nominal alias, since the
  fix is `UserId(x)`, not "annotate as int." The newtype boundary is
  now routed through `tyc::newtype_violation` with help text that
  names the constructor call.
- **`from __future__ import annotations` not duplicated (N12).** A
  user who hand-wrote `from __future__ import annotations` at the
  top of a `.ty` file used to get a second one inserted by the emit
  pass, which Python's compiler then warned about and tools like
  `ruff format` would re-collapse on every save.
- **Comptime `str.join(...)` (N3).** Added to the comptime sandbox
  alongside the existing `str` / `int` / `float` / arithmetic /
  ternary / `env` surface. `comptime let URL: str = "/".join([host,
  path])` now evaluates at build time.

### Performance / tooling

- **Batched venv introspection + shared preprocess across check
  passes.** The third-party signature recovery introduced in 0.2.2
  used to fire one Python subprocess per module per `tyc check`
  invocation. The new batch path collects every public class /
  function across every imported module in one round-trip, and the
  preprocess output (rewrites for `let`, `pub`, `freeze`, …) is now
  shared across the resolver, the type-checker, the analyser, and
  the desugar pass via a Salsa-tracked query — a meaningful drop in
  end-to-end check time on every project that touches more than a
  couple of dependencies.

### LSP / `tyc check`

- **Semantic-token kinds for attribute access.** Bare-import access
  on a third-party class — `nn.Module`, `pd.DataFrame`,
  `torch.optim.Adam` — now paints as a class instead of falling
  through to the generic `property` / `method` token. The LSP
  introspects the receiver module's `dir(...)` once via the existing
  venv-signature cache and consults a `(receiver, attr) → kind` map
  before emitting each `Attribute` token.
- **Grouped `tyc check` diagnostics.** Errors are now grouped by
  source file (`-- errors in ./src/a.ty --`) instead of interleaved
  by analysis phase, with a per-code summary tally at the bottom
  (`1 error(s): tyc::arg_count`, `2 error(s): tyc::type_mismatch`)
  and an `tyc explain <code>` suggestion. CI logs cluster related
  errors instead of scattering them across files.
- **Surface introspection failure reasons in hover.** Hovering a
  third-party import whose subprocess introspection failed used to
  silently fall through to "no docs available." Hover now renders
  the actual reason (`NoPython`, `ImportFailed`, `Timeout`,
  `SpawnFailed`) and the recovery hint (`Install it with
  \`tyc add torch\`.`).
- **Per-module introspection timeout 3 s → 10 s** so heavy ML
  packages (`torch.nn` triggers C-extension init in the multi-
  hundred-ms range) complete on cold first-import instead of
  timing out.
- **Prewarm the actual dotted module path.** `import torch.nn as nn`
  now warms `torch.nn`, not just `torch`, so the first `nn.<dot>`
  doesn't block on the subprocess.
- **VS Code grammar.** The bundled TextMate grammar gains the v0.3.0
  keywords (`freeze`, `newtype`, `pub`, `frozen`, `plain`, `class!`),
  highlights `newtype X = Base` declarations alongside the existing
  type-alias rule, and accepts stacked modifier chains (`pub freeze
  let`, `pub comptime let`).

### Stress round 2026-05-22 (recorded in `docs/findings.md`)

- 93 fresh `.ty` programs across `01-language-edge` (incl. paren-
  precedence + freeze + match), `02-io`, `03-ml-numpy`,
  `04-ai-llm`, `05-agents`, `06-api`, `07-sdk`, `08-meta-stress`,
  `09-error-quality`.
- 13 findings filed (3 CRITICAL silent-wrong-output, 5 HIGH,
  2 MEDIUM, 3 LOW). All closed in this revision with a regression
  test plus the original stress probe retained as a forward-looking
  guard.

## 0.3.0

Six new language features for everyday Python annoyances, a coordinated
sweep that closes every remaining open finding from the May 2026 stress
campaigns (O2–O29), and cross-platform install support: pre-built `tyc`
binaries for **Linux (x86_64 + aarch64)** and **Windows (x86_64)** join
the existing **macOS (Apple Silicon + Intel)** matrix.

### Added — language

- **`newtype Name = Base` — nominal aliases over base types.**
  TypeScript-style nominal aliasing that keeps same-shaped primitives
  (`UserId` vs `PostId`, `USD` vs `EUR`, internal vs external IDs)
  from being silently swapped. Asymmetric by design: a `UserId` flows
  into an `int`-typed slot (the runtime value *is* an `int`), but a
  bare `int` requires an explicit `UserId(x)` constructor call to
  satisfy a `UserId`-typed target. Compiles to a zero-cost
  `typing.NewType` call. New `tyc::newtype_violation` diagnostic.
- **`freeze let X = expr` — deep-immutable bindings.** Closes the gap
  left by `let`, which only locks the binding name and not the
  underlying value. `freeze let` wraps the RHS in
  `__typhon_freeze__(...)` from `typhon_runtime.freeze`, which
  recursively converts `list → tuple`, `dict → MappingProxyType`,
  `set → frozenset`, and descends into nested values. Anything without
  a clean immutable equivalent (file handles, sockets, generators,
  non-frozen dataclasses) raises `TypeError` at startup rather than
  via a confusing downstream mutation.
- **`pub` modifier for module-level visibility.** When a module
  declares at least one `pub` name, desugar synthesises a top-of-file
  `__all__ = [...]` list so `from foo import *`, Sphinx autoapi, IDE
  re-export filters, and the checker's re-export inference all see
  the public surface — no hand-maintained `__all__` lists required.
  Composes with the existing keyword stack (`pub let`,
  `pub frozen class`, `pub model`).

### Added — diagnostics

- **`tyc::blocking_in_async`.** Catches direct calls to known-blocking
  stdlib functions (`time.sleep`, `requests.get`, `socket.recv`,
  `subprocess.run`, `input`, `urllib.request.urlopen`, …) inside an
  `async def` body. A blocking call halts the entire event loop until
  it returns; the diagnostic suggests `asyncio.to_thread(...)` /
  `loop.run_in_executor(...)`. Suppressed inside `unsafe:` regions.
- **`tyc::resource_not_managed`.** Flags bare assignments of
  context-manager-returning calls (`open`, `socket.socket`,
  `sqlite3.connect`, `tempfile.*`) that aren't wrapped in a `with`
  statement, where deterministic cleanup matters and the runtime
  would otherwise leave teardown to the garbage collector. Severity
  defaults to `warn`; controlled by `[strictness] resource-not-managed`.
- **`tyc::div_by_zero_literal`.** Catches `x / 0`, `x // 0`, and
  `x % 0` at compile time when the divisor is a literal — `0`, `0.0`,
  `-0`, `-0.0`, or any unary-negated form. Pure constant-fold lint
  with zero false positives. Flow-sensitive analysis (`if d != 0:`
  guards on runtime values) is deliberately out of scope.
- **`tyc::unsafe_value_leak`** (O14). A `return x` outside the
  `unsafe:` block where `x` was declared, against a function with a
  concrete annotated return type, now fires a dedicated diagnostic
  with help text pointing at both workaround forms (`let x: T = …`
  inside the block, or `let typed: T = x` outside).
- **`tyc::pattern_shadows_outer`** (O10). `case Wrap(value):` against
  an outer `let value` now fires a dedicated diagnostic instead of
  the misleading `tyc::immutable_assign`. Suggests renaming the
  capture — the right advice for the Rust/OCaml/Scala intuition every
  newcomer brings to `match`.
- **`tyc::extend_builtin`** (O23). `extend list[int]:` (parametric
  target) now fires a dedicated diagnostic naming the parametric
  shape, rather than the confusing downstream
  `tyc::impl_unknown_class` cascade.

### Added — install + release

- **Linux pre-built binaries.** `tyc-<version>-x86_64-unknown-linux-gnu.tar.gz`
  and `tyc-<version>-aarch64-unknown-linux-gnu.tar.gz` ship on every
  release tag. The same `install.sh` now detects `Linux` from
  `uname -s` and resolves the matching tarball; the macOS path is
  unchanged (Gatekeeper quarantine xattr clearing is skipped on
  Linux). Built on `ubuntu-22.04` for broad glibc compatibility.
- **Windows pre-built binaries.** `tyc-<version>-x86_64-pc-windows-msvc.zip`
  ships on every release tag, alongside a new `install.ps1`
  PowerShell installer. The script downloads the zip, verifies its
  SHA-256, extracts to `%LOCALAPPDATA%\Programs\Typhon` by default,
  and adds the directory to the user-level `PATH` via
  `[Environment]::SetEnvironmentVariable`. Supports `--Version` and
  `--InstallDir` flags + `TYPHON_VERSION` / `TYPHON_INSTALL_DIR`
  env vars.
- **Release workflow.** `.github/workflows/release.yml` now runs a
  five-job matrix (macOS Apple Silicon + Intel, Linux x86_64 +
  aarch64, Windows x86_64) and uploads tarballs + the Windows zip +
  a combined `SHA256SUMS` file to the GitHub Release. Linux
  aarch64 cross-compiles from Ubuntu via the `aarch64-linux-gnu-gcc`
  toolchain.

### Findings sweep — every open finding closed (O2–O29)

This release coordinates the two final findings-closure branches
(`claude/findings-documentation-review-HhuVH` and
`claude/finish-open-findings-dmLv6`). Across nine stress campaigns
(May 17–21 2026, ~600 hand-written `.ty` programs, ~120 distinct
findings) the **Open** column on `docs/findings.md` is now empty
for the first time since campaign tracking began.

- **`tyc fmt`** (O12, B9) — five new PEP 8 rules wired into the
  in-process pass: space after `:`, spaces around `->`, space after
  `,`, single-space around binary `+` / `-` and top-level `=`, two
  blank lines before top-level `def` / `class` / `async def`. The
  O12 repro `def    f(  x:int,y:int)->int:` reformats end-to-end.
- **TypedDict-style dict literals** (O15). `let alice: User = {"id":
  1, "name": "Alice"}` against a registered class shape now matches
  keys against fields and flows each value under the declared field
  type before falling through to the ordinary `dict[K, V]` path.
- **Sized-style Protocols on built-ins** (O16). `list`, `dict`,
  `tuple`, `set`, `str`, `bytes`, `range`, `frozenset`, `bytearray`
  now satisfy a user-declared Protocol whose declared methods are
  all common dunders (`__len__`, `__iter__`, `__getitem__`,
  `__contains__`, `__eq__`, `__bool__`, …).
- **Inline `?`** (O17). `Ok(add(parse(s)?, parse(t)?))` compiles. A
  new `expand_inline_question_ops` pre-pass lifts every mid-line `)?`
  into a `__typhon_qi_N__` temp + propagation guard before the
  existing end-of-line pass runs.
- **`while` narrowing** (O2). `Stmt::While` now applies test-implied
  narrowings to the body via the same path the `if` checker uses;
  the linked-list iterator idiom
  `while cur is not None: total += cur.value; cur = cur.next`
  type-checks.
- **`tuple[T, ...]`** (O3) — resolves to an internal
  `tuple_variadic[T]` head that the unifier accepts against any
  fixed-length tuple literal whose elements are all assignable to
  `T`, including `()`.
- **Cyclic type aliases** (O4) — surface `tyc::cyclic_type_alias`
  once, then rewrite the alias body to `Any` so subsequent uses fall
  through silently instead of cascading into `type_mismatch` errors.
- **`class! Foo(Exception)`** (O5) — synthesises
  `def __init__(self, *args, **kwargs)` calling `super().__init__`
  when the body has no annotated fields, so `raise AppError("boom")`
  reaches the parent constructor.
- **Generator `return`** (O6) — `return` and `return value` inside a
  generator function body type-check against the declared
  `Iterator[T]` / `Generator[Y, S, R]` return type.
- **`tyc migrate` nullable forward-refs** (O21) — `Optional["Item"]`
  now becomes `"Item?"`, not the previously unparseable `"Item"?`.
- **`tyc migrate` Union → `T?`** (O22) — rewrites `Union[T, None]`
  (and `Union[None, T]`, and the `typing.Union[...]` qualified form)
  to `T?` and drops the import; PEP 604 pipe-union fallback for
  multi-arm unions so imports are never left dangling.
- **`tyc explain --list`** (O25) — now prints every diagnostic code
  the binary knows about; the "not yet implemented" message for
  unknown codes is gone.
- **VM `Result` repr** (O24) — `Value::ResultOk` / `Value::ResultErr`
  match CPython's dataclass default (`Ok(value=20)` /
  `Err(error='oops')`); single-quote preference matches Python's
  `repr`. `tyc run` and `tyc run --compile` now produce
  byte-identical stdout for Result-bearing programs.
- **REPL prompts when piped** (O26) — `tyc repl` checks
  `stdin.is_terminal()` and skips the `>>> ` / `... ` prompts when
  stdin is piped.
- **`tyc build --no-sync`** (O29) — new flag (and `TYC_NO_SYNC=1`
  env var) skips the `uv sync` step while still merging
  `pyproject.toml`. Stress harnesses and REPL-like iteration on
  tmp projects no longer pay the per-invocation reprovision cost.
- **`MatchSequence` bracket recovery** (O27) — `case [a, b]:`
  re-emits as `[a, b]` rather than the default `(a, b)` by peeking
  at the original `TextRange` to recover the bracket choice.
- **Pipe corner cases** (O28) — `5 |> (lambda x: x * 2)()` and
  `(1 |> add(2)) |> add(3)` both compile. New
  `expand_pipes_in_subexpressions` pre-pass recursively expands
  pipes inside every balanced `(...)` group before the line-level
  pass runs.

### Tests

- 4 new preprocess unit tests for `newtype` lowering (`Name =
  NewType(...)` round-trip, generic bases, fmt round-trip,
  indented-form rejection).
- 7 new unit tests for `tyc::div_by_zero_literal` covering `/`,
  `//`, `%`, float zero, negated zero, and `unsafe:` suppression.
- New regression tests for `tyc::blocking_in_async`,
  `tyc::resource_not_managed`, `tyc::unsafe_value_leak`,
  `tyc::pattern_shadows_outer`, and `tyc::extend_builtin`.
- `tyc fmt` regression suite covers each of the five new PEP 8
  rules end-to-end.
- All B9-bucket pre-existing-bug repros under
  `stress/round-2026-05-21/` build clean.

## 0.2.5

Second editor-UX pass on the 0.2.4 LSP work. Closes the three
remaining "doesn't match what VS Code does for Python" gaps in
the original report:

### Added

- **Module-path tokens in `from X.Y import Z`.** Dotted module
  paths in both `from` and bare `import` statements now emit a
  `namespace` token per segment, with `defaultLibrary` applied for
  stdlib roots. Previously the resolver only emitted a token for
  `Z` (the binding), leaving `X.Y` uncoloured — visually the most
  prominent part of every import line. Each segment is its own
  token so themes (and future "go to import" code actions) can
  target sub-segments.
- **Shape-aware kwarg colouring.** Call sites like
  `Agent(client=…, model=…)` now classify each kwarg name against
  the callee's real signature:
  - `property` (orange) when the kwarg names a declared parameter.
  - `parameter` (yellow) when the callee declares `**kwargs` and
    the kwarg isn't on the explicit list.
  - No token (white) when the kwarg is unrecognised and the callee
    has no catch-all — a visible cue that something's off without
    us claiming a hard diagnostic.

  The LSP pre-resolves callee signatures by batch-querying the
  introspection cache for every top-level imported class /
  function in the open buffer. Signature parsing is tolerant of
  nested-tuple defaults (`a=(1, 2)`), quoted commas
  (`sep=', '`), positional-only `/`, kw-only `*`, and the
  conventional `self` / `cls` first parameter.
- **Class docstring fallback to `__init__`.** When a class body
  carries no docstring (common pattern when the author wrote the
  documentation on `__init__` instead), hover now falls back to
  `__init__.__doc__` so the popover still shows parameter
  documentation. Without the fallback the hover for classes like
  `agent_framework.Agent` degraded to "📦 from …" with no Markdown
  body.
- **RST inline cleanup in hover docstrings.** Two of the most
  common Sphinx markup shapes are normalised to Markdown before
  rendering: ``\`\`code\`\``` (RST double-backtick) becomes
  ``\`code\``` (Markdown), and Sphinx role markup like
  `:class:\`Foo\``, `:func:\`bar\``, `:meth:\`baz\`` has the role
  stripped, leaving just the backticked symbol. Pylance does the
  full Sphinx → HTML render; this is the 80/20 that catches the
  shapes appearing in most third-party docstrings.
- **Signature truncation cap raised** from 400 → 1024 characters
  so Pydantic / SQLAlchemy / Django model constructors with 20+
  typed parameters render their full signature instead of being
  dropped entirely.

### Tests

- 10 new tests in `tyc-lsp::semantic`:
  - Module-path emission: `from foo.bar import Baz`,
    `from os.path import join` (stdlib modifier), dotted
    `import foo.bar.baz`.
  - Kwarg classification: real-param → `property`,
    `**kwargs` catch-all → `parameter`, unknown → no token.
  - Signature parser: basic param names, `**kwargs` detection,
    nested-default commas, `self` / `cls` skip.
- 2 new tests in `tyc-lsp` for `render_docstring`: RST
  double-backtick code, Sphinx role directive stripping.

## 0.2.4

Editor developer-UX pass: semantic-token colouring for the LSP and
structured docstring rendering in hover. The two together close the
gap users hit on their first day with Typhon — "which of these
imports is from my project vs the library?" and "what arguments
does this take and what do they mean?".

### Added

- **LSP semantic tokens.** `textDocument/semanticTokens/full` is now
  served. Walks the resolved module and parsed AST to emit a token
  stream tagged with LSP-standard types (`class`, `function`,
  `method`, `property`, `parameter`, `variable`, `namespace`) and
  modifiers (`declaration`, `defaultLibrary`). VS Code themes apply
  colours automatically — stdlib imports get the `defaultLibrary`
  shade (Python convention: muted blue), third-party / project
  imports get the usual class/function colours, and method calls
  (`agent.run()`) are coloured distinctly from property reads
  (`agent.name`). The legend is published in the server capabilities
  so the indices stay stable across releases.
- **Structured docstring sections in hover.** `render_docstring` now
  detects Google / NumPy / Sphinx-style sections (`Args:`,
  `Parameters\n----------`, `:param name:`) and re-renders them as
  Markdown headers + bullets. Parameter lines (`name: desc`,
  `name (type): desc`, `name : type\n    desc`) become
  `- **name** — desc` bullets, so the hover popover shows the
  parameter list with descriptions instead of a wall of indented
  text. Free prose, examples, and unrecognised sections are
  preserved verbatim.

### Tests

- 7 new tests in `tyc-lsp::semantic` covering stdlib /
  third-party / project token classification, declaration-modifier
  emission on class + function decl sites, method-vs-property
  detection in `Expr::Attribute`, and LSP delta-encoding
  correctness.
- 5 new tests in `tyc-lsp` for `render_docstring`: Google `Args:`,
  NumPy `Parameters\n----------`, Sphinx `:param X:`, recognised
  `Examples:` section, and the pass-through for unstructured
  prose. The existing PEP 257 indent-strip test is updated to
  assert on the new structured output.

## 0.2.3

UX polish on the arity diagnostic landed in 0.2.2 plus full hover
developer-UX for third-party imports in the LSP. Lands as one
release: the diagnostic naming and the hover preview are the same
"tell me what's wrong / tell me what this thing is" story.

### Added

- **`tyc::missing_argument` diagnostic.** When the checker can
  pinpoint *which* parameter wasn't supplied (constructor or
  free function), the new code fires instead of the count-based
  `tyc::arg_count` — so `Agent(name=..., tools=...)` now reads
  `missing required argument to 'Agent': 'client'` and a one-line
  `help: supply 'client' when calling 'Agent'`, instead of the
  misleading "expected 1, got 4". Multiple missing names render as
  ``` `a`, `b` ``` with the plural form. `tyc::arg_count` still
  fires for shape mismatches that can't be reduced to a missing-name
  list — `missing_required_fields` and `missing_required_params`
  detect positional+kwarg double-binding, too-many-positionals, and
  `*iter` / `**dict` unpacks and return empty so the count-based
  diagnostic stays the source of truth for those cases.
- **LSP hover docs for third-party imports.** Hovering an imported
  class or function in VS Code (or any LSP-aware editor) now shows
  the source module, the recovered signature in a fenced `python`
  code block, and the runtime docstring rendered as proper Markdown
  — pulled from the same venv-introspection cache that already
  powers completion. Project / stdlib symbols fall through to the
  existing kind-only hover.
- **Responsive prewarm on document open / change.**
  `check_and_publish` spawns a detached task that introspects every
  third-party import in the open buffer the moment the file is
  parsed, so the cache is hot by the time the user hovers. The
  first hover used to wait on the subprocess (30–100 ms typical);
  subsequent hovers hit the cache. The prewarm never blocks
  diagnostics publishing, and is debounced by document version so
  rapid typing doesn't queue redundant blocking-thread work.
- **Markdown rendering for hover.** Hover now publishes
  `MarkupContent { kind: Markdown, … }` instead of the older
  `MarkedString::String` shape so signatures appear in fenced
  code blocks and docstrings render as paragraphs.
- **Multi-line docstrings.** The Python introspection script now
  returns the full docstring (up to 4 KB) instead of the first
  line; the LSP strips PEP 257 indentation and trims surrounding
  blanks before rendering. Caps the visible body at 40 lines with
  an explicit truncation marker so module-level docstrings (numpy,
  pandas, sklearn) don't flood the popover.
- **Off-runtime introspection in hover.** The hover handler runs
  the cold-path `cache.members()` call through
  `tokio::task::spawn_blocking` so a worst-case 5-second timeout
  can never stall the async runtime. The prewarm makes cold hits
  rare; this is the safety net for the case where the prewarm
  hasn't completed yet.
- **Poisoned-mutex recovery on hover + prewarm.** Both paths now
  recover poisoned `IntrospectionCache` mutexes via
  `into_inner()`, matching the completion path. A prior panic no
  longer permanently disables hover / prewarm for the rest of the
  session.

### Tests

- The three `tyc-db` cross-module tests and the four `tyc-types`
  arity tests that asserted on "wrong number of arguments" now
  match the new wording (and assert on the specific missing name).
- 4 new regression tests in `tyc-types` covering the
  `missing_argument` guards: positional+kwarg double-binding (ctor
  + free fn), too-many-positionals (ctor + free fn with kw-only
  required).
- 5 new tests in `tyc-lsp` covering `render_docstring` (PEP 257
  strip, blank-line trim, 40-line cap, empty input) and `sig_tail`
  (prefix strip, unknown-shape pass-through).
- One `tyc-types` arity test on `def add(a, b)` accepts either
  wording to stay forward-compatible with future diagnostic
  refinements.

## 0.2.2

Third-party signature recovery via venv introspection. The flagship
gap this release closes: a project that imports a class from an
unstubbed PyPI package (`from agent_framework import Agent`) and
calls it missing a required argument (`Agent(name="x", tools=[])`
without the required `client` kwarg) passed `tyc check` and
`tyc build` clean in 0.2.1, then crashed at runtime with
`TypeError: Agent.__init__() missing 1 required positional
argument: 'client'`. The checker had no signature for `Agent`
because no `.dty` stub was authored, so the callable degraded to
`Type::Unknown` and the arity check at
`tyc/crates/tyc-types/src/lib.rs:6061` (which only fires for
project-local classes) was skipped.

0.2.2 closes the loop by shelling to the project's
`.venv/bin/python` (or a fallback `python3` on PATH), asking
`inspect.signature` for the real parameter list of every public
class and free function in each declared dependency, and folding
the result into the same `ModuleShapes` registry that
`tyc-db::build_external_shapes` already consumes. No changes to the
checker itself — once the shape is in the registry, the existing
cross-module constructor / function arity path fires identically
to in-project calls.

### Added

- **`tyc/src/venv_signatures.rs`: venv-driven signature
  introspection for the type checker.** Walks every `.ty` file's
  `import` / `from ... import ...` / `lazy import` statements to
  collect dotted module names, then runs an embedded Python helper
  in the project venv that emits structured per-parameter info
  (name, kind, has-default) for every public class and free
  function. The Rust side converts that into an `InterfaceShape`
  (for classes — each `__init__` param becomes a field, with
  defaulted params populating `field_defaults`) or an `ArityInfo`
  (for free functions — kw-only / positional / `*args` / `**kwargs`
  preserved), and merges the result into the project shape
  registry. `tyc check` and `tyc build` consume the enriched
  registry; no changes were needed in `tyc-types` or `tyc-db`.

### Safety rails

- Only modules whose top-level package is listed in
  `[dependencies]` / `[dev-dependencies]` (or maps to a declared
  distribution via `.dist-info/top_level.txt`) are introspected.
  Stdlib (`os`, `json`, `collections`) and project modules stay on
  their existing resolution paths — no Python subprocesses for
  ordinary stdlib usage.
- Classes whose `__init__` declares `*args` or `**kwargs` are
  deliberately skipped. False positives on permissive Python APIs
  (every extra kwarg firing `tyc::unknown_kwarg`) would be worse
  than the existing miss.
- All failures (no venv, no Python on PATH, import-time exception,
  5-second introspection timeout) silently no-op. Worst case is the
  prior 0.2.1 behaviour — the runtime catches what the checker
  couldn't.
- Subprocess `current_dir` is pinned to the project root so the
  same `tyc check` from any subdirectory produces the same shape
  registry. Same reproducibility contract that already applies to
  `tyc::unknown_module`.
- The introspection result is cached per `VenvSignatures` instance
  keyed by dotted module name; one subprocess per module per
  `tyc check` invocation.

### Tests

- 10 new unit tests in `tyc::venv_signatures` covering the
  shape-conversion logic (required kw-only params, `**kwargs`
  bail-out, `*args` bail-out, positional+kw-only mix, `*args` /
  `**kwargs` on free functions, dotted-name validation, allow-list
  gating, and import-statement extraction across every Typhon /
  Python form).
- One new integration test in `tyc::commands::check::tests`
  (`check_introspects_third_party_class_constructor_arity`) that
  builds a fake third-party package, runs the introspection
  helper, and asserts the recovered shape models the original bug.
  Skips silently when no Python 3 is on PATH so CI runners without
  Python don't fail the suite.

### Caveats

- An author who genuinely needs the missing-arity check on a
  class with `**kwargs` should write a `.dty` stub — the stub
  declares the real surface and the arity check fires normally.
  See `docs/guides/08-…-stubs` (TBD).
- Python imports can have side effects. Modules that touch the
  network or sleep at import time would now do so during
  `tyc check`. The 5-second timeout caps the cost; users on
  pathological packages can declare the dep out of
  `[dependencies]` to skip introspection.

## 0.2.1

Correctness fixes surfaced by the
`stress/round-2026-05-20-exploration` corpus (~80 fresh `.ty`
programs across syntax edges, I/O, ML/NumPy, AI/LLM clients, agents,
HTTP servers, and SDK clients).  Documented per finding under
`stress/round-2026-05-20-exploration/FINDINGS.md`.

The flagship fixes in this point release are two **silent
wrong-output / wrong-rejection** bugs that the prior round's stress
corpus shook out:

- A pathological hole in the emitter precedence table that let
  `(a + b).upper()` round-trip as `a + b.upper()` — same semantics
  problem as the walrus bug fixed in 0.2.0, but with attribute /
  call / subscript / boolean-op as the outer context instead of an
  arithmetic BinOp.  Surfaced live in `pathlib.Path / "x"` chains and
  a NumPy least-squares reduction (`(dx * dy).sum() / (dx * dx).sum()`).
- The type checker refused to accept `None` or `T?` values against an
  `impl X: def f(self, p: T?)` parameter — the method's per-param
  types were never recorded and fell back to a `Vec![Type::Unknown; arity]`
  shape, which collided with the call-site
  nullable-into-non-nullable guard.

### Fixed

- **`tyc-emit`: parentheses preserved around non-atomic expressions
  used as the receiver of postfix ops.**  `Attribute`, `Call`,
  `Subscript`, and `BoolOp` emit arms now route the inner expression
  through a `needs_paren_for_postfix` guard.  Adds wrapping around
  `BinOp` / `BoolOp` / `UnaryOp` / `Lambda` / `IfExp` / `Compare` /
  `Named` (walrus) / `Await` / `Yield` / `YieldFrom` / `Starred` /
  `Generator` whenever they appear in those four contexts.  Also
  parenthesises a lower-precedence `BoolOp::Or` child inside a
  `BoolOp::And` parent.  (FINDINGS E1 — silent precedence bug.)
- **`tyc-types`: `MethodSig` now records per-parameter types.**
  `collect_class_shape` populates `MethodSig::param_types` from the
  declared annotations (stripping the implicit `self` / `cls` slot
  to mirror `arity_info`).  The call-site resolution path for
  `instance.method(...)` reads these into the `Type::Function::params`
  it returns, so `instance.method(value)` is now type-checked against
  the real declared parameter types instead of `Vec![Type::Unknown; arity]`.
  Fixes `impl X: def f(self, p: T?)` rejecting `None` and `T?`
  arguments.  (FINDINGS E2 — impl `T?` params.)
- **`tyc-types`: `self` inside an `impl` block carries the user-facing
  class name, not the desugarer's `__typhon_impl_X` pseudo-class.**
  The pseudo-class is an intermediate shape that the merge pass folds
  into the real class; previously the checker walked the methods
  first and `return self` against `-> X` failed with
  `expected X, found __typhon_impl_X`.  Stripping the prefix at
  `self`-receiver binding time gives the user the diagnostic surface
  they expect.  (FINDINGS E3 — broke `__enter__` / context-manager
  patterns.)
- **`tyc-types`: call-site `func_type` is unwrapped through type
  aliases.**  Calling through a transparent
  `type Handler = Callable[[Req], Resp]` alias now resolves to the
  underlying `Type::Function`, so the call's return type is `Resp`
  rather than `Handler`.  Middleware / decorator / handler-pipeline
  patterns work without inlining the `Callable[...]`.  (FINDINGS E4.)
- **`tyc-types`: user-defined dunders take precedence over the
  numeric-coercion table in `BinOp` inference.**  `Vec2(...) * 5.0`
  for `impl Vec2: def __mul__(self, scalar: float) -> Vec2` now
  resolves to `Vec2`, not `Float`.  Also reaches for the reflected
  dunder (`__radd__` / `__rmul__` / …) when the LHS is a primitive
  and the RHS is a user class.  (FINDINGS E5.)
- **`tyc-types`: exhaustiveness recognises positional class
  patterns.**  `case Leaf(value):` / `case Branch(left, right):`
  (positional captures of every declared field) now count as total
  matches for the named variant, so `missing_return` no longer fires
  on legitimately-total `match` statements over recursive sealed
  unions.  (FINDINGS E6 / R3.12 follow-up.)
- **`tyc-analyse`: comptime f-strings.**  `comptime let TITLE: str = f"{APP} v{MAJOR}.{MINOR}"`
  now evaluates at build time as long as every interpolation is
  itself a comptime constant.  Format specs and conversion flags
  (`!r` / `!s` / `!a` / `:>5`) remain unsupported and surface as
  explicit comptime errors instead of being silently dropped.
  (FINDINGS E7.)
- **`tyc-types`: calling a `Type::Class(...)` whose shape we don't
  have degrades to `Unknown` instead of treating it as a
  constructor.**  Catches the `self.linear(x)` shape where `linear`
  is an instance field typed as a foreign class (e.g. `torch.nn.Linear`) —
  the call is most likely invoking `__call__`, not constructing a
  fresh instance.  Pre-fix the imported class's "constructor" result
  would leak into `mut`-bound rebinds; post-fix the result is
  `Unknown` and the surrounding annotation drives assignability.
  (Knock-on fix surfaced by E3.)

### Tests

- 7 new regression tests in `tyc-types` covering E2, E3, E4, E5,
  E6 (positional / shorter-positional class patterns), and the
  dunder-rejects-arg-type-mismatch case added during PR-#87 review.
- 3 new regression tests in `tyc-analyse` covering E7 (the happy
  path, the format-spec rejection, and the
  list/tuple/dict-interpolation rejection added in PR-#87 review).
- 6 new emit round-trip tests in `tyc-emit` covering the
  paren-stripping shapes (`(BinOp).attr`, `(BinOp)[idx]`,
  `(ternary).attr`, `(lambda)(arg)`, `(Or).And`,
  `(path / "x").method(...)`).

### Documented in `stress/round-2026-05-20-exploration/`

A new stress round runs the full eight-domain corpus against this
release.  The remaining open issues (E8 class-const slot
descriptors, E9 `?` in subexpressions, E10 `for`-target rebinding,
E11 per-build venv DX, and the typed-SDK `dict[str, object]`
variance issue) are catalogued in
`stress/round-2026-05-20-exploration/FINDINGS.md` for the next
round.

## 0.2.0

Constructor / method arity safety. The flagship bug this release
catches: a class declared with `class ApiClient: api_key: str` that
the user instantiates as `ApiClient(base_url="…")` — passing `tyc
check` and `tyc build` in 0.1.6, crashing at runtime with `TypeError:
missing 1 required positional argument`. v0.2.0 surfaces the same
bug at check time, before the build ever runs.

### Review-driven fixes (post initial v0.2.0 RC)

- Bare-import dotted access now uses qualified `module.class` names
  internally, so two imports exporting the same class don't collide
  in the lookup table. Diagnostics also surface the qualified name
  (`clients.ApiClient`) for disambiguation.
- Same fix applied to imported free functions.
- `model X:` declarations correctly require every non-defaulted
  field at construction even when defaults appear earlier in the
  body — `ArityInfo` now carries a per-param `required_positional`
  flag rather than relying on the "all required come first" Python
  convention.
- `impl X:` / `extend X:` blocks contributing fields with defaults
  now merge `field_defaults` correctly; previously they were treated
  as required at construction.
- `[project] src = "app/src"` (nested src) now derives dotted names
  correctly — the basename of the configured src dir is what
  `path_to_dotted` actually needs.
- The post-construction audit no longer fires on `return c.field` or
  `f(c.field)` (receiver-of-attribute-access isn't an instance
  escape) and no longer emits duplicate diagnostics for repeated
  names like `return c if cond else c`.
- `setattr(obj=c, name=…, value=…)` (kwarg form) now drops audit
  tracking like the positional form does.
- `infer_expr_readonly` handles `Expr::Call` so chained calls like
  `clients.ApiClient(…).url(…)` resolve the receiver type for
  method arity checks.
- The project shape registry is now `Arc<HashMap<…>>` end-to-end so
  per-file `ExternalShapes` snapshots are O(1) refcount bumps
  instead of O(modules) deep clones.

### Added

- **`tyc::arg_count` now fires on class constructors.** The
  auto-generated `__init__` of `class` and `model` declarations is
  arity-checked at every call site. Fields with no `= default` are
  required; fields with a default are optional. `T?` without an
  explicit `= None` is still required (Typhon doesn't auto-inject the
  default), matching the emitted dataclass's runtime semantics.
- **`tyc::arg_count` now fires on `impl` methods.** Method signatures
  carry full `ArityInfo` (param names, defaults, `*args`/`**kwargs`)
  instead of a single arity count. `user.greet()` is flagged when
  `greet` declares a required `prefix: str` parameter.
- **Cross-module arity checks.** `from foo import ApiClient`
  followed by `ApiClient(…)` arity-checks against `foo`'s exported
  shape. `import foo as f` followed by `f.ApiClient(…)` does too via
  the new `Type::Module(name)` modelling. Both `.ty` source and
  `.dty` stubs flow through a project-wide shape registry built once
  per invocation. Works in `tyc check`, `tyc build`, and the LSP.
- **Salsa-cached shape extraction.** A new
  `tyc_db::module_shapes_query(file)` salsa-tracked query caches
  per-file shape extraction. The LSP backend keeps a per-project
  `HashMap<dotted_name, SourceFile>` so handles survive across
  keystrokes; a keystroke in one file only re-runs extraction for
  that file.
- **`tyc::missing_field_init` post-construction audit.** Catches the
  `X.__new__(X)` / `object.__new__(X)` bypass-construction pattern:
  if the instance escapes the function (return / call argument)
  without every required field assigned, the audit fires. Dropped
  conservatively on `setattr`, on `obj.method(…)` calls, and inside
  `unsafe:` regions.
- Public API in `tyc-types`: `InterfaceShape`, `MethodSig`,
  `ArityInfo`, `ModuleShapes`, `ExternalShapes`, plus
  `extract_module_shapes` and `check_module_with_imports`. Downstream
  tools building on the type-check pipeline now have a stable
  surface for cross-module checks.

### Changed

- `Type::Module(String)` joins the type enum, exposed for the bare-
  import attribute-access path.
- `tyc-db` re-exports `ModuleShapes` so CLI and LSP callers don't need
  to depend on `tyc-types` directly.
- The check pipeline's `Type::Function` arm now consults
  attribute-callee arity info before falling through to the
  permissive shape, closing the long-standing method-arity gap.

### Limitations

- Dotted-attribute annotations (`let c: f.Cls = …`) don't yet resolve
  to the foreign class shape. The constructor call itself
  arity-checks, but the binding lands as `Type::Unknown`. Workaround:
  use `from foo import Cls` or drop the annotation.
- The post-construction audit only flags return statements and
  function-call arguments as escapes; container-literal storage
  (`return [c]`) and outer-scope assignment aren't tracked.
- The audit is intra-procedural. A method that genuinely initialises
  fields suppresses the diagnostic (correctly); a method that
  doesn't will also suppress it (false negative).
- The audit doesn't track subclass field requirements separately.

### Migration notes from 0.1.6

The new arity checks are strict by default and may surface
pre-existing latent bugs in your codebase — that's the point. Two
patterns commonly need attention:

1. `Foo()` calls where `Foo` has required fields. Either add the
   missing arguments or give the fields defaults (`field: str = ""`).
2. Method calls that previously passed under the permissive shape.
   If a method signature changes (e.g. you add a parameter), every
   call site is now flagged immediately.

There are no behavioural changes at runtime — the emitted Python is
identical to 0.1.6. Only `tyc check` / `tyc build` reject more
programs.

## 0.1.6

See the [v0.1.6 release notes](https://github.com/CodeHalwell/Typhon/releases/tag/v0.1.6).

Phase 5 — Interop and developer experience: `plain class` marker,
`Enum`/`Flag`/`ABC` auto-skip plus configurable
`[emit] skip-decoration-bases`, `class-default` validation,
`or`/`and` truthy-union typing, generator→`Iterable` conformance,
`tyc explain <code>` / `tyc cheatsheet`, upgraded `tyc init`,
`.py`-in-`src/` copy-through, `tyc build --check`,
`tyc::contains_secret_literal`, miette `url(...)` deep-links,
`tyc fmt` wrapping `ruff format`, `tyc debug --break <ty>:<line>`.

## Earlier

For history before 0.1.6 see `docs/roadmap.md` and the corresponding
GitHub release tags.
