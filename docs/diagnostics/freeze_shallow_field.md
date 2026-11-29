# tyc::freeze_shallow_field

A warning for a `freeze let` value that is, or holds, an instance of a
`frozen` class with a field of a mutable container type (`list`, `dict`,
`set`, `bytearray`, `deque`, or a type that contains one).

`freeze let` deep-freezes lists, dicts and sets, but it keeps an instance of a
`frozen` class exactly as it is: the instance already refuses field
reassignment, and rebuilding it would change its identity. A list, dict or set
*inside* one of its fields is therefore not frozen, and can still be changed
through the frozen binding.

## Example

```typhon
class Config frozen:
    name: str
    hosts: list[str]

freeze let CONFIG = Config(name="prod", hosts=["a", "b"])

CONFIG.hosts.append("c")    # runs: the list was never frozen
```

```text
Warning: tyc::freeze_shallow_field

  ⚠ `freeze let CONFIG` does not freeze `hosts`: field `hosts: list[str]` of
  │ frozen class `Config` stays mutable
```

The field is found through nested frozen classes (`inner.tags`) and inherited
fields too.

## Why a warning

The program runs, and behaves as it always has; the warning says that a value
declared deeply immutable is not. It never fails a build.

## Fix

Give the field an immutable type, and build the value from one:

```typhon
class Config frozen:
    name: str
    hosts: tuple[str, ...]

freeze let CONFIG = Config(name="prod", hosts=("a", "b"))
```

Use `frozenset[T]` for a set and `Mapping[K, V]` (with a `MappingProxyType`,
or a `frozendict` on a 3.15 target) for a dict.

See also [`tyc::freeze_not_freezable`](./freeze_not_freezable.md), the error for
a `freeze let` value that holds an instance of a class that is not `frozen`.
