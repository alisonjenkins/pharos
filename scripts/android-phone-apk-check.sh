#!/usr/bin/env bash
# Check a built Pharos phone APK carries what the phone and the car need
# (spec 044, T17): the Pharos label, minSdk 26, targetSdk 36, the car's media service,
# art provider and voice search entry, a dex holding the car's entry
# classes, and libmain.so exporting every `Java_` symbol those
# classes call. An APK whose library lost its exports (no `link()` use)
# loads, then throws UnsatisfiedLinkError in the car; this catches it here.
#
#   bash scripts/android-phone-apk-check.sh path/to/pharos-phone.apk
#
# PHAROS_TV_SERVER, when set, is the server the build named: the link filter
# must name its host; set empty, the filter must keep the placeholder. Unset,
# the check reads ~/.config/pharos/server as the build does.
#
# AAPT2 names the aapt2 binary; without it the script asks the `.#android`
# dev shell. Each check prints `ok` or `FAIL` with the value it found; the
# exit status is the number of failures (0 = good).

set -u

apk=${1:-}
if [ -z "$apk" ] || [ ! -f "$apk" ]; then
  echo "android-phone-apk-check: usage: android-phone-apk-check.sh <apk>" >&2
  exit 64
fi
root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)

# shellcheck disable=SC2016 # expanded by the dev shell, not here
tools=$(cd "$root" && nix develop .#android -c sh -c \
  'echo "$ANDROID_HOME/build-tools/35.0.0/aapt2"; ls -d "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin/llvm-nm')
AAPT2=${AAPT2:-$(printf '%s\n' "$tools" | sed -n 1p)}
LLVM_NM=${LLVM_NM:-$(printf '%s\n' "$tools" | sed -n 2p)}
for tool in "$AAPT2" "$LLVM_NM"; do
  if [ ! -x "$tool" ]; then
    echo "android-phone-apk-check: tool not found at '$tool' (set AAPT2 / LLVM_NM)" >&2
    exit 64
  fi
done

# The server the build named, found as android-phone-apk.sh finds it:
# PHAROS_TV_SERVER when set (empty = none), else the first line of
# ${XDG_CONFIG_HOME:-~/.config}/pharos/server when that file exists.
server_file=${XDG_CONFIG_HOME:-$HOME/.config}/pharos/server
if [ -z "${PHAROS_TV_SERVER+set}" ] && [ -f "$server_file" ]; then
  PHAROS_TV_SERVER=$(head -n 1 "$server_file" | tr -d '[:space:]')
fi

failures=0
pass() { echo "ok    $1"; }
fail() { echo "FAIL  $1"; failures=$((failures + 1)); }

badging=$("$AAPT2" dump badging "$apk" 2>&1) || {
  echo "android-phone-apk-check: aapt2 could not read $apk: $badging" >&2
  exit 64
}
manifest=$("$AAPT2" dump xmltree --file AndroidManifest.xml "$apk" 2>&1) || {
  echo "android-phone-apk-check: aapt2 could not dump the manifest: $manifest" >&2
  exit 64
}

label=$(printf '%s\n' "$badging" | sed -n "s/^application-label:'\(.*\)'$/\1/p" | head -n 1)
if [ "$label" = "Pharos" ]; then pass "label is Pharos"; else fail "label is '$label', want 'Pharos'"; fi

package=$(printf '%s\n' "$badging" | sed -n "s/^package: name='\([^']*\)'.*/\1/p")
if [ -n "$package" ]; then pass "package is $package"; else fail "no package name in badging"; fi

min_sdk=$(printf '%s\n' "$badging" | sed -n "s/^minSdkVersion:'\(.*\)'$/\1/p")
if [ "$min_sdk" = "26" ]; then pass "minSdk is 26"; else fail "minSdk is '$min_sdk', want '26'"; fi

# Google Play refuses a phone app or update below this; dx's default is 34.
target_sdk=$(printf '%s\n' "$badging" | sed -n "s/^targetSdkVersion:'\(.*\)'$/\1/p")
if [ "$target_sdk" = "36" ]; then pass "targetSdk is 36"; else fail "targetSdk is '$target_sdk', want '36'"; fi

for name in \
  com.alisonjenkins.pharos.auto.PharosMediaService \
  com.alisonjenkins.pharos.auto.PharosArtProvider \
  com.alisonjenkins.pharos.auto.PharosSearchActivity \
  com.alisonjenkins.pharos.auto.PharosLinkActivity \
  dev.dioxus.main.MainActivity; do
  if printf '%s\n' "$manifest" | grep -q "\"$name\""; then pass "manifest declares $name"; else fail "manifest lacks $name"; fi
done
# The art provider's authority follows the application id, so this APK and
# the spike's can both be installed (art.rs derives the same value).
if printf '%s\n' "$manifest" | grep -q "\"$package.art\""; then
  pass "art authority is $package.art"
else
  fail "art authority is not $package.art"
fi
if printf '%s\n' "$manifest" | grep -q '"android.media.browse.MediaBrowserService"'; then
  pass "service answers MediaBrowserService"
else
  fail "service has no MediaBrowserService intent filter"
fi
# FR-603 / ADR 0172: a build that names a server (PHAROS_TV_SERVER, as
# android-phone-apk.sh exports it) puts that host in the link filter in place
# of the source's placeholder; a build that names none (FR-901) keeps the
# placeholder, which no link matches.
if ! printf '%s\n' "$manifest" | grep -q '"/ui/together/"'; then
  fail "manifest has no /ui/together/ link filter"
elif [ -n "${PHAROS_TV_SERVER:-}" ]; then
  want_host=${PHAROS_TV_SERVER#https://}
  want_host=${want_host%%/*}
  want_host=${want_host%%:*}
  if printf '%s\n' "$manifest" | grep -q 'pharos-link-host.invalid'; then
    fail "link filter still names pharos-link-host.invalid, want $want_host"
  elif printf '%s\n' "$manifest" | grep -qF "\"$want_host\""; then
    pass "link filter covers /ui/together/ on $want_host"
  else
    fail "link filter does not name $want_host"
  fi
elif printf '%s\n' "$manifest" | grep -q 'pharos-link-host.invalid'; then
  pass "no server named: link filter keeps pharos-link-host.invalid"
else
  fail "no server named, but the link filter names a host other than pharos-link-host.invalid"
fi

# The notification's small icon and the themed launcher layer (crates/pharos-ui/android/res).
resources=$("$AAPT2" dump resources "$apk" 2>&1)
for res in drawable/ic_stat_pharos drawable/ic_launcher_monochrome; do
  if printf '%s\n' "$resources" | grep -q "resource 0x[0-9a-f]* $res\b"; then pass "APK has $res"; else fail "APK lacks $res"; fi
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if unzip -q -o "$apk" 'classes*.dex' lib/arm64-v8a/libmain.so -d "$tmp" 2>/dev/null &&
  [ -f "$tmp/lib/arm64-v8a/libmain.so" ]; then
  pass "APK has dex files and lib/arm64-v8a/libmain.so"
else
  fail "APK lacks dex files or lib/arm64-v8a/libmain.so"
fi
for class in PharosMediaService PharosArtProvider PharosSearchActivity PharosLinkActivity PharosPlayerListener; do
  holder=$(grep -alF "Lcom/alisonjenkins/pharos/auto/$class;" "$tmp"/classes*.dex 2>/dev/null | head -n 1 || true)
  if [ -n "$holder" ]; then
    pass "$(basename "$holder") holds $class"
  else
    fail "no dex holds $class"
  fi
done
if [ -f "$tmp/lib/arm64-v8a/libmain.so" ]; then
  # The JVM resolves a native method on its first call, so a missing export
  # only shows up in the car. Every Java_ function the crate defines must be
  # exported; the source is the list of truth, as run.sh uses it.
  want=$(grep -rhoE '\bJava_[A-Za-z0-9_]+' "$root/crates/pharos-android/src" | sort -u)
  if [ -z "$want" ]; then
    fail "no Java_ symbols found under crates/pharos-android/src"
  fi
  have=$("$LLVM_NM" -D --defined-only "$tmp/lib/arm64-v8a/libmain.so" | awk '$NF ~ /^Java_/ {print $NF}' | sort -u)
  missing=$(comm -23 <(printf '%s\n' "$want") <(printf '%s\n' "$have"))
  while IFS= read -r sym; do
    [ -n "$sym" ] || continue
    fail "libmain.so lacks $sym"
  done <<< "$missing"
  if [ -n "$want" ] && [ -z "$missing" ]; then
    pass "libmain.so exports all $(printf '%s\n' "$want" | grep -c .) Java_ symbols of pharos-android"
  fi
fi

exit "$failures"
