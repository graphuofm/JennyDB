#!/bin/sh
# Installs the jennydb command line (which is also the MCP server) from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/graphuofm/JennyDB/main/install.sh | sh
#
#   JENNYDB_VERSION      the release to install, for example v0.1.0 (default: the latest)
#   JENNYDB_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
set -eu

# Everything is inside a function, so that a download that breaks off runs nothing.
main() {
  repo="graphuofm/JennyDB"
  version="${JENNYDB_VERSION:-latest}"
  dir="${JENNYDB_INSTALL_DIR:-$HOME/.local/bin}"

  case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "JennyDB is released for Linux and macOS, not for $(uname -s). Build it from source: cargo build --release -p jennydb-cli" ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=arm64 ;;
    *) fail "there is no release for the processor $(uname -m). Build it from source: cargo build --release -p jennydb-cli" ;;
  esac
  asset="jennydb-$os-$arch.tar.gz"

  if [ "$version" = latest ]; then
    base="https://github.com/$repo/releases/latest/download"
  else
    base="https://github.com/$repo/releases/download/$version"
  fi

  command -v curl >/dev/null 2>&1 || fail "curl is needed to download the release"
  command -v tar >/dev/null 2>&1 || fail "tar is needed to unpack the release"
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  echo "downloading $asset ($version)"
  curl -fsSL -o "$tmp/$asset" "$base/$asset" ||
    fail "could not download $base/$asset (is there a release $version with a build for $os $arch?)"
  curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" ||
    fail "could not download $base/SHA256SUMS"

  want=$(awk -v f="$asset" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || fail "SHA256SUMS of this release does not list $asset"
  if command -v sha256sum >/dev/null 2>&1; then
    have=$(sha256sum "$tmp/$asset" | awk '{ print $1 }')
  elif command -v shasum >/dev/null 2>&1; then
    have=$(shasum -a 256 "$tmp/$asset" | awk '{ print $1 }')
  else
    fail "sha256sum or shasum is needed to check the download"
  fi
  [ "$want" = "$have" ] || fail "the checksum of $asset is wrong (expected $want, got $have); nothing was installed"

  tar -xzf "$tmp/$asset" -C "$tmp"
  mkdir -p "$dir"
  mv "$tmp/jennydb" "$dir/jennydb"
  chmod 755 "$dir/jennydb"

  echo "installed $("$dir/jennydb" version | head -n 1) to $dir/jennydb"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "note: $dir is not on your PATH. Add it with: export PATH=\"$dir:\$PATH\"" ;;
  esac
  echo "next: export JENNYDB_URL='postgresql://...', then run: jennydb init && jennydb doctor"
}

fail() {
  echo "error: $1" >&2
  exit 1
}

main "$@"
