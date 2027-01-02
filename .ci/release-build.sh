#!/usr/bin/env bash
# The binaries of a release: static x86_64 Linux (musl, linked by the toolchain's own rust-lld), one per program, and
# SHA256SUMS, into $RELEASE_OUT (release-out/ by default). Publishes nothing. Called by scripts/release.sh; run it
# alone to rehearse.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
cd "$root"
if [[ -z ${CMLR_RELEASE_SHELL:-} ]]; then
  # the C compiler for the TLS library, from the pinned shell; this script again inside it
  export CMLR_RELEASE_SHELL=1
  exec nix-shell .ci/release-shell.nix --run 'exec bash .ci/release-build.sh'
fi
out=${RELEASE_OUT:-$root/release-out}
target=x86_64-unknown-linux-musl
bins=(cmlr-outbound-bridge cmlr-inbound-bridge)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages and C objects: map every local prefix to a neutral one.
remap=(--remap-path-prefix="$root=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-cc}"
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$root=/src -ffile-prefix-map=$cargo_home=/cargo"
# What an earlier build left must not be there to take if this one fails.
rm -f -- "$out/SHA256SUMS"
for bin in "${bins[@]}"; do
  rm -f -- "$out/$bin-x86_64-linux-musl" "$CARGO_TARGET_DIR/$target/release/$bin"
done
rustup target add "$target"
cargo build --release --locked --target "$target"

mkdir -p "$out"
assets=()
for bin in "${bins[@]}"; do
  asset=$bin-x86_64-linux-musl
  install -m 0755 "$CARGO_TARGET_DIR/$target/release/$bin" "$out/$asset"
  kind=$(file -b "$out/$asset")
  grep -q 'static' <<< "$kind" || { echo "$asset is not statically linked: $kind" >&2; exit 1; }
  if grep -a -q -F -e "$root" -e "$cargo_home" -e "$sysroot" "$out/$asset"; then
    echo "a build path is left in $asset" >&2
    exit 1
  fi
  assets+=("$asset")
done
(cd "$out" && sha256sum "${assets[@]}" > SHA256SUMS)
# Each must start: without its settings it says why not and ends with 1.
for asset in "${assets[@]}"; do
  code=0
  env -i BRIDGE_PORT=none INBOUND_BRIDGE_PORT=none "$out/$asset" > /dev/null 2>&1 || code=$?
  [[ $code == 1 ]] || { echo "$asset does not start: exit $code" >&2; exit 1; }
done
