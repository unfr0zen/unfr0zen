#!/bin/sh
set -eu
cd "$(dirname "$0")"
export PATH="$PATH:/opt/homebrew/bin:/usr/local/bin:/usr/local/go/bin:$HOME/.local/bin:$PWD/../../../.work/go/bin"
command -v go >/dev/null || {
    echo "error: Install Go (brew install go) to build the embedded WireGuard client."
    exit 1
}
case "$PLATFORM_NAME" in
    iphoneos) minimum="-miphoneos-version-min=17.0" ;;
    iphonesimulator) minimum="-mios-simulator-version-min=17.0" ;;
    *) exit 1 ;;
esac
CC="$(xcrun --sdk "$PLATFORM_NAME" --find clang)"
export CC GOOS=ios CGO_ENABLED=1
set --
for arch in $ARCHS; do
    case "$arch" in
        x86_64) export GOARCH=amd64 ;;
        arm64) export GOARCH=arm64 ;;
        *) exit 1 ;;
    esac
    export CGO_CFLAGS="-arch $arch -isysroot $SDKROOT $minimum"
    export CGO_LDFLAGS="$CGO_CFLAGS"
    lib="$TARGET_TEMP_DIR/tunnel-$arch.a"
    go build -mod=readonly -trimpath -buildvcs=false -buildmode=c-archive -o "$lib" .
    set -- "$@" "$lib"
done
xcrun lipo -create "$@" -output "$BUILT_PRODUCTS_DIR/libNestTunnel.a"
