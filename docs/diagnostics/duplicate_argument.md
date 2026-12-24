# tyc::duplicate_argument

A call supplied multiple values for the same argument. This includes a
keyword supplied by a literal `**` expansion and an explicit keyword.

```ty
def greet(name: str) -> str:
    return "Hello, " + name

let message = greet("Ada", name="Ada")
```

Pass the parameter once with `greet("Ada")` or `greet(name="Ada")`.
The same argument-binding rule applies to methods and constructors.
