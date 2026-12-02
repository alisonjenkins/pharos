# Build, align and sign the Android TV APK (spec 025). Run from anywhere in
# the repo as `nix run .#android-apk [-- --release]`.
#
# Signing uses a keystore YOU provide; this script never creates keys, and
# nothing here puts one in the repo or the nix store:
#   PHAROS_ANDROID_KEYSTORE            path to the .keystore / .jks
#   PHAROS_ANDROID_KEYSTORE_PASS_FILE  file holding the store+key password
#   PHAROS_ANDROID_KEY_ALIAS           key alias in that keystore
# Optional:
#   PHAROS_ANDROID_APK_OUT             output path (default target/pharos-tv-<profile>.apk)
#   PHAROS_ANDROID_AAB_OUT             --bundle output path (default target/pharos-tv-release.aab)
#   PHAROS_ANDROID_VERSION_CODE        versionCode (default minutes since 2026-01-01 UTC)
#   PHAROS_ANDROID_VERSION_NAME        versionName (default dx's, from the crate version)
#   CARGO_TARGET_DIR                   cargo/dx target dir (default <repo>/target)

# --bundle also writes a signed Android App Bundle for Google Play
# (ADR-0160) from the same build as the APK. Play takes release builds only.
profile=debug
dx_flags=()
bundle=0
for arg in "$@"; do
  case "$arg" in
    --release) profile=release; dx_flags+=(--release) ;;
    --bundle) bundle=1 ;;
    *) echo "android-apk: unknown argument: $arg" >&2; exit 2 ;;
  esac
done
if [ "$bundle" -eq 1 ] && [ "$profile" != release ]; then
  echo "android-apk: --bundle needs --release (Google Play refuses debuggable builds)" >&2
  exit 2
fi

missing=0
for var in PHAROS_ANDROID_KEYSTORE PHAROS_ANDROID_KEYSTORE_PASS_FILE PHAROS_ANDROID_KEY_ALIAS; do
  if [ -z "${!var:-}" ]; then
    echo "android-apk: $var is not set" >&2
    missing=1
  fi
done
[ "$missing" -eq 0 ] || exit 1
for f in "$PHAROS_ANDROID_KEYSTORE" "$PHAROS_ANDROID_KEYSTORE_PASS_FILE"; do
  if [ ! -f "$f" ]; then
    echo "android-apk: no such file: $f" >&2
    exit 1
  fi
done

# Absolute before the cd below, so a path relative to where this was run
# still names the same file for apksigner.
PHAROS_ANDROID_KEYSTORE=$(realpath "$PHAROS_ANDROID_KEYSTORE")
PHAROS_ANDROID_KEYSTORE_PASS_FILE=$(realpath "$PHAROS_ANDROID_KEYSTORE_PASS_FILE")

root=$(git rev-parse --show-toplevel)
cd "$root" || exit 1
target_dir=${CARGO_TARGET_DIR:-$root/target}
out=${PHAROS_ANDROID_APK_OUT:-$target_dir/pharos-tv-$profile.apk}

echo "android-apk: building the page visualiser" >&2
nix develop -c sh scripts/tv-visualiser.sh
echo "android-apk: building the page HLS engine" >&2
nix develop -c sh scripts/tv-hls.sh

gradle_root=$target_dir/dx/pharos-tv/$profile/android/app
main_dir=$gradle_root/app/src/main
dx_build() {
  echo "android-apk: building $1 ($profile)" >&2
  nix develop .#android -c dx build --platform android --package pharos-ui \
    --bin pharos-tv --features mobile --target "$1" \
    "${dx_flags[@]}" || {
    echo "android-apk: dx build for $1 failed (see its error above)" >&2
    exit 1
  }
}

# One APK for every TV: 64-bit boxes (NVIDIA Shield) run arm64-v8a natively,
# 32-bit-only ones (the TCL G08) take armeabi-v7a. dx builds one target per
# run into the same gradle project, so build arm64 first, keep its library,
# and put it back beside the armv7 one before gradle assembles below.
arm64_lib=$target_dir/pharos-tv-$profile-arm64-v8a.so
dx_build aarch64-linux-android
cp "$main_dir/jniLibs/arm64-v8a/libmain.so" "$arm64_lib" || {
  echo "android-apk: the arm64 build left no jniLibs/arm64-v8a/libmain.so" >&2
  exit 1
}
# Google Play refuses a 64-bit library whose LOAD segments are aligned for
# pages smaller than 16 KB (.cargo/config.toml sets the link flag).
# shellcheck disable=SC2016 # expanded by the dev shell, not here
readelf=$(nix develop .#android -c sh -c 'ls "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin/llvm-readelf | head -n 1')
aligns=$("$readelf" -lW "$arm64_lib" | sed -n 's/^ *LOAD .* \(0x[0-9a-fA-F]*\)$/\1/p')
if [ -z "$aligns" ]; then
  echo "android-apk: llvm-readelf found no LOAD segments in the arm64 library" >&2
  exit 1
fi
small_align=
for align in $aligns; do
  [ $((align)) -ge 16384 ] || small_align="$small_align$align"$'\n'
done
if [ -n "$small_align" ]; then
  printf 'event=android_page_align status=fail abi=arm64-v8a align=%s\n' "$(printf '%s' "$small_align" | tr '\n' ',')" >&2
  echo "android-apk: the arm64 library is not aligned for 16 KB pages" >&2
  exit 1
fi
printf 'event=android_page_align status=ok abi=arm64-v8a\n' >&2
dx_build armv7-linux-androideabi
mkdir -p "$main_dir/jniLibs/arm64-v8a"
cp "$arm64_lib" "$main_dir/jniLibs/arm64-v8a/libmain.so"
rm -f "$arm64_lib"

# dx 0.7 has no setting for the launcher icon, TV banner or app_name: lay
# crates/pharos-ui/android/res over the gradle project it generated, point
# the banner at ours, and assemble again (crates/pharos-ui/android/res/README.md).
cp -r crates/pharos-ui/android/res/. "$main_dir/res/"
rm -f "$main_dir/res/README.md"
sed -i 's|android:banner="@mipmap/ic_launcher"|android:banner="@drawable/pharos_banner"|' \
  "$main_dir/AndroidManifest.xml"
grep -q 'android:banner="@drawable/pharos_banner"' "$main_dir/AndroidManifest.xml" || {
  echo "android-apk: could not point the manifest banner at pharos_banner" >&2
  exit 1
}
# dx writes versionCode 1 every build. The Google TV launcher keeps an app's
# label until its versionCode rises (a reinstall or reboot does not refresh
# it), so count minutes since 2026-01-01 UTC: every build installs as newer.
version_code=${PHAROS_ANDROID_VERSION_CODE:-$((($(date -u +%s) - 1767225600) / 60))}
sed -i "s/versionCode = [0-9]*/versionCode = $version_code/" "$gradle_root/app/build.gradle.kts"
grep -q "versionCode = $version_code" "$gradle_root/app/build.gradle.kts" || {
  echo "android-apk: could not set versionCode $version_code" >&2
  exit 1
}
if [ -n "${PHAROS_ANDROID_VERSION_NAME:-}" ]; then
  sed -i "s/versionName = \"[^\"]*\"/versionName = \"$PHAROS_ANDROID_VERSION_NAME\"/" "$gradle_root/app/build.gradle.kts"
  grep -q "versionName = \"$PHAROS_ANDROID_VERSION_NAME\"" "$gradle_root/app/build.gradle.kts" || {
    echo "android-apk: could not set versionName $PHAROS_ANDROID_VERSION_NAME" >&2
    exit 1
  }
fi
apk_dir=$gradle_root/app/build/outputs/apk
rm -rf "$apk_dir"
# dx's template marks only the debug build type debuggable, so a release
# build must assemble the release variant or it ships debuggable.
case $profile in
  release) assemble=assembleRelease ;;
  *) assemble=assembleDebug ;;
esac
echo "android-apk: assembling with the Pharos icon and banner ($assemble)" >&2
(cd "$gradle_root" && nix develop "$root#android" -c ./gradlew --quiet "$assemble") || {
  echo "android-apk: gradle $assemble failed (see its error above)" >&2
  exit 1
}

built=$(find "$apk_dir" -name '*.apk' | head -n 1)
if [ -z "$built" ]; then
  echo "android-apk: no APK found under $apk_dir" >&2
  exit 1
fi

# shellcheck disable=SC2016 # expanded by the dev shell, not here
build_tools=$(nix develop .#android -c sh -c 'echo "$ANDROID_HOME/build-tools/35.0.0"')

# B1329: refuse an APK missing the TV's label, icon, banner, dark theme or
# config changes before it is signed (scripts/android-apk-check.sh).
echo "android-apk: checking the APK's TV resources" >&2
AAPT2=$build_tools/aapt2 bash "$root/scripts/android-apk-check.sh" "$built" || {
  echo "android-apk: the built APK failed its checks; not signing it" >&2
  exit 1
}
manifest=$("$build_tools/aapt2" dump xmltree --file AndroidManifest.xml "$built") || {
  echo "android-apk: could not read the manifest of $built; not signing it" >&2
  exit 1
}
debuggable=$(printf '%s\n' "$manifest" | grep -c 'android:debuggable.*=true' || true)
echo "android-apk: gradle $assemble built $(basename "$built") debuggable=$debuggable" >&2
if [ "$profile" = release ] && [ "$debuggable" != 0 ]; then
  echo "android-apk: the release APK is debuggable; refusing to sign it" >&2
  exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$(dirname "$out")"
"$build_tools/zipalign" -f -p 4 "$built" "$tmp/aligned.apk"
# JAVA_HOME comes from the dev shell; apksigner is a java launcher.
nix develop .#android -c "$build_tools/apksigner" sign \
  --ks "$PHAROS_ANDROID_KEYSTORE" \
  --ks-pass "file:$PHAROS_ANDROID_KEYSTORE_PASS_FILE" \
  --ks-key-alias "$PHAROS_ANDROID_KEY_ALIAS" \
  --out "$out" "$tmp/aligned.apk"
verified=$(nix develop .#android -c "$build_tools/apksigner" verify --print-certs "$out")
printf '%s\n' "$verified" | sed -n '1,2p'
ls -l "$out"

[ "$bundle" -eq 1 ] || exit 0
aab_out=${PHAROS_ANDROID_AAB_OUT:-$target_dir/pharos-tv-release.aab}
bundle_dir=$gradle_root/app/build/outputs/bundle
rm -rf "$bundle_dir"
echo "android-apk: bundling for Google Play (bundleRelease)" >&2
(cd "$gradle_root" && nix develop "$root#android" -c ./gradlew --quiet bundleRelease) || {
  echo "android-apk: gradle bundleRelease failed (see its error above)" >&2
  exit 1
}
built_aab=$(find "$bundle_dir" -name '*.aab' | head -n 1)
if [ -z "$built_aab" ]; then
  echo "android-apk: no bundle found under $bundle_dir" >&2
  exit 1
fi
# apksigner cannot sign a bundle; Play reads a jarsigner signature with the
# upload key, which is the Pharos key (ADR-0160).
mkdir -p "$(dirname "$aab_out")"
nix develop .#android -c jarsigner \
  -keystore "$PHAROS_ANDROID_KEYSTORE" \
  -storepass:file "$PHAROS_ANDROID_KEYSTORE_PASS_FILE" \
  -keypass:file "$PHAROS_ANDROID_KEYSTORE_PASS_FILE" \
  -signedjar "$aab_out" "$built_aab" "$PHAROS_ANDROID_KEY_ALIAS" >/dev/null || {
  echo "android-apk: jarsigner could not sign $built_aab" >&2
  exit 1
}
nix develop .#android -c jarsigner -verify "$aab_out" >/dev/null || {
  echo "android-apk: the signed bundle $aab_out does not verify" >&2
  exit 1
}
printf 'event=android_bundle status=signed version_code=%s path=%q\n' "$version_code" "$aab_out" >&2
ls -l "$aab_out"
