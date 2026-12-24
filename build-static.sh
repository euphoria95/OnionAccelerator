#!/usr/bin/env bash
# One static onion-accelerator per processor, in dist/: no libc, Python or library is
# needed where it runs. The C parts (SQLite, liblzma, bzip2, ring) are compiled by zig, which
# brings its own musl headers for every target, so an x86_64 machine builds both.
#
#   ./build-static.sh                    x86_64 and aarch64
#   ./build-static.sh aarch64            only that one
#   ./build-static.sh test [ARGS...]     every Rust test, built this way, on this x86_64
#   ZIG="python3 -m ziglang" ...            another zig
#
# Needs: rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl; zig >= 0.13.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
export ZIG=${ZIG:-zig}
DIST=$HERE/dist
WRAP=$HERE/target/zig-wrappers
mkdir -p "$DIST" "$WRAP"

# The compiled file names no directory of the machine that built it.
CARGO_DIR=${CARGO_HOME:-$HOME/.cargo}
export OA_PREFIX_MAPS="-ffile-prefix-map=$CARGO_DIR=cargo -ffile-prefix-map=$HERE=src"

# cc-rs names the target in rustc's words, which zig does not read; the wrapper names it in
# zig's.
cat >"$WRAP/ar" <<'SH'
#!/bin/sh
exec $ZIG ar "$@"
SH
chmod +x "$WRAP/ar"

# static_cargo ARCH COMMAND ARGS...: cargo, set up to build for ARCH.
static_cargo() {
    local arch=$1 command=$2 target=$1-unknown-linux-musl under
    shift 2
    under=${target//-/_}
    cat >"$WRAP/cc-$arch" <<SH
#!/usr/bin/env bash
args=()
for a in "\$@"; do
    case \$a in --target=*) ;; *) args+=("\$a") ;; esac
done
exec \$ZIG cc -target $arch-linux-musl -fno-sanitize=undefined \$OA_PREFIX_MAPS "\${args[@]}"
SH
    chmod +x "$WRAP/cc-$arch"
    env "CC_$under=$WRAP/cc-$arch" "AR_$under=$WRAP/ar" \
        "CARGO_TARGET_${under^^}_LINKER=rust-lld" \
        "CARGO_TARGET_${under^^}_RUSTFLAGS=-C target-feature=+crt-static --remap-path-prefix=$CARGO_DIR=cargo --remap-path-prefix=$HERE=src" \
        CARGO_PROFILE_RELEASE_STRIP=symbols CARGO_INCREMENTAL=0 \
        cargo "$command" --manifest-path "$HERE/Cargo.toml" --locked --target "$target" "$@"
}

if [ "${1:-}" = test ]; then
    shift
    static_cargo x86_64 test --workspace "$@"
    exit
fi

for arch in ${*:-x86_64 aarch64}; do
    case $arch in
        x86_64|aarch64) ;;
        *) echo "build-static: no processor '$arch': x86_64 or aarch64" >&2; exit 2 ;;
    esac
done
for arch in ${*:-x86_64 aarch64}; do
    static_cargo "$arch" build --release -p onion-accelerator --bin onion-accelerator
    install -m 755 "$HERE/target/$arch-unknown-linux-musl/release/onion-accelerator" \
        "$DIST/onion-accelerator-linux-$arch"
done
(cd "$DIST" && sha256sum onion-accelerator-linux-* >SHA256SUMS && cat SHA256SUMS)
