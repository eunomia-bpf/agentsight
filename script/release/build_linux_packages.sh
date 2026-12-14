#!/usr/bin/env bash
# Build the AgentSight .deb and .rpm packages from release binaries.
#
# Usage: build_linux_packages.sh <x86_64|aarch64> <agentsight> <agentpprof> <version> <out-dir>
#
# Writes agentsight_<version>-1_<amd64|arm64>.deb and
# agentsight-<version>-1.<x86_64|aarch64>.rpm into <out-dir> and checks
# their metadata and file lists. Uses nfpm from PATH, or downloads the pinned
# release below and verifies its checksum.
set -euo pipefail

if [[ $# -ne 5 ]]; then
  echo "usage: $0 <x86_64|aarch64> <agentsight> <agentpprof> <version> <out-dir>" >&2
  exit 2
fi
arch="$1" agentsight="$2" agentpprof="$3" version="$4" out="$5"
repo_root="$(cd "$(dirname "$0")/../.." && pwd)"

NFPM_VERSION=2.49.2
case "$arch" in
  x86_64) deb_arch=amd64 nfpm_asset=Linux_x86_64
          nfpm_sha256=494554fc9105c0bcea5c5e8e6cb9b4ac155ff5b22f27501c9e9e8d8803ca1c15 ;;
  aarch64) deb_arch=arm64 nfpm_asset=Linux_arm64
           nfpm_sha256=c8fbda66464c76d0dff238ac6edbca5d818c14b333a10611f7dd9a492b7cefde ;;
  *) echo "unsupported architecture: $arch" >&2; exit 2 ;;
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

nfpm="$(command -v nfpm || true)"
if [[ -z "$nfpm" ]]; then
  tarball="nfpm_${NFPM_VERSION}_${nfpm_asset}.tar.gz"
  curl -fsSL --retry 3 -o "$work/$tarball" \
    "https://github.com/goreleaser/nfpm/releases/download/v${NFPM_VERSION}/${tarball}"
  echo "${nfpm_sha256}  $work/$tarball" | sha256sum -c -
  tar -xzf "$work/$tarball" -C "$work" nfpm
  nfpm="$work/nfpm"
fi

stage="$work/stage"
mkdir -p "$stage/completions" "$out"
out="$(cd "$out" && pwd)"
deb="$out/agentsight_${version}-1_${deb_arch}.deb"
rpm="$out/agentsight-${version}-1.${arch}.rpm"
install -m 0755 "$agentsight" "$stage/agentsight"
install -m 0755 "$agentpprof" "$stage/agentpprof"
# The packaged binary generates its own completions, so the script runs on the
# architecture it packages (the release matrix builds natively per arch).
"$stage/agentsight" completions bash > "$stage/completions/agentsight.bash"
"$stage/agentsight" completions zsh > "$stage/completions/_agentsight"
"$stage/agentsight" completions fish > "$stage/completions/agentsight.fish"

install -m 0644 "$repo_root/LICENSE" "$repo_root/README.md" "$stage/"

export PKG_ARCH="$deb_arch" PKG_VERSION="$version"
cd "$stage"
"$nfpm" package --config "$repo_root/packaging/nfpm/agentsight.yaml" --packager deb --target "$deb"
"$nfpm" package --config "$repo_root/packaging/nfpm/agentsight.yaml" --packager rpm --target "$rpm"

test -s "$deb"
test -s "$rpm"
dpkg-deb --info "$deb" | grep -F "Version: ${version}-1"
dpkg-deb --contents "$deb" | grep -F './usr/bin/agentsight'
if command -v rpm >/dev/null; then
  rpm -qip "$rpm" | grep -E "^Version +: ${version}$"
  rpm -qlp "$rpm" | grep -Fx /usr/bin/agentsight
fi
(cd "$out" && sha256sum "$(basename "$deb")" > "$(basename "$deb").sha256" \
  && sha256sum "$(basename "$rpm")" > "$(basename "$rpm").sha256")
echo "built $deb and $rpm"
