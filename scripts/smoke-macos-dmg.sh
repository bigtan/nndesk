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

# 正常卸载仍被 helper 占用时强制卸载；退出清理允许挂载点尚未建立，避免覆盖原始失败原因。
cleanup() {
    hdiutil detach "$MOUNT" >/dev/null 2>&1 ||
        hdiutil detach "$MOUNT" -force >/dev/null 2>&1 || true
    rm -rf "$TEMP_ROOT"
}
trap cleanup EXIT

# attach 与 create 共享 runner 的瞬态占用风险；失败先清理半挂载，再以五次上限退避。
# 仅隐藏成功输出，逐次保留完整失败诊断与最终退出码，保持 macOS 自带 Bash 3.2 兼容。
attach_dmg() {
    local attempt output status=1
    for attempt in 1 2 3 4 5; do
        if output="$(hdiutil attach -nobrowse -readonly -mountpoint "$MOUNT" "$DMG" 2>&1)"; then
            return 0
        else
            status=$?
        fi
        printf 'hdiutil attach failed (%s/5, exit %s):\n%s\n' "$attempt" "$status" "$output" >&2
        hdiutil detach "$MOUNT" -force >/dev/null 2>&1 || true
        if [[ $attempt -lt 5 ]]; then
            sleep $((attempt * 2))
        fi
    done
    return "$status"
}

mkdir -p "$MOUNT" "$EXTRACT"
attach_dmg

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
