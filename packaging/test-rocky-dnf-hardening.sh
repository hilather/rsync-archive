#!/usr/bin/env bash
# Guards: Rocky dnf install must not pull full coreutils (conflicts with
# coreutils-single) and must --allowerasing for curl vs curl-minimal.
# Require Rocky 8, 9, and 10 in both packages.yml and release.yml.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PACKAGES_YML="${ROOT}/.github/workflows/packages.yml"
RELEASE_YML="${ROOT}/.github/workflows/release.yml"
DEPS="${ROOT}/packaging/install-rocky-build-deps.sh"
BUILD="${ROOT}/packaging/build-native-packages.sh"
README="${ROOT}/README.md"

[[ -f "$PACKAGES_YML" ]] || { echo "FAIL: missing $PACKAGES_YML" >&2; exit 1; }
[[ -f "$RELEASE_YML" ]] || { echo "FAIL: missing $RELEASE_YML" >&2; exit 1; }
[[ -f "$DEPS" ]] || { echo "FAIL: missing $DEPS" >&2; exit 1; }
[[ -f "$BUILD" ]] || { echo "FAIL: missing $BUILD" >&2; exit 1; }

fail=0
pass() { echo "PASS: $1"; }
bad() { echo "FAIL: $1" >&2; fail=$((fail + 1)); }

has_rocky_image() {
  local yml="$1" ver="$2"
  grep -q "rockylinux/rockylinux:${ver}" "$yml" && return 0
  grep -q 'rockylinux/rockylinux:${{ matrix.rocky }}' "$yml" && grep -q "\"${ver}\"" "$yml"
}

for yml in "$PACKAGES_YML" "$RELEASE_YML"; do
  base="$(basename "$yml")"
  has_rocky_image "$yml" 8 && pass "$base has Rocky 8 image" || bad "$base: no Rocky 8 image"
  has_rocky_image "$yml" 9 && pass "$base has Rocky 9 image" || bad "$base: no Rocky 9 image"
  has_rocky_image "$yml" 10 && pass "$base has Rocky 10 image" || bad "$base: no Rocky 10 image"
done

grep -q 'install-rocky-build-deps.sh' "$PACKAGES_YML" && pass "packages.yml calls dnf helper" || bad "packages.yml does not call dnf helper"
grep -q 'install-rocky-build-deps.sh' "$RELEASE_YML" && pass "release.yml calls dnf helper" || bad "release.yml does not call dnf helper"
grep -q 'build-native-packages.sh' "$PACKAGES_YML" && pass "packages.yml calls package builder" || bad "packages.yml missing builder"
grep -q 'build-native-packages.sh' "$RELEASE_YML" && pass "release.yml calls package builder" || bad "release.yml missing builder"

if grep -E '^\s+coreutils(\s|$)' "$DEPS"; then
  bad "dnf helper must not install full coreutils (conflicts with coreutils-single)"
else
  pass "dnf helper does not install full coreutils"
fi
grep -q -- '--allowerasing' "$DEPS" && pass "dnf helper uses --allowerasing" || bad "missing --allowerasing"
grep -q powertools "$DEPS" && pass "Rocky 8 PowerTools" || bad "missing powertools"
grep -q crb "$DEPS" && pass "Rocky 9/10 CRB" || bad "missing crb"
grep -q '9|10' "$DEPS" && pass "Rocky 10 shares CRB with 9" || bad "Rocky 10 not handled in helper"

grep -q 'shell: /usr/bin/bash' "$PACKAGES_YML" && pass "packages.yml forces /usr/bin/bash" || bad "packages.yml must defaults.run.shell /usr/bin/bash"
grep -q 'shell: /usr/bin/bash' "$RELEASE_YML" && pass "release.yml Rocky jobs force /usr/bin/bash" || bad "release.yml Rocky jobs must defaults.run.shell /usr/bin/bash"
grep -q 'bash file' "$DEPS" && pass "dnf helper installs bash and file" || bad "dnf helper must install bash and file"

if grep -q 'cargo test --release' "$PACKAGES_YML" "$RELEASE_YML"; then
  bad "workflows must not cargo test --release (panic=abort)"
else
  pass "workflows do not cargo test --release"
fi
grep -q 'cargo build --release --locked' "$BUILD" \
  && pass "release build is cargo build --release --locked" \
  || bad "missing cargo build --release --locked"
grep -q 'rename_rpm_with_distro' "$BUILD" \
  && pass "RPMs renamed with DISTRO_LABEL so Rocky 8/9/10 do not clobber" \
  || bad "RPM flatten would overwrite rocky8 with rocky9"
grep -q 'SKIP_TARBALL' "$BUILD" \
  && pass "builder supports SKIP_TARBALL" \
  || bad "builder must support SKIP_TARBALL so release tarball names stay"
if grep -q -- '-name '\''\*.rpm'\''' "$BUILD" && grep -q 'size 0c' "$BUILD"; then
  pass "empty-artifact check is limited to shippable globs"
else
  bad "empty-artifact check must only fail on *.rpm / *.tar.gz / *.sha256 (not empty rpm-requires.txt)"
fi
grep -q 'SKIP_TARBALL=1' "$RELEASE_YML" \
  && pass "release.yml sets SKIP_TARBALL=1" \
  || bad "release.yml must SKIP_TARBALL so existing tarball names stay"
grep -q 'dist/\*\.rpm' "$RELEASE_YML" \
  && pass "release.yml uploads *.rpm" \
  || bad "release.yml publish/upload must include dist/*.rpm"

if grep -q 'PACKAGE_FAMILY:-rpm' "$BUILD" && ! grep -q 'packager deb' "$BUILD"; then
  pass "builder defaults to rpm and has no deb path"
else
  bad "builder must default PACKAGE_FAMILY=rpm and not emit .deb"
fi

grep -q 'dnf install' "$README" && pass "README documents dnf install" || bad "README must document dnf install of the RPM"
grep -q '\.rpm' "$README" && pass "README mentions .rpm" || bad "README must mention .rpm"
grep -q 'rocky8' "$README" && grep -q 'rocky9' "$README" && grep -q 'rocky10' "$README" \
  && pass "README names Rocky 8/9/10 RPM assets" \
  || bad "README must tell users to pick rocky8 / rocky9 / rocky10 RPMs"

# | tee steps must run under pipefail. GitHub default shell is bash -e {0}
# (no pipefail). A file-level grep is not enough: Rocky jobs already set
# defaults.run.shell with -o pipefail, which must not cover ubuntu/publish.
if python3 "$ROOT/packaging/check-release-tee-pipefail.py" "$RELEASE_YML"; then
  pass "release.yml | tee steps run under pipefail"
else
  bad "release.yml has a | tee step without pipefail"
fi

[[ "$fail" -eq 0 ]] || exit 1
echo "OK: Rocky dnf / workflow hardening ($ROOT)"
