#!/bin/sh
set -eu
REPO_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$REPO_ROOT"
export LC_ALL=C

RUST_TARGET=x86_64-unknown-linux-gnu
CROSS_PREFIX=x86_64-linux-gnu

for tool in cargo rustup python3 readelf bun "$CROSS_PREFIX-gcc" "$CROSS_PREFIX-ar"; do
    command -v "$tool" >/dev/null 2>&1 || { echo "missing build dependency: $tool (see docs/packaging.md)" >&2; exit 1; }
done
python3 -c 'import yaml' || { echo "install scripts/requirements-build.txt before building" >&2; exit 1; }
[ -n "${SOURCE_DATE_EPOCH:-}" ] || command -v git >/dev/null 2>&1 || { echo "missing git or SOURCE_DATE_EPOCH" >&2; exit 1; }
test "$(bun --version)" = "$(cat .bun-version)" || { echo "use the Bun version in .bun-version" >&2; exit 1; }

mkdir -p build dist
STAGE=$(mktemp -d "$REPO_ROOT/build/.stage-web.XXXXXX")
trap 'rm -rf "$STAGE"' EXIT
trap 'exit 1' HUP INT TERM
CARGO_TARGET_DIR=$(CDPATH= cd -- "${CARGO_TARGET_DIR:-$REPO_ROOT/target}" 2>/dev/null || { mkdir -p "${CARGO_TARGET_DIR:-$REPO_ROOT/target}" && CDPATH= cd -- "${CARGO_TARGET_DIR:-$REPO_ROOT/target}"; } && pwd)
export CARGO_TARGET_DIR

mkdir -p "$STAGE/web-libs" "$STAGE/fonts"
for lib in ld-linux-x86-64.so.2 libgcc_s.so.1 libm.so.6 libc.so.6 libresolv.so.2 libnss_dns.so.2 libnss_files.so.2; do
    p=$("$CROSS_PREFIX-gcc" -print-file-name="$lib")
    test "$p" != "$lib" && test -r "$p" || { echo "compiler runtime library not found: $lib" >&2; exit 1; }
    cp "$p" "$STAGE/web-libs/$lib"
done
cp /etc/ssl/certs/ca-certificates.crt "$STAGE/ca-certificates.crt"
cp runtime/nsswitch.conf "$STAGE/nsswitch.conf"
cp /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc "$STAGE/fonts/"
for name in NotoSans NotoSansArabic NotoSansHebrew NotoSansDevanagari NotoSansThai; do
    cp "/usr/share/fonts/truetype/noto/$name-Regular.ttf" "$STAGE/fonts/"
done
cp /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf "$STAGE/fonts/"
for pkg in fonts-noto-cjk fonts-noto-core fonts-dejavu-core; do
    cp "/usr/share/doc/$pkg/copyright" "$STAGE/fonts/$pkg.copyright"
done

if [ "${FERRYMAN_SKIP_BUN_INSTALL:-0}" != "1" ]; then
    bun install --frozen-lockfile
fi
bun run build
cp -R dist/web "$STAGE/assets"

rustup target add "$RUST_TARGET"
env CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    cargo build --locked --profile dist --target "$RUST_TARGET" --bin ferryman-web -p ferryman-web --no-default-features --features lazycat
cp "$CARGO_TARGET_DIR/$RUST_TARGET/dist/ferryman-web" "$STAGE/ferryman-web"
chmod 755 "$STAGE/ferryman-web"

python3 scripts/check-artifacts.py write web "$STAGE"
rm -rf build/web
mv "$STAGE" build/web
trap - EXIT HUP INT TERM
