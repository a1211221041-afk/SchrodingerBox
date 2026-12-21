#!/usr/bin/env bash
# Package macOS release binaries for SchrodingerBox (SB) into:
#   - sb-macos-<arch>-<version>.tar.gz (CLI & portable binaries)
#   - sb-macos-<arch>-<version>.zip    (SchrodingerBox.app bundle)
#
# Usage:
#   ./scripts/package-macos.sh [--version v0.1.0] [--target-dir target/release] [--out-dir dist] [--arch arm64]
set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION=""
TARGET_DIR="target/release"
OUT_DIR="dist"
ARCH=""

usage() {
    cat >&2 <<'EOF'
Usage: package-macos.sh [--version TAG] [--target-dir DIR] [--out-dir DIR] [--arch arm64|x64]
EOF
}

while (( $# > 0 )); do
    case "$1" in
        --version)
            VERSION="${2:-}"
            shift 2
            ;;
        --target-dir)
            TARGET_DIR="${2:-}"
            shift 2
            ;;
        --out-dir)
            OUT_DIR="${2:-}"
            shift 2
            ;;
        --arch)
            ARCH="${2:-}"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            usage
            exit 2
            ;;
    esac
done

resolve_path() {
    local p="$1"
    if [[ "$p" = /* ]]; then
        printf '%s\n' "$p"
    else
        printf '%s/%s\n' "$REPO_ROOT" "$p"
    fi
}

if [[ -z "$VERSION" ]]; then
    if git_tag="$(git -C "$REPO_ROOT" describe --tags --exact-match 2>/dev/null)"; then
        VERSION="$git_tag"
    else
        sha="$(git -C "$REPO_ROOT" rev-parse --short HEAD 2>/dev/null || printf 'dev')"
        VERSION="dev-${sha}"
    fi
fi

if [[ -z "$ARCH" ]]; then
    case "$(uname -m)" in
        arm64|aarch64) ARCH="arm64" ;;
        x86_64) ARCH="x64" ;;
        *) ARCH="$(uname -m)" ;;
    esac
fi

TARGET_DIR="$(resolve_path "$TARGET_DIR")"
OUT_DIR="$(resolve_path "$OUT_DIR")"

for bin in workbench workbench-cli workbench-relay; do
    if [[ ! -f "${TARGET_DIR}/${bin}" ]]; then
        echo "Required binary not found: ${TARGET_DIR}/${bin}" >&2
        exit 1
    fi
done

mkdir -p -- "${OUT_DIR}"

work_dir="$(mktemp -d)"
trap 'rm -rf -- "$work_dir"' EXIT

bundle_version="${VERSION#v}"
if [[ ! "$bundle_version" =~ ^[0-9]+\.[0-9]+ ]]; then
    bundle_version="0.1.0"
fi

# 1. Build SchrodingerBox.app bundle
app_name="SchrodingerBox"
app_dir="${work_dir}/${app_name}.app"
mkdir -p -- \
    "${app_dir}/Contents/MacOS" \
    "${app_dir}/Contents/Resources"

for bin in workbench workbench-cli workbench-relay; do
    install -m 0755 -- "${TARGET_DIR}/${bin}" "${app_dir}/Contents/MacOS/${bin}"
done

icon_png="${REPO_ROOT}/crates/app/assets/sb-icon-512.png"
icon_svg="${REPO_ROOT}/crates/app/assets/sb-icon.svg"
has_icns="false"

if [ -f "${icon_svg}" ]; then
    install -m 0644 -- "${icon_svg}" "${app_dir}/Contents/Resources/sb-icon.svg"
fi

if [ -f "${icon_png}" ] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
    iconset_dir="${work_dir}/AppIcon.iconset"
    mkdir -p -- "${iconset_dir}"
    sips -z 16 16     "${icon_png}" --out "${iconset_dir}/icon_16x16.png" >/dev/null
    sips -z 32 32     "${icon_png}" --out "${iconset_dir}/icon_16x16@2x.png" >/dev/null
    sips -z 32 32     "${icon_png}" --out "${iconset_dir}/icon_32x32.png" >/dev/null
    sips -z 64 64     "${icon_png}" --out "${iconset_dir}/icon_32x32@2x.png" >/dev/null
    sips -z 128 128   "${icon_png}" --out "${iconset_dir}/icon_128x128.png" >/dev/null
    sips -z 256 256   "${icon_png}" --out "${iconset_dir}/icon_128x128@2x.png" >/dev/null
    sips -z 256 256   "${icon_png}" --out "${iconset_dir}/icon_256x256.png" >/dev/null
    sips -z 512 512   "${icon_png}" --out "${iconset_dir}/icon_256x256@2x.png" >/dev/null
    sips -z 512 512   "${icon_png}" --out "${iconset_dir}/icon_512x512.png" >/dev/null
    sips -z 1024 1024 "${icon_png}" --out "${iconset_dir}/icon_512x512@2x.png" >/dev/null
    iconutil -c icns "${iconset_dir}" -o "${app_dir}/Contents/Resources/AppIcon.icns"
    has_icns="true"
elif [ -f "${icon_png}" ]; then
    install -m 0644 -- "${icon_png}" "${app_dir}/Contents/Resources/sb-icon-512.png"
fi

{
    cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>${app_name}</string>
    <key>CFBundleExecutable</key>
    <string>workbench</string>
    <key>CFBundleIdentifier</key>
    <string>com.biground.sb.workbench</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${app_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${bundle_version}</string>
    <key>CFBundleVersion</key>
    <string>${bundle_version}</string>
EOF
    if [[ "$has_icns" == "true" ]]; then
        cat <<'EOF'
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
EOF
    fi
    cat <<'EOF'
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
EOF
} > "${app_dir}/Contents/Info.plist"

# Ad-hoc sign the assembled app bundle on macOS so Apple Silicon can launch it cleanly
if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep --sign - "${app_dir}"
fi

# Package .app bundle into sb-macos-<arch>-<version>.zip
zip_path="${OUT_DIR}/sb-macos-${ARCH}-${VERSION}.zip"
rm -f -- "${zip_path}"
if command -v ditto >/dev/null 2>&1; then
    ditto -c -k --sequesterRsrc --keepParent "${app_dir}" "${zip_path}"
else
    (cd -- "${work_dir}" && zip -ry "${zip_path}" "${app_name}.app")
fi

# 2. Build portable tarball sb-macos-<arch>-<version>.tar.gz
tar_name="sb-macos-${ARCH}-${VERSION}"
tar_stage="${work_dir}/${tar_name}"
mkdir -p -- "${tar_stage}"

for bin in workbench workbench-cli workbench-relay; do
    install -m 0755 -- "${TARGET_DIR}/${bin}" "${tar_stage}/${bin}"
done
if [ -f "${icon_svg}" ]; then
    install -m 0644 -- "${icon_svg}" "${tar_stage}/sb-icon.svg"
fi
if [ -f "${icon_png}" ]; then
    install -m 0644 -- "${icon_png}" "${tar_stage}/sb-icon-512.png"
fi

tar_path="${OUT_DIR}/${tar_name}.tar.gz"
tar -czf "${tar_path}" -C "${work_dir}" "${tar_name}"

echo "macOS packages ready:"
echo "  - ${zip_path}"
echo "  - ${tar_path}"
