# Compile-fail examples

These examples show errors the toolchain should catch during `tyc check` and
`tyc build`. Each source file contains a small repair that must pass both
commands. The harness requires exit status 1 and the exact expected error
codes for the rejected form. For the repair, it requires exit status 0,
a fresh `build/main.py` and successful byte-compilation of every emitted
Python module. Repairs marked `# run: offline` must also run successfully
with assertions enabled. A crash, timeout, unexpected error or rejected
repair fails the suite.

## Run the suite

Run the suite from the repository root with a built compiler and Python
3.13 or later.

```sh
python3.13 scripts/test-compile-fail.py tyc/target/debug/tyc
```

The default tier runs core language examples and local `.dty` contracts
offline. Use `--filter '*missing*'` to run only cases whose paths match a glob.

| Tier | Source of type information |
|---|---|
| `offline` | Typhon syntax, builtins, compiler-bundled signatures, and local `.dty` signatures in `stubs/_support/`. |
| `stdlib` | The stdlib typeshed shipped with Astral ty, invoked through `tyc check --with-ty` and `tyc build --with-ty`. |
| `installed` | Native checks against pinned Python distributions, using recovered signatures or the compiler's bundled contracts. |
| `all` | All three tiers. CI runs this selection. |

For the full suite, create a Python 3.13 environment:

```sh
python3.13 -m venv .venv-compile-fail
. .venv-compile-fail/bin/activate
python -m pip install ty==1.5.0 -r corpus/compile-fail/installed/requirements.txt
python scripts/test-compile-fail.py tyc/target/debug/tyc --tier all \
    --dependency-python "$VIRTUAL_ENV/bin/python"
```

The installed tier imports pinned dependencies for signature inspection.
It runs one case at a time to keep simultaneous package imports from
exhausting the compiler's introspection timeout. `--jobs` controls the
offline and standard-library workers. When the installed tier is selected,
the harness uses `--dependency-python` for both byte-compilation and execution.

## Add a case

```python
# expect: tyc::type_mismatch
# message: expected `int`, found `str`

# fix: let retries: int = 3
let retries: int = "three"
```

- Put the expected codes on the first line, followed by any other metadata
  before the first blank line. For two distinct errors, list
  both codes separated by a comma. Repeat a code if it must occur twice.
- Use `# message:` for a stable fragment such as the required parameter name.
- Place `# fix:` immediately before the faulty line. The harness inherits the
  indentation of that line. Use `# fix-json:` followed by a JSON string to
  replace a line with several statements. Supply replacement source in
  either form.
- In `installed/`, add a `# dependencies:` line to the header with the
  distribution names from [requirements.txt](installed/requirements.txt).
- Add `# run: offline` to the header only for a self-contained repair that
  can run in an empty temporary project. Use assertions to check the result.
  Leave it off examples that need a service, network access or credentials.
  Local `.dty` cases always stop after byte-compilation because they provide
  signatures without implementations.
- Keep each fault narrow. The repair helps distinguish a genuine check
  from rejection caused by setup, a missing import, or another statement.

Cases use `tyc::…` for compiler diagnostics and `ty::…` for errors from
Astral ty. [Current coverage boundaries](coverage.md)
