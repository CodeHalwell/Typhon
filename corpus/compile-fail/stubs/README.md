# Checking calls against local stubs

These cases use small, hand-written contracts. The harness copies the `.dty`
modules to a fresh project's source directory and checks one example and its
repair at a time. This tier runs entirely offline with the compiler and
the checked-in signatures. [Local signatures](_support/)

The signatures model selected uses of each library. For example, the NumPy
cases use one-dimensional shapes, Redis reads return optional bytes, and the
HTTPX contract lists request keywords explicitly to exercise precedence over
the bundled stub. Each case checks the declared contract only. Other versions,
overloads and configurations of the libraries may accept additional forms.

Run this selection from the repository root with a built compiler. [Harness
guide](../README.md)

```sh
python3 scripts/test-compile-fail.py tyc/target/debug/tyc --filter 'stubs/*'
```
