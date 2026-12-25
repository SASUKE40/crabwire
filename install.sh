#!/bin/sh
# Installs crabwire on macOS and Linux:
#
#   curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh
#
# Arguments run the program once it is installed:
#
#   curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh -s -- up
#
# CRABWIRE_VERSION      release to install, such as 0.1.0 (default: the latest)
# CRABWIRE_INSTALL_DIR  where the program goes (default: ~/.local/bin)
# CRABWIRE_BASE_URL     replaces https://github.com/SASUKE40/crabwire/releases; https only,
#                       except that a loopback address can use http for tests
#
# Everything is inside one function that the last line calls, so an incomplete download does nothing.

crabwire_install() {
  set -eu

  say() { printf '%s\n' "$*"; }
  fail() {
    printf 'crabwire install: %s\n' "$*" >&2
    exit 1
  }
  has() { command -v "$1" >/dev/null 2>&1; }

  # fetch URL FILE
  fetch() {
    if has curl; then
      if [ "$scheme" = https ]; then
        curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"
      else
        curl --proto '=http' -fsS -o "$2" "$1"
      fi
    elif has wget; then
      wget -q -O "$2" "$1"
    else
      fail "curl or wget is needed."
    fi || fail "could not download $1"
  }

  sha256() {
    if has sha256sum; then
      sha256sum <"$1"
    elif has shasum; then
      shasum -a 256 <"$1"
    else
      openssl dgst -sha256 -r <"$1"
    fi | cut -d ' ' -f 1
  }

  tmp=''
  staged=''
  cleanup() {
    [ -z "$staged" ] || rm -f "$staged"
    [ -z "$tmp" ] || rm -rf "$tmp"
  }
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 141' PIPE
  trap 'exit 143' TERM HUP

  # Platform
  os=$(uname -s)
  arch=$(uname -m)
  if [ "$os" = Darwin ] && [ "$arch" = x86_64 ] &&
    [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
    arch=arm64 # a translated shell on Apple silicon
  fi
  case $arch in
    x86_64 | amd64) cpu=x86_64 ;;
    aarch64 | arm64) cpu=aarch64 ;;
    *) fail "there is no build for the $arch architecture. From source: cargo install --git https://github.com/SASUKE40/crabwire" ;;
  esac
  case $os in
    Linux) target=$cpu-unknown-linux-musl ;;
    Darwin) target=$cpu-apple-darwin ;;
    MINGW* | MSYS* | CYGWIN*) fail "on Windows, run in PowerShell: irm https://github.com/SASUKE40/crabwire/releases/latest/download/install.ps1 | iex" ;;
    *) fail "there is no build for $os. From source: cargo install --git https://github.com/SASUKE40/crabwire" ;;
  esac

  # Address
  base=${CRABWIRE_BASE_URL:-https://github.com/SASUKE40/crabwire/releases}
  base=${base%/}
  case $base in
    https://*) scheme=https ;;
    http://*)
      scheme=http
      authority=${base#http://}
      authority=${authority%%/*}
      case $authority in
        localhost | 127.0.0.1 | '[::1]') port=0 ;;
        localhost:* | 127.0.0.1:*) port=${authority#*:} ;;
        '[::1]:'*) port=${authority#'[::1]:'} ;;
        *) port= ;;
      esac
      case $port in
        '' | *[!0-9]*) fail "CRABWIRE_BASE_URL must use https." ;;
      esac
      ;;
    *) fail "CRABWIRE_BASE_URL must use https." ;;
  esac
  version=${CRABWIRE_VERSION:-latest}
  version=${version#v}
  case $version in
    latest) from=$base/latest/download ;;
    '' | *[!0-9A-Za-z.+-]*) fail "CRABWIRE_VERSION is not a version number." ;;
    *) from=$base/download/v$version ;;
  esac

  # Destination
  if [ -n "${CRABWIRE_INSTALL_DIR:-}" ]; then
    dir=$CRABWIRE_INSTALL_DIR
  elif [ -n "${HOME:-}" ]; then
    dir=$HOME/.local/bin
  else
    fail "HOME is not set; set CRABWIRE_INSTALL_DIR."
  fi

  # Download and check
  has sha256sum || has shasum || has openssl ||
    fail "sha256sum, shasum or openssl is needed to check the download."
  archive=crabwire-$target.tar.gz
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/crabwire.XXXXXX")
  say "Downloading $archive ($version)"
  fetch "$from/SHA256SUMS" "$tmp/SHA256SUMS"
  fetch "$from/$archive" "$tmp/$archive"
  want=$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1; exit }' "$tmp/SHA256SUMS")
  [ "${#want}" -eq 64 ] || fail "SHA256SUMS has no entry for $archive. Nothing was installed."
  got=$(sha256 "$tmp/$archive")
  [ "$got" = "$want" ] || fail "the checksum of $archive does not match (expected $want, got $got). Nothing was installed."
  tar -xzf "$tmp/$archive" -C "$tmp" crabwire || fail "could not unpack $archive"
  if [ ! -f "$tmp/crabwire" ] || [ -L "$tmp/crabwire" ]; then
    fail "$archive does not hold the program."
  fi

  # Install: write next to the destination, try it, then rename over the old file
  mkdir -p "$dir" || fail "could not create $dir"
  dir=$(cd "$dir" && pwd) || fail "could not open $dir"
  [ ! -d "$dir/crabwire" ] || fail "$dir/crabwire is a directory."
  staged=$(mktemp "$dir/.crabwire.XXXXXX") || fail "could not write to $dir"
  cat "$tmp/crabwire" >"$staged" || fail "could not write to $dir"
  chmod 755 "$staged"
  installed=$("$staged" --version </dev/null) || fail "the downloaded program does not run on this computer. Nothing was installed."
  mv -f "$staged" "$dir/crabwire" || fail "could not replace $dir/crabwire"
  staged=''

  say "Installed $installed at $dir/crabwire"
  case ":${PATH:-}:" in
    *":$dir:"*)
      found=$(command -v crabwire || true)
      if [ "$found" != "$dir/crabwire" ]; then
        say "" "Another crabwire comes first in PATH: $found"
      fi
      ;;
    *)
      say ""
      say "$dir is not in PATH. Add it, here and in your shell's startup file:"
      case ${SHELL:-} in
        */fish) say "  fish_add_path \"$dir\"" ;;
        *) say "  export PATH=\"$dir:\$PATH\"" ;;
      esac
      ;;
  esac
  say ""
  if [ "$#" -gt 0 ]; then
    "$dir/crabwire" "$@" </dev/null
  else
    say "Next:"
    say "  crabwire up"
  fi
}

crabwire_install "$@"
