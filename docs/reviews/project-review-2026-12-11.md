# Typhon project review · 11 December 2026

This review covers the compiler, CLI, VM, editor tools, examples, documentation and release instructions in `Typhon` at `260bfb72`, plus the companion `typhon-site` at `46dbd8b`. The review records the initial fixes and the subsequent runtime and tooling checks. No release was published.

## Findings and fixes

| Impact | Finding | Change and verification |
| --- | --- | --- |
| High | A standalone compiled script importing `main.ty` could silently execute the sibling instead. Package imports could also lose transitive dependencies. | Stage imports before choosing a free entry filename. Follow flat relative imports and imports from packages. CLI tests check the output and original filenames in diagnostics. |
| High | The valid-program check accepted two matching crashes. In `string.ty`, an extra receiver made `Template.__init_subclass__()` fail. | Align class binding in the checker, desugarer and VM. Reject matching failures and incomparable valid programs. The revised check caught the old compiler and passed all seven programs with the fix. A separate test disables fallback for class hooks. |
| High | Formatting or Python emission could change behavior by dropping syntax, runtime helper imports or parts of nested format strings. | Preserve class keyword unpacking, interpolation and conversion details, and Typhon syntax such as `pub *` and `unsafe`. Test helper imports in nested expressions and handlers. The formatter comparison found no change in the emitted Python syntax trees. |
| High | The type checker could accept incompatible tuple members or treat an iterable as an iterator. It could also reject valid method calls and unpacked arguments. | Check each tuple member, distinguish iterator requirements, resolve the actual callable and avoid guessing positional slots after an unknown spread. Added positive and negative tests. |
| Medium | VM iteration, ordering and rounding differed from Python in everyday operations. | Added coverage for strict `zip`, lazy iteration, `min` and `max`, sorting with callbacks, large integers and nested formatting. The follow-up fixed the NaN case below. |
| Medium | Editor navigation could read an older saved version of a sibling file. Repeated server starts could leak watchers. | Use open buffers for navigation, handle nullable syntax and multiline imports, and release watchers after a failed start or restart. Compiled and packaged the extension and tested the lifecycle with both a mock client and a real extension host. |
| Medium | Some published examples failed, and manual checksum commands could verify an unrelated file. | Corrected runnable examples and selected the exact release archive before extraction. Checked good, missing and mismatched checksum entries on Linux. The two bundled installer scripts match the compiler repository byte for byte. |
| Medium | The website demo had insufficient contrast in light mode. When clipboard access failed, only part of the source was available. | Improved contrast, heading order and keyboard labels. Exposed selectable full source on copy failure. Added `npm run verify-examples` to check the release version, seven examples, three generated Python excerpts, a diagnostic location and two demo outputs. |

## Follow-up on the three runtime differences

1. **Pydantic validation.** Normal `tyc run` now selects compiled Python before executing programs with model declarations or Pydantic imports. Direct constructors and `model_validate` use the installed Pydantic version. The two structured-output cases now match on Python 3.13 and 3.15. A configuration test also checks integer coercion and rejection of invalid input. Standalone scripts need Pydantic installed. Explicit `--no-fallback` still uses the VM's nonvalidating model support and is unsuitable for untrusted input.
2. **Sorting with NaN.** The VM now produces `[1, nan, 3]` for `sorted([float("nan"), 3, 1])` in [p13.ty](../../stress/round-2026-09-01/vm/p13.ty), matching both Python versions with fallback disabled. Tests exercise all 64 triples from three integers and NaN in both sort directions. Comparison order on large inputs with inconsistent comparisons can still depend on the merge algorithm.
3. **Coverage has limits.** The comparison uses ordinary `tyc run`, which can automatically switch to Python. Agreement alone cannot prove native VM support. Prioritize tests with `--no-fallback` for new VM features and distinguish intentionally failing CLI invocations from unintentional runtime failures in the stress corpus.

## Initial release build comparison

Each run compared 1,481 examples and stress cases with Pydantic 2.13.4 and PyYAML 6.0.1 installed. These counts show the original three differences before the follow-up. All emitted Python compiled. The three corresponding entries in the [3.13 baseline](../../scripts/differential-baseline.txt) were removed after both interpreters matched those programs.

| Outcome | CPython 3.13.5 | CPython 3.15.2 |
| --- | ---: | ---: |
| Matching output and successful exit | 1,078 | 1,071 |
| Matching output and nonzero exit | 6 | 5 |
| Known output differences | 3 | 11 |
| Missing imports on both paths | 92 | 92 |
| Both paths failed with no output | 27 | 27 |
| Rejected at build time, including diagnostic probes | 267 | 267 |
| Nondeterministic and excluded | 8 | 8 |

The eight additional [3.15 differences](../../scripts/differential-baseline-py315.txt) reflect Python version changes. The 119 runs that failed on both paths with empty output give no evidence that the program works.

## Other validation

- In the initial Linux review, `cargo test --locked --workspace --no-fail-fast` passed 3,714 tests with zero failures. The three ignored tests are two developer sweep helpers and one documentation test. Rust formatting, Clippy with warnings denied, the optimized build and the Windows MSVC cross-check passed.
- A clean `tyc init` project passed checking and produced identical output with fallback disabled and with built Python on 3.15. Both checked CLI tutorials produced the expected exit codes on success and failure paths.
- All 14 configuration fixtures passed with Python 3.13 and 3.15. The 3.15-only fixtures were build-only on 3.13. All seven valid library programs exited successfully on both versions. The formatter comparison covered 1,488 units, including 267 consistently rejected inputs.
- The local build performance check took a median of 21 ms over nine runs against the committed 22 ms reference and 32 ms limit. This used the absolute baseline, so the difference is not evidence of a speedup.
- The documentation built 138 pages. Astro checks passed. The example audit scanned 522 candidate blocks, classified 184 failures as likely fragments and flagged no remaining standalone issues. It does not certify fragments. An internal link scan found only the generated 404 page's own canonical URL.
- The website passed TypeScript checks, static export, CSP generation and a Cloudflare Worker dry run. Local checks covered the installer routes, five site pages, six viewport widths, both themes, keyboard use and clipboard failure. Browser checks used Chromium.

## Tooling and platform follow-up

- A real VS Code 1.150.0 extension host on Linux passed diagnostics, unsaved sibling completion and go-to-definition before and after language server restart. See the [extension test instructions](../../editors/vscode/README.md).
- Firefox 162 passed mobile and desktop checks for the five website pages and two documentation pages.
- Updating `serde_json` and `pin-project-lite` resolved three Rust advisories and one withdrawn dependency. All four `cargo deny` checks passed, with six duplicate-version warnings and one unused license allowance. JavaScript audits found no remaining high or critical advisories after targeted updates.
- [Native CI](../../.github/workflows/ci.yml) now runs the [CLI smoke test](../../scripts/native-smoke.py) on Windows and macOS under Python 3.13 and 3.15. The test covers a project in a path with spaces, a sibling called `main.ty` and NaN sorting. Consult the branch's Actions run for the result on each platform. The larger macOS workspace suite remains advisory.
