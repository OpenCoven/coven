#!/usr/bin/env bash
# Run from a clean repository checkout on Apple Silicon with Xcode selected.
set -euo pipefail
umask 077
cd "$(dirname "$0")/../.."
out=${1:?supply a new absolute output directory}
[[ "$out" = /* && ! -e "$out" ]] || exit 2
[[ "$(cbindgen --version)" = "cbindgen 0.29.4" ]] || exit 2
[[ -z "$(git status --porcelain)" ]] || { echo "Use a clean checkout" >&2; exit 2; }
src=crates/coven-mobile-apple
mkdir "$out"
mkdir "$out/Headers" "$out/simulator"
export CARGO_TARGET_DIR="$out/target"
export IPHONEOS_DEPLOYMENT_TARGET=16.0 MACOSX_DEPLOYMENT_TARGET=13.0
{
    git rev-parse HEAD 'HEAD^{tree}'
    rustc -Vv
    cargo --version
    cbindgen --version
    swift --version
    xcodebuild -version
    for sdk in macosx iphoneos iphonesimulator; do
        echo "$sdk $(xcrun --sdk "$sdk" --show-sdk-version)"
    done
} > "$out/source.txt"

cbindgen --config "$src/cbindgen.toml" "$src/src/lib.rs" --output "$out/Headers/CovenMobile.h"
cp "$src/module.modulemap" "$out/Headers/"
lib=libcoven_mobile_apple.a
for target in aarch64-apple-darwin aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios; do
    echo "$target" >> "$out/source.txt"
    cargo build --locked --release -p coven-mobile-apple --target "$target"
done
xcrun lipo -create "$CARGO_TARGET_DIR/aarch64-apple-ios-sim/release/$lib" \
    "$CARGO_TARGET_DIR/x86_64-apple-ios/release/$lib" -output "$out/simulator/$lib"
xc="$out/CovenMobile.xcframework"
xcodebuild -create-xcframework \
    -library "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/$lib" -headers "$out/Headers" \
    -library "$CARGO_TARGET_DIR/aarch64-apple-ios/release/$lib" -headers "$out/Headers" \
    -library "$out/simulator/$lib" -headers "$out/Headers" -output "$xc"
cargo build --locked --release -p coven-mobile-apple --example loopback
cp "$CARGO_TARGET_DIR/release/examples/loopback" "$out/host"
compile() {
    local arch=$1 sdk=$2 triple=$3 slice="$xc/$4"
    xcrun --sdk "$sdk" swiftc -swift-version 6 -parse-as-library \
        -sdk "$(xcrun --sdk "$sdk" --show-sdk-path)" -target "$triple" \
        -I "$slice/Headers" "$src"/swift/*.swift "$slice/$lib" \
        -framework Security -framework SystemConfiguration -o "$out/$arch"
}
compile mac macosx arm64-apple-macosx13.0 macos-arm64
compile sim iphonesimulator arm64-apple-ios16.0-simulator ios-arm64_x86_64-simulator
compile intel iphonesimulator x86_64-apple-ios16.0-simulator ios-arm64_x86_64-simulator
compile device iphoneos arm64-apple-ios16.0 ios-arm64
git diff --quiet HEAD
[[ "$(git rev-parse HEAD)" = "$(head -1 "$out/source.txt")" ]]
(cd "$out" && { find CovenMobile.xcframework -type f | LC_ALL=C sort | xargs shasum -a 256
    shasum -a 256 source.txt host mac sim intel device target/*/release/libcoven_mobile_apple.a
} > SHA256SUMS)
