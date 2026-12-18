#!/usr/bin/env bash
set -euo pipefail

REPO="PerceivingAI/portus-window"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
SKILLS_DIR="${HOME}/.claude/skills/portus-window"
SKIP_FFMPEG="${PORTUS_SKIP_FFMPEG:-0}"

for arg in "$@"; do
    case "$arg" in
        --no-ffmpeg) SKIP_FFMPEG=1 ;;
    esac
done

echo "==> Installing Portus Window for Linux..."

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64) ARCH_SUFFIX="x86_64" ;;
    *)
        echo "Error: Unsupported architecture '$ARCH' (precompiled Linux releases currently support x86_64 only)." >&2
        echo "To build from source, install Rust + GTK/WebKitGTK dev dependencies and run: cargo build --release --workspace --locked" >&2
        exit 1
        ;;
esac

TAG=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null | grep '"tag_name":' | sed -E 's/.*"([^"]+)".*/\1/' || echo "latest")
if [[ -z "$TAG" ]]; then
    TAG="latest"
fi
TARBALL="portus-window-linux-${ARCH_SUFFIX}.tar.gz"
if [[ "$TAG" == "latest" ]]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
fi
URL="${BASE_URL}/${TARBALL}"
CHECKSUM_URL="${BASE_URL}/SHA256SUMS"

TEMP_DIR=$(mktemp -d)
trap 'rm -rf "$TEMP_DIR"' EXIT

echo "==> Downloading ${TARBALL} (${TAG})..."
if ! curl -fsSL "$URL" -o "$TEMP_DIR/$TARBALL"; then
    echo "Error: Could not download precompiled release archive from $URL" >&2
    echo "If you want to build from source instead, see https://github.com/${REPO}" >&2
    exit 1
fi

echo "==> Verifying SHA-256 checksum..."
if ! curl -fsSL "$CHECKSUM_URL" -o "$TEMP_DIR/SHA256SUMS"; then
    echo "Error: Could not download SHA256SUMS from $CHECKSUM_URL" >&2
    exit 1
fi
EXPECTED_HASH="$(awk -v file="$TARBALL" '
    {
        name = $2
        sub(/^.*\//, "", name)
        if (name == file) { print $1; exit }
    }
' "$TEMP_DIR/SHA256SUMS")"
if [[ -z "$EXPECTED_HASH" ]]; then
    echo "Error: No SHA-256 checksum entry found for ${TARBALL}" >&2
    exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL_HASH="$(sha256sum "$TEMP_DIR/$TARBALL" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
    ACTUAL_HASH="$(shasum -a 256 "$TEMP_DIR/$TARBALL" | awk '{print $1}')"
else
    echo "Error: Neither sha256sum nor shasum is available to verify download integrity" >&2
    exit 1
fi
if [[ "${ACTUAL_HASH,,}" != "${EXPECTED_HASH,,}" ]]; then
    echo "Error: SHA-256 checksum mismatch for ${TARBALL}" >&2
    echo "  expected: $EXPECTED_HASH" >&2
    echo "  actual:   $ACTUAL_HASH" >&2
    exit 1
fi

tar -xzf "$TEMP_DIR/$TARBALL" -C "$TEMP_DIR"

mkdir -p "$INSTALL_DIR"
install -m 0755 "$TEMP_DIR/portus-window" "$INSTALL_DIR/portus-window.new"
mv -f "$INSTALL_DIR/portus-window.new" "$INSTALL_DIR/portus-window"
install -m 0755 "$TEMP_DIR/portus-window-cli" "$INSTALL_DIR/portus-window-cli.new"
mv -f "$INSTALL_DIR/portus-window-cli.new" "$INSTALL_DIR/portus-window-cli"

echo "✓ Binaries installed to $INSTALL_DIR"

if [[ -d "$TEMP_DIR/skills/portus-window" ]]; then
    mkdir -p "$SKILLS_DIR" "${HOME}/.agents/skills/portus-window" "${HOME}/.codex/skills/portus-window"
    cp -r "$TEMP_DIR/skills/portus-window/"* "$SKILLS_DIR/"
    cp -r "$TEMP_DIR/skills/portus-window/"* "${HOME}/.agents/skills/portus-window/"
    cp -r "$TEMP_DIR/skills/portus-window/"* "${HOME}/.codex/skills/portus-window/"
    echo "✓ Agent skill installed to $SKILLS_DIR"
fi

if command -v ffmpeg >/dev/null 2>&1; then
    echo "✓ Found system ffmpeg ($(command -v ffmpeg))"
elif [[ "$SKIP_FFMPEG" != "1" ]]; then
    echo ""
    echo "Optional dependency: ffmpeg was not found on your PATH."
    echo "ffmpeg is optional for Portus Window, but required if you want to record window video (portus-window-cli record)."
    INSTALL_FFMPEG="y"
    if [[ -r /dev/tty ]]; then
        read -r -p "Install ffmpeg now using your system package manager? [Y/n] " REPLY </dev/tty || REPLY="n"
        if [[ "$REPLY" =~ ^[Nn]$ ]]; then
            INSTALL_FFMPEG="n"
        fi
    else
        INSTALL_FFMPEG="n"
    fi
    if [[ "$INSTALL_FFMPEG" == "y" ]]; then
        if command -v apt-get >/dev/null 2>&1; then
            sudo apt-get update && sudo apt-get install -y ffmpeg
        elif command -v dnf >/dev/null 2>&1; then
            sudo dnf install -y ffmpeg
        elif command -v pacman >/dev/null 2>&1; then
            sudo pacman -Sy --noconfirm ffmpeg
        elif command -v zypper >/dev/null 2>&1; then
            sudo zypper install -y ffmpeg
        else
            echo "Could not detect a supported package manager. Install ffmpeg manually to enable window recording."
        fi
    fi
fi

echo ""
echo "Portus Window installation complete!"
echo "Ensure $INSTALL_DIR is in your PATH."
