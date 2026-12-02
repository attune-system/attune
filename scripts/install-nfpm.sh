#!/usr/bin/env bash
set -euo pipefail

install_dir=${1:?Usage: install-nfpm.sh <install-directory>}
version=2.41.1

# https://github.com/goreleaser/nfpm/releases/download/v2.41.1/checksums.txt
case "$(uname -m)" in
    x86_64)
        arch=x86_64
        digest=b3cf95aa6dabed836d09ad7f0c190a13c74c5b1304db60846f0f702ee407f430
        ;;
    aarch64)
        arch=arm64
        digest=17350a838c8e2c422c6e573ed379b18424565d2de8a2b1cb1b20211976124eb5
        ;;
    *)
        printf 'Unsupported host architecture for nfpm.\n' >&2
        exit 1
        ;;
esac

mkdir -p -- "$install_dir"
stage_dir=$(mktemp -d "$install_dir/.nfpm.XXXXXX")
trap 'rm -rf -- "$stage_dir"' EXIT
trap 'exit 1' HUP INT TERM
archive="nfpm_${version}_Linux_${arch}.tar.gz"

curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    --retry 3 --output "$stage_dir/$archive" \
    "https://github.com/goreleaser/nfpm/releases/download/v${version}/${archive}"

if ! (cd "$stage_dir" && printf '%s  %s\n' "$digest" "$archive" | sha256sum --check --status); then
    printf 'SHA-256 verification failed for %s.\n' "$archive" >&2
    exit 1
fi

tar -xzf "$stage_dir/$archive" -C "$stage_dir" nfpm
chmod 0755 "$stage_dir/nfpm"
mv -fT -- "$stage_dir/nfpm" "$install_dir/nfpm"
