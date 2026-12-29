#!/bin/sh
# AnyLink native Rust CLI installer for Linux (x86_64/aarch64) and macOS (aarch64).
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh
#   ANYLINK_VERSION=v2.0.0 ANYLINK_INSTALL_DIR=/usr/local/bin sh install.sh

set -eu

REPO="fauzulkc/AnyLink"
INSTALL_DIR="${ANYLINK_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${ANYLINK_VERSION:-latest}"

log() {
    printf '[anylink] %s\n' "$1"
}

err() {
    printf '[anylink] ERROR: %s\n' "$1" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "Required command not found: $1"
}

fetch_to_file() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        err "Neither curl nor wget is installed."
    fi
}

fetch_stdout() {
    url="$1"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO- "$url"
    else
        err "Neither curl nor wget is installed."
    fi
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        err "Neither sha256sum nor shasum is available to verify checksum."
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)
            case "$arch" in
                x86_64|amd64)
                    printf '%s' "x86_64-unknown-linux-gnu"
                    ;;
                aarch64|arm64)
                    printf '%s' "aarch64-unknown-linux-gnu"
                    ;;
                *)
                    err "Unsupported Linux architecture: $arch (supported: x86_64, aarch64)"
                    ;;
            esac
            ;;
        Darwin)
            case "$arch" in
                arm64|aarch64)
                    printf '%s' "aarch64-apple-darwin"
                    ;;
                *)
                    err "Unsupported macOS architecture: $arch (prebuilt binary available for arm64/aarch64; build from source with 'cargo build --release -p anylink-cli')"
                    ;;
            esac
            ;;
        *)
            err "Unsupported OS: $os (on Windows, use install.ps1)"
            ;;
    esac
}

resolve_version() {
    if [ "$VERSION" = "latest" ]; then
        api_json="$(fetch_stdout "https://api.github.com/repos/${REPO}/releases/latest")" || \
            err "Failed to query latest release from GitHub API. Set ANYLINK_VERSION=v2.0.0 explicitly if rate-limited."
        tag="$(printf '%s' "$api_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
        [ -n "$tag" ] || err "Could not parse tag_name from GitHub API response. Set ANYLINK_VERSION=v2.0.0 explicitly."
        printf '%s' "$tag"
    else
        case "$VERSION" in
            v*) printf '%s' "$VERSION" ;;
            *)  printf 'v%s' "$VERSION" ;;
        esac
    fi
}

main() {
    need_cmd tar
    need_cmd awk
    need_cmd mktemp

    target="$(detect_target)"
    tag="$(resolve_version)"
    asset="anylink-${tag}-${target}.tar.gz"
    base_url="https://github.com/${REPO}/releases/download/${tag}"

    tmp_dir="$(mktemp -d)"
    trap 'rm -rf "$tmp_dir"' EXIT INT TERM

    archive_path="${tmp_dir}/${asset}"
    sums_path="${tmp_dir}/SHA256SUMS.txt"

    log "Installing AnyLink ${tag} (${target})..."
    log "Downloading ${asset}..."
    fetch_to_file "${base_url}/${asset}" "$archive_path" || err "Failed to download ${base_url}/${asset}"

    log "Downloading SHA256SUMS.txt..."
    fetch_to_file "${base_url}/SHA256SUMS.txt" "$sums_path" || err "Failed to download ${base_url}/SHA256SUMS.txt"

    expected="$(awk -v name="$asset" '{
        f = $2
        sub(/^\*/, "", f)
        if (f == name) { print $1; exit }
    }' "$sums_path")"
    [ -n "$expected" ] || err "Checksum entry for ${asset} not found in SHA256SUMS.txt"

    actual="$(sha256_file "$archive_path")"
    if [ "$expected" != "$actual" ]; then
        err "SHA-256 checksum mismatch for ${asset} (expected ${expected}, got ${actual})"
    fi
    log "SHA-256 checksum verified."

    tar -xzf "$archive_path" -C "$tmp_dir"
    extracted_bin="${tmp_dir}/anylink-${tag}-${target}/anylink"
    if [ ! -f "$extracted_bin" ]; then
        extracted_bin="$(find "$tmp_dir" -type f -name 'anylink' | head -n 1)"
    fi
    [ -n "$extracted_bin" ] && [ -f "$extracted_bin" ] || err "Extracted archive does not contain an 'anylink' binary."

    mkdir -p "$INSTALL_DIR"
    dest_bin="${INSTALL_DIR}/anylink"
    cp "$extracted_bin" "$dest_bin"
    chmod 0755 "$dest_bin"

    log "Installed to ${dest_bin}"
    "$dest_bin" --version || true

    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            log "Add ${INSTALL_DIR} to your PATH to run 'anylink' directly:"
            log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac
}

main "$@"
