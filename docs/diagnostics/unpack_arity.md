# tyc::unpack_arity

A tuple whose length the checker knows is unpacked into a different number of
targets.

## Example

```typhon
def main() -> None:
    let (a, b) = (1, 2, 3)          # error: 3 elements, 2 targets
    for name, score in [("ann", 3, True)]:
        print(name, score)          # error: 3 elements, 2 targets
```

```text
Error: tyc::unpack_arity

  × cannot unpack a tuple of 3 element(s) into 2 target(s)
  help: give one target per element, or collect the rest with a starred
        target (`a, *rest = ...`)
```

## Why

CPython raises `ValueError: too many values to unpack` (or `not enough values
to unpack`) on the line, every time it runs. The check fires only when the
length is certain: a fixed-length `tuple[A, B, C]` or a tuple literal. A
`tuple[int, ...]`, a list or another iterable of unknown length is not checked.

A starred target takes the rest: `a, *rest = (1, 2, 3)` is fine, and
`a, b, c, *rest = (1, 2)` is reported, since it needs at least three elements.

## Fix

Match the targets to the tuple, or collect the rest with a starred target:

```typhon
let (a, b, c) = (1, 2, 3)
let (first, *rest) = (1, 2, 3)
```

The typed form `let (a: int, b: int) = t` is not checked by this
diagnostic.
