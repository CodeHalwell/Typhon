//! End-to-end integration tests for the `tyc` CLI binary.
//!
//! Each test invokes the real `tyc` binary via `std::process::Command` using the
//! `CARGO_BIN_EXE_tyc` path that Cargo injects automatically for integration
//! test targets.  This validates that all CLI commands and their argument wiring
//! work correctly when called from the outside, not just as library functions.

use std::path::Path;
use std::process::Command;

// ── helpers ───────────────────────────────────────────────────────────────────

fn tyc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tyc"))
}

/// Write a minimal `typhon.toml` + `src/main.ty` under `dir`.
fn scaffold(dir: &Path, src_content: &str) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("typhon.toml"),
        "[project]\nname = \"test\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
    )
    .unwrap();
    std::fs::write(dir.join("src").join("main.ty"), src_content).unwrap();
}

// ── tyc init ─────────────────────────────────────────────────────────────────

#[test]
fn init_creates_project_structure() {
    let tmp = tempfile::tempdir().unwrap();
    let status = tyc()
        .args(["init", "myapp", "--dir"])
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(status.success(), "tyc init should succeed");
    // `tyc init NAME --dir DIR` scaffolds into `DIR/NAME/`, matching
    // `cargo new` / `bun init NAME` / `uv init NAME` semantics.
    let project = tmp.path().join("myapp");
    assert!(
        project.join("typhon.toml").exists(),
        "typhon.toml missing in named subdirectory"
    );
    assert!(
        project.join("src").join("main.ty").exists(),
        "src/main.ty missing in named subdirectory"
    );
    assert!(
        project.join("tests").is_dir(),
        "tests/ dir missing in named subdirectory"
    );
}

#[test]
fn init_embeds_project_name_in_toml() {
    let tmp = tempfile::tempdir().unwrap();
    tyc()
        .args(["init", "coolproject", "--dir"])
        .arg(tmp.path())
        .status()
        .unwrap();
    let toml = std::fs::read_to_string(tmp.path().join("coolproject").join("typhon.toml")).unwrap();
    assert!(
        toml.contains("coolproject"),
        "project name not present in typhon.toml"
    );
}

#[test]
fn init_rejects_existing_toml() {
    let tmp = tempfile::tempdir().unwrap();
    // First init must succeed.
    tyc()
        .args(["init", "proj", "--dir"])
        .arg(tmp.path())
        .status()
        .unwrap();
    // Second init on the same dir must fail.
    let status = tyc()
        .args(["init", "proj", "--dir"])
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "re-init of an existing project should fail"
    );
}

// ── tyc check ────────────────────────────────────────────────────────────────

#[test]
fn check_passes_on_valid_source() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("ok.ty"), "let x: int = 42\n").unwrap();
    let status = tyc().arg("check").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "tyc check should pass on valid source");
}

#[test]
fn check_fails_on_type_error() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("bad.ty"), "let x: int = \"hello\"\n").unwrap();
    let status = tyc().arg("check").arg(tmp.path()).status().unwrap();
    assert!(
        !status.success(),
        "tyc check should fail on a type mismatch"
    );
}

#[test]
fn check_passes_nullable_annotation() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("nullable.ty"), "let x: str? = None\n").unwrap();
    let status = tyc().arg("check").arg(tmp.path()).status().unwrap();
    assert!(
        status.success(),
        "tyc check should accept T? (nullable) annotations"
    );
}

#[test]
fn dict_get_two_arg_narrows_to_v() {
    // FINDINGS #71: `d.get(k, default)` where `default: V` must narrow
    // from `V | None` to `V`. With a V-incompatible default the result
    // widens to `V | type(default)`. The one-arg form stays nullable.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("dict_get.ty"),
        "def main() -> None:\n    \
            let d: dict[str, int] = {\"a\": 1}\n    \
            let x: int = d.get(\"a\", 0)\n    \
            let y: int | str = d.get(\"a\", \"fallback\")\n    \
            let z: int | None = d.get(\"a\")\n    \
            print(x, y, z)\n",
    )
    .unwrap();
    let status = tyc().arg("check").arg(tmp.path()).status().unwrap();
    assert!(
        status.success(),
        "tyc check should narrow dict.get(k, default) to V (or V | type(default))"
    );
}

#[test]
fn dict_get_default_kwarg_narrows_to_v() {
    // Follow-up to #71: the kwarg form `d.get(k, default=…)` must
    // narrow the same way as the positional form. Without this, users
    // writing the more-readable kwarg call would silently get the
    // nullable signature and a confusing `int | None` mismatch.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("dict_get_kwarg.ty"),
        "def main() -> None:\n    \
            let d: dict[str, int] = {\"a\": 1}\n    \
            let x: int = d.get(\"a\", default=0)\n    \
            let y: int | str = d.get(\"a\", default=\"fallback\")\n    \
            print(x, y)\n",
    )
    .unwrap();
    let status = tyc().arg("check").arg(tmp.path()).status().unwrap();
    assert!(
        status.success(),
        "tyc check should narrow dict.get(k, default=…) the same as the positional form"
    );
}

#[test]
fn dict_get_two_arg_mismatched_default_still_rejects_non_nullable_target() {
    // FINDINGS #71 follow-up: if the default's type can't fit the target
    // annotation, the union widening must still surface as a mismatch.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("dict_get_bad.ty"),
        "def main() -> None:\n    \
            let d: dict[str, int] = {\"a\": 1}\n    \
            let z: int = d.get(\"a\", \"wrong\")\n    \
            print(z)\n",
    )
    .unwrap();
    let status = tyc().arg("check").arg(tmp.path()).status().unwrap();
    assert!(
        !status.success(),
        "tyc check should still reject a default whose type doesn't fit the annotation"
    );
}

#[test]
fn duplicate_class_emits_diagnostic() {
    // FINDINGS #77: two `class Foo:` declarations in the same module must
    // surface as `tyc::duplicate_class` rather than silently shadowing.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("dup.ty"),
        "class Foo:\n    a: int\n\nclass Foo:\n    b: str\n\ndef main() -> None:\n    print(\"ok\")\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        !out.status.success(),
        "expected duplicate_class to fail check"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let combined = format!("{stderr}{stdout}");
    assert!(
        combined.contains("tyc::duplicate_class"),
        "expected tyc::duplicate_class in output, got: {combined}"
    );
}

#[test]
fn impl_unknown_class_emits_diagnostic() {
    // FINDINGS #78: `impl UnknownClass:` for a class that doesn't exist
    // must fire `tyc::impl_unknown_class` rather than emitting dead code.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("imp.ty"),
        "impl UnknownClass:\n    def hello(self) -> None:\n        print(\"hi\")\n\n\
            def main() -> None:\n    print(\"ok\")\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        !out.status.success(),
        "expected impl_unknown_class to fail check"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::impl_unknown_class"),
        "expected tyc::impl_unknown_class in output, got: {combined}"
    );
}

#[test]
fn impl_alias_sealed_union_diagnostics_point_at_real_source() {
    // B15: distributing `impl Alias:` over a sealed union (`type X = A | B`)
    // byte-duplicates the impl body once per variant in the preprocessed
    // buffer, pushing the 2nd…Nth blocks *past the real source's EOF*.
    // Before the fix, the diagnostic for the second variant rendered at a
    // synthetic line number greater than the file's real line count.
    //
    // This asserts (a) every rendered `[file:line:col]` location lands on a
    // line that actually exists in the source, and (b) the per-variant
    // diagnostics resolve to the single, real `return` member line the
    // user wrote — never a line past EOF.
    let tmp = tempfile::tempdir().unwrap();
    let src = "type TreeAlias = Leaf | Node\n\
               \n\
               class Leaf:\n\
               \x20\x20\x20\x20value: int\n\
               \n\
               class Node:\n\
               \x20\x20\x20\x20left: int\n\
               \x20\x20\x20\x20right: int\n\
               \n\
               impl TreeAlias:\n\
               \x20\x20\x20\x20def total(self) -> int:\n\
               \x20\x20\x20\x20\x20\x20\x20\x20return self.nonexistent_field + 1\n";
    let real_line_count = src.lines().count();
    // The user-written impl body member (`return …`) is the 12th line.
    let body_line = 12usize;
    let path = tmp.path().join("tree.ty");
    std::fs::write(&path, src).unwrap();

    let out = tyc().arg("check").arg(&path).output().unwrap();
    assert!(
        !out.status.success(),
        "expected the bogus-attribute check to fail"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::attribute_not_found"),
        "expected attribute_not_found, got:\n{combined}"
    );
    // Both variants must be reported (one diagnostic each for Leaf/Node).
    assert!(
        combined.contains("on `Leaf`") && combined.contains("on `Node`"),
        "expected a diagnostic for each union variant, got:\n{combined}"
    );

    // Parse every `tree.ty:<line>:<col>` location from the rendered output
    // and assert none exceeds the real source's line count.
    let mut saw_location = false;
    for cap in combined.split("tree.ty:").skip(1) {
        let digits: String = cap.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        saw_location = true;
        let line: usize = digits.parse().unwrap();
        assert!(
            line <= real_line_count,
            "B15: diagnostic reported line {line}, past the source's real \
             {real_line_count} lines:\n{combined}"
        );
        // The distributed impl body collapses to the single real member
        // line the user authored.
        assert_eq!(
            line, body_line,
            "B15: per-variant diagnostic should resolve to the real impl \
             member line {body_line}, got {line}:\n{combined}"
        );
    }
    assert!(
        saw_location,
        "expected at least one `tree.ty:<line>:<col>` location, got:\n{combined}"
    );
}

#[test]
fn impl_generic_alias_sealed_union_diagnostics_point_at_real_source() {
    // B15 generic case: distributing a GENERIC `impl[T] Tree[T]:` over a
    // sealed union (`type Tree[T] = Leaf[T] | Branch[T]`) byte-duplicates
    // the impl body once per variant. The sanitised headers carry the
    // `[T]` arg on the name (`impl Leaf[T]:` / `impl Branch[T]:`), so the
    // `impl `/`impl[` recognition in both the check-driver gating and the
    // B15 remap must accept the generic form. Before the fix, the second
    // variant's diagnostic rendered at a synthetic line past the file's
    // real EOF; after, it resolves to the single real impl member line.
    let tmp = tempfile::tempdir().unwrap();
    let src = "class Leaf[T]:\n\
               \x20\x20\x20\x20value: int\n\
               \n\
               class Branch[T]:\n\
               \x20\x20\x20\x20left: int\n\
               \x20\x20\x20\x20right: int\n\
               \n\
               type Tree[T] = Leaf[T] | Branch[T]\n\
               \n\
               impl[T] Tree[T]:\n\
               \x20\x20\x20\x20def total(self) -> int:\n\
               \x20\x20\x20\x20\x20\x20\x20\x20return self.nonexistent_field + 1\n";
    let real_line_count = src.lines().count();
    // The user-written impl body member (`return …`) is the 12th line.
    let body_line = 12usize;
    let path = tmp.path().join("tree.ty");
    std::fs::write(&path, src).unwrap();

    let out = tyc().arg("check").arg(&path).output().unwrap();
    assert!(
        !out.status.success(),
        "expected the bogus-attribute check to fail"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::attribute_not_found"),
        "expected attribute_not_found, got:\n{combined}"
    );
    // Both variants must be reported (one diagnostic each for Leaf/Branch).
    assert!(
        combined.contains("on `Leaf`") && combined.contains("on `Branch`"),
        "expected a diagnostic for each union variant, got:\n{combined}"
    );

    let mut saw_location = false;
    for cap in combined.split("tree.ty:").skip(1) {
        let digits: String = cap.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        saw_location = true;
        let line: usize = digits.parse().unwrap();
        assert!(
            line <= real_line_count,
            "B15 (generic): diagnostic reported line {line}, past the source's \
             real {real_line_count} lines:\n{combined}"
        );
        assert_eq!(
            line, body_line,
            "B15 (generic): per-variant diagnostic should resolve to the real \
             impl member line {body_line}, got {line}:\n{combined}"
        );
    }
    assert!(
        saw_location,
        "expected at least one `tree.ty:<line>:<col>` location, got:\n{combined}"
    );
}

#[test]
fn real_adjacent_duplicate_impls_report_their_own_lines() {
    // B15 robustness: two GENUINELY-REAL, adjacent `impl A:` / `impl B:`
    // blocks with byte-identical bodies are indistinguishable from a
    // sealed-union distribution by text alone. A diagnostic firing in the
    // SECOND block must report the SECOND block's real source line — it
    // must NOT be collapsed onto the first block (which the distribution
    // remap would wrongly do).
    let tmp = tempfile::tempdir().unwrap();
    // No `type _ = A | B` alias is declared, so neither block is a
    // distribution. Each `total` reads a field the class lacks, firing
    // `attribute_not_found` once per block at its own line.
    let src = "class A:\n\
               \x20\x20\x20\x20a_field: int\n\
               \n\
               class B:\n\
               \x20\x20\x20\x20b_field: int\n\
               \n\
               impl A:\n\
               \x20\x20\x20\x20def total(self) -> int:\n\
               \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n\
               \n\
               impl B:\n\
               \x20\x20\x20\x20def total(self) -> int:\n\
               \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n";
    // `return self.missing` inside `impl A:` is line 9, inside `impl B:`
    // line 13 (1-based). Pre-fix, the second would have collapsed onto
    // the first; the fix keeps them on their own distinct lines.
    let second_block_line = 13usize;
    let first_block_line = 9usize;
    let path = tmp.path().join("dup.ty");
    std::fs::write(&path, src).unwrap();

    let out = tyc().arg("check").arg(&path).output().unwrap();
    assert!(
        !out.status.success(),
        "expected the bogus-attribute check to fail"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::attribute_not_found"),
        "expected attribute_not_found, got:\n{combined}"
    );
    // Collect every reported line number for dup.ty.
    let mut lines: Vec<usize> = Vec::new();
    for cap in combined.split("dup.ty:").skip(1) {
        let digits: String = cap.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<usize>() {
            lines.push(n);
        }
    }
    assert!(
        !lines.is_empty(),
        "expected at least one `dup.ty:<line>:<col>` location, got:\n{combined}"
    );
    // The B-block diagnostic must land on the SECOND block's real line,
    // never remapped onto the first block.
    assert!(
        lines.contains(&second_block_line),
        "B15: the `impl B:` diagnostic must report its real line \
         {second_block_line}, got {lines:?}:\n{combined}"
    );
    // Sanity: both real blocks are reported at their own distinct lines
    // (the bug would collapse the second onto the first).
    assert!(
        lines.contains(&first_block_line),
        "expected the `impl A:` diagnostic at line {first_block_line}, \
         got {lines:?}:\n{combined}"
    );
}

#[test]
fn alias_present_but_real_adjacent_impls_report_their_own_lines() {
    // Finding 1 (B15 edge): the source declares BOTH a sealed-union alias
    // `type Event = A | B` AND manually-written, adjacent `impl A:` /
    // `impl B:` blocks (NOT `impl Event:`) whose bodies are byte-identical
    // and whose names match the alias's variant list in order. The
    // preprocessor did NOT distribute anything here (the user wrote the
    // per-variant impls themselves), so its recorded
    // `impl_distributed_lines` is empty. The OLD diagnostic remap
    // re-derived the distributed set from the text and — unable to tell
    // this apart from a real distribution — wrongly collapsed the `impl B:`
    // diagnostic onto `impl A:`. Threading the recorded metadata closes the
    // edge: the `impl B:` diagnostic must report B's OWN real line.
    let tmp = tempfile::tempdir().unwrap();
    let src = "type Event = A | B\n\
               \n\
               class A:\n\
               \x20\x20\x20\x20a_field: int\n\
               \n\
               class B:\n\
               \x20\x20\x20\x20b_field: int\n\
               \n\
               impl A:\n\
               \x20\x20\x20\x20def total(self) -> int:\n\
               \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n\
               \n\
               impl B:\n\
               \x20\x20\x20\x20def total(self) -> int:\n\
               \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n";
    // `return self.missing` inside `impl A:` is line 11, inside `impl B:`
    // line 15 (1-based).
    let first_block_line = 11usize;
    let second_block_line = 15usize;
    let path = tmp.path().join("edge.ty");
    std::fs::write(&path, src).unwrap();

    let out = tyc().arg("check").arg(&path).output().unwrap();
    assert!(
        !out.status.success(),
        "expected the bogus-attribute check to fail"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::attribute_not_found"),
        "expected attribute_not_found, got:\n{combined}"
    );
    let mut lines: Vec<usize> = Vec::new();
    for cap in combined.split("edge.ty:").skip(1) {
        let digits: String = cap.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<usize>() {
            lines.push(n);
        }
    }
    assert!(
        !lines.is_empty(),
        "expected at least one `edge.ty:<line>:<col>` location, got:\n{combined}"
    );
    // The `impl B:` diagnostic must land on B's own real line, NOT be
    // collapsed onto the first block by the text re-derivation.
    assert!(
        lines.contains(&second_block_line),
        "Finding 1: the `impl B:` diagnostic must report its real line \
         {second_block_line}, got {lines:?}:\n{combined}"
    );
    assert!(
        lines.contains(&first_block_line),
        "expected the `impl A:` diagnostic at line {first_block_line}, \
         got {lines:?}:\n{combined}"
    );
}

#[test]
fn cyclic_type_alias_emits_diagnostic() {
    // FINDINGS #81: `type A = B; type B = A` forms a cycle. No concrete
    // type can ever satisfy it; reject at check time instead of letting
    // Python's lazy alias evaluation defer the error indefinitely.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("cyc.ty"),
        "type A = B\ntype B = A\n\ndef main() -> None:\n    print(\"ok\")\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        !out.status.success(),
        "expected cyclic_type_alias to fail check"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::cyclic_type_alias"),
        "expected tyc::cyclic_type_alias in output, got: {combined}"
    );
}

#[test]
fn async_without_await_emits_warning() {
    // FINDINGS #83: an `async def` body that never `await`s should fire
    // a `tyc::async_without_await` warning. The warning must not block
    // a check from succeeding (it's an advisory, not an error).
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("quiet.ty"),
        "async def quiet() -> int:\n    return 1\n\n\
            def main() -> None:\n    print(\"ok\")\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        out.status.success(),
        "async_without_await is a warning; check should still succeed"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::async_without_await"),
        "expected tyc::async_without_await in output, got: {combined}"
    );
}

#[test]
fn async_with_await_does_not_warn() {
    // Negative case: an `async def` that actually `await`s something must
    // not produce the warning. Use `asyncio.sleep(0)` so we have an
    // `await` site without a second `async def` that would itself fire
    // `async_without_await`.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("awaits.ty"),
        "import asyncio\n\n\
            async def outer() -> int:\n    \
                await asyncio.sleep(0)\n    \
                return 1\n\n\
            def main() -> None:\n    print(\"ok\")\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(out.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !combined.contains("tyc::async_without_await"),
        "did not expect tyc::async_without_await for a body that awaits, got: {combined}"
    );
}

#[test]
fn question_op_on_bare_async_call_fires_missing_await() {
    // `inner(n)?` where `inner` is an `async def` desugars to
    // `__typhon_q_0__ = inner(n)`; without an `await` the `.value` read
    // lands on the coroutine at runtime. The check must reject it (the
    // documented idiom is `await inner(n)?`) instead of silently
    // miscompiling — even though the enclosing function is itself `async`.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("q.ty"),
        "import asyncio\n\n\
            async def inner(n: int) -> Result[int, str]:\n    \
                await asyncio.sleep(0)\n    return Ok(n)\n\n\
            async def outer(n: int) -> Result[int, str]:\n    \
                let v: int = inner(n)?\n    return Ok(v + 1)\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success(), "bare async `?` must fail the check");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        combined.contains("tyc::missing_await"),
        "expected tyc::missing_await on bare async `?`, got: {combined}"
    );
}

#[test]
fn question_op_on_awaited_async_call_is_clean() {
    // Negative case: the documented `await inner(n)?` idiom must keep
    // checking clean (the `inside_await` guard exempts it).
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("q.ty"),
        "import asyncio\n\n\
            async def inner(n: int) -> Result[int, str]:\n    \
                await asyncio.sleep(0)\n    return Ok(n)\n\n\
            async def outer(n: int) -> Result[int, str]:\n    \
                let v: int = await inner(n)?\n    return Ok(v + 1)\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "await inner(n)? must check clean, got: {combined}"
    );
    assert!(
        !combined.contains("tyc::missing_await"),
        "did not expect missing_await on the awaited form, got: {combined}"
    );
}

#[test]
fn await_on_stored_asyncio_task_unwraps_to_value() {
    // A `go work() -> t` handle parked in an explicitly-annotated
    // `list[asyncio.Task[int]]` and awaited in a loop must unwrap to `int`,
    // not stay typed as `Task[int]` (which fired `tyc::type_mismatch`).
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("t.ty"),
        "import asyncio\n\n\
            async def work(n: int) -> int:\n    \
                await asyncio.sleep(0)\n    return n * n\n\n\
            async def run() -> int:\n    \
                mut tasks: list[asyncio.Task[int]] = []\n    \
                go work(3) -> t\n    tasks.append(t)\n    \
                mut total: int = 0\n    \
                for task in tasks:\n        \
                    let r: int = await task\n        total = total + r\n    \
                return total\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "await on a stored asyncio.Task[int] must type as int, got: {combined}"
    );
}

#[test]
fn vm_run_lowers_extension_calls_in_imported_package_modules() {
    // docs/reviews/release-readiness-review-2026-09-30.md §5 follow-up: an
    // `extend str` declared in a package submodule (`catalogue/text.ty`)
    // must be lowered (1) in the entry module importing it by dotted name
    // and (2) inside a sibling module of the package that reaches it with
    // a relative import — both ran under `tyc build` + CPython but raised
    // `AttributeError: 'str' object has no attribute 'slug'` under
    // `tyc run`, which skipped dotted modules and never merged an imported
    // module's own cross-module extensions.
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    let pkg = src.join("catalogue");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"u\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
    )
    .unwrap();
    std::fs::write(pkg.join("__init__.ty"), "pub *\n").unwrap();
    std::fs::write(
        pkg.join("text.ty"),
        "extend str:\n    def slug(self) -> str:\n        return self.lower().replace(\" \", \"-\")\n\n\
            pub def describe(n: int) -> str:\n    return f\"Item {n}\"\n",
    )
    .unwrap();
    std::fs::write(
        pkg.join("store.ty"),
        "from .text import describe\n\n\
            pub def summary(ns: list[int]) -> str:\n    \
                return \", \".join([describe(n).slug() for n in ns])\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "from catalogue import summary\nfrom catalogue.text import describe\n\n\
            def main() -> None:\n    \
                print(describe(7).slug())\n    \
                print(summary([1, 2]))\n\n\
            if __name__ == \"__main__\":\n    main()\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "tyc run must lower package-module extension calls, got: {combined}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("item-7\n"),
        "entry-module receiver: {combined}"
    );
    assert!(
        stdout.contains("item-1, item-2"),
        "imported-module receiver: {combined}"
    );
}

#[test]
fn vm_run_lowers_extension_calls_reached_through_a_from_dot_import() {
    // PR #488 review: `from . import text` binds the *submodule*, and its
    // extensions must reach the importing module's rewrite — the scan used
    // to resolve the package facade instead and left `text.describe(n).slug()`
    // as a native attribute access.
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    let pkg = src.join("catalogue");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"u\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
    )
    .unwrap();
    std::fs::write(pkg.join("__init__.ty"), "pub *\n").unwrap();
    std::fs::write(
        pkg.join("text.ty"),
        "extend str:\n    def slug(self) -> str:\n        return self.lower().replace(\" \", \"-\")\n\n\
            pub def describe(n: int) -> str:\n    return f\"Item {n}\"\n",
    )
    .unwrap();
    std::fs::write(
        pkg.join("store.ty"),
        "from . import text\n\n\
            pub def summary(ns: list[int]) -> str:\n    \
                return \", \".join([text.describe(n).slug() for n in ns])\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "from catalogue.store import summary\n\n\
            def main() -> None:\n    print(summary([1, 2]))\n\n\
            if __name__ == \"__main__\":\n    main()\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "tyc run must succeed, got: {combined}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("item-1, item-2"),
        "from-dot import receiver: {combined}"
    );
}

#[test]
fn vm_run_resolves_siblings_and_binds_sealed_union_alias() {
    // Two regressions in one project: (1) the `tyc run` gating check must
    // resolve sibling modules (not check `main.ty` in isolation, which fired
    // a false `unknown_module` + knock-on `missing_return`); and (2) the VM
    // must bind an imported `pub type` sealed-union alias as a module
    // attribute (else `from shapes import AB` raised `AttributeError`).
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"u\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
    )
    .unwrap();
    std::fs::write(
        src.join("shapes.ty"),
        "pub class A frozen:\n    v: int\n\n\
            pub class B frozen:\n    v: int\n\n\
            pub type AB = A | B\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "from shapes import A, AB, B\n\n\
            def pick(x: AB) -> int:\n    \
                match x:\n        \
                    case A(v):\n            return v\n        \
                    case B(v):\n            return v * 2\n\n\
            def main() -> None:\n    print(pick(A(v=21)))\n\n\
            if __name__ == \"__main__\":\n    main()\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "tyc run on a sibling-importing project must succeed, got: {combined}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("21"),
        "expected `21` on stdout, got: {combined}"
    );
}

#[test]
fn tyc_run_falls_back_to_the_compiled_path_for_an_unmodelled_attribute() {
    // The import scan only sees module names. `json` is modelled, but the
    // VM's model of it has no `detect_encoding`, so without an
    // attribute-level scan this program died with `AttributeError` under the
    // VM while the compiled path ran it. (`re` no longer serves as the
    // example: any `re` import now takes the compiled path, W5-13.) The scan asks the VM what each modelled module exports
    // and sends a program reading anything else down the compiled path,
    // naming the `module.attr` in the note.
    let project = tempfile::tempdir().unwrap();
    let script = project.path().join("uses_detect_encoding.ty");
    std::fs::write(
        &script,
        "import json\n\n\
         def main() -> None:\n    \
             print(json.detect_encoding(b\"{}\"))\n    \
             print(json.dumps([\"bbb\"]))\n\n\
         main()\n",
    )
    .unwrap();

    let out = tyc().arg("run").arg(&script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tyc run must fall back rather than fail:\n{stderr}{stdout}"
    );
    assert!(
        stdout.contains("bbb"),
        "the program must actually run:\n{stderr}{stdout}"
    );
    assert!(
        stderr.contains("`json.detect_encoding` is not modelled by the in-process VM"),
        "the fallback must name the missing attribute:\n{stderr}"
    );

    // `--no-fallback` still refuses: the VM's own AttributeError surfaces.
    let strict = tyc()
        .arg("run")
        .arg("--no-fallback")
        .arg(&script)
        .output()
        .unwrap();
    let strict_err = String::from_utf8_lossy(&strict.stderr);
    assert!(
        !strict.status.success() && strict_err.contains("AttributeError"),
        "--no-fallback must surface the VM's AttributeError:\n{strict_err}"
    );

    // An attribute the VM does export keeps the program in the VM.
    let plain = project.path().join("uses_dumps.ty");
    std::fs::write(
        &plain,
        "import json\n\ndef main() -> None:\n    print(json.dumps({\"a\": 1}))\n\nmain()\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(&plain).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("not modelled"),
        "a modelled-attribute program must stay in the VM:\n{stderr}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("{\"a\": 1}"),
        "{stderr}"
    );
}

#[test]
fn tyc_run_falls_back_to_the_compiled_path_for_an_unmodelled_module() {
    // The VM models a documented subset of the stdlib. `tyc run` is
    // contractually a drop-in for `tyc build` + CPython, so a program
    // importing something outside that subset must run, not die with
    // `ModuleNotFoundError` on code the compiled path handles.
    let project = tempfile::tempdir().unwrap();
    let script = project.path().join("uses_sqlite.ty");
    std::fs::write(
        &script,
        "import sqlite3\n\n\
         def main() -> None:\n    \
             with sqlite3.connect(\":memory:\") as conn:\n        \
                 let cur = conn.cursor()\n        \
                 cur.execute(\"CREATE TABLE t (x INTEGER)\")\n        \
                 cur.execute(\"INSERT INTO t VALUES (42)\")\n        \
                 for row in cur.execute(\"SELECT x FROM t\"):\n            \
                     print(row[0])\n\n\
         main()\n",
    )
    .unwrap();

    let out = tyc().arg("run").arg(&script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tyc run must fall back rather than fail:\n{stderr}{stdout}"
    );
    assert!(
        stdout.contains("42"),
        "the program must actually run:\n{stderr}{stdout}"
    );
    assert!(
        stderr.contains("not modelled by the in-process VM"),
        "the fallback must say why it happened:\n{stderr}"
    );

    // `--no-fallback` keeps the VM's own failure, for a hermetic run or to
    // find out whether the VM covers a program's imports.
    let strict = tyc()
        .arg("run")
        .arg("--no-fallback")
        .arg(&script)
        .output()
        .unwrap();
    let strict_err = String::from_utf8_lossy(&strict.stderr);
    assert!(
        strict_err.contains("No module named 'sqlite3'"),
        "--no-fallback must surface the VM's ModuleNotFoundError:\n{strict_err}"
    );

    // A program whose imports the VM *does* model must not be diverted.
    let plain = project.path().join("plain.ty");
    std::fs::write(
        &plain,
        "import json\n\ndef main() -> None:\n    print(json.dumps({\"a\": 1}))\n\nmain()\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(&plain).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("not modelled"),
        "a modelled-import program must stay in the VM:\n{stderr}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("{\"a\": 1}"),
        "{stderr}"
    );
}

#[test]
fn vm_binds_module_dunders_like_cpython() {
    // CPython gives every module its own `__name__`, `__doc__` and
    // `__file__`. The VM bound `__name__` only on the entry module, so an
    // imported sibling saw the entry's `"__main__"` and its
    // `if __name__ == "__main__":` block ran under `tyc run` but not after
    // `tyc build` — and `__doc__` was missing everywhere.
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"u\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
    )
    .unwrap();
    std::fs::write(
        src.join("sib.ty"),
        "\"\"\"Sibling doc.\"\"\"\n\n\
         print(\"sib\", __name__)\n\
         if __name__ == \"__main__\":\n    print(\"SHOULD NOT RUN\")\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "\"\"\"Main doc.\"\"\"\n\
         import sib\n\n\
         print(\"main\", __name__, __doc__, sib.__doc__, sib.__name__)\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "tyc run must succeed, got: {combined}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("sib sib\n"),
        "an imported module's `__name__` is its own module name, got: {combined}"
    );
    assert!(
        !stdout.contains("SHOULD NOT RUN"),
        "an imported module's main-guard must stay shut, got: {combined}"
    );
    assert!(
        stdout.contains("main __main__ Main doc. Sibling doc. sib"),
        "module dunders must match CPython, got: {combined}"
    );
}

#[test]
fn pub_enum_parses_checks_and_exports() {
    // `pub enum` must parse (it was a hard parse error), check clean, and
    // contribute its name to the synthesised `__all__`.
    let project = tempfile::tempdir().unwrap();
    scaffold(
        project.path(),
        "pub enum Species:\n    CAT\n    DOG\n    BIRD\n\n\
            def describe(s: Species) -> str:\n    return s.name\n\n\
            def main() -> None:\n    print(describe(Species.DOG))\n",
    );
    let check = tyc().arg("check").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&check.stderr),
        String::from_utf8_lossy(&check.stdout)
    );
    assert!(
        check.status.success(),
        "pub enum must check clean: {combined}"
    );

    let build = tyc().arg("build").arg(project.path()).output().unwrap();
    assert!(build.status.success(), "pub enum must build");
    let main_py = std::fs::read_to_string(project.path().join("build").join("main.py")).unwrap();
    assert!(
        main_py.contains("\"Species\""),
        "Species must appear in __all__, got:\n{main_py}"
    );
}

#[test]
fn vm_run_binds_forward_declared_sealed_union_alias() {
    // A `pub type AB = A | B` declared *above* its variant classes (a
    // forward reference the checker accepts) must still bind the real value
    // for `from shapes import AB` — the eager bind falls back to a name
    // placeholder, corrected by the post-body resolution pass before the
    // module's attributes are snapshotted. Regression for the Codex review
    // on PR #187. (The import itself fails if the binding is missing. The
    // test used to also print `isinstance(A(v=1), AB)`, which CPython
    // rejects with `TypeError` and is now `tyc::alias_not_a_class`.)
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"u\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
    )
    .unwrap();
    std::fs::write(
        src.join("shapes.ty"),
        "pub type AB = A | B\n\n\
            pub class A frozen:\n    v: int\n\n\
            pub class B frozen:\n    v: int\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "from shapes import A, AB, B\n\n\
            def pick(x: AB) -> int:\n    \
                match x:\n        \
                    case A(v):\n            return v\n        \
                    case B(v):\n            return v * 2\n\n\
            def main() -> None:\n    \
                print(pick(B(v=10)))\n\n\
            if __name__ == \"__main__\":\n    main()\n",
    )
    .unwrap();
    let out = tyc().arg("run").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "run with a forward-declared imported alias must succeed: {combined}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("20"), "expected `20`, got: {combined}");
}

#[test]
fn user_defined_task_type_is_not_await_unwrapped() {
    // The await-unwrap for `Task[T]` / `Future[T]` is keyed on the bare
    // name, so it must be suppressed when the project defines its own
    // (non-awaitable) class of that name — otherwise `await t` would falsely
    // type as the inner type. Regression for the Codex review on PR #187.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("t.ty"),
        "class Task[T]:\n    payload: T\n\n\
            async def use(t: Task[int]) -> int:\n    \
                let r: int = await t\n    return r\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !out.status.success(),
        "awaiting a user-defined (non-awaitable) Task must not type-check"
    );
    assert!(
        combined.contains("tyc::type_mismatch"),
        "expected tyc::type_mismatch, got: {combined}"
    );
}

// ── tyc fmt ──────────────────────────────────────────────────────────────────

#[test]
fn fmt_check_passes_on_already_formatted_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("x.ty"), "let x: int = 1\n").unwrap();
    let status = tyc()
        .args(["fmt", "--check"])
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "tyc fmt --check should succeed when no changes needed"
    );
}

#[test]
fn fmt_check_fails_on_unformatted_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("y.ty"), "def f():\n\tpass\n").unwrap();
    let status = tyc()
        .args(["fmt", "--check"])
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "tyc fmt --check should fail when a file would be reformatted"
    );
}

#[test]
fn fmt_rewrites_tab_indentation_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("z.ty");
    std::fs::write(&path, "def f():\n\tpass\n").unwrap();
    let status = tyc().arg("fmt").arg(&path).status().unwrap();
    assert!(status.success(), "tyc fmt should succeed");
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(
        content.contains("    pass"),
        "tab indentation should be rewritten to spaces"
    );
}

// ── tyc build ────────────────────────────────────────────────────────────────

#[test]
fn build_produces_py_file_from_simple_source() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "let greeting: str = \"hello\"\n");
    let status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "tyc build should succeed");
    assert!(
        tmp.path().join("build").join("main.py").exists(),
        "build/main.py should be emitted"
    );
}

/// A flat source root is not a package, so a sibling import emits as
/// absolute: `python build/main.py` puts `build/` on `sys.path`, and the
/// relative form would fail there with "attempted relative import with no
/// known parent package" — while the VM resolves it, splitting the two
/// surfaces on a layout `tyc check` accepts.
#[test]
fn build_flattens_relative_imports_in_a_flat_source_root() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "from .models import Point\n\ndef main() -> None:\n    print(Point(x=1, y=2))\n\nmain()\n",
    );
    std::fs::write(
        tmp.path().join("src").join("models.ty"),
        "pub class Point:\n    x: int\n    y: int\n",
    )
    .unwrap();
    let status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "tyc build should succeed");
    let emitted = std::fs::read_to_string(tmp.path().join("build").join("main.py")).unwrap();
    assert!(
        emitted.contains("from models import Point"),
        "sibling import should emit absolute, got:\n{emitted}"
    );
    assert!(
        !emitted.contains("from .models"),
        "the relative form must not survive:\n{emitted}"
    );
}

/// `tyc run --compile <file>` stages the script into a temp scaffold, so
/// without a label the user is pointed at `/tmp/tyc-script-…/src/main.ty`
/// for a diagnostic in a file they can see right there.
#[test]
fn single_file_compile_reports_the_user_s_own_path() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("scriptish.ty");
    std::fs::write(&script, "let x: int = \"not an int\"\n").unwrap();
    let out = tyc()
        .arg("run")
        .arg("--compile")
        .arg("--temp")
        .arg(&script)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("scriptish.ty"),
        "diagnostics should name the script, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("tyc-script-"),
        "the temp scaffold path must not leak into diagnostics:\n{stderr}"
    );
}

#[test]
fn implicit_class_methods_bind_the_class_once() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("hooks.ty");
    std::fs::write(
        &script,
        r#"plain class Parent:
    pass

impl Parent:
    def __init_subclass__(cls: object) -> None:
        super().__init_subclass__()
        print("called", cls.__name__)

    def __class_getitem__(cls: object, key: str) -> None:
        print(cls.__name__, key)

Parent.__init_subclass__()
Parent.__class_getitem__("item")

plain class Child(Parent):
    pass

Child.__class_getitem__("inherited")
"#,
    )
    .unwrap();
    for mode in ["--no-fallback", "--compile"] {
        let out = tyc().args(["run", mode]).arg(&script).output().unwrap();
        assert!(
            out.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .collect::<Vec<_>>(),
            [
                "called Parent",
                "Parent item",
                "called Child",
                "Child inherited"
            ],
            "{mode}"
        );
    }
}

#[test]
fn single_file_compile_follows_flat_relative_imports() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("models.ty"),
        "pub def label() -> str:\n    return 'ok'\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("helper.ty"),
        "from .models import label\npub def show() -> None:\n    print(label())\n",
    )
    .unwrap();
    let script = tmp.path().join("run.ty");
    std::fs::write(&script, "from .helper import show\nshow()\n").unwrap();
    let out = tyc()
        .args(["run", "--compile"])
        .arg(&script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}

#[test]
fn single_file_compile_preserves_a_sibling_named_main() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("main.ty"),
        "pub def message() -> str:\n    return \"from main\"\n",
    )
    .unwrap();
    let script = tmp.path().join("script.ty");
    std::fs::write(&script, "from main import message\nprint(message())\n").unwrap();
    let out = tyc()
        .args(["run", "--compile"])
        .arg(script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "from main");
}

#[test]
fn single_file_compile_follows_imports_from_a_package_and_labels_their_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let package = tmp.path().join("greetings");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("__init__.ty"),
        "from helper import text\npub def greet() -> str:\n    return text()\n",
    )
    .unwrap();
    let script = tmp.path().join("script.ty");
    std::fs::write(&script, "from greetings import greet\nprint(greet())\n").unwrap();
    let helper = tmp.path().join("helper.ty");
    std::fs::write(&helper, "pub def text() -> str:\n    return \"hello\"\n").unwrap();
    let run = || {
        tyc()
            .args(["run", "--compile"])
            .arg(&script)
            .output()
            .unwrap()
    };
    let out = run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");

    std::fs::write(&helper, "pub def text() -> str:\n    return 42\n").unwrap();
    let out = run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("helper.ty"), "{stderr}");
    assert!(!stderr.contains("tyc-script-"), "{stderr}");
}

/// A bare `.ty` file that imports a sibling is a program the VM runs on its
/// own — the import scan must not read `helper` as an unmodelled external
/// module and send it down the compiled path, which used to stage only the
/// entry and then fail on the very import the VM resolves.
#[test]
fn run_resolves_sibling_modules_beside_a_bare_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("helper.ty"),
        "pub def greet(name: str) -> str:\n    return f\"hi {name}\"\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("prog.ty"),
        "from helper import greet\n\ndef main() -> None:\n    print(greet(\"ada\"))\n\nmain()\n",
    )
    .unwrap();
    let out = tyc()
        .arg("run")
        .arg(tmp.path().join("prog.ty"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("hi ada"),
        "sibling import should just run:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("not modelled"),
        "a sibling module is not an unmodelled import:\n{stderr}"
    );
}

/// `--temp` builds into a scratch directory outside the project, which the
/// output confinement check has to allow — it exists to stop a checked-out
/// tree redirecting the *default* `out`, not to veto a destination the
/// caller named.
#[test]
fn run_compile_temp_builds_outside_the_project_root() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "def main() -> None:\n    print(\"temp ok\")\n\nmain()\n",
    );
    let out = tyc()
        .arg("run")
        .arg("--compile")
        .arg("--temp")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("temp ok"),
        "--temp should build and run:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("outside"),
        "the scratch build directory must not be refused:\n{stderr}"
    );
}

#[test]
fn check_mode_does_not_create_the_output_directory() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "def main() -> None:\n    print(\"hi\")\n\nmain()\n",
    );
    let out = tyc()
        .arg("build")
        .arg("--check")
        .arg("--out")
        .arg("newdir")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    // `--check` reports on stderr, leaving stdout for the program's output.
    let reported = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        reported.contains("would write"),
        "--check should report what it would write:\n{reported}"
    );
    assert!(
        !tmp.path().join("newdir").exists(),
        "--check must not create the output directory"
    );
    // The same invocation without `--check` still creates it.
    tyc()
        .arg("build")
        .arg("--out")
        .arg("newdir")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    assert!(
        tmp.path().join("newdir").join("main.py").is_file(),
        "a real build still writes into the output directory"
    );
}

#[test]
fn a_basemodel_string_literal_does_not_pull_in_pydantic() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "def main() -> None:\n    let banner: str = \"BaseModel\"\n    # BaseModel here too\n    print(banner)\n\nmain()\n",
    );
    tyc()
        .arg("build")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    let manifest = std::fs::read_to_string(tmp.path().join("pyproject.toml")).unwrap_or_default();
    assert!(
        !manifest.contains("pydantic"),
        "a string literal must not add pydantic as a dependency:\n{manifest}"
    );
}

#[test]
fn run_scans_an_adjacent_package_for_unmodelled_imports() {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        tmp.path().join("app.ty"),
        "from pkg.store import name\n\n\ndef main() -> None:\n    print(name())\n\n\nmain()\n",
    )
    .unwrap();
    std::fs::write(pkg.join("__init__.ty"), "").unwrap();
    // `sqlite3` is not modelled by the VM, so the run has to compile.
    std::fs::write(
        pkg.join("store.ty"),
        "import sqlite3\n\n\ndef name() -> str:\n    return sqlite3.version if False else \"store\"\n",
    )
    .unwrap();
    let out = tyc()
        .arg("run")
        .arg(tmp.path().join("app.ty"))
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("store"),
        "the package's unmodelled import should send the run down the compiled path:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("sqlite3"),
        "the fallback should name the import it could not model:\n{stderr}"
    );
}

#[test]
fn vm_imports_a_submodule_through_its_package() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "from pkg import store\nfrom pkg.inner import deep\n\n\ndef main() -> None:\n    print(store.name(), deep.value())\n    try:\n        from pkg import nope\n    except ImportError as e:\n        print(\"ImportError\", str(e)[:44])\n\n\nmain()\n",
    );
    let pkg = tmp.path().join("src").join("pkg");
    std::fs::create_dir_all(pkg.join("inner")).unwrap();
    std::fs::write(pkg.join("__init__.ty"), "").unwrap();
    std::fs::write(
        pkg.join("store.ty"),
        "def name() -> str:\n    return \"store\"\n",
    )
    .unwrap();
    std::fs::write(pkg.join("inner").join("__init__.ty"), "").unwrap();
    std::fs::write(
        pkg.join("inner").join("deep.ty"),
        "def value() -> int:\n    return 7\n",
    )
    .unwrap();
    let out = tyc()
        .arg("run")
        .arg("--no-fallback")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("store 7"),
        "`from pkg import submodule` should load the submodule:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("ImportError cannot import name 'nope' from 'pkg'"),
        "a name the package does not have is an ImportError, not an AttributeError:\n{stdout}"
    );
}

#[test]
fn fmt_round_trips_the_corpus_shapes_it_used_to_corrupt() {
    // End-to-end, through the real binary (so the `ruff format` wrap is in
    // play, unlike the crate-level tests which disable it):
    //
    //   * a `freeze let` bound to a multi-line string must survive
    //     formatting — it used to come back with the desugaring's
    //     `__typhon_freeze__(` baked in and no longer parse;
    //   * a multi-line `with`-chain using `?` must be accepted — the
    //     formatter used to reject source `tyc check` accepts;
    //   * formatting must converge in one pass, and the program must still
    //     run to the same output afterwards.
    let tmp = tempfile::tempdir().unwrap();
    let source = concat!(
        "freeze let BANNER = \"\"\"\n",
        "hi ) there\n",
        "\"\"\"\n",
        "\n",
        "\n",
        "def pair(a: Result[str, str], b: Result[str, str]) -> Result[str, str]:\n",
        "    with x = a?,\n",
        "         y = b?:\n",
        "        return Ok(x + y)\n",
        "    else err:\n",
        "        return Err(err)\n",
        "\n",
        "\n",
        "def main() -> None:\n",
        "    print(BANNER.strip(), pair(Ok(\"a\"), Ok(\"b\")))\n",
        "\n",
        "\n",
        "main()\n",
    );
    scaffold(tmp.path(), source);
    let entry = tmp.path().join("src").join("main.ty");

    let before = tyc()
        .arg("run")
        .arg("--no-fallback")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    let before_out = String::from_utf8_lossy(&before.stdout).into_owned();
    assert!(
        before_out.contains("hi ) there"),
        "the unformatted program should run: {before_out}"
    );

    let fmt1 = tyc().arg("fmt").arg(&entry).output().unwrap();
    assert!(
        fmt1.status.success(),
        "tyc fmt rejected source tyc check accepts:\n{}",
        String::from_utf8_lossy(&fmt1.stderr)
    );
    let pass1 = std::fs::read_to_string(&entry).unwrap();
    assert!(
        !pass1.contains("__typhon_freeze__"),
        "the freeze desugaring leaked into the formatted source:\n{pass1}"
    );

    // Convergence: a second pass must be a no-op, and `--check` must agree.
    let fmt2 = tyc().arg("fmt").arg(&entry).output().unwrap();
    assert!(fmt2.status.success(), "second fmt pass failed");
    assert_eq!(
        pass1,
        std::fs::read_to_string(&entry).unwrap(),
        "tyc fmt is not idempotent on this file"
    );
    let check = tyc()
        .arg("fmt")
        .arg("--check")
        .arg(&entry)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "tyc fmt --check should pass on already-formatted source:\n{}",
        String::from_utf8_lossy(&check.stderr)
    );

    // And meaning is preserved.
    let after = tyc()
        .arg("run")
        .arg("--no-fallback")
        .arg(tmp.path())
        .env("TYC_NO_SYNC", "1")
        .output()
        .unwrap();
    assert_eq!(
        before_out,
        String::from_utf8_lossy(&after.stdout),
        "formatting changed the program's output"
    );
}

#[test]
fn fmt_reports_a_broken_file_and_still_formats_the_rest() {
    // One unparseable file must not stop the walk: `tyc fmt <dir>` used to
    // bail out at the first failure, leaving the tree half-formatted with
    // no record of what it never reached.
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "def main() -> None:\n    print(1)\n\n\nmain()\n",
    );
    let src = tmp.path().join("src");
    // Sorts before `main.ty`, so it is visited first.
    std::fs::write(src.join("aa_broken.ty"), "def f(:\n").unwrap();
    std::fs::write(src.join("zz_messy.ty"), "def g():\n\tpass\n").unwrap();

    let out = tyc().arg("fmt").arg(&src).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "an unformattable file must still fail the run"
    );
    assert!(
        stderr.contains("1 file could not be formatted"),
        "the failure should be counted and named:\n{stderr}"
    );
    let messy = std::fs::read_to_string(src.join("zz_messy.ty")).unwrap();
    assert!(
        messy.contains("    pass"),
        "the file after the broken one must still be formatted, got {messy:?}"
    );
}

#[test]
fn diagnostics_in_one_file_keep_their_own_source() {
    // The renderer sanitised the FIRST diagnostic of a file and lent that
    // buffer to every other one in the group. Diagnostics grouped by file
    // do not all carry the same buffer: most are remapped onto the
    // original `.ty` text, but any that isn't still carries the
    // preprocessed one. Lending that to a remapped diagnostic renders its
    // original-coordinate span against preprocessed text — which put a
    // `tyc::type_mismatch` two lines off, inside a comment, under a line
    // reading `dict[str, object] | None` where the source says `?`.
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("k.ty");
    std::fs::write(
        &file,
        concat!(
            "class E:\n",        // 1
            "    status: int\n", // 2
            "\n",                // 3
            "\n",                // 4
            "class SDK:\n",      // 5
            "    url: str\n",    // 6
            "\n",                // 7
            "\n",                // 8
            "impl SDK:\n",       // 9
            // The `?` here lengthens the preprocessed line by six bytes,
            // which is what drags every later span out of alignment.
            "    def req(self, body: dict[str, object]?) -> Result[dict[str, object], E]:\n", // 10
            "        # a comment\n",                                                          // 11
            "        if body is None:\n",                                                     // 12
            "            return Ok({\"a\": 1})\n", // 13  <- the mismatch
            "        return Err(E(status=404))\n", // 14
            "\n",                                  // 15
            "\n",                                  // 16
            "def main() -> None:\n",               // 17
            "    let u: int = 1\n",                // 18
            "    match u:\n",                      // 19
            "        case int(u): print(u)\n",     // 20
        ),
    )
    .unwrap();

    let out = tyc().arg("check").arg(&file).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let block = stderr
        .split("type mismatch")
        .nth(1)
        .unwrap_or_else(|| panic!("expected a type mismatch:\n{stderr}"));
    let anchor = block
        .lines()
        .find(|l| l.contains("╭─["))
        .unwrap_or_else(|| panic!("no anchor line:\n{stderr}"));
    assert!(
        anchor.contains("k.ty:13:"),
        "the mismatch is on line 13; got {anchor}\n{stderr}"
    );
    // And the rendered listing is the user's source, not the lowering.
    assert!(
        !stderr.contains("dict[str, object] | None"),
        "the preprocessed form leaked into the listing:\n{stderr}"
    );
    assert!(
        !stderr.contains("__typhon_impl_"),
        "the impl lowering leaked into the listing:\n{stderr}"
    );
}

#[test]
fn build_fails_on_type_error() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "let x: int = \"wrong type\"\n");
    let status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(
        !status.success(),
        "tyc build should fail when there is a type mismatch"
    );
}

/// A `plain class` (or a `class!` with its own `__init__`) is called with
/// that `__init__`'s arguments, not its annotated fields.
#[test]
fn check_accepts_init_arguments_that_differ_from_the_fields() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "plain class E(Exception):\n    code: int\n    def __init__(self, msg: str, code: int) -> None:\n        super().__init__(msg)\n        self.code = code\n\
         plain class Box[T]:\n    item: T\n    def __init__(self, label: str, item: T) -> None:\n        self.item = item\n\
         class! R:\n    n: int\n    def __init__(self, s: str) -> None:\n        self.n = len(s)\n\
         e = E(\"boom\", 3)\nb = Box(\"lbl\", 5)\nb2 = Box[int](\"lbl\", 5)\nr = R(\"abc\")\nprint(e.code, b.item, b2.item, r.n)\n",
    );
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        out.status.success(),
        "constructor arguments were checked against the fields:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A type parameter pinned by the binding's annotation is checked against
/// the `__init__` parameter it appears in.
#[test]
fn check_pins_init_type_parameters_from_the_annotation() {
    for (call, ok) in [("Box(\"ok\", 1)", true), ("Box(\"ok\", \"bad\")", false)] {
        let tmp = tempfile::tempdir().unwrap();
        scaffold(
            tmp.path(),
            &format!(
                "plain class Box[T]:\n    item: T\n    def __init__(self, label: str, item: T) -> None:\n        self.item = item\n\
                 let b: Box[int] = {call}\nprint(b)\n"
            ),
        );
        let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "`{call}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// ...and those arguments are checked against that `__init__`'s types.
#[test]
fn check_rejects_arguments_that_do_not_match_init() {
    for call in [
        "E(1, 3)",
        "E(msg=\"a\", code=\"b\")",
        "R(5)",
        "R(\"a\", k=\"x\")",
        "Box[int](\"lbl\", \"bad\")",
        "Box[int](5, 1)",
        "Box[int](label=5, item=1)",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        scaffold(
            tmp.path(),
            &format!(
                "plain class E:\n    code: int\n    def __init__(self, msg: str, code: int) -> None:\n        self.code = code\n\
                 class! R:\n    n: int\n    def __init__(self, s: str, *, k: int = 0) -> None:\n        self.n = len(s)\n\
                 plain class Box[T]:\n    item: T\n    def __init__(self, label: str, item: T) -> None:\n        self.item = item\n\
                 x = {call}\nprint(x)\n"
            ),
        );
        let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
        assert!(!out.status.success(), "`{call}` should not type-check");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("type mismatch"),
            "`{call}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn check_types_variadic_init_arguments() {
    let header = "plain class Box[T]:\n    items: list[T]\n    def __init__(self, *items: T, **named: T) -> None:\n        self.items = list(items)\n\
                  plain class Tag:\n    def __init__(self, label: str, *rest: int, **extra: str) -> None:\n        pass\n";
    for call in [
        "let x: Box[int] = Box(\"bad\")",
        "let x: Box[int] = Box(1, named=\"bad\")",
        "let x = Box[int](1, \"bad\")",
        "let x = Box[int](k=\"bad\")",
        "let x = Tag(\"a\", \"bad\")",
        "let x = Tag(\"a\", x=1)",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        scaffold(tmp.path(), &format!("{header}{call}\nprint(x)\n"));
        let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
        assert!(!out.status.success(), "`{call}` should not type-check");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("type mismatch"),
            "`{call}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        &format!(
            "{header}let a: Box[int] = Box(1, 2, named=3)\nlet b = Box[int](1, k=2)\nlet c = Tag(\"a\", 1, 2, x=\"s\")\nprint(a, b, c)\n"
        ),
    );
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        out.status.success(),
        "well-typed variadic calls should type-check: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A keyword spelling a positional-only parameter's name lands in
    // `**kwargs`, so it takes the `**kwargs` type, not the parameter's.
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "plain class C:\n    def __init__(self, x: str, /, **kw: int) -> None:\n        pass\n\
         print(C(\"ok\", x=1))\n",
    );
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        out.status.success(),
        "`x=` should reach `**kw`: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // ...which leaves the positional-only `x` itself unfilled.
    for call in ["C(x=1)", "f(x=1)"] {
        let tmp = tempfile::tempdir().unwrap();
        scaffold(
            tmp.path(),
            &format!(
                "plain class C:\n    def __init__(self, x: str, /, **kw: int) -> None:\n        pass\n\
                 def f(x: str, /, **kw: int) -> None:\n    pass\n\
                 print({call})\n"
            ),
        );
        let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
        assert!(!out.status.success(), "`{call}` should not type-check");
    }
}

#[test]
fn check_rejects_calls_that_do_not_fit_the_init_arity() {
    for call in [
        "E()",
        "E(\"a\", 1, 2)",
        "E(\"a\", 1, nope=3)",
        "R()",
        "R(\"a\", 1)",
        "Box[int]()",
        "Box[int](\"lbl\", 1, 2)",
        "Box[int](label=\"lbl\", item=1)",
        "Box(\"lbl\")",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        scaffold(
            tmp.path(),
            &format!(
                "plain class E:\n    code: int\n    def __init__(self, msg: str, code: int) -> None:\n        self.code = code\n\
                 class! R:\n    n: int\n    def __init__(self, s: str, *, k: int = 0) -> None:\n        self.n = len(s)\n\
                 plain class Box[T]:\n    item: T\n    def __init__(self, label: str, item: T, /) -> None:\n        self.item = item\n\
                 x = {call}\nprint(x)\n"
            ),
        );
        let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
        assert!(!out.status.success(), "`{call}` should not type-check");
    }
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "plain class E:\n    code: int\n    def __init__(self, msg: str, code: int = 0, *rest: int, **kw: int) -> None:\n        self.code = code\n\
         class! R:\n    n: int\n    def __init__(self, s: str, *, k: int = 0) -> None:\n        self.n = len(s)\n\
         plain class Box[T]:\n    item: T\n    def __init__(self, label: str, item: T, /) -> None:\n        self.item = item\n\
         let args = [1, 2]\n\
         print(E(\"a\"), E(\"a\", 1, 2, 3, z=4), E(msg=\"a\"), E(\"a\", *args))\n\
         print(R(\"a\"), R(s=\"a\", k=2), Box[int](\"l\", 1), Box(\"l\", 1))\n",
    );
    let out = tyc().arg("check").arg(tmp.path()).output().unwrap();
    assert!(
        out.status.success(),
        "calls that fit `__init__` should type-check: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn build_emits_dataclass_decorator_for_class() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "class Point:\n    x: int\n    y: int\n");
    let status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "build should succeed for a plain class");
    let out = std::fs::read_to_string(tmp.path().join("build").join("main.py")).unwrap();
    assert!(
        out.contains("@dataclasses.dataclass"),
        "class should be emitted as a @dataclasses.dataclass"
    );
}

#[test]
fn build_emits_typhon_runtime_when_result_used() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "def f() -> Ok[int]:\n    return Ok(1)\n");
    tyc().arg("build").arg(tmp.path()).status().unwrap();
    let runtime_pkg = tmp.path().join("build").join("typhon_runtime");
    assert!(
        runtime_pkg.join("__init__.py").exists(),
        "typhon_runtime/__init__.py should be emitted when Ok/Err/Result are used"
    );
    assert!(
        runtime_pkg.join("tasks.py").exists(),
        "typhon_runtime/tasks.py should be emitted"
    );
    assert!(
        runtime_pkg.join("lazy.py").exists(),
        "typhon_runtime/lazy.py should be emitted"
    );
}

// ── tyc trace ────────────────────────────────────────────────────────────────

#[test]
fn trace_exits_zero_with_no_input() {
    // `tyc trace` with no path argument reads stdin — close it explicitly
    // so the test gets EOF immediately instead of hanging forever when the
    // harness runs with an inherited pipe that never closes (detached
    // shells, some CI runners).
    let status = tyc()
        .arg("trace")
        .stdin(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tyc trace should exit 0 with no input");
}

#[test]
fn trace_passes_through_non_frame_lines() {
    // A traceback with no `.py` file references should be printed unchanged.
    let dir = tempfile::tempdir().unwrap();
    let tb_path = dir.path().join("tb.txt");
    std::fs::write(
        &tb_path,
        "Traceback (most recent call last):\nValueError: oops\n",
    )
    .unwrap();
    let out = tyc().arg("trace").arg(&tb_path).output().unwrap();
    assert!(out.status.success(), "tyc trace should succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Traceback"),
        "header line should be preserved; got: {stdout}"
    );
    assert!(
        stdout.contains("ValueError"),
        "exception line should be preserved; got: {stdout}"
    );
}

#[test]
fn trace_rewrites_frame_with_map_file() {
    // Build a real project so `tyc build` emits a `.py.map` sidecar, then
    // feed a synthetic traceback pointing at the emitted `.py` to
    // `tyc trace` and verify the path is rewritten to the `.ty` source.
    //
    // Use two annotated-assignment statements. The emitter prepends a
    // `from __future__ import annotations` header to every built module
    // (so self-referencing class annotations don't NameError at import),
    // so Python lines 2 and 3 map to ty lines 1 and 2 respectively.
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "x: int = 1\ny: str = \"hello\"\n");
    let build_status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(
        build_status.success(),
        "build should succeed before trace test"
    );

    let py_path = tmp.path().join("build").join("main.py");
    let map_path = tmp
        .path()
        .join("build")
        .join(".sourcemaps")
        .join("main.py.map");
    assert!(py_path.exists(), "main.py should exist after build");
    assert!(map_path.exists(), "main.py.map should exist after build");

    // Write a synthetic traceback referencing line 3 of the built .py file
    // (the second user-visible statement, after the future-import header).
    // The v2 source map should remap that back to ty line 2.
    let tb = format!(
        "Traceback (most recent call last):\n  File \"{}\", line 3, in <module>\n    y: str = \"hello\"\n",
        py_path.display()
    );
    let tb_path = tmp.path().join("tb.txt");
    std::fs::write(&tb_path, &tb).unwrap();

    let out = tyc().arg("trace").arg(&tb_path).output().unwrap();
    assert!(out.status.success(), "tyc trace should succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("main.ty"),
        "trace should rewrite .py path to .ty; got: {stdout}"
    );
    assert!(
        stdout.contains("line 2"),
        "line number should be preserved; got: {stdout}"
    );
    assert!(
        !stdout.contains("main.py\""),
        ".py path should be replaced; got: {stdout}"
    );
}

// ── tyc profile ───────────────────────────────────────────────────────────────

#[test]
fn profile_instruments_scaffolded_project() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "def greet() -> str:\n    return \"hello\"\n");
    let status = tyc().arg("profile").arg(tmp.path()).status().unwrap();
    assert!(
        status.success(),
        "tyc profile should succeed on a valid project"
    );
    assert!(
        tmp.path().join("build").join("typhon_profile.py").exists(),
        "typhon_profile.py should be dropped into the build dir"
    );
}

#[test]
fn profile_decorates_top_level_functions() {
    let tmp = tempfile::tempdir().unwrap();
    scaffold(tmp.path(), "def greet() -> str:\n    return \"hello\"\n");
    let status = tyc().arg("profile").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "tyc profile should succeed");
    let py = std::fs::read_to_string(tmp.path().join("build").join("main.py")).unwrap();
    assert!(
        py.contains("@__typhon_profile_record"),
        "top-level functions should be decorated with @__typhon_profile_record; got:\n{py}"
    );
}

// ── full pipeline ─────────────────────────────────────────────────────────────

/// Full pipeline smoke test: init → write Phase 3 source → check → build → verify output.
///
/// Exercises: `interface` (→ `Protocol`), sealed union type alias, `@pure`
/// function, and class desugaring — the four key Phase 3 features.
#[test]
fn full_pipeline_phase3_features() {
    let tmp = tempfile::tempdir().unwrap();

    // Scaffold the project via `tyc init`.
    let status = tyc()
        .args(["init", "demo", "--dir"])
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(status.success(), "tyc init failed");

    // Replace the generated main.ty with a Phase 3 feature showcase:
    //   - `interface` declaration (→ Protocol class)
    //   - two concrete classes conforming to the interface
    //   - sealed union type alias (`type AnyGreeter = ...`)
    //   - `@pure` function
    let src = r#"
interface Greeter:
    def greet(self) -> str:
        ...

class EnglishGreeter:
    def greet(self) -> str:
        return "Hello"

class SpanishGreeter:
    def greet(self) -> str:
        return "Hola"

type AnyGreeter = EnglishGreeter | SpanishGreeter

@pure
def double(x: int) -> int:
    return x * 2

let g: Greeter = EnglishGreeter()
let result: int = double(21)
"#;
    let project = tmp.path().join("demo");
    std::fs::write(project.join("src").join("main.ty"), src).unwrap();

    // `tyc check` must pass.
    let status = tyc().arg("check").arg(&project).status().unwrap();
    assert!(status.success(), "tyc check failed on Phase 3 fixture");

    // `tyc build` must succeed and produce main.py.
    let status = tyc().arg("build").arg(&project).status().unwrap();
    assert!(status.success(), "tyc build failed on Phase 3 fixture");

    let py = std::fs::read_to_string(project.join("build").join("main.py")).unwrap();
    assert!(
        py.contains("Protocol"),
        "interface should be emitted as a Protocol class"
    );
    assert!(
        py.contains("@dataclasses.dataclass"),
        "concrete classes should be emitted as dataclasses"
    );
    assert!(
        py.contains("double"),
        "pure function should appear in emitted output"
    );
}

// ── tyc migrate ───────────────────────────────────────────────────────────────

#[test]
fn migrate_rewrites_optional_annotation() {
    let tmp = tempfile::tempdir().unwrap();
    let py_path = tmp.path().join("app.py");
    std::fs::write(
        &py_path,
        "from typing import Optional\n\nname: Optional[str] = None\n",
    )
    .unwrap();

    let status = tyc().arg("migrate").arg(&py_path).status().unwrap();
    assert!(
        status.success(),
        "tyc migrate should succeed on valid Python"
    );

    let ty_path = tmp.path().join("app.ty");
    assert!(ty_path.exists(), "tyc migrate should produce a .ty file");

    let ty_src = std::fs::read_to_string(&ty_path).unwrap();
    assert!(
        ty_src.contains("str?"),
        "Optional[str] should be rewritten to str?; got:\n{ty_src}"
    );
}

#[test]
fn migrate_adds_let_to_module_level_assignment() {
    let tmp = tempfile::tempdir().unwrap();
    let py_path = tmp.path().join("constants.py");
    std::fs::write(&py_path, "PORT: int = 8080\nHOST: str = \"localhost\"\n").unwrap();

    let status = tyc().arg("migrate").arg(&py_path).status().unwrap();
    assert!(status.success(), "tyc migrate should succeed");

    let ty_src = std::fs::read_to_string(tmp.path().join("constants.ty")).unwrap();
    assert!(
        ty_src.contains("let PORT"),
        "module-level annotated assign should gain `let`; got:\n{ty_src}"
    );
    assert!(
        ty_src.contains("let HOST"),
        "module-level annotated assign should gain `let`; got:\n{ty_src}"
    );
}

#[test]
fn migrate_drops_dataclass_decorator() {
    let tmp = tempfile::tempdir().unwrap();
    let py_path = tmp.path().join("model.py");
    std::fs::write(
        &py_path,
        "from dataclasses import dataclass\n\n@dataclass\nclass Point:\n    x: int\n    y: int\n",
    )
    .unwrap();

    let status = tyc().arg("migrate").arg(&py_path).status().unwrap();
    assert!(status.success(), "tyc migrate should succeed");

    let ty_src = std::fs::read_to_string(tmp.path().join("model.ty")).unwrap();
    assert!(
        !ty_src.contains("@dataclass"),
        "dataclass decorator should be removed; got:\n{ty_src}"
    );
    assert!(
        ty_src.contains("class Point"),
        "class declaration should be preserved; got:\n{ty_src}"
    );
}

#[test]
fn migrate_check_mode_writes_to_stdout_not_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let py_path = tmp.path().join("thing.py");
    std::fs::write(&py_path, "x: int = 1\n").unwrap();

    let out = tyc()
        .args(["migrate", "--check"])
        .arg(&py_path)
        .output()
        .unwrap();
    assert!(out.status.success(), "tyc migrate --check should succeed");

    // The .ty file must NOT be written in --check mode.
    assert!(
        !tmp.path().join("thing.ty").exists(),
        "tyc migrate --check must not write a .ty file"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("let x"),
        "migrated source should appear on stdout; got:\n{stdout}"
    );
}

#[test]
fn migrate_missing_path_errors() {
    let status = tyc()
        .arg("migrate")
        .arg("/no/such/path/does/not/exist.py")
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "migrate of a missing path should fail with non-zero exit"
    );
}

// ── tyc check --stubs ─────────────────────────────────────────────────────────

#[test]
fn check_stubs_passes_when_stub_matches_implementation() {
    let tmp = tempfile::tempdir().unwrap();
    // Write a .ty implementation file.
    std::fs::write(
        tmp.path().join("math.ty"),
        "def add(a: int, b: int) -> int:\n    return a + b\n",
    )
    .unwrap();
    // Write a matching .dty stub.
    std::fs::write(
        tmp.path().join("math.dty"),
        "def add(a: int, b: int) -> int: ...\n",
    )
    .unwrap();

    let status = tyc()
        .arg("check")
        .arg("--stubs")
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "check --stubs should pass when stub matches implementation"
    );
}

#[test]
fn check_stubs_fails_when_stub_declares_missing_function() {
    let tmp = tempfile::tempdir().unwrap();
    // Implementation has `add` only.
    std::fs::write(
        tmp.path().join("math.ty"),
        "def add(a: int, b: int) -> int:\n    return a + b\n",
    )
    .unwrap();
    // Stub declares `add` and an extra `sub` that doesn't exist.
    std::fs::write(
        tmp.path().join("math.dty"),
        "def add(a: int, b: int) -> int: ...\ndef sub(a: int, b: int) -> int: ...\n",
    )
    .unwrap();

    let status = tyc()
        .arg("check")
        .arg("--stubs")
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "check --stubs should fail when stub declares a function absent from the implementation"
    );
}

#[test]
fn check_stubs_fails_when_implementation_has_extra_public_function() {
    let tmp = tempfile::tempdir().unwrap();
    // Implementation has both `add` and `mul`; stub only declares `add`.
    std::fs::write(
        tmp.path().join("math.ty"),
        "def add(a: int, b: int) -> int:\n    return a + b\n\ndef mul(a: int, b: int) -> int:\n    return a * b\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("math.dty"),
        "def add(a: int, b: int) -> int: ...\n",
    )
    .unwrap();

    let status = tyc()
        .arg("check")
        .arg("--stubs")
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "check --stubs should fail when implementation has a public function not in the stub"
    );
}

#[test]
fn check_stubs_standalone_dty_without_implementation_passes() {
    // A .dty with no sibling .ty/.py is valid — it may stub an external library.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("external.dty"),
        "def fetch(url: str) -> str: ...\n",
    )
    .unwrap();

    let status = tyc()
        .arg("check")
        .arg("--stubs")
        .arg(tmp.path())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "standalone .dty with no implementation should pass --stubs"
    );
}

// ── source-map accuracy for sugar-expanded constructs ─────────────────────────
//
// `?` and `gather:` emit multiple Python lines from a single Typhon line.  The
// v2 source map records a 1-indexed line number in the expanded preprocessed
// text for each emitted Python line; entries are non-zero for every line.
// These tests build real projects and verify the map structure and `tyc trace`
// behaviour for those constructs.

/// Parse a `.py.map` JSON sidecar and return the `lines` array.  Panics on
/// malformed JSON.
fn parse_map_lines(map_body: &str) -> Vec<u32> {
    let v: serde_json::Value = serde_json::from_str(map_body).expect("valid JSON in .py.map");
    v["lines"]
        .as_array()
        .expect("lines array in .py.map")
        .iter()
        .map(|x| x.as_u64().expect("numeric line entry") as u32)
        .collect()
}

#[test]
fn source_map_question_op_expansion_maps_back_to_original_line() {
    // Build a project whose second statement uses `?` (error propagation).
    // After `expand_question_ops`, that one Typhon line expands to several
    // Python lines.  The v2 source map should record the originating Typhon
    // line for each of those expanded lines.
    //
    // Source layout (line numbers 1-indexed):
    //   1: def parse(s: str) -> Result[int, str]:
    //   2:     let n = try_result(lambda: int(s), lambda e: str(e))?
    //   3:     return Ok(n)
    //
    // The `?` on line 2 expands to ≥3 Python lines; all of them should map
    // back to line 2 (or nearby) of the preprocessed source.
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "\
def parse(s: str) -> Result[int, str]:
    let n = try_result(lambda: int(s), lambda e: str(e))?
    return Ok(n)
",
    );
    let status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "build should succeed for ? operator test");

    let map_path = tmp
        .path()
        .join("build")
        .join(".sourcemaps")
        .join("main.py.map");
    assert!(map_path.exists(), "main.py.map should be emitted");

    let map_body = std::fs::read_to_string(&map_path).unwrap();
    assert!(
        map_body.contains("\"version\":2"),
        "map should be v2 format"
    );
    assert!(
        map_body.contains("\"line_strategy\":\"table\""),
        "map should use table strategy"
    );

    let lines = parse_map_lines(&map_body);
    assert!(!lines.is_empty(), "lines array must not be empty");

    // Value-level assertions. `ty_line >= 1` — which is what every source-map
    // test in this file used to assert — is satisfied by a table of all 1s,
    // so it only ever caught an *absent* map, never a wrong one.
    //
    // Three real invariants are checked instead.
    //
    // 1. The table is monotonically non-decreasing. Emission walks the module
    //    in source order, so for *this* program a later output line can never
    //    originate above an earlier one, and a shuffled or garbage table is
    //    rejected. Note this is a property of the fixture, not of source maps
    //    in general: a `with`-chain copies its `else` body into each binding's
    //    guard, so those output lines legitimately point back "early". Do not
    //    generalise this assertion to a fixture using one.
    for w in lines.windows(2) {
        assert!(
            w[1] >= w[0],
            "source map is not monotonic: {} follows {}",
            w[1],
            w[0]
        );
    }

    // 2. Every value is a real line of the *`.ty` file* — the three-line
    //    program above. Until v1.0.0-alpha.7 the table recorded lines of the
    //    *preprocessed buffer* instead: `tyc-emit` produced
    //    `(out_line -> preprocessed_line)` and nothing composed it with a
    //    `preprocessed_line -> ty_line` map, because none of the text passes
    //    in front of `preprocess` produced one. This table ran to 7 on a
    //    3-line file, so `tyc trace`, `tyc debug --break`, `tyc ty`
    //    re-attribution and `[emit] traceback-remap` all pointed past EOF for
    //    any file using `?`, `gather:`, a `with`-chain, `rescue`, pipes or
    //    typed unpack — which is most idiomatic Typhon. This assertion is what
    //    stops that regressing.
    let ty_line_count = 3;
    for &line in &lines {
        assert!(
            line >= 1 && line <= ty_line_count,
            "source map points at .ty line {line}, but the file has only {ty_line_count} lines \
             — the table is recording preprocessed-buffer lines again"
        );
    }

    // 3. The lines of the `?` expansion all map back to the *single* `.ty`
    //    line they came from (line 2, `let n = try_result(lambda: int(s), lambda e: str(e))?`). Before the fix they
    //    mapped to 3, 4, 5, 6 — four consecutive preprocessed-buffer lines.
    assert!(
        lines.iter().filter(|&&l| l == 2).count() >= 2,
        "the `?` expansion should collapse onto .ty line 2; got {lines:?}"
    );

    // The `?` expansion injects at least three Python lines containing
    // `__typhon_q_` (assignment, isinstance guard, return/unwrap).  Reading
    // the emitted Python and counting those lines is a targeted proxy for
    // "the expansion produced multiple Python lines", and avoids the pitfall
    // of checking for any adjacent duplicate in the whole map (which can be
    // satisfied by unrelated function-header entries).
    let py_path = tmp.path().join("build").join("main.py");
    let py_src = std::fs::read_to_string(&py_path).unwrap();
    let q_expansion_count = py_src.lines().filter(|l| l.contains("__typhon_q_")).count();
    assert!(
        q_expansion_count >= 3,
        "? expansion should produce ≥3 Python lines containing __typhon_q_; got {q_expansion_count}"
    );
}

#[test]
fn source_map_question_op_traceback_rewrite() {
    // End-to-end: build a project with `?`, then feed a synthetic traceback
    // pointing at a Python line inside the expanded block to `tyc trace` and
    // verify the output names `main.ty` (not `main.py`).
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "\
def parse(s: str) -> Result[int, str]:
    let n = try_result(lambda: int(s), lambda e: str(e))?
    return Ok(n)
",
    );
    let build_status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(build_status.success(), "build should succeed");

    let py_path = tmp.path().join("build").join("main.py");
    let map_path = tmp
        .path()
        .join("build")
        .join(".sourcemaps")
        .join("main.py.map");
    assert!(py_path.exists(), "main.py should exist");
    assert!(map_path.exists(), "main.py.map should exist");

    // Scan the emitted Python for a line injected by the `?` expansion
    // (`__typhon_q_N__`) so we don't hardcode a brittle line number.
    let py_src = std::fs::read_to_string(&py_path).unwrap();
    let frame_py_line: u32 = py_src
        .lines()
        .enumerate()
        .find_map(|(i, l)| {
            if l.contains("__typhon_q_") {
                Some((i + 1) as u32)
            } else {
                None
            }
        })
        .expect("emitted Python should contain a __typhon_q_ variable from ? expansion");

    let tb = format!(
        "Traceback (most recent call last):\n  File \"{}\", line {}, in parse\n",
        py_path.display(),
        frame_py_line
    );
    let tb_path = tmp.path().join("tb.txt");
    std::fs::write(&tb_path, &tb).unwrap();

    let out = tyc().arg("trace").arg(&tb_path).output().unwrap();
    assert!(out.status.success(), "tyc trace should succeed");
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(
        stdout.contains("main.ty"),
        "trace should rewrite .py path to .ty source; got: {stdout}"
    );
    assert!(
        !stdout.contains("main.py\""),
        ".py path should be replaced in trace output; got: {stdout}"
    );
    // We don't assert on the exact remapped line number because the `?`
    // expansion shifts lines — the important thing is that the path rewrite worked.
}

#[test]
fn source_map_gather_block_expansion_maps_back_to_original_line() {
    // Build a project with a `gather:` block (which lowers to asyncio.TaskGroup
    // and emits several Python lines from a compact Typhon block).
    // The v2 source map must record a valid Typhon line for every emitted line.
    let tmp = tempfile::tempdir().unwrap();
    scaffold(
        tmp.path(),
        "\
async def fetch_a() -> int:
    return 1

async def fetch_b() -> int:
    return 2

async def load() -> int:
    gather:
        a = fetch_a()
        b = fetch_b()
    return 0
",
    );
    let status = tyc().arg("build").arg(tmp.path()).status().unwrap();
    assert!(status.success(), "build should succeed for gather: test");

    let map_path = tmp
        .path()
        .join("build")
        .join(".sourcemaps")
        .join("main.py.map");
    let map_body = std::fs::read_to_string(&map_path).unwrap();
    let lines = parse_map_lines(&map_body);

    assert!(!lines.is_empty(), "lines array must not be empty");

    // Every map entry must be non-zero (no gap in the table).
    for (py_idx, &ty_line) in lines.iter().enumerate() {
        assert!(
            ty_line >= 1,
            "Python line {} maps to source line 0 — invalid gap in source map",
            py_idx + 1,
        );
    }

    // The `gather:` block lowers to an `async with asyncio.TaskGroup()` header
    // plus one `create_task` call per branch, producing ≥3 Python lines that
    // contain `__typhon_tg_` or `__typhon_gather_`.  Counting those lines is
    // targeted at the gather expansion specifically, unlike checking for any
    // adjacent map duplicate (which fires on blank-line / function-header pairs
    // unrelated to gather).
    let py_path = tmp.path().join("build").join("main.py");
    let py_src = std::fs::read_to_string(&py_path).unwrap();
    let gather_expansion_count = py_src
        .lines()
        .filter(|l| l.contains("__typhon_tg_") || l.contains("__typhon_gather_"))
        .count();
    assert!(
        gather_expansion_count >= 3,
        "gather: expansion should produce ≥3 Python lines with __typhon_tg_/__typhon_gather_; \
         got {gather_expansion_count}"
    );
}

// ── corpus round-trip sweep ───────────────────────────────────────────────────

/// Walk `examples/` and assert that `tyc check` succeeds on every
/// `.ty` source file. Closes roadmap concrete-next-step #1 ("Corpus
/// round-trip sweep") — any change to the type checker, resolver,
/// or analyser that breaks a previously-working example now fails CI
/// immediately rather than being discovered in a manual sweep
/// campaign.
///
/// Failures are collected rather than short-circuited so a single
/// run surfaces the complete breakage list. Files under
/// `examples/testing/` are intentional failure probes and are
/// excluded.
/// Round-trip the curated third-party-Python corpus through `tyc
/// migrate` + `tyc check`. Catches regressions in the migrator's
/// rewrite catalogue (dataclass, Protocol, NewType, generics) and in
/// the checker's handling of the migrator's output. Failures are
/// collected so a single run surfaces the complete list.
///
/// The corpus lives at `stress/third-party-py-corpus/*.py`. Adding a
/// file there automatically extends this sweep — no test-side wiring
/// required.
#[test]
fn third_party_corpus_round_trips_cleanly() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let corpus_dir = manifest_dir.join("../../../stress/third-party-py-corpus");
    let corpus_dir = match corpus_dir.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            eprintln!(
                "skipping third-party corpus sweep: dir not found at {}",
                corpus_dir.display()
            );
            return;
        }
    };
    let mut py_files: Vec<std::path::PathBuf> = std::fs::read_dir(&corpus_dir)
        .expect("read corpus dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "py"))
        .collect();
    py_files.sort();
    assert!(
        !py_files.is_empty(),
        "expected at least one .py file under {}",
        corpus_dir.display()
    );

    let mut failures: Vec<(std::path::PathBuf, String, String)> = Vec::new();
    for py in &py_files {
        // Each fixture goes in its own tempdir so the migrator's
        // sibling `.ty` output and the subsequent `tyc check` run
        // can't cross-contaminate. The `--check` flag prints to
        // stdout so we capture the migrated source explicitly.
        let tmp = tempfile::tempdir().expect("tempdir");
        let target_py = tmp.path().join(py.file_name().unwrap());
        std::fs::copy(py, &target_py).expect("copy fixture");

        let migrate_out = tyc()
            .arg("migrate")
            .arg(&target_py)
            .output()
            .expect("migrate spawn");
        if !migrate_out.status.success() {
            failures.push((
                py.clone(),
                "migrate".into(),
                String::from_utf8_lossy(&migrate_out.stderr).into_owned(),
            ));
            continue;
        }

        // `tyc migrate` writes `foo.ty` next to `foo.py`. Set up a
        // small Typhon project around it so `tyc check` has a typhon.toml
        // anchor (the corpus dir itself is not a project root).
        let ty_path = target_py.with_extension("ty");
        if !ty_path.exists() {
            failures.push((
                py.clone(),
                "migrate-output".into(),
                format!("expected migrated file at {}", ty_path.display()),
            ));
            continue;
        }

        let project_root = tempfile::tempdir().expect("project tempdir");
        let src_dir = project_root.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::copy(&ty_path, src_dir.join("main.ty")).unwrap();
        std::fs::write(
            project_root.path().join("typhon.toml"),
            "[project]\nname = \"corpus\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
             [python]\ntarget = \"3.13\"\n[emit]\nformat = false\n[strictness]\n[env]\n",
        )
        .unwrap();

        let check_out = tyc()
            .arg("check")
            .arg(project_root.path())
            .output()
            .expect("check spawn");
        if !check_out.status.success() {
            failures.push((
                py.clone(),
                "check".into(),
                format!(
                    "{}\n{}\n--- migrated source ---\n{}",
                    String::from_utf8_lossy(&check_out.stdout),
                    String::from_utf8_lossy(&check_out.stderr),
                    std::fs::read_to_string(&ty_path).unwrap_or_default(),
                ),
            ));
        }
    }

    if !failures.is_empty() {
        let mut msg = format!(
            "{} of {} third-party fixture(s) failed migrate→check:\n",
            failures.len(),
            py_files.len()
        );
        for (path, stage, out) in &failures {
            msg.push_str(&format!("── {} [{stage}] ──\n{out}\n", path.display()));
        }
        panic!("{msg}");
    }
}

#[test]
fn corpus_examples_all_check_clean() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let examples_dir = manifest_dir.join("../../../examples");
    let examples_dir = match examples_dir.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            // `examples/` doesn't exist relative to the manifest in
            // some checkout layouts; skip rather than fail loudly.
            eprintln!(
                "skipping corpus sweep: examples dir not found at {}",
                examples_dir.display()
            );
            return;
        }
    };
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(|n| n == "testing")
                {
                    continue;
                }
                collect(&path, out);
            } else if path.extension().is_some_and(|e| e == "ty") {
                out.push(path);
            }
        }
    }
    let mut ty_files: Vec<std::path::PathBuf> = Vec::new();
    collect(&examples_dir, &mut ty_files);
    ty_files.sort();
    assert!(
        !ty_files.is_empty(),
        "expected at least one .ty file under {}",
        examples_dir.display()
    );

    let mut failures: Vec<(std::path::PathBuf, std::process::Output)> = Vec::new();
    for file in &ty_files {
        let out = tyc()
            .arg("check")
            .arg(file)
            .output()
            .expect("tyc check spawn");
        if !out.status.success() {
            failures.push((file.clone(), out));
        }
    }
    if !failures.is_empty() {
        let mut msg = format!(
            "{} of {} corpus example(s) failed `tyc check`:\n",
            failures.len(),
            ty_files.len()
        );
        for (path, out) in &failures {
            msg.push_str(&format!(
                "── {} ──\n{}\n{}\n",
                path.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ));
        }
        panic!("{msg}");
    }
}

#[test]
fn perf_advice_surfaces_and_respects_suggest_perf() {
    // End-to-end: a `sorted(xs)[0]` fires `tyc::perf_sorted_first`. The advice
    // is surfaced by `tyc check` but is advice-only (never fails the build),
    // and `[strictness] suggest-perf = false` silences the whole family —
    // mirroring how `suggest-gather` gates `tyc::gather_opportunity`.
    let body = "def first(xs: list[int]) -> int:\n    return sorted(xs)[0]\n";

    // Default (suggest-perf on): advice present, check still succeeds.
    let on = tempfile::tempdir().unwrap();
    scaffold(on.path(), body);
    let out = tyc().arg("check").arg(on.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "advice must not fail the check: {combined}"
    );
    assert!(
        combined.contains("perf_sorted_first"),
        "expected perf_sorted_first advice; got: {combined}"
    );

    // suggest-perf = false: the perf family is silenced.
    let off = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(off.path().join("src")).unwrap();
    std::fs::write(
        off.path().join("typhon.toml"),
        "[project]\nname = \"t\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[strictness]\nsuggest-perf = false\n",
    )
    .unwrap();
    std::fs::write(off.path().join("src").join("main.ty"), body).unwrap();
    let out2 = tyc().arg("check").arg(off.path()).output().unwrap();
    let combined2 = format!(
        "{}{}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(out2.status.success(), "{combined2}");
    assert!(
        !combined2.contains("perf_sorted_first"),
        "suggest-perf = false must silence perf advice; got: {combined2}"
    );
}

#[test]
fn bundled_httpx_stub_checks_without_venv() {
    // A project that declares (but hasn't installed) httpx still type-checks
    // against the compiler-bundled stub: construction is validated, the
    // `httpx.Response` / `httpx.AsyncClient` types resolve, and no
    // `unintrospectable-dependency` warning fires — with no `.venv` present.
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"x\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [python]\ntarget = \"3.13\"\n[dependencies]\nhttpx = \">=0.27\"\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "import httpx\n\n\
         async def fetch(url: str) -> httpx.Response:\n    \
             let client: httpx.AsyncClient = httpx.AsyncClient(base_url=\"https://x\", timeout=10)\n    \
             let resp: httpx.Response = await client.get(url, params={\"q\": \"x\"})\n    \
             await client.aclose()\n    \
             return resp\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.status.success(),
        "bundled httpx stub should let the project check cleanly, got: {combined}"
    );
    assert!(
        !combined.contains("unintrospectable"),
        "bundled httpx must suppress the unintrospectable-dependency warning, got: {combined}"
    );
}

#[test]
fn bundled_httpx_stub_catches_bad_constructor_kwarg() {
    // The bundle delivers real checking, not blanket leniency: a wrong
    // constructor kwarg is still caught.
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"x\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [dependencies]\nhttpx = \"*\"\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "import httpx\n\ndef f() -> None:\n    \
             let c: httpx.AsyncClient = httpx.AsyncClient(no_such_kwarg=1)\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !out.status.success(),
        "a bad httpx constructor kwarg must fail check, got: {combined}"
    );
    assert!(
        combined.contains("unknown_kwarg") || combined.contains("no_such_kwarg"),
        "expected an unknown-kwarg diagnostic, got: {combined}"
    );
}

#[test]
fn bundled_stubs_keep_cross_module_classes_distinct() {
    // Both httpx and requests define `Response`. The qualified↔bare
    // assignability relaxation must NOT conflate them: assigning a
    // `requests.Response` into an `httpx.Response` slot stays a mismatch.
    let project = tempfile::tempdir().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        project.path().join("typhon.toml"),
        "[project]\nname = \"x\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
         [dependencies]\nhttpx = \"*\"\nrequests = \"*\"\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.ty"),
        "import httpx\nimport requests\n\ndef f() -> None:\n    \
             let r: httpx.Response = requests.get(\"https://x\")\n",
    )
    .unwrap();
    let out = tyc().arg("check").arg(project.path()).output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !out.status.success(),
        "requests.Response into httpx.Response must mismatch, got: {combined}"
    );
    assert!(
        combined.contains("type_mismatch"),
        "expected type_mismatch, got: {combined}"
    );
}
