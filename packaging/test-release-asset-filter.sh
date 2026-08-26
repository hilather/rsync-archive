#!/usr/bin/env bash
# Regression: GitHub Releases reject empty blobs. Flatten/upload must only
# include non-empty files.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/release"
: >"$TMP/release/file-info.txt"
echo "ok" >"$TMP/release/file-info-rocky9.txt"
echo "rpm-bytes" >"$TMP/release/rsync-archive-0.0.0-1.rocky8.x86_64.rpm"
printf '' >"$TMP/release/empty.sha256"

mapfile -t files < <(
  find "$TMP/release" -maxdepth 1 -type f ! -name '.*' -size +0c -printf '%f\n' | sort
)
mapfile -t empty_files < <(
  find "$TMP/release" -maxdepth 1 -type f ! -name '.*' -size 0c -printf '%f\n' | sort || true
)

echo "non-empty: ${files[*]}"
echo "empty: ${empty_files[*]}"

printf '%s\n' "${files[@]}" | grep -qx 'rsync-archive-0.0.0-1.rocky8.x86_64.rpm'
printf '%s\n' "${files[@]}" | grep -qx 'file-info-rocky9.txt'
if printf '%s\n' "${files[@]}" | grep -qx 'file-info.txt'; then
  echo "FAIL: empty file-info.txt must not be in upload list" >&2
  exit 1
fi
if printf '%s\n' "${files[@]}" | grep -qx 'empty.sha256'; then
  echo "FAIL: empty sha256 sidecar must not be in upload list" >&2
  exit 1
fi
[[ "${#files[@]}" -eq 2 ]] || {
  echo "FAIL: expected 2 non-empty assets, got ${#files[@]}" >&2
  exit 1
}
[[ "${#empty_files[@]}" -eq 2 ]] || {
  echo "FAIL: expected 2 empty files detected, got ${#empty_files[@]}" >&2
  exit 1
}

# release.yml must drop 0-byte files before softprops upload.
if ! grep -q 'size +0c\|-size 0' "$ROOT/.github/workflows/release.yml"; then
  echo "FAIL: release.yml must skip or delete 0-byte assets before upload" >&2
  exit 1
fi

echo "OK: release asset filter skips empty files ($ROOT)"
