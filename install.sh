#!/usr/bin/env bash
# Savfox installer — one-line install:
#   curl -fsSL https://savfox.ai/install.sh | bash
#
# Environment variables:
#   SAVFOX_VERSION  — specific version to install (default: latest)
#   SAVFOX_DIR      — installation directory (default: ~/.savfox/bin)
#   SAVFOX_REPO     — GitHub repo (default: savfox-ai/savfox)

set -euo pipefail

REPO="${SAVFOX_REPO:-savfox-ai/savfox}"
INSTALL_DIR="${SAVFOX_DIR:-$HOME/.savfox/bin}"
VERSION="${SAVFOX_VERSION:-latest}"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

info() { printf "${BLUE}info${NC}  %s\n" "$1" >&2; }
warn() { printf "${YELLOW}warn${NC}  %s\n" "$1" >&2; }
error() { printf "${RED}error${NC} %s\n" "$1" >&2; }
success() { printf "${GREEN}✓${NC} %s\n" "$1" >&2; }

# Detect OS and architecture
detect_platform() {
    local os arch

    case "$(uname -s)" in
        Linux*)   os="linux" ;;
        Darwin*)  os="darwin" ;;
        MINGW*|MSYS*|CYGWIN*) os="windows" ;;
        *)
            error "Unsupported operating system: $(uname -s)"
            exit 1
            ;;
    esac

    case "$(uname -m)" in
        x86_64|amd64)  arch="x86_64" ;;
        aarch64|arm64) arch="aarch64" ;;
        *)
            error "Unsupported architecture: $(uname -m)"
            exit 1
            ;;
    esac

    PLATFORM="${os}"
    ARCH="${arch}"

    case "${os}/${arch}" in
        linux/*)
            LEGACY_TARGET="${arch}-unknown-linux-gnu"
            RELEASE_PLATFORM="linux-${arch}-gnu"
            ;;
        darwin/*)
            LEGACY_TARGET="${arch}-apple-darwin"
            RELEASE_PLATFORM="macos-${arch}"
            ;;
        windows/x86_64)
            LEGACY_TARGET="x86_64-pc-windows-msvc"
            RELEASE_PLATFORM="windows-${arch}-msvc"
            ;;
        *) error "No release binary for ${os}/${arch}"; return 1 ;;
    esac

    if [ "$os" = "windows" ]; then
        BINARY_NAME="savfox.exe"
        ARCHIVE_EXT="zip"
    else
        BINARY_NAME="savfox"
        ARCHIVE_EXT="tar.gz"
    fi
}

# Get the download URL for the specified version
get_download_url() {
    local version="$1"
    local base_url="https://github.com/${REPO}/releases"

    if [ "$version" = "latest" ]; then
        # Fetch latest release tag
        local effective_url
        effective_url=$(curl -fsSL "${base_url}/latest" -o /dev/null -w '%{url_effective}') || return 1
        if [[ "$effective_url" != "${base_url}/tag/"* ]]; then
            error "Could not determine latest version"
            return 1
        fi
        version="${effective_url##*/}"
        info "Latest version: ${version}"
    fi

    if [[ ! "$version" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+([.-][a-zA-Z0-9.-]+)?$ ]]; then
        error "Invalid release version: ${version}"
        return 1
    fi
    [[ "$version" == v* ]] || version="v${version}"
    local filename="savfox-${version}-${RELEASE_PLATFORM}.${ARCHIVE_EXT}"
    echo "${base_url}/download/${version}/${filename}"
}

download() {
    if command -v curl &>/dev/null; then
        curl -fsSL "$1" -o "$2"
    elif command -v wget &>/dev/null; then
        wget -qO "$2" "$1"
    else
        error "Neither curl nor wget found. Please install one of them."
        return 1
    fi
}

# Download and install
install() (
    local url="$1"
    local tmpdir

    tmpdir=$(mktemp -d)
    trap 'rm -rf "$tmpdir"' EXIT

    info "Downloading from ${url}..."

    if ! download "$url" "${tmpdir}/savfox-archive"; then
        # Older releases used the Rust target triple in the filename.
        url="${url/%$RELEASE_PLATFORM.$ARCHIVE_EXT/$LEGACY_TARGET.$ARCHIVE_EXT}"
        info "Trying legacy archive ${url}..."
        download "$url" "${tmpdir}/savfox-archive" || return 1
    fi
    download "${url}.sha256" "${tmpdir}/savfox-archive.sha256" || return 1

    local expected actual checksum_filename
    read -r expected checksum_filename < "${tmpdir}/savfox-archive.sha256"
    if [[ ! "$expected" =~ ^[0-9a-fA-F]{64}$ ]]; then
        error "Invalid SHA256 checksum file"
        return 1
    fi
    if command -v sha256sum &>/dev/null; then
        actual=$(sha256sum "${tmpdir}/savfox-archive")
    elif command -v shasum &>/dev/null; then
        actual=$(shasum -a 256 "${tmpdir}/savfox-archive")
    else
        error "Neither sha256sum nor shasum found"
        return 1
    fi
    actual="${actual%% *}"
    expected=$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')
    if [ "$actual" != "$expected" ]; then
        error "SHA256 checksum mismatch"
        return 1
    fi

    info "Extracting..."

    if [ "$ARCHIVE_EXT" = "zip" ]; then
        unzip -q "${tmpdir}/savfox-archive" -d "${tmpdir}/extracted"
    else
        mkdir -p "${tmpdir}/extracted"
        tar -xzf "${tmpdir}/savfox-archive" -C "${tmpdir}/extracted"
    fi

    # Find the binary
    local binary
    binary=$(find "${tmpdir}/extracted" -name "${BINARY_NAME}" -type f | head -1)

    if [ -z "$binary" ]; then
        error "Binary '${BINARY_NAME}' not found in archive"
        exit 1
    fi

    # Install to target directory
    mkdir -p "$INSTALL_DIR"
    cp "$binary" "${INSTALL_DIR}/${BINARY_NAME}"
    chmod +x "${INSTALL_DIR}/${BINARY_NAME}"

    success "Installed to ${INSTALL_DIR}/${BINARY_NAME}"
)

# Emit one literal word in the target shell's single-quote syntax.
quote_shell_word() {
    local value="$1"
    # Bash 3.2 interprets backslashes in parameter replacements differently
    # from later Bash versions. Emit each escape literally with printf instead.
    local char
    printf "'"
    while [[ -n "$value" ]]; do
        char="${value:0:1}"
        value="${value:1}"
        if [[ "$char" == "'" && "$2" != fish ]]; then
            printf '%s' "'\\''"
        elif [[ "$char" == "'" || ( "$char" == "\\" && "$2" == fish ) ]]; then
            printf '\\%s' "$char"
        else
            printf '%s' "$char"
        fi
    done
    printf "'"
}

setup_path() {
    if [[ ":$PATH:" == *":$INSTALL_DIR:"* ]]; then
        return
    fi

    warn "$INSTALL_DIR is not in your PATH"
    local shell_name="${SHELL:-}" shell_config="" path_command quoted_dir
    shell_name="${shell_name##*/}"
    quoted_dir=$(quote_shell_word "$INSTALL_DIR" "$shell_name")
    case "$shell_name" in
        zsh)  shell_config="${ZDOTDIR:-$HOME}/.zshrc" ;;
        bash) shell_config="$HOME/.bashrc" ;;
        fish) shell_config="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" ;;
    esac

    if [[ "$shell_name" == fish ]]; then
        path_command="fish_add_path --path -- $quoted_dir"
    else
        path_command="export PATH=$quoted_dir:\"\$PATH\""
    fi

    if [[ -n "$shell_config" ]]; then
        mkdir -p "$(dirname "$shell_config")"
        if ! grep -Fxq -- "$path_command" "$shell_config" 2>/dev/null; then
            printf '\n%s\n' "$path_command" >> "$shell_config"
        fi
        info "PATH is configured in $shell_config. Restart your shell or run"
    else
        info "Add this to your shell config"
    fi
    info "  $path_command"
}

# Verify installation
verify() {
    if "${INSTALL_DIR}/${BINARY_NAME}" --version &>/dev/null; then
        local version
        version=$("${INSTALL_DIR}/${BINARY_NAME}" --version 2>&1 || true)
        success "Savfox installed successfully: ${version}"
    else
        warn "Binary installed but could not verify. You may need to install system dependencies."
    fi
}

main() {
    echo ""
    echo "  ╔═══════════════════════════╗"
    echo "  ║   Savfox Installer        ║"
    echo "  ╚═══════════════════════════╝"
    echo ""

    detect_platform
    info "Platform: ${PLATFORM}/${ARCH}"
    info "Install directory: ${INSTALL_DIR}"

    local url
    url=$(get_download_url "$VERSION")

    install "$url"
    setup_path
    verify

    echo ""
    info "Get started:"
    info "  savfox exec \"Hello, world!\""
    info "  savfox gateway --port 18881"
    echo ""
}

if [[ "${BASH_SOURCE[0]:-$0}" == "$0" ]]; then
    main "$@"
fi
