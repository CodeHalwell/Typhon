#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
: "${VSCODE_EXECUTABLE:?Set VSCODE_EXECUTABLE to the VS Code desktop executable}"
TYC="${TYC:-$(command -v tyc || true)}"
if [ ! -x "$TYC" ]; then
    echo 'Set TYC to the path of a built tyc binary.' >&2
    exit 1
fi

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
project="$root/test project"
mkdir -p "$project/src" "$root/user/User"
node -e 'console.log(JSON.stringify({
    "typhon.server.path": require("node:path").resolve(process.argv[1]),
    "chat.disableAIFeatures": true,
    "extensions.autoCheckUpdates": false,
    "extensions.autoUpdate": false
}))' "$TYC" > "$root/user/User/settings.json"
printf '[project]\nname = "smoke"\nsrc = "src"\n' > "$project/typhon.toml"
printf 'let old: int = 3\n' > "$project/src/provider.ty"
printf 'import provider\nprint(provider.y)\nlet n: int = "wrong"\n' > "$project/src/main.ty"

"$VSCODE_EXECUTABLE" --disable-gpu --user-data-dir="$root/user" --extensions-dir="$root/extensions" \
    --disable-extensions --disable-telemetry --disable-updates --skip-welcome --skip-release-notes \
    --extensionDevelopmentPath="$PWD" --extensionTestsPath="$PWD/test/host.cjs" "$project"
