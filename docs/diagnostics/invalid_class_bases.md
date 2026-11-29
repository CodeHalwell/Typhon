# tyc::invalid_class_bases

A class statement whose list of bases CPython rejects when the class is
created.

## Example

```typhon
plain class Child(Parent):   # error: `Parent` is defined further down
    pass

plain class Parent:
    pass

interface Shape(Shape):      # error: it lists itself as a base
    def area(self) -> float

plain class A:
    pass
plain class B(A):
    pass
plain class C(A, B):         # error: no consistent method resolution order
    pass

plain class D(A, A):         # error: `A` is listed twice
    pass

plain class Box[T](object):  # error: no consistent method resolution order
    pass
```

## Why

Each of these fails the moment the module is imported:

- a base list is evaluated when the `class` statement runs, so a base defined
  further down the module (or the class itself) raises `NameError`;
- a base listed twice raises `TypeError: duplicate base class`;
- bases that cannot be put in one method resolution order raise
  `TypeError: Cannot create a consistent method resolution order (MRO)`. A
  subclass must come before its own bases (`C(B, A)`, not `C(A, B)`), and a
  generic class gets an implicit `Generic` base after its others, which an
  explicit `object` cannot precede;
- a literal in place of a class (`class C(5):`) raises `TypeError`.

Only what is certain from the module itself is reported: a base imported from
another module, a module with `from … import *`, or a name a function rebinds
through `global` is left alone.

## Fix

Define (or import) a base above the classes that use it, list each base once
and subclasses before their bases, and drop an explicit `object` from a
generic class.
