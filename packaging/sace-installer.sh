#!/bin/sh
# SACE installer for macOS and Linux.
# Usage:
#   curl -fsSL https://sace.sh/install | sh
#
# Optional environment variables:
#   SACE_HOME              Install root (default: "$HOME/.sace"; binaries go in "$SACE_HOME/bin")
#   SACE_VERSION           Specific release tag, e.g. "v0.1.0" (default: latest release)
#   SACE_RELEASE_BASE_URL  Override download base URL (for mirrors or local testing)
#   SACE_NO_MODIFY_PATH    Set to "1" to skip updating shell profile files

set -eu

REPO="sace-dev/sace"
BINARIES="sace sace-server sace-adapter-rs sace-adapter-lean"

say() {
    printf 'sace-installer: %s\n' "$*"
}

err() {
    printf 'sace-installer: error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "required command '$1' was not found in PATH"
}

download() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL "$url" -o "$dest" 2>/dev/null \
            || {
                # Allow http:// only when explicitly overridden for local testing.
                case "$url" in
                    http://127.0.0.1:*|http://localhost:*)
                        curl -fsSL "$url" -o "$dest"
                        ;;
                    *)
                        curl --proto '=https' --tlsv1.2 -fsSL "$url" -o "$dest"
                        ;;
                esac
            }
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        err "either 'curl' or 'wget' is required to download SACE"
    fi
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
    else
        err "no SHA-256 tool found (expected sha256sum, shasum, or openssl)"
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Darwin)
            # If running under Rosetta 2 on Apple Silicon, prefer the native arm64 build.
            if [ "$arch" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
                arch="arm64"
            fi
            case "$arch" in
                arm64|aarch64) printf '%s\n' "aarch64-apple-darwin" ;;
                x86_64|amd64)  printf '%s\n' "x86_64-apple-darwin" ;;
                *) err "unsupported macOS architecture: $arch" ;;
            esac
            ;;
        Linux)
            case "$arch" in
                x86_64|amd64)  printf '%s\n' "x86_64-unknown-linux-gnu" ;;
                arm64|aarch64) printf '%s\n' "aarch64-unknown-linux-gnu" ;;
                *) err "unsupported Linux architecture: $arch" ;;
            esac
            ;;
        *)
            err "unsupported operating system: $os (on Windows, run: irm https://sace.sh/install.ps1 | iex)"
            ;;
    esac
}

add_to_path_posix() {
    profile="$1"
    bin_dir="$2"
    line="export PATH=\"${bin_dir}:\$PATH\""
    if [ -f "$profile" ] && grep -F "$bin_dir" "$profile" >/dev/null 2>&1; then
        return 0
    fi
    {
        printf '\n# Added by SACE installer\n'
        printf '%s\n' "$line"
    } >> "$profile"
    say "added ${bin_dir} to ${profile}"
}

add_to_path_fish() {
    fish_cfg="$1"
    bin_dir="$2"
    if [ -f "$fish_cfg" ] && grep -F "$bin_dir" "$fish_cfg" >/dev/null 2>&1; then
        return 0
    fi
    mkdir -p "$(dirname "$fish_cfg")"
    {
        printf '\n# Added by SACE installer\n'
        printf 'fish_add_path "%s"\n' "$bin_dir"
    } >> "$fish_cfg"
    say "added ${bin_dir} to ${fish_cfg}"
}

configure_path() {
    bin_dir="$1"
    if [ "${SACE_NO_MODIFY_PATH:-0}" = "1" ]; then
        return 0
    fi
    case ":${PATH:-}:" in
        *":${bin_dir}:"*) return 0 ;;
    esac

    shell_name="$(basename "${SHELL:-sh}")"
    case "$shell_name" in
        zsh)
            add_to_path_posix "${ZDOTDIR:-$HOME}/.zshrc" "$bin_dir"
            ;;
        bash)
            if [ "$(uname -s)" = "Darwin" ] && [ -f "$HOME/.bash_profile" ]; then
                add_to_path_posix "$HOME/.bash_profile" "$bin_dir"
            else
                add_to_path_posix "$HOME/.bashrc" "$bin_dir"
            fi
            ;;
        fish)
            add_to_path_fish "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" "$bin_dir"
            ;;
        *)
            add_to_path_posix "$HOME/.profile" "$bin_dir"
            ;;
    esac
}

main() {
    need_cmd tar
    need_cmd mktemp
    need_cmd awk

    target="$(detect_target)"
    sace_home="${SACE_HOME:-$HOME/.sace}"
    bin_dir="${sace_home}/bin"

    if [ -n "${SACE_RELEASE_BASE_URL:-}" ]; then
        base_url="${SACE_RELEASE_BASE_URL%/}"
    elif [ -n "${SACE_VERSION:-}" ]; then
        case "$SACE_VERSION" in
            v*) version="$SACE_VERSION" ;;
            *)  version="v${SACE_VERSION}" ;;
        esac
        base_url="https://github.com/${REPO}/releases/download/${version}"
    else
        base_url="https://github.com/${REPO}/releases/latest/download"
    fi

    tmp_dir="$(mktemp -d 2>/dev/null || mktemp -d -t 'sace-installer')"
    trap 'rm -rf "$tmp_dir"' EXIT INT TERM

    sums_file="${tmp_dir}/SHA256SUMS.txt"
    say "fetching release manifest for ${target}..."
    download "${base_url}/SHA256SUMS.txt" "$sums_file"

    # Match the archive line in SHA256SUMS.txt without calling the GitHub API.
    entry="$(awk -v suffix="-${target}.tar.gz" '
        NF >= 2 {
            file = $2
            sub(/^\*/, "", file)
            sub(/^.*\//, "", file)
            if (index(file, "sace-") == 1 && length(file) > length(suffix) &&
                substr(file, length(file) - length(suffix) + 1) == suffix) {
                print tolower($1) " " file
                exit 0
            }
        }
    ' "$sums_file")"

    if [ -z "$entry" ]; then
        err "no release archive for target '${target}' found in ${base_url}/SHA256SUMS.txt"
    fi

    expected_sha="$(printf '%s' "$entry" | awk '{print $1}')"
    archive_name="$(printf '%s' "$entry" | awk '{print $2}')"

    case "$expected_sha" in
        [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f])
            ;;
        *)
            err "malformed SHA-256 entry in SHA256SUMS.txt for ${archive_name}"
            ;;
    esac

    archive_path="${tmp_dir}/${archive_name}"
    say "downloading ${archive_name}..."
    download "${base_url}/${archive_name}" "$archive_path"

    actual_sha="$(sha256_file "$archive_path")"
    if [ "$actual_sha" != "$expected_sha" ]; then
        err "SHA-256 verification failed for ${archive_name}: expected ${expected_sha}, got ${actual_sha}"
    fi
    say "SHA-256 verified (${expected_sha})"

    extract_dir="${tmp_dir}/extract"
    mkdir -p "$extract_dir"
    tar -xzf "$archive_path" -C "$extract_dir"

    mkdir -p "$bin_dir"
    installed=0
    for bin in $BINARIES; do
        src=""
        if [ -f "${extract_dir}/${bin}" ]; then
            src="${extract_dir}/${bin}"
        else
            for candidate in "${extract_dir}"/*/"${bin}"; do
                if [ -f "$candidate" ]; then
                    src="$candidate"
                    break
                fi
            done
        fi
        if [ -z "$src" ]; then
            if [ "$bin" = "sace" ] || [ "$bin" = "sace-server" ]; then
                err "required binary '${bin}' missing from ${archive_name}"
            fi
            continue
        fi
        # Copy to a sibling temp file then rename so running binaries are never overwritten in place.
        staged="${bin_dir}/.${bin}.tmp.$$"
        cp "$src" "$staged"
        chmod 0755 "$staged"
        mv -f "$staged" "${bin_dir}/${bin}"
        installed=$((installed + 1))
    done

    configure_path "$bin_dir"

    say "installed ${installed} binaries into ${bin_dir}"
    printf '\n'
    printf 'Next steps:\n'
    case ":${PATH:-}:" in
        *":${bin_dir}:"*) ;;
        *) printf '  export PATH="%s:$PATH"   # or restart your shell\n' "$bin_dir" ;;
    esac
    printf '  sace up\n'
    printf '  sace doctor\n'
}

main "$@"
