#!/usr/bin/env python3
"""Exercise the compile-fail runner's handling of unsuccessful checks."""

import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "compile_fail", Path(__file__).with_name("test-compile-fail.py")
)
runner = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = runner
spec.loader.exec_module(runner)

TYPE_ERROR = "tyc::type_mismatch\n\n  × expected int\n"


class RunnerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        override = patch.object(runner, "ROOT", root)
        override.start()
        self.addCleanup(override.stop)
        fixture = root / "core" / "wrong-type.ty"
        fixture.parent.mkdir()
        fixture.write_text(
            "# expect: tyc::type_mismatch\n"
            "# message: expected int\n"
            "def demo() -> None:\n"
            "# fix marker is scoped to the next statement\n"
            '    # fix-json: "let number: int = 1\\nprint(number)"\n'
            '    let number: int = "bad"\n',
            encoding="utf-8",
        )
        self.case = runner.read_case(fixture)

    def simulate(
        self,
        negative=(1, TYPE_ERROR),
        repair=(0, ""),
        emit=True,
        source="pass\n",
        helper=None,
    ):
        # Only fake tyc. Exercise real byte-compilation and execution.
        run = subprocess.run

        def compiler(args, *, cwd, env, timeout, **kwargs):
            self.assertNotIn("TYC_SKIP_CHECK", env)
            if args[0] != "tyc":
                return run(args, cwd=cwd, env=env, timeout=timeout, **kwargs)
            project = Path(cwd)
            text = (project / "src" / "main.ty").read_text(encoding="utf-8")
            if text == self.case.invalid:
                if negative is None:
                    raise subprocess.TimeoutExpired(args, timeout)
                status, output = negative
            else:
                self.assertEqual(text, self.case.repaired)
                status, output = repair
                if args[1] == "build" and emit:
                    (project / "build").mkdir()
                    (project / "build" / "main.py").write_text(source, encoding="utf-8")
                    if helper is not None:
                        (project / "build" / "helper.py").write_text(
                            helper, encoding="utf-8"
                        )
            return subprocess.CompletedProcess(args, status, "", output)

        with patch.object(runner.subprocess, "run", side_effect=compiler):
            return runner.run_case(self.case, "tyc", None, 4)

    def test_rejected_program_and_fresh_repair_succeed(self):
        self.assertIn(
            "    let number: int = 1\n    print(number)\n", self.case.repaired
        )
        with patch.dict("os.environ", {"TYC_SKIP_CHECK": "1"}):
            self.assertEqual(self.simulate(), "")

    def test_status_and_error_codes_are_both_required(self):
        cases = (
            ((0, TYPE_ERROR), "got exit 0"),
            ((101, TYPE_ERROR), "got exit 101"),
            ((1, TYPE_ERROR.replace("×", "⚠")), "got exit 1 and {}"),
            (
                (1, TYPE_ERROR.replace("type_mismatch", "missing_argument")),
                "missing_argument",
            ),
            ((1, TYPE_ERROR + TYPE_ERROR), "'tyc::type_mismatch': 2"),
            (None, "exceeded 4s"),
        )
        for negative, expected in cases:
            with self.subTest(negative=negative):
                self.assertIn(expected, self.simulate(negative=negative))

    def test_source_excerpt_cannot_supply_the_expected_message(self):
        output = (
            "tyc::type_mismatch\n\n  × another issue\n  2 │ # message: expected int\n"
        )
        self.assertIn("missing diagnostic text", self.simulate(negative=(1, output)))

    def test_expected_type_error_cannot_hide_missing_dependency_signatures(self):
        for noun in ("dependency", "dependencies"):
            with self.subTest(noun=noun):
                output = (
                    f"error: declared {noun} could not be introspected: sqlalchemy\n"
                    + TYPE_ERROR
                )
                error = self.simulate(negative=(1, output))
                self.assertIn("dependency introspection failed", error)

    def test_repair_must_pass_and_emit_python(self):
        self.assertIn("repaired check", self.simulate(repair=(1, TYPE_ERROR)))
        self.assertIn("no emitted build/main.py", self.simulate(emit=False))

    def test_byte_compiles_the_entry_and_unimported_helpers(self):
        for file in ("source", "helper"):
            with self.subTest(file=file):
                error = self.simulate(**{file: "return 42\n"})
                self.assertIn("repaired byte-compile", error)
                self.assertIn("SyntaxError", error)

    def test_only_marked_repairs_run_and_assertions_remain_enabled(self):
        body = 'assert False, "broken repair"\n'
        self.assertEqual(self.simulate(source=body), "")
        fixture = self.case.path
        fixture.write_text(
            self.case.invalid.replace("def demo", "# run: offline\ndef demo"),
            encoding="utf-8",
        )
        self.case = runner.read_case(fixture)
        with patch.dict("os.environ", {"PYTHONOPTIMIZE": "1"}):
            error = self.simulate(source=body)
            self.assertIn("repaired run", error)
            self.assertIn("AssertionError: broken repair", error)
        self.assertEqual(
            self.simulate(
                source="import helper\nassert helper.value == 1\n", helper="value = 1\n"
            ),
            "",
        )

    def test_invalid_execution_directives_are_rejected(self):
        for group, value, problem in (
            ("core", "live", "only supported run directive"),
            ("stubs", "offline", "no runtime implementation"),
        ):
            with self.subTest(group=group):
                path = runner.ROOT / group / self.case.path.name
                path.parent.mkdir(exist_ok=True)
                path.write_text(
                    self.case.invalid.replace("def demo", f"# run: {value}\ndef demo"),
                    encoding="utf-8",
                )
                with self.assertRaisesRegex(ValueError, problem):
                    runner.read_case(path)

    def test_external_error_keeps_its_own_namespace(self):
        log = "error[missing-argument]: Missing argument for parameter `key`\n"
        errors, messages = runner.error_diagnostics(log)
        self.assertEqual(errors, {"ty::missing-argument": 1})
        self.assertIn("parameter `key`", messages)

    def test_metadata_directives_belong_in_the_header(self):
        for directive in (
            "# message: hidden",
            "# expect: tyc::type_mismatch",
            "# dependencies: attrs",
            "# run: offline",
        ):
            with self.subTest(directive=directive):
                self.case.path.write_text(
                    self.case.invalid + directive + "\n", encoding="utf-8"
                )
                with self.assertRaisesRegex(ValueError, "fixture header"):
                    runner.read_case(self.case.path)

    def test_repair_must_contain_source(self):
        self.case.path.write_text(
            '# expect: tyc::type_mismatch\n# fix-json: " "\nlet number: int = "bad"\n',
            encoding="utf-8",
        )
        with self.assertRaisesRegex(ValueError, "replacement source"):
            runner.read_case(self.case.path)

    def test_stdlib_case_must_exercise_the_external_checker(self):
        stdlib = runner.ROOT / "stdlib" / self.case.path.name
        stdlib.parent.mkdir()
        stdlib.write_text(self.case.invalid, encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "stdlib cases must expect ty::"):
            runner.read_case(stdlib)


if __name__ == "__main__":
    unittest.main()
