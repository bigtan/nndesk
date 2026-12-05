#!/usr/bin/env bash
# @author kongweiguang
# 校验 Linux AppImage 解包运行状态以及 Debian (.deb) 安装、覆盖重装与彻底卸载生命周期。

set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "Usage: $0 <installer.AppImage> <installer.deb> <expected-version>" >&2
    exit 2
fi

APPIMAGE="$1"
DEB="$2"
EXPECTED="$3"

[[ -f "$APPIMAGE" && -f "$DEB" ]] || {
    echo "Linux installers are missing: $APPIMAGE / $DEB" >&2
    exit 1
}

TEMPORARY="$(cd "$(mktemp -d)" && pwd -P)"
cleanup() {
    if dpkg-query -W -f='${Status}' nndesk 2>/dev/null | grep -q 'install ok installed'; then
        sudo dpkg --purge nndesk >/dev/null 2>&1 || true
    fi
    rm -rf "$TEMPORARY"
}
trap cleanup EXIT

cp "$APPIMAGE" "$TEMPORARY/nnDesk.AppImage"
chmod +x "$TEMPORARY/nnDesk.AppImage"
(cd "$TEMPORARY" && ./nnDesk.AppImage --appimage-extract >/dev/null)

APPIMAGE_BIN="$TEMPORARY/squashfs-root/usr/bin/nndesk"
APPIMAGE_HOST="$TEMPORARY/squashfs-root/usr/bin/nndesk-host"
[[ -x "$APPIMAGE_BIN" && -x "$APPIMAGE_HOST" ]] || {
    echo "AppImage binaries usr/bin/nndesk or usr/bin/nndesk-host are missing" >&2
    exit 1
}

readelf -d "$APPIMAGE_BIN" | grep -E 'RUNPATH|RPATH' | grep -q '\$ORIGIN/lib' || {
    echo "AppImage binary is missing \$ORIGIN/lib RUNPATH" >&2
    readelf -d "$APPIMAGE_BIN" >&2
    exit 1
}

version="$("$TEMPORARY/squashfs-root/AppRun" --version)"
[[ "$version" == "nnDesk $EXPECTED" ]] || {
    echo "AppImage version mismatch: expected 'nnDesk $EXPECTED', got '$version'" >&2
    exit 1
}

deb_depends="$(dpkg-deb -f "$DEB" Depends)"
for dep in libxcb1 libxkbcommon0 libxkbcommon-x11-0 libxcb-xkb1 libvulkan1; do
    [[ "$deb_depends" == *"$dep"* ]] || {
        echo "Debian package Depends is missing $dep: $deb_depends" >&2
        exit 1
    }
done

sudo dpkg -i "$DEB"
[[ -x /usr/bin/nndesk && -x /usr/bin/nndesk-host ]] || {
    echo "Debian install missing /usr/bin/nndesk or /usr/bin/nndesk-host" >&2
    exit 1
}
version="$(/usr/bin/nndesk --version)"
[[ "$version" == "nnDesk $EXPECTED" ]] || {
    echo "Debian package version mismatch: expected 'nnDesk $EXPECTED', got '$version'" >&2
    exit 1
}

# 重复安装验证包管理器升级路径。
sudo dpkg -i "$DEB"
sudo dpkg --purge nndesk
[[ ! -e /usr/bin/nndesk && ! -e /usr/bin/nndesk-host ]] || {
    echo "Debian uninstall left binaries behind" >&2
    exit 1
}

echo "Linux AppImage and Debian install lifecycle smoke passed."
