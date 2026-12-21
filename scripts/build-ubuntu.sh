#!/usr/bin/env bash
# Ubuntu x86_64: ./scripts/build-ubuntu.sh [--deps-only]
# Run workbench from the resulting directory under Wayland or X11. A Vulkan
# driver is recommended. Install fonts-noto-cjk for Chinese and fonts-jetbrains-mono for code.
# The Rust test fixtures also use Node.js. To run Cargo directly with rustup, first
# export RUSTUP_TOOLCHAIN=1.100.0-x86_64-unknown-linux-gnu in your shell.
# Shift-click the workspace folder action to launch x-terminal-emulator there.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if [[ $(uname -sm) != "Linux x86_64" ]]; then
    echo "This package requires x86_64 Linux." >&2
    exit 1
fi
if (( $# > 1 )) || [[ ${1:-} != "" && $1 != --deps-only ]]; then
    echo "Usage: $0 [--deps-only]" >&2
    exit 2
fi

packages=(
    build-essential git pkg-config cmake clang libclang-dev
    libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev
    libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
    libfontconfig1-dev libvulkan-dev libssl-dev libx11-dev libxi-dev
    libx11-xcb-dev libxcb-xkb-dev libxkbfile-dev libzstd-dev
    xdg-utils
)
missing=()
for package in "${packages[@]}"; do
    if [[ $(dpkg-query -W -f='${db:Status-Status}' "$package" 2>/dev/null || true) != installed ]]; then
        missing+=("$package")
    fi
done
if (( ${#missing[@]} )); then
    echo "Install the missing Ubuntu dependencies and rerun:" >&2
    echo "sudo apt update && sudo apt install ${missing[*]}" >&2
    exit 1
fi

# Select the Linux host even when rust-toolchain.toml pins a Windows host.
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.100.0-x86_64-unknown-linux-gnu}"
if ! command -v cargo >/dev/null || ! rustc -vV | grep -qx 'host: x86_64-unknown-linux-gnu'; then
    echo "Install Rust via https://rustup.rs and run: rustup toolchain install $RUSTUP_TOOLCHAIN" >&2
    exit 1
fi
if [[ ${1:-} == --deps-only ]]; then
    echo "Ubuntu prerequisites found."
    exit 0
fi

sha=$(git rev-parse --short HEAD)
out="dist/sb-linux-x64-$sha"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --release --workspace --bins
mkdir -p -- "$out"
for binary in workbench workbench-cli workbench-relay; do
    install -m 0755 -- "$CARGO_TARGET_DIR/release/$binary" "$out/$binary"
done

if [ -f "crates/app/assets/sb-icon.svg" ]; then
    install -m 0644 -- "crates/app/assets/sb-icon.svg" "$out/sb-icon.svg"
fi
if [ -f "crates/app/assets/sb-icon-512.png" ]; then
    install -m 0644 -- "crates/app/assets/sb-icon-512.png" "$out/sb-icon-512.png"
fi

cat > "$out/sb.desktop" <<'EOF'
[Desktop Entry]
Version=1.0
Type=Application
Name=SchrodingerBox
Name[zh_CN]=薛定谔的魔盒
GenericName=AI Harness Workbench
Comment=你永远不知道，你的下一个token会变成什么
Exec=workbench %U
Icon=sb
Terminal=false
Categories=Development;Utility;
StartupWMClass=workbench
EOF

cat > "$out/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
if [ "$(id -u)" -eq 0 ]; then
    PREFIX="${PREFIX:-/usr/local}"
else
    PREFIX="${PREFIX:-$HOME/.local}"
fi
BIN_DIR="${PREFIX}/bin"
SHARE_DIR="${PREFIX}/share"

mkdir -p -- "${BIN_DIR}" "${SHARE_DIR}/applications"
for binary in workbench workbench-cli workbench-relay; do
    install -m 0755 -- "${SCRIPT_DIR}/${binary}" "${BIN_DIR}/${binary}"
done

if [ -f "${SCRIPT_DIR}/sb-icon.svg" ]; then
    mkdir -p -- "${SHARE_DIR}/icons/hicolor/scalable/apps"
    install -m 0644 -- "${SCRIPT_DIR}/sb-icon.svg" "${SHARE_DIR}/icons/hicolor/scalable/apps/sb.svg"
fi
if [ -f "${SCRIPT_DIR}/sb-icon-512.png" ]; then
    mkdir -p -- "${SHARE_DIR}/icons/hicolor/512x512/apps"
    install -m 0644 -- "${SCRIPT_DIR}/sb-icon-512.png" "${SHARE_DIR}/icons/hicolor/512x512/apps/sb.png"
fi

sed "s|^Exec=.*|Exec=${BIN_DIR}/workbench %U|" "${SCRIPT_DIR}/sb.desktop" \
    > "${SHARE_DIR}/applications/sb.desktop"
chmod 0644 -- "${SHARE_DIR}/applications/sb.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${SHARE_DIR}/applications" || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1 && [ -d "${SHARE_DIR}/icons/hicolor" ]; then
    gtk-update-icon-cache -f -t "${SHARE_DIR}/icons/hicolor" || true
fi

echo "Installed SchrodingerBox (SB) to ${BIN_DIR}"
EOF
chmod 0755 -- "$out/install.sh"

echo "Package ready: $out/"
