#!/usr/bin/env bash
# vm-differential.sh — VM ↔ CPython differential harness (review item T0.2 / T0.4).
#
# The VM (`tyc run`) is contractually a drop-in for `tyc build && python`.
# This harness proves or disproves that, per unit, over the whole `.ty` corpus:
#
#   1. build the unit with `tyc build`, byte-compile EVERY emitted `.py`
#      (an emitted file CPython cannot compile is an emitter bug, reported
#      as `noncompiling` and never baselined), then execute the emitted
#      Python under python3.13               → (stdout_cpython, exit_cpython)
#   2. execute the same source with the in-process VM (`tyc run`)
#                                                     → (stdout_vm,      exit_vm)
#   3. diverges iff stdout or exit code differ.
#
# Units rejected by `tyc build` (exit 1) are pinned in
# scripts/nobuild-baseline.txt — mostly diagnostic probes written to be
# rejected. That list is not a burn-down, but it must not drift silently:
# a unit that stops building is a regression, and one that starts building
# means a diagnostic stopped firing. Both directions fail; --update
# rewrites it alongside the divergence baseline.
#
# Known divergences live in a checked-in expectations file
# (scripts/differential-baseline.txt). The gate fails when:
#   * a unit diverges and is NOT in the baseline           (regression), or
#   * a unit is in the baseline and no longer diverges     (stale baseline).
# Both directions fail, so the baseline cannot rot; --update rewrites it.
#
# Units whose stdout is nondeterministic BY CONSTRUCTION (a printed duration,
# an unseeded random draw) are declared in
# scripts/differential-nondeterministic.txt and excluded from the verdict.
# That is NOT the baseline: the baseline means "known VM bug", a declaration
# means "not comparable". Declaring is necessary because the self-consistency
# probe below is probabilistic — a coarse enough value repeats on both sides
# and is then reported as a new divergence. See that file's header.
#
# Only exit zero can be an agreement. Executable examples and valid programs
# must succeed. The examples below that start services, use external APIs or
# require optional packages are compiled and reported separately. Stress
# programs include negative tests, inventoried in differential-failures.tsv.
#
# Everything is network-free (TYC_NO_SYNC / TYC_NO_INTROSPECT) and needs only
# bash, coreutils, a release `tyc`, and python3.13.
#
# Usage:
#   scripts/vm-differential.sh [options]
#     --scope examples|stress|valid|all   corpus subset (default: all)
#       valid = corpus/valid (the valid-programs corpus, W6-18), gated by its
#       own baseline via --baseline scripts/valid-corpus-baseline.txt and by
#       the valid-corpus CI job. `all` stays examples+stress so the main
#       differential baseline is unaffected.
#     --filter REGEX                only units whose id matches REGEX
#     --jobs N                      parallel workers (default: nproc)
#     --timeout N                   per-side wall-clock seconds (default: 20)
#     --update                      rewrite the baseline from this run's result
#     --baseline PATH               alternate expectations file
#     --extra-baseline PATH         additional expectations, unioned with the
#       baseline. Used by the CPython 3.15 leg: the VM matches 3.13's error
#       messages and float `sum`, so the units whose stdout changed in 3.15
#       itself live in scripts/differential-baseline-py315.txt rather than
#       in a copy of the whole baseline. Not combinable with --update.
#     --report PATH                 write the full per-unit TSV report here
#     --keep                        keep the scratch workdirs for inspection
#     -h|--help
#
# Environment:
#   TYC                 path to the tyc binary (default: tyc/target/release/tyc)
#   PYTHON313           python3.13 interpreter (default: python3.13)
#   TYC_REQUIRE_PYTHON  set to 1 in CI (same convention as the Rust suite).
#                       A missing python3.13 is fatal either way — this harness
#                       never degrades to a partial run, because a skip nothing
#                       observes is indistinguishable from a pass. The variable
#                       only changes the wording of the failure.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT" || exit 2

TYC="${TYC:-$REPO_ROOT/tyc/target/release/tyc}"
PYTHON313="${PYTHON313:-python3.13}"
BASELINE="$REPO_ROOT/scripts/differential-baseline.txt"
NOBUILD_BASELINE="$REPO_ROOT/scripts/nobuild-baseline.txt"
NONDET="$REPO_ROOT/scripts/differential-nondeterministic.txt"
SCOPE="all"
FILTER=""
JOBS="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)"
TIMEOUT=20
UPDATE=0
KEEP=0
REPORT=""
EXTRA_BASELINE=""

while [ $# -gt 0 ]; do
    case "$1" in
        --scope)    SCOPE="$2"; shift 2 ;;
        --filter)   FILTER="$2"; shift 2 ;;
        --jobs)     JOBS="$2"; shift 2 ;;
        --timeout)  TIMEOUT="$2"; shift 2 ;;
        --baseline) BASELINE="$2"; shift 2 ;;
        --extra-baseline) EXTRA_BASELINE="$2"; shift 2 ;;
        --report)   REPORT="$2"; shift 2 ;;
        --update)   UPDATE=1; shift ;;
        --keep)     KEEP=1; shift ;;
        -h|--help)  sed -n '2,/^set -uo pipefail/{ /^set -uo pipefail/!p; }' "${BASH_SOURCE[0]}"; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

if [ "$UPDATE" = "1" ] && { [ -n "$FILTER" ] || [ "$SCOPE" != all ]; }; then
    echo "error: --update requires the entire examples + stress corpus." >&2
    exit 2
fi

if [ "$UPDATE" = "1" ] && [ -n "$EXTRA_BASELINE" ]; then
    echo "error: --update rewrites --baseline only; drop --extra-baseline and edit" >&2
    echo "       '$EXTRA_BASELINE' by hand." >&2
    exit 2
fi

# ---------------------------------------------------------------- preflight --
if [ ! -x "$TYC" ]; then
    echo "error: tyc binary not found at '$TYC'." >&2
    echo "       build it with: (cd tyc && cargo build --release)" >&2
    echo "       or point TYC=... at an existing binary." >&2
    exit 2
fi

if ! command -v "$PYTHON313" >/dev/null 2>&1; then
    # Emitted Typhon targets CPython 3.13+. The system `python3` is frequently
    # older; running the emitted code under it would silently under-test.
    if [ "${TYC_REQUIRE_PYTHON:-0}" = "1" ]; then
        echo "error: '$PYTHON313' not found and TYC_REQUIRE_PYTHON=1." >&2
        echo "       The differential gate cannot run without CPython 3.13+." >&2
        exit 2
    fi
    echo "error: '$PYTHON313' not found on PATH." >&2
    echo "       Typhon emits CPython 3.13+; python3 ($(python3 --version 2>&1)) is not a" >&2
    echo "       substitute. Install 3.13 or set PYTHON313=/path/to/python3.13." >&2
    echo "       Refusing to run a harness that would pass vacuously." >&2
    exit 2
fi

case "$("$PYTHON313" -c 'import sys;print(sys.version_info[:2]>=(3,13))' 2>/dev/null)" in
    True) ;;
    *) echo "error: '$PYTHON313' is not CPython 3.13+." >&2; exit 2 ;;
esac

# `--update` rewrites the baseline from this run. A unit whose runtime needs a
# package the recording environment lacks (every `model` class needs pydantic;
# one stress unit imports yaml) is classified `vacuous`/`nobuild` instead of
# `diverge`, so a `--update` on a bare machine would silently write a TRUNCATED
# baseline — dropping real known divergences, which the next CI run then reports
# as regressions. Refuse to record without the baseline's declared package set,
# the same "never pass vacuously" reasoning the python3.13 check above applies.
if [ "$UPDATE" = "1" ]; then
    if ! "$PYTHON313" -c 'import pydantic, yaml' >/dev/null 2>&1; then
        echo "error: --update needs the baseline's declared runtime packages" >&2
        echo "       (pydantic, PyYAML) importable under '$PYTHON313', or it" >&2
        echo "       would record a truncated baseline. Install them first:" >&2
        echo "         $PYTHON313 -m pip install pydantic PyYAML" >&2
        exit 2
    fi
fi

# ------------------------------------------------------------- unit listing --
# A "unit" is one independently-executable thing:
#   * a project        — any directory containing typhon.toml (id ends in '/')
#   * a standalone .ty — any .ty file not inside a project directory
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/tyc-diff.XXXXXX")"
cleanup() { [ "$KEEP" = "1" ] || rm -rf "$SCRATCH"; }
trap cleanup EXIT

# `timeout` is GNU-only; see scripts/portable.sh.
source "$(dirname "${BASH_SOURCE[0]}")/portable.sh"
ensure_timeout "$SCRATCH/bin"

case "$SCOPE" in
    examples) ROOTS=(examples) ;;
    stress)   ROOTS=(stress) ;;
    all)      ROOTS=(examples stress) ;;
    valid)   ROOTS=(corpus/valid) ;;
    *) echo "unknown --scope '$SCOPE' (examples|stress|valid|all)" >&2; exit 2 ;;
esac

PROJECTS="$SCRATCH/projects.txt"
UNITS="$SCRATCH/units.txt"
# `-printf` is a GNU find extension; on BSD find it fails, and swallowing that
# with 2>/dev/null silently emptied the project list — every project-internal
# .ty was then mis-discovered as a standalone unit and the corpus grew by
# hundreds of broken entries with no error. Use -exec dirname (POSIX) and
# refuse to continue if it finds nothing.
find "${ROOTS[@]}" -name typhon.toml -exec dirname {} \; | sort -u > "$PROJECTS"
# corpus/valid holds standalone files only, so an empty project list is
# expected there; every other scope has project apps.
if [ ! -s "$PROJECTS" ] && [ "$SCOPE" != "valid" ]; then
    echo "error: project discovery found no ${ROOTS[*]}/*/typhon.toml." >&2
    echo "       Either there are no project units, or find failed (wrong working" >&2
    echo "       directory, unreadable trees). Refusing to run against a corpus that" >&2
    echo "       is not the one the baseline was recorded on." >&2
    exit 2
fi

{
    # project units
    sed 's:$:/:' "$PROJECTS"
    # standalone .ty units: every .ty not under a project directory
    find "${ROOTS[@]}" -name '*.ty' -type f 2>/dev/null | sort | while IFS= read -r f; do
        under_project=0
        while IFS= read -r p; do
            case "$f" in "$p"/*) under_project=1; break ;; esac
        done < "$PROJECTS"
        [ "$under_project" = "0" ] && printf '%s\n' "$f"
    done
} | sort -u > "$UNITS"

if [ -n "$FILTER" ]; then
    grep -E "$FILTER" "$UNITS" > "$UNITS.f" || true
    mv "$UNITS.f" "$UNITS"
fi

TOTAL="$(wc -l < "$UNITS" | tr -d ' ')"
if [ "$TOTAL" -eq 0 ]; then
    echo "error: no units selected (scope=$SCOPE filter='$FILTER')." >&2
    exit 2
fi

# Units declared nondeterministic by construction (clock / RNG / scheduling in
# their stdout). They are excluded from the VM-vs-CPython verdict instead of
# being left to the probabilistic self-nondeterminism probe, which reports them
# as NEW divergences whenever both sides happen to be self-consistent.
DECLARED="$SCRATCH/declared.txt"
: > "$DECLARED"
if [ -f "$NONDET" ]; then
    grep -vE '^\s*(#|$)' "$NONDET" | sed 's/[[:space:]]*$//' | sort -u > "$DECLARED"
fi
N_DECLARED_TOTAL="$(wc -l < "$DECLARED" | tr -d ' ')"

echo "VM <-> CPython differential harness"
echo "  tyc      : $TYC"
echo "  python   : $PYTHON313 ($("$PYTHON313" --version 2>&1))"
echo "  scope    : $SCOPE${FILTER:+  filter=/$FILTER/}"
echo "  units    : $TOTAL   (jobs=$JOBS, per-side timeout=${TIMEOUT}s)"
echo "  baseline : ${BASELINE#$REPO_ROOT/}${EXTRA_BASELINE:+ + ${EXTRA_BASELINE#$REPO_ROOT/}}"
echo "  declared : ${NONDET#$REPO_ROOT/}  ($N_DECLARED_TOTAL nondeterministic-by-construction)"
echo

# ----------------------------------------------------------------- the work --
# One worker per unit. Writes exactly one TSV line to $SCRATCH/results/<n>.
mkdir -p "$SCRATCH/fallback"
export REPO_ROOT TYC PYTHON313 TIMEOUT SCRATCH DECLARED KEEP

# Wrapper: runs the unit, then drops its scratch workdir unless --keep. Without
# this the run accumulates one directory per unit (~190 KB each, so a few
# hundred MB over the full corpus) and `--keep`, whose whole purpose is to hand
# you ONE workdir to inspect, buries it under a thousand others.
#
# The inner result is captured and re-emitted rather than printed directly so
# the workdir can be removed after the verdict is known. An empty capture is
# NOT printed: a worker that dies without a verdict must stay invisible here so
# the reconciliation below still catches it as a lost unit.
run_unit() {
    unit="$1"
    slug="$(printf '%s' "$unit" | tr '/.' '__')"
    work="$SCRATCH/w/$slug"
    out="$(run_unit_inner "$unit" "$work")"
    [ -n "$out" ] && printf '%s\n' "$out"
    [ "${KEEP:-0}" = "1" ] || rm -rf "$work"
    return 0
}

run_unit_inner() {
    unit="$1"
    work="$2"
    # A setup failure must never appear as a compiler diagnostic. An empty
    # worker result fails the unit reconciliation below.
    rm -rf "$work" || return 2
    mkdir -p "$work" || return 2

    # Declared nondeterministic by construction? Then the VM-vs-CPython
    # comparison is meaningless for this unit and must not produce a verdict.
    declared=0
    if [ -s "$DECLARED" ] && grep -qxF -- "$unit" "$DECLARED"; then
        declared=1
    fi

    if [ "${unit%/}" != "$unit" ]; then
        # project unit — copy so the working tree is never mutated
        cp -R "$REPO_ROOT/${unit%/}/." "$work/" || return 2
        rm -rf "$work/build" "$work/.venv" || return 2
        vm_target="."
    else
        # standalone file — synthesise a minimal project around it
        mkdir -p "$work/src" || return 2
        cp "$REPO_ROOT/$unit" "$work/src/main.ty" || return 2
        cat > "$work/typhon.toml" <<'TOML' || return 2
[project]
name = "diffunit"
version = "0.1.0"
src = "src"
out = "build"

[python]
target = "3.13"

[emit]
class-default = "dataclass"
format = false

[strictness]
unintrospectable-dependency = "off"

[env]
required = []
TOML
        vm_target="src/main.ty"
    fi

    # -- 1. build ------------------------------------------------------------
    ( cd "$work" || exit 2
      TYC_NO_SYNC=1 TYC_NO_INTROSPECT=1 \
        timeout "$TIMEOUT" "$TYC" build --no-sync >build.log 2>&1 )
    bcode=$?
    # tyc returns 1 for a diagnostic. Never let a listed rejection hide a
    # Rust panic (101), command error, timeout, signal or other failure.
    if [ "$bcode" -gt 1 ]; then
        printf 'execution-failed\t%s\tunexpected tyc build exit=%s\n' "$unit" "$bcode"
        return
    fi
    if [ $bcode -ne 0 ]; then
        printf '%s\t%s\t%s\n' "nobuild" "$unit" "tyc build exit=$bcode"
        return
    fi
    common_env=(env PYTHONHASHSEED=0 PYTHONDONTWRITEBYTECODE=1 TZ=UTC LC_ALL=C.UTF-8)

    # -- 1b. every emitted file must COMPILE ---------------------------------
    # Running `build/main.py` only exercises the modules it imports, so an
    # emitter bug in a module reached by no code path — or in a program that
    # exits early — sails through. `compileall` parses AND compiles every
    # emitted `.py`, which is the strongest statement the "every .ty emits
    # valid .py" contract can make without executing it. A failure here is an
    # emitter bug, never a VM one, so it is reported separately and is never
    # baselined away.
    # Judged by exit status, not output: `compileall` also prints
    # `SyntaxWarning`s (`"is" with a literal`, an invalid escape), which are
    # style notes about *valid* Python and must not fail an emitter gate.
    compile_log=$( cd "$work" && "$PYTHON313" -m compileall -q -x '(^|/)\.venv/' build 2>&1 )
    if [ $? -ne 0 ]; then
        first=$(printf '%s' "$compile_log" | tr '\n' ' ' | cut -c1-140)
        printf '%s\t%s\t%s\n' "noncompiling" "$unit" "$first"
        return
    fi

    if [ ! -f "$work/build/main.py" ]; then
        printf '%s\t%s\t%s\n' "noentry" "$unit" "no build/main.py emitted"
        return
    fi

    # These examples need a running service or external dependencies.
    # Always compile their complete output, but never start a server or
    # contact a paid API from the offline differential suite.
    case "$unit" in
        examples/28-fastapi-server/*|examples/47-mini-app/|examples/apps/01-task-scheduler/|examples/apps/11-realtime-game-server/|examples/apps/13-vector-db/|examples/apps/14-api-gateway/)
            printf 'build-only\t%s\tserver integration\n' "$unit"; return ;;
        examples/38-llm-anthropic/*|examples/40-llm-tool-use/*|examples/43-agent-framework/*|examples/apps/05-web-crawler/)
            printf 'build-only\t%s\texternal network integration\n' "$unit"; return ;;
        examples/testing/test_calculator.ty)
            printf 'build-only\t%s\tpytest with sibling module\n' "$unit"; return ;;
        examples/29-numpy-arrays/*|examples/apps/03-ml-orchestrator/) needs=numpy ;;
        examples/33-pytorch-tensors/*) needs=torch ;;
        *) needs="" ;;
    esac
    if [ -n "$needs" ] && ! "$PYTHON313" -c 'import importlib.util, sys; sys.exit(importlib.util.find_spec(sys.argv[1]) is None)' "$needs"; then
        printf 'build-only\t%s\toptional dependency %s unavailable\n' "$unit" "$needs"
        return
    fi
    script_args=()
    # The core examples must keep working in the native interpreter.
    # An automatic fallback here would compare CPython with itself.
    vm_flags=()
    case "$unit" in
        examples/0[1-5]-*/*|examples/0[7-9]-*/*|examples/10-*/*) vm_flags=(--no-fallback) ;;
    esac
    vm_args=()
    if [ "$unit" = examples/21-cli-tool/todo_cli.ty ]; then
        mkdir -p "$work/home"
        common_env+=("HOME=$work/home")
        script_args=(list)
        vm_args=(-- list)
    fi

    # -- 2. CPython side -----------------------------------------------------
    ( cd "$work" && "${common_env[@]}" \
        timeout "$TIMEOUT" "$PYTHON313" build/main.py "${script_args[@]}" \
        </dev/null >cpy.out 2>cpy.err )
    ccode=$?

    # -- 3. VM side ----------------------------------------------------------
    # `TYC_NO_SYNC=1` matches the build side: `tyc run` falls back to the
    # compiled path for a program importing a module the VM does not model,
    # and that fallback would otherwise `uv sync` the project — giving the
    # VM side a populated `.venv` the CPython side never had, so the two
    # would differ on the *environment* rather than on semantics.
    # `PYTHON313` is exported so the fallback execs the same interpreter.
    ( cd "$work" && "${common_env[@]}" TYC_NO_SYNC=1 TYC_NO_INTROSPECT=1 \
        timeout "$TIMEOUT" "$TYC" run "${vm_flags[@]}" --python "$PYTHON313" "$vm_target" "${vm_args[@]}" \
        </dev/null >vm.out 2>vm.err )
    vcode=$?
    if grep -qF 'running via `--compile`' "$work/vm.err"; then
        touch "$SCRATCH/fallback/$slug"
    fi

    # A differing partial stdout or a nondeterministic example cannot
    # turn a failed run into coverage.
    case "$unit" in
        examples/*|corpus/valid/*)
            if [ "$ccode" -ne 0 ] || [ "$vcode" -ne 0 ]; then
                printf 'execution-failed\t%s\texit cpython=%s vm=%s\n' "$unit" "$ccode" "$vcode"
                return
            fi ;;
    esac

    # All examples except the declared clock/RNG/scheduling demonstrations
    # must be reproducible. An unexpected variation is a test failure.
    case "$unit" in
        examples/*)
            if [ "$declared" = "1" ]; then
                printf 'nondeterministic\t%s\tdeclared; both exited 0\n' "$unit"
                return
            fi ;;
    esac

    # 124 is GNU timeout's "killed on timeout".
    if [ $ccode -eq 124 ] && [ $vcode -eq 124 ]; then
        printf '%s\t%s\t%s\n' "both-timeout" "$unit" "both sides exceeded ${TIMEOUT}s"
        return
    fi

    if cmp -s "$work/cpy.out" "$work/vm.out" && [ "$ccode" = "$vcode" ]; then
        if [ "$ccode" -ne 0 ]; then
            if grep -qE '^(ModuleNotFoundError|ImportError)' "$work/cpy.err"; then
                printf '%s\t%s\t%s\n' "vacuous" "$unit" "both failed — import error (exit=$ccode)"
            else
                reason=$(grep -oE '^[A-Za-z_.]*(Error|Exception)[A-Za-z]*' "$work/cpy.err" | tail -1)
                [ -z "$reason" ] && reason="no exception"
                printf '%s\t%s\t%s\n' "vacuous-runtime" "$unit" "both failed at runtime — $reason (exit=$ccode)"
            fi
        elif [ "$declared" = "1" ]; then
            # Listed as nondeterministic, yet both sides agreed this run. Weak
            # evidence the entry is stale — surfaced as a warning below, never a
            # failure, because a genuinely nondeterministic unit does agree by
            # chance now and then.
            printf '%s\t%s\t%s\n' "nondeterministic" "$unit" "declared; but agreed this run — candidate for removal"
        else
            printf '%s\t%s\t%s\n' "ok" "$unit" "exit=$ccode"
        fi
        return
    fi

    # Divergent: re-run BOTH sides to rule out self-nondeterminism (clocks,
    # randomness, tempfile paths, address-dependent repr, task scheduling).
    # A unit that disagrees with *itself* cannot be used to judge the VM, so it
    # is excluded and reported rather than allowed to flake the gate red.
    variation=nondeterministic
    case "$unit" in examples/*|corpus/valid/*) variation=execution-failed ;; esac
    for _i in 1 2; do
        ( cd "$work" && "${common_env[@]}" \
            timeout "$TIMEOUT" "$PYTHON313" build/main.py "${script_args[@]}" \
            </dev/null >cpy2.out 2>/dev/null )
        c2code=$?
        if ! cmp -s "$work/cpy.out" "$work/cpy2.out" || [ "$ccode" != "$c2code" ]; then
            printf '%s\t%s\t%s\n' "$variation" "$unit" "CPython disagrees with itself"
            return
        fi
        ( cd "$work" && "${common_env[@]}" TYC_NO_SYNC=1 TYC_NO_INTROSPECT=1 \
            timeout "$TIMEOUT" "$TYC" run "${vm_flags[@]}" --python "$PYTHON313" "$vm_target" "${vm_args[@]}" \
            </dev/null >vm2.out 2>/dev/null )
        v2code=$?
        if ! cmp -s "$work/vm.out" "$work/vm2.out" || [ "$vcode" != "$v2code" ]; then
            printf '%s\t%s\t%s\n' "$variation" "$unit" "VM disagrees with itself"
            return
        fi
    done

    reason=""
    [ "$ccode" != "$vcode" ] && reason="exit cpython=$ccode vm=$vcode"
    if ! cmp -s "$work/cpy.out" "$work/vm.out"; then
        cl=$(wc -l < "$work/cpy.out" | tr -d ' ')
        vl=$(wc -l < "$work/vm.out" | tr -d ' ')
        first=$(diff "$work/cpy.out" "$work/vm.out" 2>/dev/null | sed -n '2p' | cut -c1-90 | tr -d '\t')
        reason="${reason:+$reason; }stdout differs (cpython ${cl}L vs vm ${vl}L)${first:+ | ${first}}"
    fi
    # This is the exact shape the declaration exists for: each side was
    # self-consistent across all three runs, so the probe cleared them, yet the
    # two disagree — because the value is nondeterministic and merely happened
    # to repeat. Without the declaration this is reported as a NEW divergence.
    if [ "$declared" = "1" ]; then
        printf '%s\t%s\t%s\n' "nondeterministic" "$unit" "declared; $reason"
        return
    fi
    printf '%s\t%s\t%s\n' "diverge" "$unit" "$reason"
}
export -f run_unit run_unit_inner

RESULTS="$SCRATCH/results.tsv"
# `xargs -a FILE -d '\n'` is GNU-only (BSD xargs has neither). Feed the unit
# list on stdin as NUL-separated records instead, which both implementations
# read with -0 and which needs no quote processing (unit paths have no
# whitespace, but -0 avoids the shell's word splitting entirely).
tr '\n' '\0' < "$UNITS" | xargs -0 -P "$JOBS" -I{} bash -c 'run_unit "$@"' _ {} > "$RESULTS"
XARGS_STATUS=$?
sort -k2,2 -o "$RESULTS" "$RESULTS"

# Reconcile: every selected unit must have produced exactly one result line.
# A worker that dies without printing (OOM kill, a signal, xargs aborting on a
# 255 exit) would otherwise silently drop its unit from every category — a
# lost divergent unit makes the gate PASS, and a lost baseline unit is
# spuriously reported as fixed. Every run_unit path ends in a printf, so a
# non-zero xargs status is worker trouble too, even when the count matches.
N_RESULTS="$(wc -l < "$RESULTS" | tr -d ' ')"
if [ "$N_RESULTS" -ne "$TOTAL" ] || [ "$XARGS_STATUS" -ne 0 ]; then
    echo "error: worker(s) lost $((TOTAL - N_RESULTS)) unit(s):" >&2
    echo "       $TOTAL unit(s) selected but $N_RESULTS result(s) recorded (xargs exit=$XARGS_STATUS)." >&2
    echo "       Refusing to gate on an incomplete run — a dropped unit is invisible" >&2
    echo "       in every category, so the result would be unreliable in BOTH directions." >&2
    exit 2
fi

# ------------------------------------------------------------- aggregation --
count() { awk -F'\t' -v c="$1" '$1 == c' "$RESULTS" | wc -l | tr -d ' '; }
N_OK=$(count ok); N_DIV=$(count diverge); N_NOBUILD=$(count nobuild)
N_NOENTRY=$(count noentry); N_VAC=$(count vacuous)
N_VACRT=$(count vacuous-runtime)
N_TMO=$(count both-timeout); N_ND=$(count nondeterministic)
N_NOCOMPILE=$(count noncompiling)

DIVERGED="$SCRATCH/diverged.txt"
awk -F'\t' '$1 == "diverge" { print $2 }' "$RESULTS" | sort > "$DIVERGED"
NOBUILT="$SCRATCH/nobuilt.txt"
awk -F'\t' '$1 == "nobuild" { print $2 }' "$RESULTS" | sort > "$NOBUILT"
NOCOMPILE_LIST="$SCRATCH/noncompiling.txt"
awk -F'\t' '$1 == "noncompiling"' "$RESULTS" | sort > "$NOCOMPILE_LIST"

if [ -n "$REPORT" ]; then
    cp "$RESULTS" "$REPORT" || exit 2
    echo "full per-unit report → $REPORT"
fi

echo "results over $TOTAL unit(s):"
printf '  %-18s %5d   %s\n' "ok"               "$N_OK"      "both exited 0 with identical stdout"
printf '  %-18s %5d   %s\n' "diverge"          "$N_DIV"     "VM disagrees with CPython"
printf '  %-18s %5d   %s\n' "vacuous"          "$N_VAC"     "agree only because an import is not installed here"
printf '  %-18s %5d   %s\n' "vacuous-runtime"  "$N_VACRT"   "both returned a nonzero status"
printf '  %-18s %5d   %s\n' "noncompiling"     "$N_NOCOMPILE" "emitted .py that CPython cannot compile — an EMITTER bug"
printf '  %-18s %5d   %s\n' "nobuild"          "$N_NOBUILD" "tyc build failed — not comparable"
printf '  %-18s %5d   %s\n' "noentry"          "$N_NOENTRY" "built but emitted no build/main.py"
printf '  %-18s %5d   %s\n' "nondeterministic" "$N_ND"      "not comparable (self-inconsistent, or declared) — excluded"
printf '  %-18s %5d   %s\n' "both-timeout"     "$N_TMO"     "both sides hit the ${TIMEOUT}s limit"
echo

printf '  %-18s %5d   %s\n' "build-only" "$(count build-only)" "optional dependency or integration example"
printf '  %-18s %5d   %s\n' "execution-failed" "$(count execution-failed)" "failed or unexpectedly unstable run"
echo "  automatic CPython fallbacks: $(find "$SCRATCH/fallback" -type f | wc -l | tr -d ' ')"
echo
# A divergence baseline cannot excuse a crash or a missing entry point.
# A valid library must also remain deterministic and agree on both paths.
if ! awk -F '\t' '
    $1 == "noncompiling" || $1 == "execution-failed" || $1 == "noentry" || $1 == "both-timeout" ||
    ($2 ~ /^corpus\/valid\// && ($1 != "ok" || $3 != "exit=0")) ||
    ($2 ~ /^examples\// && $1 != "ok" && $1 != "build-only" && $1 != "nondeterministic") {
        print "FAIL: " $0; failed = 1
    }
    END { exit failed }
' "$RESULTS"; then
    exit 1
fi
# Stress includes deliberate runtime errors and third-party imports.
# Require explicit review of every new shared failure, even if it printed.
if ! awk -F '\t' '
    FILENAME == ARGV[1] { expected[$2] = $1; next }
    ($1 == "vacuous" || $1 == "vacuous-runtime") && expected[$2] != $1 {
        print "FAIL: unexpected shared failure: " $0; failed = 1
    }
    END { exit failed }
' scripts/differential-failures.tsv "$RESULTS"; then
    exit 1
fi

# --------------------------------------------------------------- baselining --
if [ "$UPDATE" = "1" ]; then
    {
        echo "# scripts/differential-baseline.txt"
        echo "#"
        echo "# Known VM <-> CPython divergences. Generated by:"
        echo "#     scripts/vm-differential.sh --update"
        echo "# Each line is a unit id (a .ty path, or a project dir ending in '/')"
        echo "# whose \`tyc run\` output does NOT match \`tyc build\` + python3.13."
        echo "#"
        echo "# The VM is contractually a drop-in for the compiled path, so EVERY"
        echo "# line here is a bug. This file exists only so the gate can fail on"
        echo "# NEW divergences while the known set is burned down. Fixing a VM bug"
        echo "# means deleting lines from this file — the gate also fails when a"
        echo "# listed unit stops diverging, so the list cannot rot."
        echo "#"
        echo "# Triage a single entry with:"
        echo "#     scripts/vm-differential.sh --filter '<unit>' --keep"
        echo "# then diff cpy.out / vm.out (and read vm.err) in the kept workdir."
        echo "#"
        echo "# ENVIRONMENT-SENSITIVE: each unit's classification (ok / diverge /"
        echo "# vacuous) depends on which third-party packages the ambient"
        echo "# python3.13 can import — e.g. every \`model\` class needs pydantic at"
        echo "# runtime, and one stress unit imports yaml. Record (--update) and"
        echo "# verify this baseline with the same package set importable:"
        echo "#     pydantic, PyYAML"
        echo "# (CI installs pinned versions in the differential job — see"
        echo "# .github/workflows/ci.yml.) Unexpected import failures fail the gate."
        echo "#"
        echo "# Generated $(date -u +%Y-%m-%d) against $("$TYC" --version 2>/dev/null | head -1)"
        echo "# Scope: $SCOPE${FILTER:+  filter=/$FILTER/}"
        echo "#"
        cat "$DIVERGED"
    } > "$BASELINE"
    echo "baseline rewritten: ${BASELINE#$REPO_ROOT/}  ($N_DIV entry/entries)"
    {
        echo "# scripts/nobuild-baseline.txt"
        echo "#"
        echo "# Units that do NOT survive \`tyc build\`. Generated by:"
        echo "#     scripts/vm-differential.sh --update"
        echo "#"
        echo "# Unlike the divergence baseline, most lines here are INTENDED:"
        echo "# the stress corpus exists partly to pin diagnostics, so a probe"
        echo "# written to be rejected belongs in this list. The gate fails in"
        echo "# both directions anyway — a unit that stops building is a"
        echo "# regression, and one that starts building means a diagnostic"
        echo "# stopped firing. Either way the list, and the reason, must be"
        echo "# updated deliberately."
        echo "#"
        echo "# Generated $(date -u +%Y-%m-%d) against $("$TYC" --version 2>/dev/null | head -1)"
        echo "# Scope: $SCOPE${FILTER:+  filter=/$FILTER/}"
        echo "#"
        cat "$NOBUILT"
    } > "$NOBUILD_BASELINE"
    echo "baseline rewritten: ${NOBUILD_BASELINE#$REPO_ROOT/}  ($(wc -l < "$NOBUILT" | tr -d ' ') entry/entries)"
    exit 0
fi

if [ ! -f "$BASELINE" ]; then
    echo "error: baseline '$BASELINE' does not exist." >&2
    echo "       create it with: scripts/vm-differential.sh --update" >&2
    exit 2
fi
if [ -n "$EXTRA_BASELINE" ] && [ ! -f "$EXTRA_BASELINE" ]; then
    echo "error: extra baseline '$EXTRA_BASELINE' does not exist." >&2
    exit 2
fi

EXPECTED="$SCRATCH/expected.txt"
cat "$BASELINE" ${EXTRA_BASELINE:+"$EXTRA_BASELINE"} \
    | grep -vE '^\s*(#|$)' | sed 's/[[:space:]]*$//' | sort -u > "$EXPECTED"

# ---- structural integrity of the nondeterministic declarations --------------
# Both checks are scope-independent and deterministic, so they can hard-fail
# without ever flaking: they read the filesystem and the baseline, not this
# run's results.
DECL_STATUS=0
if [ -s "$DECLARED" ]; then
    MISSING="$SCRATCH/declared_missing.txt"
    : > "$MISSING"
    while IFS= read -r d; do
        [ -e "$REPO_ROOT/${d%/}" ] || printf '%s\n' "$d" >> "$MISSING"
    done < "$DECLARED"
    if [ -s "$MISSING" ]; then
        DECL_STATUS=1
        echo "FAIL: $(wc -l < "$MISSING" | tr -d ' ') nondeterministic declaration(s) name a path that no longer exists —"
        echo "      remove or re-point them in ${NONDET#$REPO_ROOT/}:"
        sed 's/^/  ! /' "$MISSING"
        echo
    fi

    BOTH="$SCRATCH/declared_and_baselined.txt"
    comm -12 "$DECLARED" "$EXPECTED" > "$BOTH"
    if [ -s "$BOTH" ]; then
        DECL_STATUS=1
        echo "FAIL: $(wc -l < "$BOTH" | tr -d ' ') unit(s) appear in BOTH the baseline and the"
        echo "      nondeterministic declarations. A unit cannot be both a known VM bug and"
        echo "      not comparable — decide which it is and remove the other entry:"
        sed 's/^/  ! /' "$BOTH"
        echo
    fi
fi

# Only compare against the slice of the baseline this run actually covered,
# so `--scope examples` / `--filter` never report the uncovered remainder as
# "fixed". A partial run can regress the gate but can never shrink it.
COVERED="$SCRATCH/covered_expected.txt"
comm -12 "$EXPECTED" <(sort -u "$UNITS") > "$COVERED"

# "Fixed" requires a genuinely comparable, non-divergent run — i.e. class
# `ok`. A baseline entry classified vacuous/vacuous-runtime/nobuild/noentry/nondeterministic/
# both-timeout was not COMPARED in this environment (typically a third-party
# package the recording environment had installed is missing here — see the
# baseline header), so it is neither fixed nor regressed: report it as
# "unverifiable here" without failing the gate. Without this split, a bare
# runner flipped every pydantic/yaml-dependent divergence to `vacuous` and the
# gate failed by design on its very first environment mismatch.
OK_UNITS="$SCRATCH/ok_units.txt"
awk -F'\t' '$1 == "ok" { print $2 }' "$RESULTS" | sort > "$OK_UNITS"

NEW="$SCRATCH/new.txt"
FIXED="$SCRATCH/fixed.txt"
UNVERIFIABLE="$SCRATCH/unverifiable.txt"
comm -23 "$DIVERGED" "$EXPECTED" > "$NEW"
comm -12 "$COVERED" "$OK_UNITS" > "$FIXED"
comm -23 "$COVERED" <(sort -u "$DIVERGED" "$OK_UNITS") > "$UNVERIFIABLE"

N_NEW=$(wc -l < "$NEW" | tr -d ' ')
N_FIXED=$(wc -l < "$FIXED" | tr -d ' ')
N_UNVER=$(wc -l < "$UNVERIFIABLE" | tr -d ' ')

status="$DECL_STATUS"

# An emitted `.py` CPython cannot compile is an EMITTER bug, and is never
# baselined: the whole contract is that every `.ty` emits valid Python.
# Running `build/main.py` only exercises the modules it imports, so this is
# the check that covers the rest of the emitted tree.
if [ "$N_NOCOMPILE" -gt 0 ]; then
    status=1
    echo "FAIL: $N_NOCOMPILE unit(s) emitted Python that CPython cannot compile."
    echo '      This is an EMITTER bug: `tyc build` reported success and wrote'
    echo "      a file that is not valid Python."
    while IFS=$'\t' read -r _ unit detail; do
        printf '  ! %s\n      %s\n' "$unit" "$detail"
    done < "$NOCOMPILE_LIST"
    echo
fi

# Units that do not survive `tyc build`, pinned the same way divergences are.
# Most are intended (a diagnostic probe written to be rejected), so the list
# is not a burn-down — but it must not drift silently in either direction: a
# unit that stops building is a regression, and one that starts building means
# a diagnostic stopped firing.
if [ ! -f "$NOBUILD_BASELINE" ]; then
    echo "error: baseline '$NOBUILD_BASELINE' does not exist." >&2
    echo "       create it with: scripts/vm-differential.sh --update" >&2
    exit 2
fi
NB_EXPECTED="$SCRATCH/nobuild_expected.txt"
grep -vE '^\s*(#|$)' "$NOBUILD_BASELINE" | sed 's/[[:space:]]*$//' | sort -u > "$NB_EXPECTED"
NB_COVERED="$SCRATCH/nobuild_covered.txt"
comm -12 "$NB_EXPECTED" <(sort -u "$UNITS") > "$NB_COVERED"
NB_NEW="$SCRATCH/nobuild_new.txt"
NB_GONE="$SCRATCH/nobuild_gone.txt"
comm -23 "$NOBUILT" "$NB_EXPECTED" > "$NB_NEW"
comm -23 "$NB_COVERED" "$NOBUILT" > "$NB_GONE"
if [ -s "$NB_NEW" ]; then
    status=1
    echo "FAIL: $(wc -l < "$NB_NEW" | tr -d ' ') unit(s) newly fail \`tyc build\`:"
    while IFS= read -r u; do
        printf '  + %s\n      %s\n' "$u" "$(awk -F'\t' -v u="$u" '$1 == "nobuild" && $2 == u { print $3 }' "$RESULTS")"
    done < "$NB_NEW"
    echo "  Either the build regressed, or the unit is a new diagnostic probe —"
    echo "  in which case record it with scripts/vm-differential.sh --update."
    echo
fi
if [ -s "$NB_GONE" ]; then
    status=1
    echo "FAIL: $(wc -l < "$NB_GONE" | tr -d ' ') unit(s) listed as non-building now BUILD:"
    sed 's/^/  - /' "$NB_GONE"
    echo "  A probe that was pinned to be rejected is now accepted — check the"
    echo "  diagnostic still fires, then re-record with --update."
    echo
fi

# Advisory, never fatal — see the header of the declarations file for why a
# single agreeing run is not proof that an entry is stale.
STALE_DECL="$SCRATCH/declared_agreed.txt"
awk -F'\t' '$1 == "nondeterministic" && /declared; but agreed this run/ { print $2 }' "$RESULTS" \
    | sort > "$STALE_DECL" || true
if [ -s "$STALE_DECL" ]; then
    echo "note: $(wc -l < "$STALE_DECL" | tr -d ' ') declared-nondeterministic unit(s) were fully reproducible AND"
    echo "      agreed on both sides this run. If that holds consistently the entry is"
    echo "      stale — drop it from ${NONDET#$REPO_ROOT/} to win back real coverage:"
    sed 's/^/  ? /' "$STALE_DECL"
    echo
fi

if [ "$N_NEW" -gt 0 ]; then
    status=1
    echo "FAIL: $N_NEW NEW divergence(s) not in the baseline:"
    while IFS= read -r u; do
        printf '  + %s\n      %s\n' "$u" "$(awk -F'\t' -v u="$u" '$1 == "diverge" && $2 == u { print $3 }' "$RESULTS")"
    done < "$NEW"
    echo
    echo "  The VM must behave identically to \`tyc build\` + CPython. Fix the VM,"
    echo "  or — if the divergence is pre-existing and out of scope — append the"
    echo "  unit id to ${EXTRA_BASELINE:-$BASELINE} with a comment explaining why." | sed "s|$REPO_ROOT/||"
    echo
fi

if [ "$N_FIXED" -gt 0 ]; then
    status=1
    echo "FAIL: $N_FIXED baseline entry/entries no longer diverge — remove them"
    echo "      from ${BASELINE#$REPO_ROOT/}${EXTRA_BASELINE:+ or ${EXTRA_BASELINE#$REPO_ROOT/}} (the baseline must only shrink, never rot):"
    sed 's/^/  - /' "$FIXED"
    echo
fi

if [ "$N_UNVER" -gt 0 ]; then
    echo "note: $N_UNVER baseline entry/entries are unverifiable here — their runs were"
    echo "      not comparable in this environment (usually a third-party package the"
    echo "      recording environment could import is missing; see the baseline header"
    echo "      for the package set the classifications assume). Neither fixed nor"
    echo "      regressed; not failing the gate on them:"
    while IFS= read -r u; do
        cls="$(awk -F'\t' -v u="$u" '$2 == u { print $1; exit }' "$RESULTS")"
        printf '  ? %s  (%s)\n' "$u" "${cls:-no result}"
    done < "$UNVERIFIABLE"
    echo
fi

if [ "$status" -eq 0 ]; then
    echo "PASS: $N_DIV divergence(s), no unexpected results."
fi
exit "$status"
