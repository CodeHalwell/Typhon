# What the checks cover

The offline tier exercises Typhon language rules and the signatures available
without a Python environment. The standard-library tier exercises Astral ty's
typeshed. The installed tier checks the compiler against the package versions
in its requirements file.

## Regression cases from the coverage audit

| Probe | Checked behavior |
|---|---|
| `date(2024)` after importing from `datetime` | The native checker names the missing month and day. The valid positional and keyword forms both build. |
| `Date(2024, 1, 2).strftime(format=...)` with `date` imported as `Date` | The checker keeps the original positional-only signature through the alias. VM parity covers user-defined `__index__` arguments. |
| `numpy.zeros()` and `numpy.empty()` | The installed-package checker validates the required shape argument for these NumPy 2.x extension functions. |
| A NumPy shape supplied as an annotated `numpy.int64` or `numpy.ndarray` | The checker accepts the integer scalar and array shape forms and the repair executes with pinned NumPy. |
| `httpx.Request("GET", "https://example.test")` | The bundled signature accepts the valid positional form. The suite covers missing arguments and exposes the constructed request's URL as `httpx.URL`. |
| `Headers.get(key, default)` | The checker preserves the header value type and accounts for the supplied default, including `None` and non-string values. |
| `dict.get(key, default=0)` | The checker reports that the built-in default parameter is positional-only. The positional repair runs under CPython. |
| `let (key, value) = ("size", 1, True)` | The native checker rejects the known tuple length at the binding. |
| Annotated or starred tuple targets | The checker rejects known arity mismatches and multiple stars at one level. The repairs exercise nested targets and ordinary iterator unpacking. |
| `add(*(1, "2"))` and spreads from fixed tuple bindings | The native checker checks the number and types of the expanded arguments, including a call through a union of callable values. |
| `add(1, **{"number": 2})` | The checker reports a duplicate argument. The VM rejects the collision when the mapping contents are determined at runtime. |
| Bound methods, callable instances and methods on a union | Known signatures are used for missing parameters, expanded keywords and variadic argument types. |
| An unknown method on the result of `sqlalchemy.create_engine("sqlite://")` with the authored `.dty` | The checker resolves the class shape through the factory return type and rejects the unknown method. |
| `attrs.asdict()` or `attrs.fields()` without the required argument | The repairs use `@define` on a `plain class` so attrs owns the generated constructor and slots. They run against pinned attrs and check the returned values. |
| `greet("Ada", name="Ada")` | The diagnostic names the parameter that receives two values. |
| `with ready:` where `ready` is a `bool` | The checker reports the missing context-manager protocol. |
| Synchronous and asynchronous context managers | The checker distinguishes the protocols. VM parity tests cover cleanup if target assignment or a later manager's entry fails. |

The suite checks, builds and byte-compiles every repair. Selected repairs
marked `# run: offline` execute in a temporary project. They can check
HTTP request and response objects in memory without sending requests.
The built-in standard-library contracts and NumPy's recovered
extension signatures cover selected APIs. Broader standard-library checking
uses `--with-ty`. Runtime-dependent spreads, partial or dynamic Python types,
and values that depend on runtime data remain subject to runtime behavior.
NumPy also enforces additional shape rules at runtime, including the
rejection of boolean dimensions.
