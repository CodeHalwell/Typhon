# The Typhon VM

`tyc-vm` is an in-process tree-walking interpreter that runs `.ty` source
directly without ever emitting Python. It is the **default execution mode**
for `tyc run`. The compile-and-exec path is still available behind
`tyc run --compile`.

## Why a VM?

- Faster iteration on pure-Typhon code: no `build/` directory, no
  `typhon_runtime.py` to write, no CPython process spawn.
- Easier debugging: errors point at `.ty` source directly, not at a
  generated `.py` line that needs `tyc trace` to remap.
- A real REPL story: the VM is the loop `tyc repl` will eventually drive.

The tradeoff is honest. The VM does not bring CPython with it, so anything
that reaches into the Python ecosystem (`numpy`, `requests`, `pydantic`,
`pandas`, …) is unavailable. When the VM hits such an import you get a
clear `ImportError` telling you to re-run with `--compile`.

## Usage

```bash
tyc run src/main.ty           # VM (default)
tyc run                       # VM, resolves src/main.ty from typhon.toml
tyc run --compile             # legacy: build → exec CPython
tyc run --compile --temp      # legacy with ephemeral build dir
```

`--no-vm` is accepted as an alias for `--compile`.

## What the VM supports today

### Language features

- Literals: `int`, `float`, `str`, `bytes`, `bool`, `None`, lists, tuples,
  dicts, sets, ranges, f-strings (with `{x:.2f}`-style format specs for
  width / precision / commas).
- Bindings: `let`, `mut`, plain assignment, annotated assignment,
  augmented assignment (`+=`, `*=`, …), walrus (`:=`), tuple/list
  unpacking with starred targets.
- Control flow: `if` / `elif` / `else`, `while`, `for`, `break`, `continue`,
  `return`, `pass`, `match` (literal / capture / wildcard / sequence /
  class patterns including the native `Ok(x)` / `Err(e)` cases).
- Functions: positional, keyword, default, `*args`, `**kwargs`, closures,
  recursion (a 1000-frame limit by default, matching CPython's
  `sys.getrecursionlimit()`; `sys.setrecursionlimit(n)` moves it, rejecting
  `n < 1` with CPython's own `ValueError`, and exceeding it raises
  `RecursionError`). A raised limit is also bounded by the native stack the
  VM runs on: about 30,000 nested calls under `tyc run` (a 256 MiB stack),
  past which the VM raises `RecursionError` where CPython 3.13 — whose
  Python-to-Python calls use no C stack — keeps going.
- Classes: annotated fields (constructor synthesised at instantiation),
  explicit `__init__`, methods declared inside `class` body, methods
  declared in a sibling `impl Foo:` block (merged on the fly), single
  inheritance, attribute set/get, `isinstance`.
- Decorators: `@pure`, `@dataclass`, `@gatherable`, `@override`, `@final`,
  `@staticmethod`, `@classmethod` — recognised and no-op'd. `@memo`,
  `@cache`, `@lru_cache` — wrap the function in a value-keyed memo cache.
  Other decorators run as regular function calls.
- Error handling: `try` / `except T as e` / `else` / `finally`, `raise`,
  the `Result[T, E]` ADT with native `Ok(...)`, `Err(...)`, and the `?`
  propagation operator. PEP 3134 chaining is tracked: `raise X from Y`
  sets `__cause__` (and `__suppress_context__`), an exception leaving an
  `except` handler — or raised by a `finally` over one still propagating —
  records the interrupted exception as its `__context__`, and an unchained
  exception answers `None` / `False`. `hasattr` on a builtin value reads a
  per-type dunder table taken from CPython (`hasattr(5, "__len__")` is
  `False`), which is also how a `@runtime_checkable` Protocol matches
  structurally under `isinstance`.
- Imports: `import`, `from ... import`, `as` aliasing, dotted module
  access. The full list of modules the VM can resolve natively is below.
- Comprehensions: list, set, dict and generator expressions (a generator
  expression is lazy).
- Generators: `yield` / `yield from` run lazily, so an unbounded
  `while True: yield` streams, and `send()` / `throw()` / `close()` and a
  generator's `return` value (`StopIteration.value`) behave as in CPython.
  A `yield` in a position the tree-walk cannot suspend falls back to eager
  collection (see "What the VM does not support yet").

### Built-in functions

`print`, `len`, `range`, `str`, `int`, `float`, `bool`, `list`, `tuple`,
`dict`, `set`, `frozenset`, `repr`, `type`, `isinstance`, `abs`, `min`,
`max`, `sum`, `sorted` (incl. `key=` / `reverse=`; since v1.0.0-beta.9
`sorted` and `list.sort` are a port of CPython's own sort, so a NaN, an
inconsistent `__lt__` or one with side effects sees the same comparisons
and gives the same result as CPython — 3.15's run-length rule on a 3.15
target), `reversed`,
`enumerate`, `zip`, `map`, `filter`, `all`, `any`, `next`, `iter`, `hex`,
`bin`, `oct`, `chr`, `ord`, `round`, `input`, `hash`, `id`, `callable`,
`issubclass` (v1.0.0-beta.1, incl. a tuple of classes),
`eval` (v1.0.0-beta.1 — a single *expression*, resolved against the module
globals since the VM has no frame introspection; when `globals` / `locals`
are passed, the expression sees only those, as in CPython — they used to be
ignored; `exec` is deliberately absent),
`open` (read / write / append / binary modes since v0.9.0, plus
`__enter__` / `__exit__` for `with` blocks). Since v0.10.0 also `divmod`
(raises `ZeroDivisionError` with CPython messages), `pow` (2- and 3-arg
modular), `format`, `ascii`, and `int(str, base)` including `base=0`
(autodetect `0x` / `0o` / `0b`). `min` / `max` accept `key=` / `default=`
keyword arguments. `property`, `classmethod`, `staticmethod` and
`super()` follow CPython's descriptor and MRO rules (see "Classes: method
resolution and class namespaces" below).

Since v0.10.0 `type(x)` returns a **real type object**, not a plain
string. `type(x).__name__` resolves to the type name, `str(type(x))`
renders `<class 'int'>`, and equality holds across the expected cases:
`type(a) == type(b)`, `type(inst) == SomeClass`, `type(5) == int`,
`type(5) == type(6)`. User instances map to their declaring class;
builtins map to cached singleton type objects.

Plus the result constructors `Ok` and `Err` (with the `.map` /
`.map_err` / `.and_then` / `.or_else` combinators bound natively
since v0.9.0), the singletons `True`, `False`, `None`, and the
placeholder bases `object`, `Protocol`, `BaseModel`, `Generic`,
`TypedDict`. `frozenset(...)` is hashable as a dict key since v0.9.0
via a `HashKey::FrozenSet` variant with insertion-order-independent
hashing; a **class object** is hashable by identity since v1.0.0-beta.1,
so a type-keyed registry (`{SomeClass: handler}`,
`functools.singledispatch`) works.

A **function object has its own `__dict__`** since v1.0.0-beta.1:
`wrapper.register = …` and other decorator-published API work as they do
in CPython.

A `class X(NamedTuple)` is a real tuple (indexable, iterable, comparable
with a plain tuple, `X(a=1, b=2)` repr, `_fields` / `_asdict` /
`_replace`) and a `class X(TypedDict)` constructs a plain `dict`, both
since v1.0.0-beta.1 — before that each built an opaque instance, so
`p[0]` and `u["k"]` raised.

### Native stdlib modules

| Module | What you get |
|---|---|
| `math` | `pi`, `e`, `inf`, `nan`, `sqrt`, `floor`, `ceil`, `log` (with base), `log2`, `log10`, `exp`, `sin`, `cos`, `tan`, `pow`, `fabs`. v0.10.0: `gcd`, `lcm`, `factorial`, `isqrt`, `comb`, `perm` (all reject non-integer args). 2026-09-30 review: the module is now complete against CPython 3.13 — `isclose` (`rel_tol` / `abs_tol`), `gamma` / `lgamma` (a port of CPython's own Lanczos code), `erf`, `erfc`, `sinh`, `cosh`, `tanh`, `asinh`, `acosh`, `atanh`, `cbrt`, `exp2`, `fma`, `frexp`, `ldexp`, `modf`, `nextafter` (with `steps=`), `ulp`, `sumprod` (CPython's extended-precision accumulator); the libm-backed names call the host C library, so they agree bit for bit with the host CPython |
| `os` / `os.path` (rebuilt v1.0.0-beta.1) | The process and filesystem surface: `getenv`, `environ`, `getcwd`, `chdir`, `listdir`, `scandir`, `walk`, `mkdir`, `makedirs`, `remove`, `rmdir`, `rename`, `replace`, `stat`, `access`, `getpid`, `cpu_count`, `system`, `strerror`, `urandom`, the `O_*` / `*_OK` / `SEEK_*` constants, `PathLike` / `fspath`, and a full `posixpath` (`join`, `split`, `splitext`, `basename`, `dirname`, `normpath`, `abspath`, `realpath`, `relpath`, `commonpath`, `commonprefix`, `expanduser`, `expandvars`, `isabs`, `exists`, `isfile`, `isdir`, `islink`, `getsize`, `getmtime`, `samefile`), which keeps a `bytes` path in bytes. Errors carry CPython's `errno` / `strerror` / `filename`. `import os.path` and `import posixpath` resolve to the same shim |
| `sys` | `argv`, `platform`, `version`, `version_info` (the project's `[python] target`, e.g. `(3, 15, 0, 'final', 0)` on a 3.15 target), `byteorder`, `maxsize`, `exit(code)`, `stdout`, `stderr`, `stdin`, `getrecursionlimit` / `setrecursionlimit`, `intern` (unreleased). v1.0.0-beta.1: `modules` (a live view of the import cache, always carrying `__main__`) and `exc_info()` (the exception being handled, with `None` for the traceback slot — the VM has no traceback object). Assigning `sys.stdout` redirects `print`, so `contextlib.redirect_stdout` works |
| `json` | `dumps`, `loads` (full JSON 7159 surface). v0.10.0: `dumps(indent=…)` pretty-prints |
| `time` | `time()`, `sleep()`, `monotonic()`. v0.10.0: `perf_counter()`, `process_time()` |
| `random` | `random()`, `seed(n)`, `getrandbits`, `randint`, `randrange`, `uniform`, `gauss`, `choice`, `shuffle`, `sample` — a **CPython-compatible MT19937**, following `random.py` / `_randommodule.c`, so `random.seed(n)` produces a **byte-identical sequence** under `tyc run` and under `tyc build` + CPython. An *unseeded* program seeds from OS-derived entropy, as CPython does at import, so it draws a different sequence on every run (v1.0.0-alpha.8 — before that the default was a fixed constant, making `tyc run` repeatable where CPython is not). `seed()` / `seed(None)` reseeds from entropy; string / bytes / float seeds are rejected (CPython hashes them through SHA-512) — use `tyc run --compile` for those. NOT cryptographic on either surface: use `secrets` |
| `enum` (v0.11.0) | `enum.Enum`, `enum.auto()` — backs the `enum Name:` keyword. Members materialise in declaration order, iteration is ordered, `ClassName.MEMBER` repr matches CPython (`<Shape.CIRCLE: 1>`) |
| `datetime` (v0.11.0) | `datetime.datetime(y, mo, d, ...)`, `.now()`, `.fromisoformat(...)`, `.isoformat()`, `+ timedelta`, comparisons, `timedelta(seconds=...)` arithmetic. Naïve / UTC only; tz-aware arithmetic needs `--compile` |
| `re` (v0.8.0, capture groups in v0.11.0) | `match`, `search`, `findall`, `sub`, `split`, `compile`. `match` is anchored at the start of the string. Some flag arguments (`re.MULTILINE`, etc.) are accepted but ignored — `tyc::python_semantic_drift` warns when the impact would change behaviour. v0.11.0: `re.Match.group(n)` / `.groups()` / `.groupdict()` return real capture groups (prior shim returned the whole match for every index). 2026-09-30 review: `IGNORECASE` / `MULTILINE` / `DOTALL` / `VERBOSE` (and the one-letter `I` / `M` / `S` / `X`) are honoured by every function instead of ignored; `ASCII` / `LOCALE` / `UNICODE` / `DEBUG` are accepted without effect; `NOFLAG`, `RegexFlag(n)` (an int here — `print(re.I)` shows `2`, not `re.IGNORECASE`), `Pattern` / `Match` as real classes (`isinstance` and `type(m) is re.Match` hold) and `error` / `PatternError` (an `Exception` subclass raised for a bad pattern, with `msg` / `pattern` attributes; the message text is the Rust engine's); `Pattern.fullmatch`, `pos` / `endpos`, `pattern` / `flags` / `groups` / `groupindex`; keyword `flags=` / `count=` / `maxsplit=` |
| `typing` (v0.8.0) | Type-only imports are stripped by the desugar pre-pass. Unreleased: the forms print and type as CPython's (`typing.List`, `typing.Optional[int]`, `<class 'typing.Generic'>`), a subscripted form answers `get_origin` / `get_args`, `isinstance(x, typing.List)` / `typing.Sequence` checks against the origin, a subscripted form used as a base (`class S(typing.Sequence[int])`) bases on its origin, and `TypeVar("T")` is a real `TypeVar` printing `~T` |
| `collections.abc` | The abstract container types (`Callable`, `Iterable`, `Iterator`, `Generator`, `Sequence`, `Mapping`, `MutableMapping`, `Set`, `Hashable`, `Awaitable`, `Coroutine`, `AsyncIterator`, the `*View`s, …). Unreleased: real classes after CPython's `_collections_abc`, with abstract and mixin methods (`Sequence.index`, `Mapping.get` / `keys` / `__eq__`, `Set`'s operators, `MutableMapping.update`, …); `isinstance` / `issubclass` answer for subclasses, the builtin types CPython registers (`list` is a `MutableSequence`), registered classes and the structural hooks (`Iterable` is anything with `__iter__`) |
| `abc` (v0.15.6) | `ABC`, `ABCMeta`, `abstractmethod`, `abstractclassmethod`, `abstractstaticmethod`, `abstractproperty`, `update_abstractmethods`. Unreleased: `ABC` and `ABCMeta` are classes, so `issubclass(H, ABC)` holds, `type(H)` is `ABCMeta`, and `H.register(Other)` records a virtual subclass |
| `asyncio` | The cooperative-sequential shim: `run`, `gather` (incl. `return_exceptions=True`), `TaskGroup` (`create_task`, `__aenter__` / `__aexit__`), `sleep` (real wall-clock), `timeout` (checked at scope exit), `Queue` (fails loudly instead of deadlocking), and the exception classes (`TimeoutError`, `CancelledError`, …). Coroutines are forced to completion at their `await` — see "What the VM does not support yet" below for the interleaving caveat |
| `collections` (v0.8.0, defaultdict in v0.11.0) | `OrderedDict`, `defaultdict` (v0.11.0: `factory` is actually invoked on missing-key access via the subscript `__missing__` hook, so `dd[k] += 1` works), `Counter`, `namedtuple`. 2026-09-30 review: `UserDict`, `UserList`, `UserString` |
| `functools` (v0.8.0) | `lru_cache`, `cache`, `cached_property`, `reduce`, `partial`, `wraps`. v1.0.0-beta.1: `partial` binds keyword arguments too (`partial(pow, exp=2)`), plus `cmp_to_key`, `total_ordering` and `singledispatch`. 2026-09-30 review: `update_wrapper`, `WRAPPER_ASSIGNMENTS` / `WRAPPER_UPDATES`, `partialmethod`, `singledispatchmethod` (the descriptor protocol they rest on — an object's `__get__` read through a class attribute — is modelled too) |
| `itertools` (v0.8.0) | `chain`, `count`, `cycle` (materialise a bounded prefix), `accumulate`, `combinations`, `permutations`, `product`, `islice`, `takewhile`, `dropwhile`, `groupby`. Unreleased: every iterator is a class, as in CPython (`type(itertools.count())` is `itertools.count`, `repr(count(3))` is `count(3)`), and arguments are checked when the iterator is built |
| `dataclasses` (v0.8.0) | `dataclass`, `field`, `fields`, `asdict`, `astuple`. v0.9.0: `field(default_factory=list)` actually invokes the factory per instance — `tags: list[str] = []` no longer shares one list across every instance |
| `pathlib` (v0.8.0, rebuilt v1.0.0-beta.1) | `PurePath` / `Path` over the `os` shim: construction and normalisation, `parts`, `parent`, `parents`, `name`, `stem`, `suffix`, `suffixes`, `with_name` / `with_stem` / `with_suffix`, `joinpath` / `/`, `relative_to`, `is_absolute`, `match`, `as_posix`, `as_uri`, comparison and hashing, `home` / `cwd` / `absolute` / `resolve` / `expanduser`, `exists` / `is_file` / `is_dir` / `stat`, `read_text` / `write_text` / `read_bytes` / `write_bytes` / `open`, `iterdir` / `glob` / `rglob` / `walk`, `mkdir` / `touch` / `unlink` / `rmdir` / `rename`. `repr` and error messages match CPython |
| `collections.deque` (v0.9.0) | Rides on `Value::List` via new `popleft` / `appendleft` / `extendleft` / `rotate` list methods. Graph / BFS / queue algorithms work end-to-end |
| `heapq` (v0.9.0) | `heappush`, `heappop`, `heapify`, `heappushpop`, `heapreplace`, `nsmallest`, `nlargest` — plus, since the 2026-09-30 review, `merge(*iterables, key=, reverse=)`. Since v1.0.0-beta.9 the heap primitives are a port of CPython's `_heapq` (they compare through `<`, so a user `__lt__` and `dataclass(order=True)` order the heap — before, instances compared as equal), and `nsmallest` / `nlargest` / `merge` are CPython's own `heapq.py` code, so even a NaN or an inconsistent `__lt__` gives CPython's result |
| `contextlib` (v0.9.0) | `@contextmanager` identity decorator and `contextmanager`-decorated factories. `with` block honours the wrapped `__enter__` / `__exit__` shape. v1.0.0-beta.1: `@asynccontextmanager` really drives its generator (it was an identity decorator, so `async with` raised), plus `suppress`, `nullcontext`, `closing`, `redirect_stdout`, `redirect_stderr`, `ExitStack`. 2026-09-30 review: `AbstractContextManager`, `AbstractAsyncContextManager`, `ContextDecorator`, `AsyncContextDecorator`, `chdir`, `aclosing`, `AsyncExitStack` |
| `pydantic` (v0.9.0, expanded v0.10.0 and v1.0.0-beta.1) | Since v1.0.0-beta.9 a plain `tyc run` hands any program that declares a `model` (or another `BaseModel`) or imports `pydantic` to CPython, because the VM cannot validate: its placeholder `BaseModel`, used only under `--no-fallback`, builds instances (`model_validate`, `model_validate_json`, `model_dump`, `model_dump_json`, nested models included) but stores a field of the wrong type as given rather than raising `ValidationError` |
| `io` (v1.0.0-beta.1) | `open` and the file objects behind it (`TextIOWrapper`, `BufferedReader` / `BufferedWriter`, `FileIO`), `StringIO`, `BytesIO`, `SEEK_*`, `UnsupportedOperation`. Modes, encodings, newline translation, `seek` / `tell` / `truncate` / `flush`, iteration by line, and the CPython error messages for a closed or wrong-mode file. Residual: `open()` without `encoding=` always uses UTF-8 and reports it as `utf-8`. That is CPython 3.15's default on every platform (PEP 686); CPython 3.13 and 3.14 use the host locale encoding instead, so on a non-UTF-8 locale (Windows' `cp1252`, for example) a 3.13-target program that omits `encoding=` reads and writes differently under `tyc run` |
| `shutil` (v1.0.0-beta.1) | `copy`, `copy2`, `copyfile`, `copytree`, `move`, `rmtree`, `which`, `disk_usage`, `SameFileError` |
| `tempfile` (v1.0.0-beta.1) | `mkdtemp`, `mkstemp`, `gettempdir`, `NamedTemporaryFile`, `TemporaryDirectory`, `TemporaryFile`, `SpooledTemporaryFile`. Names are drawn from `os.urandom` (never from the program's seedable `random`); files are created `O_EXCL | O_NOFOLLOW` with mode `0600`, retried on collision, and later writes go to the file that was created (checked by device and inode), not to whatever the name points at by then. |
| `glob` (v1.0.0-beta.1) | `glob`, `iglob`, `escape`, `has_magic` — the same matcher `pathlib.Path.glob` uses, including `**` |
| `hashlib` (v1.0.0-beta.1) | `md5`, `sha1`, `sha224`, `sha256`, `sha384`, `sha512`, plus unkeyed `blake2b` / `blake2s` at their default digest sizes (a `key=` / `digest_size=` argument raises rather than returning a wrong digest), `new`, with `update` / `digest` / `hexdigest` / `copy` and the `digest_size` / `block_size` / `name` attributes. 2026-09-30 review: `sha3_224` / `sha3_256` / `sha3_384` / `sha3_512`, `pbkdf2_hmac` (any modelled digest; an unknown digest name raises `ValueError` where CPython raises `UnsupportedDigestmodError`), `file_digest` |
| `base64` (v1.0.0-beta.1) | `b64encode` / `b64decode` (incl. `altchars`), `urlsafe_*`, `standard_*`, `b32encode` / `b32decode`, `b16encode` / `b16decode`, `encodebytes` / `decodebytes` |
| `csv` (v1.0.0-beta.1) | `reader`, `writer`, `DictReader`, `DictWriter`, the `QUOTE_*` policies, `excel` / `excel-tab` / `unix` dialects and `register_dialect`. Quoted fields spanning lines are parsed, and `escapechar` escapes on both sides — `QUOTE_NONE` raises `csv.Error` for a field it cannot write without one, as CPython does. No `Sniffer` |
| `string` (v1.0.0-beta.1) | The constant tables (`ascii_letters`, `digits`, `punctuation`, …), `capwords`, `Template` (`substitute` / `safe_substitute`) |
| `operator` (v1.0.0-beta.1) | The function forms of every operator plus `itemgetter`, `attrgetter`, `methodcaller`, `countOf`, `indexOf`, `length_hint`. 2026-09-30 review: the in-place operators (`iadd` … `ixor`), `index`, `inv`, `call` |
| `bisect` (v1.0.0-beta.1) | `bisect_left`, `bisect_right`, `insort_left`, `insort_right` (and the `bisect` / `insort` aliases), with `lo` / `hi` / `key` |
| `copy` (unreleased) | `copy`, `deepcopy` (with a `memo` dict, self-referencing structures and shared references kept shared), `replace`, `Error` / `error`. Honours `__copy__`, `__deepcopy__`, `__getstate__` / `__setstate__` and `__slots__`; an instance is rebuilt with `object.__new__` and its attributes, never through `__init__`. Enum members, classes and functions copy as themselves |
| `__future__` (v1.0.0-beta.1) | The feature flags, so `from __future__ import annotations` imports rather than raising |
| `asyncio` additions (v1.0.0-beta.1) | `to_thread` (runs the call inline — there is no other thread under the sequential scheduler), and `Lock` / `Semaphore` / `BoundedSemaphore` / `Event`. Acquisition always succeeds at once, since two coroutines are never inside the same critical section; `Event.wait()` on an unset event fails loudly rather than deadlocking, like `Queue.get` on an empty queue. 2026-09-30 review: `create_task` (and the `go` lowering) require a running loop — outside `asyncio.run` they raise `RuntimeError: no running event loop` without running the coroutine, as `typhon_runtime.tasks.spawn` does under CPython; a nested `asyncio.run` raises; `await` on a non-awaitable is CPython's `TypeError: object int can't be used in 'await' expression`; `map(f, xs, ys, …)` zips its iterables; a plain `import pkg.sub` binds `sub` on `pkg`, native submodules (`os.path`) are the package's own object, and a directory without `__init__.ty` is a PEP 420 namespace package |
| `typhon_runtime` (and `typhon_runtime.*`) | `Ok`, `Err`, `tasks.spawn`, `lazy.lazy_let`, `lazy.lazy_import` — the `spawn` shim runs synchronously. `Ok` / `Err` carry bound `.map` / `.map_err` / `.and_then` / `.or_else` combinators since v0.9.0. Submodule imports (`from typhon_runtime.freeze import deep_freeze`) resolve to the matching submodule |

`enum` is resolved separately by the interpreter (it backs the `enum` keyword), not through the module table.

**Anything outside this set takes the compiled path automatically**
(v1.0.0-beta.1). `tyc run` scans the program's imports *before* executing
anything; if one names a module the VM does not model — or, since the
2026-09-30 review, reads a `module.attr` that the VM's model of a modelled
module does not export (`re.purge`, `hashlib.scrypt`) — it prints a `note:`
saying which, then builds the project and runs it under CPython — exactly
what `tyc run --compile` does. The attribute scan asks the VM itself what
each module exports (its live `dir()`, no hand-written table) and only ever
judges a bare name bound by one `import`: a `from` import, an attribute the
program sets itself, or a name rebound anywhere in the file is never judged. Nothing half-executes and restarts, so the
program's output and exit code are the compiled path's. `--no-fallback`
turns the scan into a hard failure instead (the VM's own
`ModuleNotFoundError`), which is what you want for a hermetic run or to
find out whether the VM covers a program. The same happens, since
v1.0.0-beta.9, for a program that declares a `model` (or any `BaseModel`
subclass) or imports `pydantic`: a model validates its input, and the VM's
placeholder does not.

Modules the VM deliberately does **not** model, because they need a real
CPython runtime rather than a shim: `sqlite3`, `subprocess`, `threading`
/ `multiprocessing`, `socket` / `urllib` / `http`, `ctypes`, `decimal`,
`fractions`, `logging`, `configparser`, `struct`, and every third-party
package (`pydantic` has the placeholder above; `numpy`, `requests`,
`yaml`, … do not). Importing one is not an error — it is a slower run.

### Built-in methods on values

- `str`: `upper`, `lower`, `strip`, `lstrip`, `rstrip`, `split`,
  `splitlines`, `join`, `replace`, `startswith`, `endswith`, `find`,
  `rfind`, `count`, `isdigit`, `isalpha`, `isalnum`, `isspace`, `isupper`,
  `islower`, `title`, `capitalize`, `swapcase`, `encode`. Since v0.10.0
  also `index`, `rindex`, `center`, `ljust`, `rjust`, `zfill`, `rsplit`,
  `partition`, `rpartition`, `removeprefix`, `removesuffix`, `casefold`,
  `isnumeric`, `istitle`, `expandtabs`. `strip` / `lstrip` / `rstrip`
  now honour their `chars` argument (previously silently ignored), and
  `str.format` stringifies values through a user `__str__`. Since
  v1.0.0-beta.1 also `isascii`, `isidentifier`, `isprintable`. The
  character properties behind `isdigit` / `isdecimal` / `isnumeric` /
  `isprintable` / `isspace`, and the titlecase mapping behind `title` /
  `capitalize`, come from tables generated out of the hosting CPython
  (`scripts/gen-unicode-props.py`) — Rust's std has none of them, and
  `char::is_numeric` answers a different question from all three.
- `list`: `append`, `extend`, `insert`, `pop`, `remove`, `index`, `count`,
  `clear`, `reverse`, `sort`, `copy`. Since v0.10.0 `sort` accepts
  `reverse=` / `key=` kwargs and honours a user `__lt__` / `__eq__`;
  `index` / `count` / `remove` and `in` membership use `__eq__`-aware
  comparison instead of identity.
- `dict`: `get`, `keys`, `values`, `items`, `pop`, `update`, `setdefault`,
  `clear`, `copy`. Since v0.10.0 `dict(other_dict)` shallow-copies and
  `dict(**kwargs)` works.
- `set`: `add`, `remove`, `discard`, `clear`, `copy`. Plus the binary
  operators `|`, `&`, `-`, `^`. Since v0.10.0 also the named forms
  `union`, `intersection`, `difference`, `symmetric_difference`,
  `issubset`, `issuperset`, `isdisjoint`, `update`. `frozenset` preserves
  the frozen sentinel through `union` / `intersection` / `difference` /
  `symmetric_difference`; `update` is rejected on frozensets.
- `tuple`: `count`, `index`.
- Set comparison is subset / superset (`{1} <= {1, 2}`), `d1 | d2` merges
  two dicts (PEP 584), a value-mixin enum member is its value under
  arithmetic and `int()` (`-Colour.RED`, `int(Colour.RED)`), and
  `Perm.READ in (Perm.READ | Perm.WRITE)` is a flag bit-test — all
  v1.0.0-beta.1; a bare `1 in 3` still raises, as in CPython.
- `bytes`: `decode`, `hex` (with a separator and group size),
  `split` / `rsplit`, `splitlines`, `strip` / `lstrip` / `rstrip`, `join`,
  `replace`, `startswith` / `endswith`, `find` / `index` / `rfind` /
  `rindex`, `count`, `lower` / `upper` / `title` / `capitalize` /
  `swapcase`, the `is*` predicates, `partition` / `rpartition`,
  `ljust` / `rjust` / `center` / `zfill`, `removeprefix` / `removesuffix`
  and `expandtabs` — ASCII-only, as CPython's are (v1.0.0-beta.1 filled
  the surface out from 17 methods to CPython's 40).
- `bytearray` (v1.0.0-beta.1): the mutable sibling of `bytes` —
  construction from bytes / an int / an iterable of ints / `str` plus an
  encoding, `append` / `extend` / `insert` / `pop` / `remove` / `clear` /
  `reverse` / `copy`, index and slice read *and* write, `+` / `*` /
  `in` / comparison against `bytes`, the `bytes` read methods, and
  `bytearray.fromhex`. `repr` is CPython's `bytearray(b'…')`, and it is
  unhashable, as CPython's is. `x in b"…"` (a byte value or a
  subsequence) works too — the VM rejected both.
- `int`: `bit_length`, `bit_count`, `to_bytes`, and the classmethod
  `int.from_bytes`. `float`: `is_integer`. Both carry the `numbers`
  tower's read-only components since v1.0.0-beta.1 — `real`, `imag`,
  `conjugate()`, plus `numerator` / `denominator` on `int`.
- Every builtin *type* also exposes its methods unbound, as CPython does:
  `str.upper(s)`, `dict.get(d, k)`, `list.count(xs, x)` (v1.0.0-beta.1),
  plus the classmethods `int.from_bytes` and `bytes.fromhex`.
- `float.hex()` and `int` / `float` `as_integer_ratio()` (v1.0.0-beta.1).
- Reflection (v1.0.0-beta.1): a class object reprs with the module its body
  ran in (`<class '__main__.User'>`), and PEP 695 type parameters are real
  `TypeVar` / `ParamSpec` / `TypeVarTuple` objects on `__type_params__`,
  carrying `__name__`, `__bound__`, `__constraints__`, `__default__` (PEP
  696) and `has_default()`. A non-generic function or class reports `()`.
  A stdlib shim's classes repr without a module: the VM's name for one is
  not always CPython's (`pathlib.Path` is modelled as `PosixPath`), so
  qualifying them would assert something untrue.
- `str.format` handles the `!r` / `!s` / `!a` conversions and the
  `{0.attr}` / `{name[key]}` accessors (v1.0.0-beta.1); `str.center`
  biases its extra pad character the way CPython does.
- A class exposes `__doc__` and `__mro__`, and a function
  `__type_params__` (v1.0.0-beta.1).
- `bytes`: `repr` matches CPython byte-for-byte (`b'hi'` by default,
  `b"with 'embedded'"` fallback, `\xNN` for non-printable bytes). Since
  v0.11.0 also `decode`, `hex`, `fromhex`, `count`, `find`, `rfind`,
  `startswith`, `endswith`, `split`, `strip`.
- `complex` (v0.11.0): `Value::Complex(re, im)` is a real VM value.
  `complex(re, im)` / `complex("1+2j")` construct it, the
  reflected dunders (`__radd__` / `__rmul__` / …) dispatch, arithmetic
  promotes from int / float, and `complex` is hashable so it works as
  a dict / set key.

### Dunder dispatch on user instances (v0.10.0)

Before v0.10.0 the VM only dispatched dunders for native types. It now
honours them on user-class instances:

- **Operator overloading.** `__add__` / `__sub__` / `__mul__` /
  `__truediv__` / `__floordiv__` / `__mod__` / `__pow__` / `__matmul__` /
  `__lshift__` / `__rshift__` / `__and__` / `__or__` / `__xor__` plus the
  reflected `__radd__` / `__rmul__` / … forms. Previously `a + b` for two
  user instances raised `TypeError: unsupported operand type`.
- **Rich comparisons.** `__eq__` / `__ne__` / `__lt__` / `__le__` /
  `__gt__` / `__ge__` dispatch, and feed `in` / `list.index` /
  `list.count` / `list.remove` / `list.sort`.
- **`__str__` / `__repr__`** are honoured by `print` / `str` / `repr` /
  f-strings. **`__len__` / `__getitem__` / `__contains__`** dispatch on
  the matching builtin call.
- **`@property` getters** are invoked on attribute read; **`@classmethod`**
  binds the class as `cls`. Both are inherited through bases, and the
  descriptor marker is cleared when a subclass plain method overrides an
  inherited property / classmethod.

### Classes: method resolution and class namespaces (beta)

Attribute lookup follows CPython's object model rather than copying a
base class's namespace into every subclass:

- **C3 linearisation.** Each class computes its `__mro__` once, by C3,
  and every lookup, `super()` and `__mro__` walk it — a diamond `D(B, C)`
  resolves `D > B > C > A`, a cooperative `__init__` diamond runs every
  `__init__` exactly once, and an inconsistent base order raises CPython's
  `TypeError: Cannot create a consistent method resolution order (MRO)`.
- **One namespace per class, read at lookup time.** An attribute set on a
  base after a subclass was created is visible through the subclass and
  its instances; a subclass's own class attribute shadows an inherited
  method; `Cls.f = func` replaces a `def f`; `del Cls.attr` removes the
  class's own binding (an inherited one raises `AttributeError`).
- **`super()`** (zero-argument, explicit two-argument, inside a
  `@classmethod`, and read as a value — `super().name` for a property or
  class attribute) searches the MRO of the bound object's type *after* the
  class that defines the running method.
- **Descriptors.** `property(fget, fset, fdel)`, `classmethod(f)` and
  `staticmethod(f)` called as functions (or stored on a class later) bind
  like their decorator forms; `@prop.deleter` is honoured; an object whose
  type defines `__set__` / `__delete__` intercepts assignment / deletion
  through an instance, and `__set_name__` is called at class creation.
- **`__init_subclass__`** of the nearest ancestor runs when a subclass is
  created, with the class header's keyword arguments.

### Value-mixin enums (beta)

A member of `IntEnum`, `StrEnum`, `IntFlag` or an enum with a data-type
mixin (`class Mode(str, Enum)`, `class L(int, Enum)`) *is* an instance of
its value's type, as in CPython: it compares and hashes like its value
(also inside containers, `sorted`, tuple comparison and dict lookups —
`{"fast": 1}[Mode.FAST]`), `isinstance(IntEnum.X, int)` holds, it
encodes in `json` as its value, and it keeps its identity as a dict key.
`str()` / `format()` show the value for `IntEnum` / `StrEnum` /
`IntFlag` and `Mode.FAST` for a plain mixin (CPython 3.12+). A
`StrEnum`'s `auto()` is the lower-cased member name, and a second name
bound to an existing value is an alias of that member.

`Flag` and `IntFlag` values follow CPython 3.13: `|`, `&`, `^` and `~`
give a member of the flag class (an `IntFlag` also keeps its type with a
plain int operand), `Perm(6)` returns the matching composite, and
iteration, `len()` and `in` work on the single-bit members a value
contains. A `Flag` rejects undeclared bits; an `IntFlag` keeps them.

### Checked casts (`as!`) follow the target table (beta)

`EXPR as! TYPE` applies the table in `docs/language.md` ("Checked boundary
casts") exactly as the generated `typhon_runtime/cast.py` does. The VM
reads the target's syntax, since its typing objects are erased stand-ins:
a `type` alias is expanded from its definition with its parameters bound
to the cast's arguments (`Pair[int]`, recursive aliases over finite
values; a cyclic value fails), a `newtype` checks the base it was declared
with (including a generic base such as `list[int]`), `Literal[...]` checks
exact type and value (`True` is not `1`), `Sequence` / `Collection` /
`AbstractSet` / `Mapping` / `MutableMapping` check kind and elements, an
`interface` checks member presence (fields as well as methods), and
targets with no runtime shape — a parameterised user class, `Callable[…]`,
`Iterator[…]`, `type[…]`, an alias used without its arguments — raise the
runtime's `TypeError: as! cannot check …`. Failure messages print the
target as CPython does (`list[int]`, `typing.Sequence[int]`, `Pair[int]`,
`__main__.UserId`, `<class 'int'>`). `NewType(...)` builds a real newtype
object (callable, `__supertype__`, printed `__main__.UserId`).

### Size limits raise, they do not abort (beta)

2026-11 security review: this now covers results the VM cannot allocate at
all, not only sized constructors. `1 << 10**12`, `bin(1 << 10**11)`,
`random.getrandbits(10**12)`, `",".join(big)`, `list(range(10**12))`,
`set(...)` / `sorted(...)` / comprehensions over a huge iterable, big-int
multiplication and `str.replace` blow-ups raise `MemoryError` (or
`OverflowError`, where CPython does) instead of aborting the process. A
small reserve is released when an ordinary allocation fails, so the
interpreter can raise `MemoryError` at the next statement. `2 ** 10**12`
raises at once where CPython would compute for minutes. Deeply nested
iterator chains (`g = (x for x in g)` a hundred thousand times) and
`json.loads` of deeply nested text raise `RecursionError` rather than
overflowing the native stack. `os.urandom` reads the operating system's
CSPRNG.

Everywhere CPython reports a size problem as an exception, so does the VM;
it used to abort (`memory allocation of … bytes failed`, exit 134) or
panic (exit 101). `"a" * 2**62`, `bytes(2**62)`, `x.zfill(2**62)` / `ljust`
/ `rjust` / `center`, `int.to_bytes(2**62)`, `os.urandom(2**62)` and an
f-string or `format` width of `2**62` raise `MemoryError`; `bytes(2**63)`
and `"x".ljust(2**63)` raise `OverflowError` with CPython's messages.
Float precisions of 65,536 and more format exactly (Rust's formatter caps
precision at `u16::MAX`); a precision past `INT_MAX` is `ValueError:
precision too big`. `round(x, n)` returns `x` itself for `n > 323` and a
signed zero for `n < -308`, as CPython does. `json.dumps` raises
`ValueError: Circular reference detected` for a self-containing list or
dict and `RecursionError` past 9,997 levels of nesting. `repr` renders a
list or dict met again inside itself as `[...]` / `{...}` at any depth
(it used to print `[...]` for any nesting past 100 levels) and raises
`RecursionError` past 9,997 levels; comparing two structures that deep
raises `RecursionError` (`==` used to answer `False`).

### Live dict views and checked iteration (beta)

`dict.keys()` / `.values()` / `.items()` are live views of their dict, as
in CPython: a key added after the view was taken shows up in it, `len`
and `in` read the current dict (`k in d.keys()` is a dict lookup, not a
scan). Iterating a dict, a dict view or a set while the loop body changes
its size raises CPython's `RuntimeError` ("dictionary changed size during
iteration" / "Set changed size during iteration"); re-binding an existing
key's value is fine. `reversed(list)` indexes the live list,
`reversed(dict)` (and of a view) raises on a size change, `reversed` of a
range is a range iterator, and a non-sequence (`set`, a generator) is
refused with `TypeError: '…' object is not reversible`.

### Sets iterate in CPython's order (beta)

A `set` / `frozenset` is a reproduction of CPython's open-addressing
table (`Objects/setobject.c`: nine linear probes then perturbed probing,
growth at three-fifths full, dummies on deletion), keyed by CPython's own
hashes. Iteration, `repr`, `list(s)`, `s.pop()` and every set operation
therefore produce CPython's order: `{-1, 0, 1}` is `{0, 1, -1}` and
`{5, 3, 1, 100, 33, 2}` is `{1, 33, 3, 100, 5, 2}`. The construction path
matters as it does in CPython — a literal of three or more constants is
copied from a constant `frozenset`, `set(other_set)` copies its table,
`set(a_dict)` resizes once up front, and `a | b`, `a & b`, `a - b`,
`a ^ b` follow `set_or` / `set_intersection` / `set_difference` /
`set_symmetric_difference`. `str` hashes use CPython's
`PYTHONHASHSEED=0` key, so string sets match a CPython run with that seed
(CPython randomises string-set order per process otherwise). All the
`set` methods accept any iterable, including `intersection_update`,
`difference_update`, `symmetric_difference_update` and `pop`.

### Smaller CPython details (beta)

- **Floats.** `repr` picks the correctly rounded digits when several
  shortest strings round-trip (`(-4819706.21)**2` is `…712.562`). An int
  too large for a float raises `OverflowError` wherever it is converted
  (`float(10**400)`, `10**400 // 3.0`), `int / int` is correctly rounded
  without converting the operands first (`10**400 / 10**399` is `10.0`),
  and a finite `**` that overflows raises `OverflowError: (34, 'Result too
  large')`.
- **The int/str digit limit.** Converting an int of more than 4,300
  decimal digits to text, or parsing one from text, raises CPython's
  `ValueError`; `sys.get_int_max_str_digits()` /
  `sys.set_int_max_str_digits(n)` read and move the limit (0 disables it).
  Hex/octal/binary conversions are unlimited, as in CPython.
- **Formatting.** `f"{x!s:<8}"` formats the converted string; a non-empty
  spec on `None` / a list / a tuple / a dict / a set is
  `TypeError: unsupported format string passed to NoneType.__format__`;
  `','` with `'_'` is a `ValueError`; `'%c'` checks its range.
- **Indexing.** A slice bound beyond the index range is clipped
  (`'abc'[2**64:]` is `''`); an index beyond it raises
  `IndexError: cannot fit 'int' into an index-sized integer`.
- **Containment.** `1 in "abc"` is a `TypeError`; a class with only
  `__iter__` or `__getitem__` supports `in` by iteration.
- **Classes.** Class decorators run (`@total_ordering`, registries, any
  decorator returning a replacement); `type(name, bases, ns)` builds a
  class; `Cls.__dict__` is a read-only view of the class namespace;
  `class X(ABC)` refuses instantiation while an `@abstractmethod` is
  unimplemented; `@dataclass(order=True)` compares field tuples and
  `@dataclass(repr=False)` falls back to the inherited `repr`; docstrings
  are dedented as CPython 3.13's compiler does; `Box[int]` on a generic
  class (PEP 695 or `Generic[T]`) is a callable generic alias usable as a
  base, `list[int]` prints `list[int]`, a class's own `__class_getitem__`
  is honoured, and `int | str` / `A | None` are runtime unions that
  `isinstance` and `issubclass` accept.
- **Protocols.** `NotImplemented` exists; a comparison or arithmetic dunder
  returning it defers to the reflected method and then to CPython's
  default (identity for `==`, `TypeError` otherwise). `await obj` drives
  `obj.__await__()` to its return value. `raise e from e` records the
  cause; `iter(g) is g` for a generator; `True.bit_length()` works; keys /
  items views compare with sets and each other as sets do.
- **`dict.fromkeys` / `str.maketrans`** are class methods (they were
  dispatched as unbound methods of their first argument).

Still different from CPython (each a known gap, not a silent wrong
answer you can rely on): a PEP 695 `type` alias is bound to its value
rather than a `TypeAliasType` object, so `isinstance(x, Alias)` works on
the VM where CPython raises `TypeError` and `Alias.__value__` is missing;
`__del__` never runs; a metaclass's `__call__` / `__new__` are not
consulted; `Named.__mro__` omits `typing.Generic`; a lone surrogate
(`"\ud800"`) cannot be represented in a Rust `String` (`'%c' % 0xD800`
yields U+FFFD); a generator that falls back to eager collection (see
"What the VM does not support yet") runs its side effects at call time;
and a subclass of a builtin value type (`class L(list)`, `class C(int)`,
`class S(str)`, and likewise `class P(property)`, `class E(enumerate)` or
`class F(functools.partial)`; also `class C(Counter)`, `class D(datetime.date)` or
`class B(io.StringIO)`, whose Python shims keep their own constructor and `__eq__`)
holds no builtin value, since the VM models those types as values or
natives rather than classes (an enum with a `str`, `int`, `float`,
`bytes` or `complex` mixin, such as `class Colour(str, Enum)`, is
modelled; `class E(list, Enum)` is not). A plain `tyc run` sends a program
with a `__del__`, a custom metaclass, an eagerly-collected generator or a
builtin subclass to CPython, so these gaps show only under
`--no-fallback`; a class whose base is computed at runtime
(`class L(choose())`) or is a type CPython refuses as a base (`bool`,
`range`, `slice`, `memoryview`) is sent there too.

### Keyword arguments and the pre-run scan (beta)

A builtin-type method binds keyword arguments to its CPython 3.13
signature: `s.replace("a", "b", count=2)`, `s.split(maxsplit=1)`,
`n.to_bytes(2, byteorder="little")` and `b.hex(sep=":")` work, a method
CPython gives no keywords (`d.get(k, default=0)`) raises CPython's
`TypeError`, and an unknown or doubled keyword raises its message.
`round(ndigits=)`, `int(base=)`, `math.prod(start=)`,
`heapq.nlargest/nsmallest(key=)`, `json.loads/load(object_hook=,
object_pairs_hook=)`, `asyncio.sleep(result=)`, `asyncio.wait_for(timeout=)`,
`functools.lru_cache(maxsize=, typed=)` and `sorted(key=None)` are
accepted too.

Before running, `tyc run` also sends a program down the compiled path
(as it does for an unmodelled import) when it uses a CPython builtin the
VM lacks (`exec`, `eval`-style `compile`, `memoryview`, `globals`,
`locals`, `aiter`, `anext`, `breakpoint`, `help`, `__import__`), calls
`.add_note()` / reads `.__notes__`, or passes a builtin or VM-modelled
module function a keyword the VM would reject or ignore
(`json.dumps(default=)`, `dataclasses.field(repr=)`, `json.loads(parse_float=)`).

A program that **schedules tasks** takes the compiled path too (W5-09):
one that uses `go`, `gather:`, or an `asyncio` member whose effect
depends on the event loop — `create_task`, `ensure_future`, `gather`,
`wait`, `wait_for`, `timeout` / `timeout_at`, `as_completed`,
`TaskGroup`, `shield`, `to_thread`, `Queue` and the other queues,
`Lock` / `Event` / `Condition` / `Semaphore` / `Barrier`, `Runner`,
`current_task` / `all_tasks`, and the event-loop accessors. The VM's
scheduler is sequential: it runs a coroutine to completion when it is
created, so such a program would print in a different order or ignore a
timeout. A program that only awaits coroutines one after another stays
on the VM. `--no-fallback` keeps the VM, with its sequential ordering.

## Multi-file projects

Since v0.9.0 the VM loads sibling `.ty` modules from the project source
root, honours relative imports (`from .repo import x`), and caches each
module's bindings as a `Value::Module`. So a project laid out as

```
src/
  main.ty
  repo/
    __init__.ty
    users.ty
```

with `from .repo.users import load` in `main.ty` runs under `tyc run`
without any `.py` emission. `tyc run --compile` now spawns
`python -m <pkg>.main` instead of `python build/main.py` so relative
imports in the entry point resolve correctly.

Since v1.0.0-beta.1 `from repo import users` — reaching a submodule through
its package, rather than naming it in full — loads `repo.users` when the
package has no such attribute, exactly as CPython's import system does; a
name the package genuinely lacks raises `ImportError`, not
`AttributeError`. A bare-file invocation whose adjacent package imports
something the VM does not model takes the compiled fallback, package and
all.

## Comptime, freeze, lazy

- `comptime let X = ...` inlines in the VM via the substitution pass
  shared with `tyc build`. `comptime let PORT = int(env(...))` no
  longer crashes with `NameError: env is not defined` under `tyc run`
  (v0.9.0).
- `freeze let CFG = {...}` actually freezes the value: `list → tuple`,
  `dict → mappingproxy-tagged dict`, `set → frozenset`, recursive.
  Mutations through aliased references raise the same `TypeError`
  CPython's `MappingProxy` does (v0.9.0). The check pass also
  pre-validates the RHS so non-`frozen` user-class constructors fail
  at `tyc check` time via the new `tyc::freeze_not_freezable`
  diagnostic instead of at first import.
- `lazy import np = numpy` uses the simpler `import M as N` rewrite in
  VM mode (the descriptor-based proxy class the build path emits has
  nothing to bind against in a tree-walking VM) (v0.9.0).

## Verifying the drop-in contract

The VM is contractually a drop-in for `tyc build` + CPython: any difference in
stdout or exit code between the two is a bug, not a documented limitation.
`scripts/vm-differential.sh` is the CI gate that holds that contract — it builds
and executes every unit in `examples/` and `stress/` both ways and diffs the
results. Divergences that exist today are pinned in
`scripts/differential-baseline.txt`, which the gate forces to only ever shrink.
See [differential-testing.md](differential-testing.md); every entry in that
baseline is a VM bug awaiting a fix.

## What the VM does not support yet

Surface as `NotImplementedError` at runtime, with the feature name in the
message:

- **Real (interleaved) concurrency.** The VM now runs async programs via a
  *cooperative sequential* scheduler: calling an `async def` produces a
  coroutine thunk (the body does not run — matching CPython); `await`,
  `asyncio.run`, `asyncio.gather` (including `return_exceptions=True`),
  `TaskGroup.create_task`, and `typhon_runtime.tasks.spawn` (the `go`
  lowering) force it to completion in program order. `gather:` blocks,
  `go f(x) -> task` + `await task`, `async for` over an async generator or
  a hand-written `__aiter__` / `__anext__` iterator, `async with` (over a
  user `__aenter__` / `__aexit__` **or** an `@asynccontextmanager`
  generator), `asyncio.sleep`
  (real wall-clock sleep), `asyncio.timeout` (checked at scope exit),
  and `asyncio.Queue` all work — with results identical to CPython
  whenever the program's correctness doesn't depend on task
  *interleaving*. Programs that do depend on it (e.g. producer/consumer
  pairs that hand off through a queue mid-flight) fail **loudly**:
  `Queue.get` on an empty queue / `put` past `maxsize` raise a
  `RuntimeError` naming `tyc run --compile` instead of deadlocking.
  A body that overruns `asyncio.timeout` raises `TimeoutError` at scope
  exit — after its side effects, unlike a real cancellation.
  `@asynccontextmanager` factories share the eager-generator limitation
  below.
- **`ExceptionGroup` / `except*`.** Modelled since v1.0.0-alpha.7. A
  failing task inside a `gather:` block or a `TaskGroup` surfaces as
  `ExceptionGroup('unhandled errors in a TaskGroup', [...])` raised from
  `__aexit__`, exactly as under CPython — so it must be handled with
  `except*`, not a plain `except ValueError:`. Before that release the VM
  ignored `is_star` entirely and raised the bare exception out of
  `create_task`, which a plain `except` caught under `tyc run` and did not
  under `tyc build && python`, from the same clean `tyc check`. `except*`
  now splits the group, runs every matching handler once with its own
  recursively-split subgroup, re-raises the unmatched remainder, and raises
  the same `TypeError` CPython does for `except* ExceptionGroup`.
  A naked `raise` inside an `except*` handler reconstitutes the original
  group (CPython's `_PyExc_PrepReraiseStar` re-raise merging); `await` on a
  failed task re-raises the task's exception; `KeyboardInterrupt` /
  `SystemExit` escape `TaskGroup.__aexit__` bare rather than grouped; and
  split sides re-derive through `BaseExceptionGroup.__new__`'s downcast
  rule, so `isinstance(e, Exception)` holds inside an `except*` handler
  over a mixed group exactly as under CPython.

  Three residual divergences: `.split()` / `.subgroup()` / `.derive()` are
  not exposed as user-callable methods, `__context__` is not chained
  between exceptions collected from handler bodies, and an uncaught group
  prints the summary line (`ExceptionGroup: g (2 sub-exceptions)`) rather
  than CPython's nested `+-+---- 1 ----` traceback tree. Inherent to
  sequential execution, and only reachable with `--no-fallback` since
  W5-09 routes task-scheduling programs to CPython: the VM cannot cancel
  sibling tasks, so a multi-failure `gather:` may report more members than
  CPython would — and the body of a `TaskGroup` sees a failed task's
  exception at the `await` rather than the `CancelledError` a real
  cancellation would deliver.
- **A generator whose `yield` sits where the tree-walk cannot suspend.**
  Generator bodies run lazily (`@contextmanager` and
  `@asynccontextmanager` factories included, since v1.0.0-beta.1, so the
  `with` body runs between setup and teardown). A `yield` in a loop test,
  a `with` item, a call argument after another call, or two yields in one
  expression falls back to eager collection: the body runs to completion
  at call time (capped at `GENERATOR_CAP = 1_000_000` items), so its side
  effects happen early, an unbounded one hits the cap, and `send()` /
  `throw()` cannot reach it. A plain `tyc run` therefore sends a program
  with such a generator to CPython with a `note:`; only `--no-fallback`
  keeps it on the VM.
- Template strings (`t"…"`).
- IPython escape commands.
- A `with` / `async with` over anything that is neither `open()`, a
  `@contextmanager` / `@asynccontextmanager` factory, nor an object
  implementing `__enter__` / `__exit__` (or `__aenter__` / `__aexit__`).
- `lazy let` inside a class body uses an identity decorator; callers must
  use the method-call form `obj.x()`. (A *module-level* `lazy let` defers
  properly since v1.0.0-beta.1 — the VM hands back the same
  materialise-on-first-use proxy the emitted runtime does, rather than
  running the initialiser at the binding.)
- **Pydantic *validation*.** Under `--no-fallback`, `model_validate` builds
  the model — nested models included, and `model_dump` unwraps them back to
  nested dicts — but it does not *validate*: a field of the wrong type is
  stored as given rather than raising `ValidationError`. A plain `tyc run`
  therefore sends any program that uses pydantic to CPython (v1.0.0-beta.9).

If your program needs any of these, run with `--compile` for now.

**Behaviour additions in v0.11.0** (vs v0.10.0):

- `enum Name:` is a first-class keyword. Bare members auto-fill with
  `enum.auto()`; explicit `MEMBER = value` is preserved. The class
  body materialises members in declaration order and
  `Shape.CIRCLE` repr matches CPython.
- Bare `super()` inside a method is rewritten by `tyc-desugar` to the
  explicit `super(EnclosingClass, self)` form, so
  `@dataclass(slots=True)` (which orphans the `__class__` cell) no
  longer crashes emitted code. Explicit `super(X, y)` calls are left
  untouched.
- `Value::Complex(re, im)` is a real VM value with arithmetic
  promotion across `int` / `float`, reflected dunders, and hash
  support.
- `Value::DictView` backs `dict.keys()` / `.values()` / `.items()`.
  Repr matches CPython (`dict_keys([...])`), iterate, support `len`,
  membership-test with `in`, re-iterable.
- `__call__` dispatches on callable instances; `__post_init__` fires
  after auto-generated construction; multi-level inheritance
  accumulates fields across the full MRO.
- Subscript `__missing__` hook backs `defaultdict`: `dd[k] += 1` works
  via the new `collections.defaultdict` shim.
- Native `datetime` (naïve / UTC) and expanded `pathlib` (with
  `__truediv__` / `.suffixes` / `.parts`).
- `re.Match.group(n)` / `.groups()` / `.groupdict()` return real
  capture groups (prior shim returned the whole match for every
  index).
- `builtins.round` uses banker's rounding (half-to-even).
- `bytes` gains `decode` / `hex` / `fromhex` / `count` / `find` /
  `rfind` / `startswith` / `endswith` / `split` / `strip`.
- `itertools.groupby` honours `key=` instead of grouping by identity;
  `str.split(maxsplit=…)` accepts the pure-keyword form.
- f-string `{x=}` debug conversion renders `x=<repr>`; `str %` and
  f-string `%` percent format types work at runtime.

**Behaviour changes in v0.11.0 — VM value semantics align with CPython**
(these were silent-wrong outputs under v0.10.0; programs that relied
on the old behaviour will see different — correct — results):

- Dataclass instance equality is value-based (same class + all fields
  equal recursively). Class identity uses the underlying `Class`
  pointer so distinct same-named classes from different modules no
  longer collide.
- Dataclass `repr` is `Name(field=value, ...)` in declared field
  order (was `<Name instance>`).
- Dataclass instances are hashable via `HashKey::Instance` (class
  identity + fields sorted by name).
- Set / frozenset equality is order-independent. (Since beta, iteration
  and `repr` follow CPython's table order — see "Sets iterate in
  CPython's order" below; they no longer sort.)
- Float `repr` matches CPython's shortest round-tripping form, with
  scientific notation for exp < -4 or ≥ 16 (`e+NN` / `e-NN`, ≥ 2
  exponent digits), `-0.0` preserved.

**Behaviour additions in v0.10.0** (vs v0.9.x):

- Dunder dispatch on user instances: operator overloading + reflected
  forms, rich comparisons, `__str__` / `__repr__` / `__len__` /
  `__getitem__` / `__contains__`, `@property` / `@classmethod`
  (inherited through bases).
- Lazy generators (`yield` / `yield from`, `send` / `throw` / `close`).
- `type(x)` returns a real type object (`type(x).__name__`,
  `type(x) == int`, `str(type(x))` → `<class 'int'>`).
- Pydantic `model_validate` / `model_dump` / `model_dump_json` for flat
  `model` classes.
- `max` / `min` / `list.sort` accept `key=` / `reverse=` / `default=`
  kwargs.
- Builtins backlog: `divmod`, `pow` (2- and 3-arg), `format`, `ascii`,
  `int(str, base)` (incl. `base=0`), full set algebra, the missing
  string methods, `dict(other)` / `dict(**kwargs)`, `math.gcd` / `lcm`
  / `factorial` / `isqrt` / `comb` / `perm`, `json.dumps(indent=…)`,
  `time.perf_counter` / `process_time`.
- `enumerate` / `zip` / `map` / `filter` no longer panic with
  `RefCell already borrowed` the instant they are iterated.
- `Path.read_text` / `write_text` / `open` tolerate (and ignore)
  `encoding=` / `errors=` kwargs instead of rejecting the call.

**Behaviour additions in v0.9.0** (vs v0.8.x):

- `Result` combinators (`.map`, `.map_err`, `.and_then`, `.or_else`)
  on `Ok` / `Err` work in the VM via bound `NativeFn` wrappers.
- `open()` honours `"w"` / `"a"` / `"wb"` / `"r+"` modes plus
  `__enter__` / `__exit__`. `json.load` / `json.dump` ride on top.
- Class patterns on built-in types (`case str() as s:`,
  `case int() as n:`, …) match in `match` blocks; the exhaustiveness
  pass recognises `case None:` + `case str() as s:` as covering
  `str?`.
- `frozenset(...)` is hashable as a dict key.
- f-string `_` thousands separator works the same way `,` does.
- `bytes` repr matches CPython byte-for-byte.
- Native shims for `collections.deque`, `heapq`, `contextlib.contextmanager`,
  and `pydantic.BaseModel`.
- `@property`, `@classmethod`, `@staticmethod`, `super()` builtins so
  decorated methods don't crash on import.
- Multi-file projects: relative imports and sibling `.ty` modules
  resolve under both `tyc run` and `tyc run --compile`.
- `dataclasses.field(default_factory=list)` invokes the factory
  per instance (no more shared mutable defaults).
- `class!` synthesised `__init__` runs; `except HttpError as e:`
  binds the user `Instance` and exception-type matching walks the
  MRO.
- `freeze let` deeply freezes (list → tuple, dict → mappingproxy,
  recursive); mutators on a frozen dict raise `TypeError` matching
  CPython. Since beta a frozen dict also *is* a `mappingproxy`:
  `type(D).__name__` names it and `isinstance(D, dict)` is `False`, and a
  frozen dataclass instance passes through unchanged (same object, fields
  not rebuilt), as the generated runtime does. On a 3.15+ `[python] target`
  a frozen dict is a `frozendict` instead, as it is in the compiled output.
- `comptime let X = ...` inlines via the substitution pass shared
  with `tyc build`.
- `lazy import M = N` uses the simpler `import M as N` rewrite.
- Typed tuple unpack `let (a: int, b: str) = pair()` parses in the VM.

**Behaviour changes in v0.8.0** (vs v0.7.x):

- `Value::Int` is now backed by `num_bigint::BigInt`. `2 ** 100` and
  `fib(99)` compute mathematically-correct results. Programs that
  *relied* on the previous silent i64 wrap-around will now compute
  different results.
- `RcDict` is now an `indexmap::IndexMap`. Dict insertion order is
  preserved across `dict.update`, `del d[k]` (via `shift_remove`),
  and `dict.pop` — so the same `.ty` no longer prints dicts in different
  orders under `tyc run` vs `tyc build && python build/main.py`.
- f-string format flags are fully wired (`{x:0>5}`, `{n:#x}`,
  `{f:.3f}`, `{v:,}`, `{w:>{width}.{prec}f}` etc.) and match CPython
  byte-for-byte.
- Mapping match patterns (`case {"type": "circle"}`,
  `case {…, **rest}`) and sequence-with-star patterns
  (`case [x, *rest, y]`) are implemented.

## Architecture

```
.ty source
    │
    ▼  tyc-syntax::preprocess  (expand `?`, `|>`, `gather:`, `go`, with-chains, lazy)
    ▼  tyc-syntax::parse_module
    │
    ▼  tyc-vm::Interpreter
       ├── env.rs           lexical scope chains with `global`/`nonlocal`
       ├── value.rs         Value enum, hash keys, Python-equality / ordering
       ├── interp.rs        statement and expression evaluators
       ├── builtins.rs      native fns, method dispatch, stdlib modules
       └── ffi.rs           file-handle shim (no PyO3 yet)
```

The VM consumes the **same preprocessed AST** that `tyc build` would
desugar, so any Typhon sugar that lowers cleanly into Python (`?`,
`gather:` once async is in, pipes, with-chains, lazy imports) is the
preprocessor's responsibility. The VM never touches sugar — it sees the
desugared form and interprets it.

`impl Foo:` lowers to `class __typhon_impl_Foo(object):`. The interpreter
recognises the synthetic name and merges the methods straight back into
the live `Foo` class object, so the user-visible model is "methods live
on `Foo`."

## Performance

The tree-walking VM optimizes for correctness/parity with CPython and for
startup latency, not for steady-state compute throughput. On a
hello-world program the VM starts and exits in ~21 ms against ~38 ms for
`tyc build` + a CPython 3.13 process spawn — and the VM skips the build
step entirely, so there's no `build/` directory or `typhon_runtime.py` to
generate first. For short scripts, the REPL, and (eventually) LSP-driven
expression evaluation, the VM wins.

Steady-state compute is the opposite story. Before the Tier 1 work the
VM measured **~5–18× slower** than `tyc build` + CPython 3.13 once fixed
startup cost was factored out (release binary, median of 3 runs, outputs
parity-checked), driven by four architectural costs: every `int` was a
heap-allocated arbitrary-precision `BigInt`, every variable read was a
string-hash `HashMap` lookup walking a parent scope chain, every call
allocated a fresh `Env` (a `HashMap`), and method resolution re-walked
the base-class chain on every miss.

Tier 1 (landed) attacks all four without changing the execution model:

- `Value::Int` wraps a `VmInt` that keeps any `i64`-range value inline
  and only promotes to a heap `BigInt` on overflow — integer arithmetic
  no longer allocates on the common path, and CPython's
  arbitrary-precision semantics are preserved exactly.
- Functions with no `global`/`nonlocal` and no captured closure
  variables resolve locals to fixed slots computed once at definition
  time; other functions keep the `HashMap` path unchanged.
- Method resolution memoises base-chain / negative lookups in a
  per-class cache, and `obj.method(args)` on a user instance dispatches
  directly without building an intermediate `BoundMethod`.

Measured after Tier 1 (same methodology): **~3–14× slower
startup-adjusted, ~2.7–6× end-to-end wall clock**. Tight loops improved
the most (a 3M-iteration accumulator went 2168ms → ~650ms, now ~3×
adjusted); recursive, call-heavy code remains the worst case (~14×
adjusted on a naive recursive `fib`) because each Typhon call still pays
a real Rust frame plus argument binding — exactly the cost Tier 2 (a
bytecode VM) targets. [`docs/vm-performance-plan.md`](vm-performance-plan.md)
has the full measured tables, the root-cause breakdown, and the tiers.

Four operations used to be *quadratic* rather than merely slower, and
are linear since v1.0.0-beta.1 (measured on an M-series Mac, release
build; times for the whole loop):

| Loop | Size | Before | After | CPython 3.13 |
|---|---|---|---|---|
| `del d[k]` over every key | 80k keys | 19.0 s | 0.03 s | 0.01 s |
| `OrderedDict.popitem(last=False)` until empty | 60k items | 47.8 s | 0.16 s | 0.01 s |
| `deque.popleft()` until empty | 200k items | quadratic | 0.73 s | 0.01 s |
| `while i < len(s): s[i]` | 200k non-ASCII chars | quadratic | 0.10 s | 0.02 s |

A dict deletes by leaving a hole, as CPython's does, and compacts once
holes outnumber live keys; `len(dict)` no longer counts the keys; a
`deque` keeps a head offset instead of shifting its list; and a long
string remembers whether it is ASCII (and, if not, where each character
starts), so `len(s)`, `s[i]` and `s[a:b]` stop rescanning it. One
behaviour follows CPython only loosely: a dict mutated during iteration
*without* changing size (a delete and an insert) may yield a different
set of remaining keys than CPython, whose answer depends on when its
table resizes; CPython documents that case as unreliable.

A bytecode VM — the point at which rough CPython parity on most code
becomes realistic — is designed as Tier 2 of that plan but not yet
started; see [`docs/vm-performance-plan.md`](vm-performance-plan.md).
PyO3-backed FFI for unsupported modules is not currently planned; it's
listed there as a non-goal for now.

## Diagnostics

An uncaught exception prints a CPython-format traceback on stderr and
exits with status 1:

- every frame names the file, the **line in the `.ty` source** and the
  function, followed by that source line as written — the VM maps the
  preprocessed buffer back through the same line table `tyc check` uses,
  so `?`, with-chains, `rescue`, `gather:` and `as!` above a frame no
  longer shift its line or show lowered Python;
- a chained exception prints first, with CPython's separator: "The above
  exception was the direct cause of the following exception:" for
  `raise … from e`, "During handling of the above exception, another
  exception occurred:" for an exception raised in an `except` or `finally`
  (suppressed by `from None`);
- a run of more than three identical frames (deep recursion) collapses into
  `[Previous line repeated N more times]`;
- the last line is `Kind: str(exc)` (so `KeyError: 'missing'` keeps its
  quotes).

Two cosmetic differences remain: the file name is the path `tyc run` was
given rather than an absolute path, and CPython 3.13's `~~~^^^` position
markers are not drawn (the compiled path's remapped tracebacks omit them
too). The recursion limit counts the module frame, as CPython does: at the
default of 1000, the 999th nested call is the last that fits.

## Talking to the VM from Rust

```rust
use tyc_vm::{Interpreter, run_source};

let code = run_source("print(1 + 2)\n", None)?;   // returns process exit code
// or, for finer control:
let mut interp = Interpreter::new();
// `Value::Int` wraps a `VmInt` (a small-int/`BigInt` two-representation
// integer); build one with `.into()` from any primitive integer.
interp.root.set("custom", tyc_vm::Value::Int(42.into()));
// … run a parsed module …
```

The crate is in `tyc/crates/tyc-vm`. See `lib.rs` for the public surface.

Regular-expression imports (`re`) select compiled CPython execution in normal `tyc run`, before user code starts, so dynamic patterns, lookaround, backreferences and Python flags retain their Python semantics. `--no-fallback` explicitly requires the VM subset; unsupported regex syntax or flags raise an error. The VM honours `re.ASCII` for its supported patterns. Under `--no-fallback`, `$` matches before a trailing newline and `fullmatch` anchors the whole alternation, as CPython does (two edge cases remain for a haystack that has interior newlines *and* ends in one: `a$\n` is not found, and `(a|a\n)$` prefers the longer match).
