#!/usr/bin/env bash
# @author kongweiguang
# 挂载校验 macOS DMG 与自更新 .app.tar.gz 结构、签名及版本输出，不触碰 /Applications。

set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "Usage: $0 <installer.dmg> <updater.app.tar.gz> <expected-version>" >&2
    exit 2
fi

DMG="$1"
ARCHIVE="$2"
EXPECTED="$3"

[[ -f "$DMG" && -f "$ARCHIVE" ]] || {
    echo "macOS artifacts are missing: $DMG / $ARCHIVE" >&2
    exit 1
}
[[ "$(uname -s)" == "Darwin" ]] || {
    echo "macOS smoke must run on macOS" >&2
    exit 1
}

TEMP_ROOT="$(mktemp -d)"
MOUNT="$TEMP_ROOT/mount"
EXTRACT="$TEMP_ROOT/extract"

cleanup() {
    hdiutil detach "$MOUNT" -quiet >/dev/null 2>&1 || true
    rm -rf "$TEMP_ROOT"
}
trap cleanup EXIT

mkdir -p "$MOUNT" "$EXTRACT"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$MOUNT" "$DMG"

APP="$MOUNT/nnDesk.app"
for required in \
    "$APP/Contents/Info.plist" \
    "$APP/Contents/MacOS/nnDesk" \
    "$APP/Contents/MacOS/nndesk-host" \
    "$APP/Contents/Resources/nndesk.icns" \
    "$APP/Contents/Resources/LICENSE" \
    "$APP/Contents/Resources/README.md"; do
    [[ -f "$required" ]] || {
        echo "DMG bundle missing required file: $required" >&2
        exit 1
    }
done
[[ -x "$APP/Contents/MacOS/nnDesk" && -x "$APP/Contents/MacOS/nndesk-host" ]] || {
    echo "DMG bundle executables are not executable" >&2
    exit 1
}

codesign --verify --deep --strict "$APP"

version="$("$APP/Contents/MacOS/nnDesk" --version)"
[[ "$version" == "nnDesk $EXPECTED" ]] || {
    echo "DMG app version mismatch: expected 'nnDesk $EXPECTED', got '$version'" >&2
    exit 1
}

# 同时验证自更新归档顶层包含唯一 nnDesk.app 且内部零符号链接。
tar -xzf "$ARCHIVE" -C "$EXTRACT"
if find "$EXTRACT" -type l -print -quit | grep -q .; then
    echo "macOS updater archive contains forbidden symlink" >&2
    exit 1
fi
[[ -x "$EXTRACT/nnDesk.app/Contents/MacOS/nnDesk" && -f "$EXTRACT/nnDesk.app/Contents/Info.plist" ]] || {
    echo "macOS updater archive missing nnDesk.app structure" >&2
    exit 1
}

echo "macOS DMG and updater archive smoke passed."
