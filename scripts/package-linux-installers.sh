#!/usr/bin/env bash
# @author kongweiguang
# 构建 Linux x86_64 可自更新 AppImage 与系统包管理器托管的 Debian (.deb) 安装包。

set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
    echo "Usage: $0 <version> <output-dir> [target-triple]" >&2
    exit 2
fi

VERSION="$1"
OUTPUT_DIR="$2"
TARGET="${3:-x86_64-unknown-linux-gnu}"

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
    echo "version must be exact SemVer: $VERSION" >&2
    exit 1
}
[[ "$(uname -s)" == "Linux" && "$(uname -m)" == "x86_64" ]] || {
    echo "Linux x86_64 packaging requires an x86_64 Linux host" >&2
    exit 1
}

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p "$OUTPUT_DIR"
OUT="$(cd "$OUTPUT_DIR" && pwd)"

RELEASE_DIR="$ROOT/target/$TARGET/release"
if [[ ! -f "$RELEASE_DIR/nndesk-desktop" && -f "$ROOT/target/release/nndesk-desktop" ]]; then
    RELEASE_DIR="$ROOT/target/release"
fi

DESKTOP_BIN="$RELEASE_DIR/nndesk-desktop"
HOST_BIN="$RELEASE_DIR/nndesk-host"
DESKTOP_FILE="$ROOT/resources/linux/com.kongweiguang.nndesk.desktop"
ICON_PNG="$ROOT/resources/icons/nndesk-256.png"
APPIMAGETOOL="${APPIMAGETOOL:-appimagetool}"

for required in "$DESKTOP_BIN" "$HOST_BIN" "$DESKTOP_FILE" "$ICON_PNG" "$ROOT/LICENSE" "$ROOT/README.md"; do
    [[ -f "$required" ]] || {
        echo "required packaging input is missing: $required" >&2
        exit 1
    }
done

command -v patchelf >/dev/null 2>&1 || {
    echo "patchelf is required to configure AppImage runtime RUNPATH" >&2
    exit 1
}
command -v "$APPIMAGETOOL" >/dev/null 2>&1 || {
    echo "appimagetool is required (set APPIMAGETOOL or install into PATH)" >&2
    exit 1
}
command -v dpkg-deb >/dev/null 2>&1 || {
    echo "dpkg-deb is required to build Debian package" >&2
    exit 1
}

STAGE="$OUT/linux-installers-stage"
APPDIR="$STAGE/nnDesk.AppDir"
DEBROOT="$STAGE/deb"
APPIMAGE_OUT="$OUT/nnDesk-v${VERSION}-linux-x86_64.AppImage"
DEB_OUT="$OUT/nnDesk-v${VERSION}-linux-x86_64.deb"

rm -rf "$STAGE"
mkdir -p \
    "$APPDIR/usr/bin/lib" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
    "$APPDIR/usr/share/doc/nndesk"

install -Dm755 "$DESKTOP_BIN" "$APPDIR/usr/bin/nndesk"
install -Dm755 "$HOST_BIN" "$APPDIR/usr/bin/nndesk-host"
install -Dm644 "$ROOT/LICENSE" "$APPDIR/usr/share/doc/nndesk/LICENSE"
install -Dm644 "$ROOT/README.md" "$APPDIR/usr/share/doc/nndesk/README.md"
install -Dm644 "$DESKTOP_FILE" "$APPDIR/usr/share/applications/com.kongweiguang.nndesk.desktop"
install -Dm644 "$DESKTOP_FILE" "$APPDIR/com.kongweiguang.nndesk.desktop"
install -Dm644 "$ICON_PNG" "$APPDIR/usr/share/icons/hicolor/256x256/apps/com.kongweiguang.nndesk.png"
install -Dm644 "$ICON_PNG" "$APPDIR/com.kongweiguang.nndesk.png"

# 将不在 AppImage 宿主机基线内的 XKB 共享库打入包内并设置 $ORIGIN/lib RUNPATH，
# 提升不同 Linux 发行版上的开箱运行兼容性，同时不污染全局 LD_LIBRARY_PATH。
for soname in libxkbcommon-x11.so.0 libxkbcommon.so.0 libxcb-xkb.so.1; do
    resolved="$(ldd "$DESKTOP_BIN" | awk -v lib="$soname" '$1 == lib && $2 == "=>" && $3 != "not" { print $3; exit }')"
    if [[ -n "$resolved" && -f "$resolved" ]]; then
        install -Dm644 "$(readlink -f "$resolved")" "$APPDIR/usr/bin/lib/$soname"
    fi
done
patchelf --set-rpath '$ORIGIN/lib' "$APPDIR/usr/bin/nndesk"
if [[ -f "$APPDIR/usr/bin/lib/libxkbcommon-x11.so.0" ]]; then
    patchelf --set-rpath '$ORIGIN' "$APPDIR/usr/bin/lib/libxkbcommon-x11.so.0"
fi

cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/nndesk" "$@"
EOF
chmod 0755 "$APPDIR/AppRun"

rm -f "$APPIMAGE_OUT" "$DEB_OUT"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGETOOL" --no-appstream "$APPDIR" "$APPIMAGE_OUT"
chmod 0755 "$APPIMAGE_OUT"

# DEB 安装包由系统包管理器（dpkg/apt）独占管理，应用内识别为只读提示，避免破坏包数据库。
install -Dm755 "$DESKTOP_BIN" "$DEBROOT/usr/bin/nndesk"
install -Dm755 "$HOST_BIN" "$DEBROOT/usr/bin/nndesk-host"
install -Dm644 "$DESKTOP_FILE" "$DEBROOT/usr/share/applications/com.kongweiguang.nndesk.desktop"
install -Dm644 "$ICON_PNG" "$DEBROOT/usr/share/icons/hicolor/256x256/apps/com.kongweiguang.nndesk.png"
install -Dm644 "$ROOT/LICENSE" "$DEBROOT/usr/share/doc/nndesk/LICENSE"
install -Dm644 "$ROOT/README.md" "$DEBROOT/usr/share/doc/nndesk/README.md"

mkdir -p "$DEBROOT/DEBIAN"
cat > "$DEBROOT/DEBIAN/control" <<EOF
Package: nndesk
Version: $VERSION
Section: net
Priority: optional
Architecture: amd64
Maintainer: kongweiguang
Depends: libc6, libasound2 | libasound2t64, libxcb1, libxkbcommon0, libxkbcommon-x11-0, libxcb-xkb1, libvulkan1
Recommends: mesa-vulkan-drivers
Description: Native P2P Remote Desktop built with Rust and GPUI
 nnDesk is a cross-platform remote desktop client and host powered by Iroh P2P and GPUI.
EOF

dpkg-deb --root-owner-group --build "$DEBROOT" "$DEB_OUT"

[[ -f "$APPIMAGE_OUT" && -f "$DEB_OUT" ]] || {
    echo "Linux release artifacts were not created" >&2
    exit 1
}

rm -rf "$STAGE"
echo "Linux AppImage and DEB installers created: $APPIMAGE_OUT, $DEB_OUT"
