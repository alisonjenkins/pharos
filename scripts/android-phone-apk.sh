# Build, align and sign the Pharos phone APK (spec 044, T17). Run from
# anywhere in the repo as `nix run .#android-phone-apk [-- --release]`.
#
# One libmain.so carries the shared UI and the car's media service: dx
# builds it with the dx activity, pharos-classgen writes the car's entry
# classes against it, and they go in as the next classesN.dex after gradle's.
#
# Signing uses a keystore YOU provide, as for the TV APK:
#   PHAROS_ANDROID_KEYSTORE            path to the .keystore / .jks
#   PHAROS_ANDROID_KEYSTORE_PASS_FILE  file holding the store+key password
#   PHAROS_ANDROID_KEY_ALIAS           key alias in that keystore
# Optional:
#   PHAROS_ANDROID_APK_OUT             output path (default target/pharos-phone-<profile>.apk)
#   PHAROS_ANDROID_VERSION_CODE        versionCode (default minutes since 2026-01-01 UTC)
#   PHAROS_ANDROID_VERSION_NAME        versionName (default dx's, from the crate version)
#   PHAROS_TV_SERVER                   the server the build points at, as the UI's
#                                      BUILD_SERVER reads it (default: the first line of
#                                      ~/.config/pharos/server if there is one, else none
#                                      and the app asks on first run; empty = none); its
#                                      host is the one whose links the app opens (ADR 0172)

set -euo pipefail

profile=debug
dx_flags=()
for arg in "$@"; do
  case "$arg" in
    --release) profile=release; dx_flags+=(--release) ;;
    *) echo "android-phone-apk: unknown argument: $arg" >&2; exit 2 ;;
  esac
done

# Spec 051 FR-901: the server the app talks to until its Settings change it.
# No address lives in the repo. PHAROS_TV_SERVER names one (set it empty for
# none); unset, the first line of ${XDG_CONFIG_HOME:-~/.config}/pharos/server
# is used when that file exists; else no server is named and the app asks on
# first run.
server_file=${XDG_CONFIG_HOME:-$HOME/.config}/pharos/server
if [ -z "${PHAROS_TV_SERVER+set}" ] && [ -f "$server_file" ]; then
  PHAROS_TV_SERVER=$(head -n 1 "$server_file" | tr -d '[:space:]')
fi
export PHAROS_TV_SERVER="${PHAROS_TV_SERVER-}"
if [ -z "$PHAROS_TV_SERVER" ]; then
  unset PHAROS_TV_SERVER
  echo "android: building with no server named; the app asks on first run" >&2
fi

missing=0
for var in PHAROS_ANDROID_KEYSTORE PHAROS_ANDROID_KEYSTORE_PASS_FILE PHAROS_ANDROID_KEY_ALIAS; do
  if [ -z "${!var:-}" ]; then
    echo "android-phone-apk: $var is not set" >&2
    missing=1
  fi
done
[ "$missing" -eq 0 ] || exit 1
for f in "$PHAROS_ANDROID_KEYSTORE" "$PHAROS_ANDROID_KEYSTORE_PASS_FILE"; do
  if [ ! -f "$f" ]; then
    echo "android-phone-apk: no such file: $f" >&2
    exit 1
  fi
done
PHAROS_ANDROID_KEYSTORE=$(realpath "$PHAROS_ANDROID_KEYSTORE")
PHAROS_ANDROID_KEYSTORE_PASS_FILE=$(realpath "$PHAROS_ANDROID_KEYSTORE_PASS_FILE")

root=$(git rev-parse --show-toplevel)
cd "$root"
target_dir=$root/target
out=${PHAROS_ANDROID_APK_OUT:-$target_dir/pharos-phone-$profile.apk}
gradle_root=$target_dir/dx/pharos-phone/$profile/android/app
main_dir=$gradle_root/app/src/main

# pharos-ui includes the page visualiser's wasm bundle at compile time, as for
# the TV; without this step a clean tree fails to build or ships a stale one.
echo "android-phone-apk: building the page visualiser" >&2
nix develop -c sh scripts/tv-visualiser.sh
echo "android-phone-apk: building the page HLS engine" >&2
nix develop -c sh scripts/tv-hls.sh

# shellcheck disable=SC2016 # expanded by the dev shell, not here
android_home=$(nix develop .#android -c sh -c 'echo "$ANDROID_HOME"')
build_tools=$android_home/build-tools/35.0.0
platform=$android_home/platforms/android-36/android.jar

# Phones are arm64; a 32-bit-only phone is not a target (spec 044).
echo "android-phone-apk: 1/6 building libmain.so for arm64 ($profile)" >&2
# The manifest names xml/automotive_app_desc, which only the overlay in step
# 3 supplies, and dx has no setting to add resources. So dx's own gradle run
# fails at resource linking after it has built libmain.so and written the
# project; step 4 runs gradle again with the resources in place. Removing the
# old library first means one found afterwards came from this build.
rm -rf "$main_dir/jniLibs"
dx_status=0
nix develop .#android -c dx build --platform android --package pharos-phone \
  --bin pharos-phone --features mobile --target aarch64-linux-android \
  "${dx_flags[@]}" || dx_status=$?
[ -f "$main_dir/jniLibs/arm64-v8a/libmain.so" ] && [ -f "$gradle_root/gradlew" ] || {
  echo "android-phone-apk: dx build failed with status $dx_status and left no libmain.so or gradle project (see its error above)" >&2
  exit 1
}
if [ "$dx_status" -ne 0 ]; then
  echo "android-phone-apk: dx assemble status=$dx_status, expected before the resource overlay; libmain.so is built, continuing" >&2
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

echo "android-phone-apk: 2/6 writing the car's entry classes for libmain" >&2
nix develop -c cargo run -q -p pharos-classgen -- --lib main "$tmp/classes"
mapfile -t classes < <(find "$tmp/classes" -name '*.class')
[ "${#classes[@]}" -gt 0 ] || {
  echo "android-phone-apk: pharos-classgen wrote no classes" >&2
  exit 1
}
mkdir -p "$tmp/dex"
nix develop .#android -c "$build_tools/d8" --release --min-api 26 \
  --lib "$platform" --output "$tmp/dex" "${classes[@]}"

# dx has no setting for the launcher icon or app_name: lay the shared
# Pharos resources, then the phone's own, over the project it generated.
echo "android-phone-apk: 3/6 laying the Pharos resources over dx's" >&2
cp -r crates/pharos-ui/android/res/. "$main_dir/res/"
cp -r crates/pharos-phone/android/res/. "$main_dir/res/"
rm -f "$main_dir/res/README.md"

# FR-603 / ADR 0172: the app opens links to the server it was built for. A
# build that names none keeps the manifest's placeholder host
# (pharos-link-host.invalid), which no link matches, so no link opens in it.
if [ -n "${PHAROS_TV_SERVER:-}" ]; then
  link_server=$PHAROS_TV_SERVER
  link_host=${link_server#https://}
  link_host=${link_host%%/*}
  link_host=${link_host%%:*}
  case $link_server in
    https://?*) ;;
    *) echo "android-phone-apk: PHAROS_TV_SERVER '$link_server' is not an https:// address" >&2; exit 1 ;;
  esac
  sed -i "s/pharos-link-host\.invalid/$link_host/" "$main_dir/AndroidManifest.xml"
  grep -q "android:host=\"$link_host\"" "$main_dir/AndroidManifest.xml" || {
    echo "android-phone-apk: could not set the link host $link_host in $main_dir/AndroidManifest.xml" >&2
    exit 1
  }
  echo "android-phone-apk: links to $link_host open in the app" >&2
else
  echo "android-phone-apk: no server named, so no links open in the app" >&2
fi

# dx writes versionCode 1 every build; count minutes since 2026-01-01 UTC so
# every build installs as newer (as the TV script does).
version_code=${PHAROS_ANDROID_VERSION_CODE:-$((($(date -u +%s) - 1767225600) / 60))}
sed -i "s/versionCode = [0-9]*/versionCode = $version_code/" "$gradle_root/app/build.gradle.kts"
grep -q "versionCode = $version_code" "$gradle_root/app/build.gradle.kts" || {
  echo "android-phone-apk: could not set versionCode $version_code" >&2
  exit 1
}
if [ -n "${PHAROS_ANDROID_VERSION_NAME:-}" ]; then
  sed -i "s/versionName = \"[^\"]*\"/versionName = \"$PHAROS_ANDROID_VERSION_NAME\"/" "$gradle_root/app/build.gradle.kts"
  grep -q "versionName = \"$PHAROS_ANDROID_VERSION_NAME\"" "$gradle_root/app/build.gradle.kts" || {
    echo "android-phone-apk: could not set versionName $PHAROS_ANDROID_VERSION_NAME" >&2
    exit 1
  }
fi

echo "android-phone-apk: 4/6 assembling with gradle" >&2
apk_dir=$gradle_root/app/build/outputs/apk
rm -rf "$apk_dir"
# dx's template marks only the debug build type debuggable, so a release
# build must assemble the release variant or it ships debuggable.
case $profile in
  release) assemble=assembleRelease ;;
  *) assemble=assembleDebug ;;
esac
(cd "$gradle_root" && nix develop "$root#android" -c ./gradlew --quiet "$assemble") || {
  echo "android-phone-apk: gradle $assemble failed (see its error above)" >&2
  exit 1
}
built=$(find "$apk_dir" -name '*.apk' | head -n 1)
[ -n "$built" ] || {
  echo "android-phone-apk: no APK found under $apk_dir" >&2
  exit 1
}
debuggable=$("$build_tools/aapt2" dump xmltree --file AndroidManifest.xml "$built" | grep -c 'android:debuggable.*=true' || true)
echo "android-phone-apk: gradle $assemble built $(basename "$built") debuggable=$debuggable" >&2
if [ "$profile" = release ] && [ "$debuggable" != 0 ]; then
  echo "android-phone-apk: the release APK is debuggable; refusing to sign it" >&2
  exit 1
fi

# Gradle may already split its own code over several dex files (a debug
# build at minSdk 26 does). ART loads classes.dex, classes2.dex, ... up to the
# first gap, so the car's classes take the next free index.
cp "$built" "$tmp/unsigned.apk"
last=$(unzip -Z1 "$tmp/unsigned.apk" | sed -n 's/^classes\([0-9]*\)\.dex$/\1/p' | sed 's/^$/1/' | sort -n | tail -n 1)
car_dex=classes$((${last:-1} + 1)).dex
echo "android-phone-apk: 5/6 adding the car's classes as $car_dex (gradle wrote ${last:-1})" >&2
mv "$tmp/dex/classes.dex" "$tmp/$car_dex"
(cd "$tmp" && zip -q -0 unsigned.apk "$car_dex")

PHAROS_TV_SERVER="${PHAROS_TV_SERVER-}" AAPT2=$build_tools/aapt2 bash "$root/scripts/android-phone-apk-check.sh" "$tmp/unsigned.apk" || {
  echo "android-phone-apk: the built APK failed its checks; not signing it" >&2
  exit 1
}

echo "android-phone-apk: 6/6 aligning and signing" >&2
mkdir -p "$(dirname "$out")"
"$build_tools/zipalign" -f -p 4 "$tmp/unsigned.apk" "$tmp/aligned.apk"
nix develop .#android -c "$build_tools/apksigner" sign \
  --ks "$PHAROS_ANDROID_KEYSTORE" \
  --ks-pass "file:$PHAROS_ANDROID_KEYSTORE_PASS_FILE" \
  --ks-key-alias "$PHAROS_ANDROID_KEY_ALIAS" \
  --out "$out" "$tmp/aligned.apk"
nix develop .#android -c "$build_tools/apksigner" verify --print-certs "$out" | sed -n '1,2p'
ls -l "$out"
