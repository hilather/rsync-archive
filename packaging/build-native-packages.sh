#!/usr/bin/env bash
# Build the release binary and a Rocky-style .rpm with nfpm.
#
# Usage (repo root, after gcc + rustc):
#   ./packaging/build-native-packages.sh
#   SKIP_BUILD=1 SKIP_TARBALL=1 PACKAGE_FAMILY=rpm DISTRO_LABEL=rocky8 \
#     OUT_DIR=dist ./packaging/build-native-packages.sh
#
# Env:
#   PACKAGE_FAMILY     default rpm (no .deb path in this repo)
#   SKIP_BUILD=1       skip cargo build (binary already at BIN_PATH)
#   SKIP_TARBALL=1     do not emit a tarball (release.yml owns tarball names)
#   OUT_DIR=dist
#   DISTRO_LABEL=rocky8
#   BIN_PATH           default target/release/rsync-archive
#   VERSION            default: Cargo.toml [package] version
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$ROOT"

export PATH="${HOME}/.cargo/bin:${HOME}/.local/bin:/usr/local/bin:/usr/bin:/bin:${PATH}"
if [[ -f "${HOME}/.cargo/env" ]]; then
    # shellcheck disable=SC1091
    . "${HOME}/.cargo/env"
fi

OUT_DIR="${OUT_DIR:-$ROOT/dist}"
NAME="${PACKAGE_NAME:-rsync-archive}"
MAINTAINER="${MAINTAINER:-rsync-archive contributors <noreply@localhost>}"
BIN_PATH="${BIN_PATH:-$ROOT/target/release/${NAME}}"
PACKAGE_FAMILY="${PACKAGE_FAMILY:-rpm}"
VERSION="${VERSION:-}"
if [[ -z "$VERSION" ]]; then
    VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
fi
VERSION="${VERSION#v}"

if [[ -z "${DISTRO_LABEL:-}" ]]; then
    if [[ -f /etc/os-release ]]; then
        # shellcheck source=/dev/null
        . /etc/os-release
        DISTRO_LABEL="${ID:-linux}${VERSION_ID:-}"
    else
        DISTRO_LABEL=linux
    fi
fi
DISTRO_LABEL="$(printf '%s' "$DISTRO_LABEL" | tr '[:upper:]' '[:lower:]' | tr -c 'a-z0-9._-' '-' | sed 's/-\+/-/g; s/^-//; s/-$//')"

ARCH_UNAME="$(uname -m)"
case "$ARCH_UNAME" in
    x86_64|amd64) ARCH_RPM=x86_64 ;;
    aarch64|arm64) ARCH_RPM=aarch64 ;;
    *) ARCH_RPM="$ARCH_UNAME" ;;
esac

if [[ "$PACKAGE_FAMILY" != "rpm" ]]; then
    echo "error: this repo packages RPMs only (PACKAGE_FAMILY=$PACKAGE_FAMILY)" >&2
    exit 2
fi

mkdir -p "$OUT_DIR"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
    echo "==> cargo build --release --locked --bin ${NAME}"
    command -v cargo
    cargo --version
    rustc --version
    cargo build --release --locked --bin "$NAME"
fi

if [[ ! -x "$BIN_PATH" ]]; then
    echo "error: release binary not executable: ${BIN_PATH}" >&2
    echo "error: build it first, or set BIN_PATH / unset SKIP_BUILD" >&2
    exit 1
fi
"$BIN_PATH" --help >/dev/null

if [[ "${SKIP_TARBALL:-0}" != "1" ]]; then
    TARBALL_BASE="${NAME}-${DISTRO_LABEL}-${ARCH_UNAME}"
    TARBALL="$OUT_DIR/${TARBALL_BASE}.tar.gz"
    STAGE="$OUT_DIR/.tarball-stage-$$"
    mkdir -p "$STAGE"
    cp -a "$BIN_PATH" "$STAGE/${NAME}"
    tar -C "$STAGE" -czf "$TARBALL" "$NAME"
    rm -rf "$STAGE"
    echo "Wrote $TARBALL"
    (
        cd "$OUT_DIR"
        sha256sum "$(basename "$TARBALL")" | tee "$(basename "$TARBALL").sha256"
    )
fi

install_nfpm() {
    if command -v nfpm >/dev/null 2>&1; then
        return 0
    fi
    echo "==> installing nfpm"
    local ver="${NFPM_VERSION:-v2.41.3}"
    local url="https://github.com/goreleaser/nfpm/releases/download/${ver}/nfpm_${ver#v}_Linux_x86_64.tar.gz"
    if [[ "$ARCH_UNAME" == "aarch64" ]]; then
        url="https://github.com/goreleaser/nfpm/releases/download/${ver}/nfpm_${ver#v}_Linux_arm64.tar.gz"
    fi
    curl --proto '=https' --tlsv1.2 --retry 3 --max-time 60 -fsSL "$url" | tar -xz -C /tmp nfpm
    mkdir -p "${HOME}/.local/bin"
    if install -m 755 /tmp/nfpm "${HOME}/.local/bin/nfpm" 2>/dev/null; then
        :
    elif command -v sudo >/dev/null 2>&1 && sudo install -m 755 /tmp/nfpm /usr/local/bin/nfpm; then
        :
    else
        install -m 755 /tmp/nfpm /usr/local/bin/nfpm
    fi
    export PATH="${HOME}/.local/bin:/usr/local/bin:${PATH}"
    command -v nfpm >/dev/null
}

# nfpm contents.src is relative to --config / cwd. Copy to a stable path under
# OUT_DIR so BIN_PATH can be anywhere (and so SKIP_BUILD does not require
# rewriting the template to an absolute path).
PACK_BIN="$OUT_DIR/.pack-bin/${NAME}"
mkdir -p "$(dirname "$PACK_BIN")"
cp -a "$BIN_PATH" "$PACK_BIN"
chmod 0755 "$PACK_BIN"
# Path in the yaml is relative to repo root (nfpm cwd).
PACK_BIN_REL="${PACK_BIN#"$ROOT"/}"

CONF="$OUT_DIR/nfpm-rpm.yaml"
# Escape replacement values that sed would treat as separators.
esc() { printf '%s' "$1" | sed -e 's/[&/\]/\\&/g'; }
sed \
    -e "s/@NAME@/$(esc "$NAME")/g" \
    -e "s/@VERSION@/$(esc "$VERSION")/g" \
    -e "s/@ARCH@/$(esc "$ARCH_RPM")/g" \
    -e "s|@MAINTAINER@|$(esc "$MAINTAINER")|g" \
    -e "s|@BIN@|$(esc "$PACK_BIN_REL")|g" \
    "$SCRIPT_DIR/nfpm.yaml.tmpl" > "$CONF"

install_nfpm
echo "==> nfpm pkg --packager rpm"
(
    cd "$ROOT"
    nfpm pkg --packager rpm --config "$CONF" --target "$OUT_DIR"
)

rename_rpm_with_distro() {
    # nfpm emits NAME-VERSION-1.x86_64.rpm for every distro. Matrix jobs
    # would clobber each other in the GitHub Release flatten step.
    shopt -s nullglob
    local f bn dest
    for f in "$OUT_DIR"/*.rpm; do
        bn="$(basename "$f")"
        case "$bn" in
            *."${DISTRO_LABEL}".*) continue ;;
        esac
        if [[ "$bn" =~ ^(.*)\.(x86_64|aarch64|noarch)\.rpm$ ]]; then
            dest="${BASH_REMATCH[1]}.${DISTRO_LABEL}.${BASH_REMATCH[2]}.rpm"
            mv -f "$f" "$OUT_DIR/$dest"
            echo "Renamed RPM $bn -> $dest"
        fi
    done
}

rename_rpm_with_distro

shopt -s nullglob
rpms=("$OUT_DIR"/*.rpm)
if [[ "${#rpms[@]}" -ne 1 ]]; then
    echo "error: expected exactly one .rpm in ${OUT_DIR}, found ${#rpms[@]}" >&2
    ls -la "$OUT_DIR" >&2 || true
    exit 1
fi
RPM="${rpms[0]}"
test -s "$RPM"
(
    cd "$OUT_DIR"
    sha256sum "$(basename "$RPM")" | tee "$(basename "$RPM").sha256"
)

if command -v rpm >/dev/null 2>&1; then
    echo "==> rpm -qpl $RPM"
    rpm -qpl "$RPM" | tee "$OUT_DIR/rpm-files.txt"
    grep -qx '/usr/bin/rsync-archive' "$OUT_DIR/rpm-files.txt"
    rpm -qp --requires "$RPM" | tee "$OUT_DIR/rpm-requires.txt"
    # nfpm does not auto-scan ELF deps; empty requires is expected (and is
    # not a GitHub Release asset). Keep a non-empty diagnostic for logs.
    if [[ ! -s "$OUT_DIR/rpm-requires.txt" ]]; then
        echo "(none)" | tee "$OUT_DIR/rpm-requires.txt"
    fi
    if grep -Ei 'liblzma|lzma' "$OUT_DIR/rpm-requires.txt"; then
        echo "error: RPM must not require liblzma (default-feature portable build)" >&2
        exit 1
    fi
fi

echo "==> artifacts in $OUT_DIR"
ls -la "$OUT_DIR"
# GitHub Releases reject 0-byte blobs. Only shippable names are uploaded.
empty="$(find "$OUT_DIR" -maxdepth 1 -type f -size 0c \
    \( -name '*.rpm' -o -name '*.tar.gz' -o -name '*.sha256' \) -print || true)"
if [[ -n "$empty" ]]; then
    echo "error: empty artifacts (GitHub will reject these):" >&2
    echo "$empty" >&2
    exit 1
fi
