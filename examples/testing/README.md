# Test the calculator with pytest

Start in the repository root with `tyc` on your path and a Python 3.15 virtual
environment containing pytest active.

```sh
python -m pytest --version
tyc init calculator-demo
cp examples/testing/*.ty calculator-demo/src/
cd calculator-demo
tyc add pytest --dev --no-sync
tyc check
tyc build --no-sync
python -m pytest -q build/test_calculator.py
```

Expect nine passing cases, including division by zero, an empty average and
three parameterized averages. Building both files together puts the tests,
calculator and generated `typhon_runtime` package in the same directory.
The calculator and its tests then share the same `Ok` and `Err` classes.
