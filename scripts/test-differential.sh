#!/usr/bin/env bash
# Exercise the gate itself. Build a disposable corpus so a harness regression
# cannot dirty real fixtures or rewrite any checked-in expectations.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(mktemp -d "${TMPDIR:-/tmp}/tyc-gate.XXXXXX")
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/scripts" "$root/corpus/valid" "$root/examples/01-hello-world" "$root/stress/rejected"
cp scripts/{vm-differential.sh,portable.sh} "$root/scripts/"
cd "$root"
touch scripts/{differential-baseline.txt,differential-failures.tsv}
echo 'stress/rejected/' >scripts/nobuild-baseline.txt
touch corpus/valid/fixture.ty examples/01-hello-world/typhon.toml stress/rejected/typhon.toml
export TYC="$root/tyc"
cat > "$TYC" <<'FIXTURE'
#!/usr/bin/env bash
set -eu
if [[ $1 == build ]]; then
    mkdir build
    case "$CASE" in
        reject) exit 1 ;;
        usage) exit 2 ;;
        panic) exit 101 ;;
        timeout) exit 124 ;;
        missing) exit 0 ;;
        broken) echo 'def fail(' >build/broken.py ;;
        nonzero) printf 'print(42)\nraise SystemExit(1)\n' >build/main.py ;;
        *) echo 'print(42)' >build/main.py ;;
    esac
elif [[ $1 == run ]]; then
    if [[ $CASE == native && $* != *--no-fallback* ]]; then exit 1; fi
    echo 42
    if [[ $CASE == nonzero ]]; then exit 1; fi
else
    exit 2
fi
FIXTURE
chmod +x "$TYC"
check_case() {
    local status=0
    CASE="$1" scripts/vm-differential.sh --scope "$2" --jobs 1 --report report.tsv >log 2>&1 || status=$?
    if [[ "$status" != "$3" || "$(cut -f1 report.tsv)" != "$4" ]]; then
        cat log >&2
        echo "Unexpected verdict for $1 in $2" >&2
        exit 1
    fi
}
for scope in valid examples; do
    check_case nonzero "$scope" 1 execution-failed
    check_case missing "$scope" 1 noentry
    check_case broken "$scope" 1 noncompiling
    check_case success "$scope" 0 ok
done
check_case native examples 0 ok
check_case reject stress 0 nobuild
for failure in usage panic timeout; do
    check_case "$failure" stress 1 execution-failed
done
echo "Differential gate checks passed"
