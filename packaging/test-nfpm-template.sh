#!/usr/bin/env bash
# Guards: nfpm template installs the binary to /usr/bin and carries Cargo.toml metadata.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMPL="${ROOT}/packaging/nfpm.yaml.tmpl"
BUILD="${ROOT}/packaging/build-native-packages.sh"

[[ -f "$TMPL" ]] || { echo "FAIL: missing $TMPL" >&2; exit 1; }

fail=0
pass() { echo "PASS: $1"; }
bad() { echo "FAIL: $1" >&2; fail=$((fail + 1)); }

grep -q 'dst: /usr/bin/rsync-archive' "$TMPL" && pass "installs to /usr/bin/rsync-archive" || bad "tmpl must dst /usr/bin/rsync-archive"
grep -q 'license: MIT' "$TMPL" && pass "license MIT" || bad "tmpl must set license MIT"
grep -q 'homepage: https://github.com/hilather/rsync-archive' "$TMPL" && pass "homepage URL" || bad "tmpl must set homepage"
grep -q 'Create non-solid 7z archives' "$TMPL" && pass "description from Cargo.toml" || bad "tmpl description missing"
grep -q 'name: "@NAME@"' "$TMPL" && pass "name placeholder" || bad "tmpl name placeholder"
grep -q 'version: "@VERSION@"' "$TMPL" && pass "version placeholder" || bad "tmpl version placeholder"
grep -q 'src: "@BIN@"' "$TMPL" && pass "bin placeholder" || bad "tmpl must use @BIN@ src"

if grep -Ei 'liblzma|depends:' "$TMPL"; then
  bad "tmpl must not declare liblzma or extra depends (portable default features)"
else
  pass "tmpl has no liblzma depends"
fi

grep -q 'exactly one' "$BUILD" && pass "builder asserts exactly one rpm" || bad "builder must assert exactly one rpm"
grep -q 'liblzma' "$BUILD" && pass "builder rejects liblzma requires" || bad "builder must check rpm requires"

[[ "$fail" -eq 0 ]] || exit 1
echo "OK: nfpm template metadata ($ROOT)"
