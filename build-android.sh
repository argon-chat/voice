#!/usr/bin/env bash
# Builds libargon_voice.so for Android and stages it under native/dist/<abi>/.
# POSIX twin of build-android.ps1; see that file (or the README) for the details.
#
#   ./build-android.sh                       # arm64-v8a + x86_64, release, bundled CA roots
#   ABIS="arm64-v8a" PROFILE=debug ./build-android.sh
#   TLS_ROOTS=native ./build-android.sh       # only for an SFU behind a private CA
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ABIS="${ABIS:-arm64-v8a x86_64}"
PROFILE="${PROFILE:-release}"
API_LEVEL="${API_LEVEL:-26}"

# Which TLS trust anchors the .so carries. Mirrors -TlsRoots in build-android.ps1.
#
#   webpki - bundles the Mozilla root set. The default, because the device store does
#            not work: on an API 36 image, connecting to a public host fails with
#            "no native root CA certificates found" — the roots have moved into the
#            Conscrypt APEX, where rustls-native-certs cannot see them.
#   native - reads the device store. Only for an SFU behind a private CA, and then
#            only on an image where that store is still readable.
TLS_ROOTS="${TLS_ROOTS:-webpki}"
case "$TLS_ROOTS" in
  webpki|native) ;;
  *) echo "TLS_ROOTS must be 'webpki' or 'native', got '$TLS_ROOTS'" >&2; exit 1 ;;
esac

command -v cargo >/dev/null || { echo "cargo not found. Install Rust: https://rustup.rs" >&2; exit 1; }
cargo ndk --version >/dev/null 2>&1 || { echo "cargo-ndk not found. Run: cargo install cargo-ndk" >&2; exit 1; }

ndk="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
if [ -z "$ndk" ] || [ ! -d "$ndk" ]; then
    cat >&2 <<'EOF'
Android NDK not found. Set ANDROID_NDK_HOME to an NDK r25+ install, e.g.

  sdkmanager "ndk;27.2.12479018"
  export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/27.2.12479018"
EOF
    exit 1
fi

declare -A TRIPLES=(
    [arm64-v8a]=aarch64-linux-android
    [x86_64]=x86_64-linux-android
    [armeabi-v7a]=armv7-linux-androideabi
    [x86]=i686-linux-android
)

installed="$(rustup target list --installed)"
abi_args=()
for abi in $ABIS; do
    triple="${TRIPLES[$abi]:-}"
    [ -n "$triple" ] || { echo "unknown ABI: $abi" >&2; exit 1; }
    grep -qx "$triple" <<<"$installed" || rustup target add "$triple"
    abi_args+=(-t "$abi")
done

dist="$root/dist"
mkdir -p "$dist"

cargo_args=(ndk "${abi_args[@]}" --platform "$API_LEVEL" -o "$dist" build -p argon-voice)
[ "$PROFILE" = "release" ] && cargo_args+=(--release)
cargo_args+=(--no-default-features --features "tls-${TLS_ROOTS}-roots")

echo "NDK:           $ndk"
echo "ABIs:          $ABIS"
echo "Profile:       $PROFILE"
echo "TLS roots:     $TLS_ROOTS"
( cd "$root" && cargo "${cargo_args[@]}" )

echo
echo "Staged libraries:"
find "$dist" -name libargon_voice.so -exec ls -lh {} \;

# libwebrtc's Android ADM is half Java. Without this jar in the APK the audio
# device module cannot be constructed and connect() produces silence.
jar="$(find "$root/target" -name libwebrtc.jar -print -quit 2>/dev/null || true)"
if [ -n "$jar" ]; then
    cp -f "$jar" "$dist/libwebrtc.jar"
    ls -lh "$dist/libwebrtc.jar"
else
    echo "WARNING: libwebrtc.jar not found under target/. See README." >&2
fi
