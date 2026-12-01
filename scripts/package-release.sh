#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 4 ]]; then
  echo "Usage: $0 VERSION TARGET BINARY OUTPUT_DIRECTORY" >&2
  exit 2
fi

version=$1
target=$2
binary=$3
output=$4
name=jcode-maki-migrator

if [[ ! "$version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
  echo "Invalid release version: $version" >&2
  exit 2
fi
case "$target" in
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu|x86_64-apple-darwin|aarch64-apple-darwin) ;;
  *) echo "Unsupported release target: $target" >&2; exit 2 ;;
esac

staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
install -m 755 "$binary" "$staging/$name"
mkdir -p "$output"
tar -czf "$output/$name-v$version-$target.tar.gz" -C "$staging" "$name"
