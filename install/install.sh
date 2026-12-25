#!/bin/sh
# preci installer for Linux, macOS and Git Bash on Windows.
#
#   curl -fsSL https://github.com/manaspros/preci/releases/latest/download/install.sh | sh
#
# Environment:
#   PRECI_VERSION         install this version instead of the latest
#   PRECI_DOWNLOAD_BASE   URL of the directory holding the archives and .sha256 files
#   PRECI_INSTALL_DIR     where the binary goes (default: $HOME/.local/bin)
#   PRECI_NO_MODIFY_PATH  set to 1 to leave shell profiles alone
set -eu

REPO="manaspros/preci"
DEFAULT_VERSION=""

tmp=""
staged=""

say() { printf '%s\n' "$*"; }

# die <what happened and why> <next command>
die() {
    printf 'preci install: %s\n' "$1" >&2
    printf 'Next: %s\n' "$2" >&2
    exit 1
}

cleanup() {
    if [ -n "$tmp" ]; then rm -rf "$tmp"; fi
    if [ -n "$staged" ]; then rm -f "$staged"; fi
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        # A mirror may not send us from https to http.
        curl -fsSL --proto-redir =https "$1" -o "$2"
    else
        wget -q -O "$2" "$1"
    fi
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum <"$1"
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 <"$1"
    else
        openssl dgst -sha256 -r <"$1"
    fi | awk '{print $1}'
}

# 'it'\''s' style quoting, so any directory name is safe in a profile line.
quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

# The profile the user's shell reads for new terminals.
profile_for() {
    case "${SHELL:-sh}" in
        */zsh) say "${ZDOTDIR:-$HOME}/.zshrc" ;;
        */fish) say "${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/preci.fish" ;;
        */bash | */bash.exe)
            case "$1" in
                Linux) say "$HOME/.bashrc" ;;
                *)
                    # Login shells read only the first of these that exists.
                    for f in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
                        if [ -f "$f" ]; then
                            say "$f"
                            return
                        fi
                    done
                    say "$HOME/.bash_profile"
                    ;;
            esac
            ;;
        *) say "$HOME/.profile" ;;
    esac
}

main() {
    version=${PRECI_VERSION:-$DEFAULT_VERSION}
    version=${version#v}
    if [ -n "$version" ]; then
        release="https://github.com/$REPO/releases/download/v$version"
    else
        release="https://github.com/$REPO/releases/latest/download"
    fi
    base=${PRECI_DOWNLOAD_BASE:-$release}
    base=${base%/}
    if command -v curl >/dev/null 2>&1; then
        retry="curl -fsSL $release/install.sh | sh"
    else
        retry="wget -qO- $release/install.sh | sh"
    fi

    [ -n "${HOME:-}" ] || die "HOME is not set, so there is nowhere to install to." "export HOME=/path/to/your/home"
    command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1 ||
        die "neither curl nor wget is installed, so nothing can be downloaded." "sudo apt-get install curl"
    command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 || command -v openssl >/dev/null 2>&1 ||
        die "no tool to verify the checksum (sha256sum, shasum or openssl)." "sudo apt-get install coreutils"

    os=$(uname -s)
    machine=$(uname -m)
    case "$machine" in
        x86_64 | amd64) arch=x86_64 ;;
        arm64 | aarch64) arch=aarch64 ;;
        *) die "there is no preci build for the $machine processor." "cargo install --git https://github.com/$REPO preci-cli" ;;
    esac
    bin=preci
    ext=tar.gz
    case "$os" in
        Linux) target=$arch-unknown-linux-musl ;;
        Darwin)
            # A shell running under Rosetta reports x86_64 on Apple silicon.
            if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then arch=aarch64; fi
            target=$arch-apple-darwin
            ;;
        MINGW* | MSYS* | CYGWIN*)
            target=$arch-pc-windows-msvc
            bin=preci.exe
            ext=zip
            ;;
        *) die "there is no preci build for $os." "cargo install --git https://github.com/$REPO preci-cli" ;;
    esac
    archive=preci-$target.$ext
    if [ "$ext" = zip ]; then unpacker=unzip; else unpacker=tar; fi
    # Newer Git Bash has no unzip, and its GNU tar cannot read zip. The tar that
    # ships with Windows can.
    if [ "$ext" = zip ] && ! command -v unzip >/dev/null 2>&1; then
        windows_tar=$(cygpath -u "${SYSTEMROOT:-C:\\Windows}")/System32/tar.exe
        if [ -x "$windows_tar" ]; then unpacker=$windows_tar; fi
    fi
    command -v "$unpacker" >/dev/null 2>&1 ||
        die "$unpacker is not installed, so the archive cannot be unpacked." "sudo apt-get install $unpacker"

    tmp=$(mktemp -d "${TMPDIR:-/tmp}/preci.XXXXXX") || die "could not create a temporary directory." "export TMPDIR=\$HOME"
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM

    say "Downloading $base/$archive"
    fetch "$base/$archive" "$tmp/$archive" ||
        die "could not download $base/$archive. Nothing was changed." "$retry"
    fetch "$base/$archive.sha256" "$tmp/$archive.sha256" ||
        die "could not download the checksum file $base/$archive.sha256, so the archive cannot be verified. Nothing was changed." "$retry"

    expected=$(awk 'NR == 1 { print $1 }' "$tmp/$archive.sha256" | tr 'A-F' 'a-f')
    case "$expected" in
        *[!0-9a-f]*) expected="" ;;
    esac
    [ ${#expected} -eq 64 ] ||
        die "the checksum file $base/$archive.sha256 holds no SHA-256 checksum. Nothing was changed." "$retry"
    actual=$(sha256_of "$tmp/$archive") || die "could not compute the checksum of $archive. Nothing was changed." "$retry"
    [ "$actual" = "$expected" ] ||
        die "checksum mismatch for $archive (expected $expected, got $actual). The download is damaged or has been altered. Nothing was changed." "$retry"

    mkdir "$tmp/unpacked" || die "could not create a directory in $tmp. Nothing was changed." "export TMPDIR=\$HOME"
    # Relative paths: Windows' tar does not understand /tmp/... ones.
    case "$unpacker" in
        unzip) unpack="unzip -q" ;;
        tar) unpack="tar -xzf" ;;
        *) unpack="" ;;
    esac
    (
        cd "$tmp/unpacked" || exit 1
        if [ -n "$unpack" ]; then $unpack "../$archive"; else "$unpacker" -xf "../$archive"; fi
    ) || die "could not unpack $archive. Nothing was changed." "$retry"
    "$tmp/unpacked/$bin" --version >/dev/null ||
        die "the downloaded preci does not run on this machine. Nothing was changed." "cargo install --git https://github.com/$REPO preci-cli"

    wanted=${PRECI_INSTALL_DIR:-$HOME/.local/bin}
    mkdir -p "$wanted" || die "could not create $wanted." "export PRECI_INSTALL_DIR=\$HOME/bin"
    # Absolute, and on Git Bash in the /c/... form that PATH needs.
    # With CDPATH set, cd prints where it went, which would end up in $dir.
    dir=$(CDPATH='' cd "$wanted" && pwd) || die "could not open $wanted. Nothing was changed." "export PRECI_INSTALL_DIR=\$HOME/bin"
    staged=$dir/.preci-new.$$
    cp "$tmp/unpacked/$bin" "$staged" || die "could not write to $dir." "export PRECI_INSTALL_DIR=\$HOME/bin"
    chmod 755 "$staged" || die "could not make $staged executable. Nothing was changed." "export PRECI_INSTALL_DIR=\$HOME/bin"
    mv -f "$staged" "$dir/$bin" ||
        die "could not replace $dir/$bin. It may be running. The old version is still there." "$retry"
    staged=""

    say ""
    say "Installed $dir/$bin"
    undo="rm $(quote "$dir/$bin")"

    case ":$PATH:" in
        *":$dir:"*) say "$dir is already on your PATH. No profile was changed." ;;
        *)
            if [ "${PRECI_NO_MODIFY_PATH:-}" = 1 ]; then
                say "PATH was left alone. Add $dir to it to run preci by name."
            else
                profile=$(profile_for "$os")
                case "$profile" in
                    *.fish) line="set -gx PATH $(quote "$dir") \$PATH" ;;
                    *) line="export PATH=$(quote "$dir"):\"\$PATH\"" ;;
                esac
                if [ -f "$profile" ] && grep -qxF "$line" "$profile"; then
                    say "$profile already adds $dir to PATH. It was not changed."
                else
                    { mkdir -p "$(dirname "$profile")" &&
                        printf '\n# >>> preci installer >>>\n%s\n# <<< preci installer <<<\n' "$line" >>"$profile"; } ||
                        die "preci is installed, but $profile could not be written." "export PATH=$(quote "$dir"):\$PATH"
                    say "Added $dir to PATH in $profile. Open a new terminal to pick it up."
                fi
                undo="$undo, then delete the lines from '# >>> preci installer >>>' to '# <<< preci installer <<<' in $profile"
            fi
            ;;
    esac
    case "$target" in
        *windows*) say "This sets up Git Bash only. For PowerShell and cmd, use install.ps1." ;;
    esac
    say "To undo: $undo"
    say ""
    "$dir/$bin" --version
}

# Called last, so a half-downloaded script runs nothing.
main
