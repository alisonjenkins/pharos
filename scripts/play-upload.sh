#!/usr/bin/env bash
# Upload a signed Android App Bundle to a Google Play track through the Play
# Developer API (ADR-0160). The `android apps` workflow runs it for the TV app.
#
#   play-upload.sh <bundle.aab> <versionCode>
#
# Environment:
#   PLAY_SERVICE_ACCOUNT_JSON  path to the service account's JSON key file
#   PLAY_PACKAGE               application id, e.g. com.alisonjenkins.pharos.tv
#   PLAY_TRACK                 track name (default internal)
#   PLAY_API_ROOT              API base URL, for tests (default Google's)
#
# Safe to re-run: a versionCode Play already holds is not uploaded again,
# and the track is set to it either way. Play refuses the API for an app's
# first bundle; upload that one in the Play Console by hand.

set -euo pipefail

aab=${1:-}
version_code=${2:-}
if [ -z "$aab" ] || [ ! -f "$aab" ] || [ -z "$version_code" ]; then
  echo "play-upload: usage: play-upload.sh <bundle.aab> <versionCode>" >&2
  exit 64
fi
: "${PLAY_SERVICE_ACCOUNT_JSON:?play-upload: PLAY_SERVICE_ACCOUNT_JSON is not set}"
: "${PLAY_PACKAGE:?play-upload: PLAY_PACKAGE is not set}"
track=${PLAY_TRACK:-internal}
for tool in curl jq openssl; do
  command -v "$tool" >/dev/null || { echo "play-upload: $tool not found" >&2; exit 1; }
done

root=${PLAY_API_ROOT:-https://androidpublisher.googleapis.com}
api=$root/androidpublisher/v3/applications/$PLAY_PACKAGE
upload_api=$root/upload/androidpublisher/v3/applications/$PLAY_PACKAGE

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

client_email=$(jq -er .client_email "$PLAY_SERVICE_ACCOUNT_JSON")
token_uri=$(jq -er '.token_uri // "https://oauth2.googleapis.com/token"' "$PLAY_SERVICE_ACCOUNT_JSON")
(umask 077 && jq -er .private_key "$PLAY_SERVICE_ACCOUNT_JSON" >"$tmp/key.pem")
now=$(date -u +%s)
header=$(printf '{"alg":"RS256","typ":"JWT"}' | b64url)
claims=$(jq -cn --arg iss "$client_email" --arg aud "$token_uri" --argjson iat "$now" \
  '{iss: $iss, scope: "https://www.googleapis.com/auth/androidpublisher", aud: $aud, iat: $iat, exp: ($iat + 3600)}' | b64url)
signature=$(printf '%s.%s' "$header" "$claims" | openssl dgst -sha256 -sign "$tmp/key.pem" -binary | b64url)
rm -f "$tmp/key.pem"

# call <method> <url> [curl args...]: prints the body; on an HTTP error
# prints the status and Play's message and fails.
call() {
  local method=$1 url=$2
  shift 2
  local status auth=()
  [ -z "${access_token:-}" ] || auth=(-H "Authorization: Bearer $access_token")
  status=$(curl -sS -o "$tmp/body" -w '%{http_code}' -X "$method" \
    "${auth[@]}" "$@" "$url") || {
    printf 'event=play_upload status=fail method=%s url=%q reason=curl\n' "$method" "$url" >&2
    return 1
  }
  if [ "$status" -ge 300 ]; then
    printf 'event=play_upload status=fail method=%s url=%q http=%s message=%q\n' \
      "$method" "$url" "$status" "$(jq -r '.error.message // .error_description // .' "$tmp/body" 2>/dev/null | head -c 500)" >&2
    return 1
  fi
  cat "$tmp/body"
}

access_token=$(call POST "$token_uri" \
  --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer' \
  --data-urlencode "assertion=$header.$claims.$signature" | jq -er .access_token)

edit_id=$(call POST "$api/edits" -H 'Content-Type: application/json' -d '{}' | jq -er .id)
committed=0
cleanup_edit() {
  if [ "$committed" -eq 0 ] && [ -n "${edit_id:-}" ]; then
    call DELETE "$api/edits/$edit_id" >/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup_edit EXIT

held=$(call GET "$api/edits/$edit_id/bundles" | jq -r --argjson vc "$version_code" \
  '[.bundles[]? | select(.versionCode == $vc)] | length')
if [ "$held" -gt 0 ]; then
  printf 'event=play_upload step=bundle status=already_held version_code=%s\n' "$version_code" >&2
else
  uploaded=$(call POST "$upload_api/edits/$edit_id/bundles?uploadType=media" \
    -H 'Content-Type: application/octet-stream' --data-binary "@$aab" | jq -er .versionCode)
  if [ "$uploaded" != "$version_code" ]; then
    printf 'event=play_upload step=bundle status=fail reason=version_mismatch uploaded=%s expected=%s\n' \
      "$uploaded" "$version_code" >&2
    exit 1
  fi
  printf 'event=play_upload step=bundle status=uploaded version_code=%s\n' "$version_code" >&2
fi

release=$(jq -cn --arg track "$track" --arg vc "$version_code" \
  '{track: $track, releases: [{versionCodes: [$vc], status: "completed"}]}')
call PUT "$api/edits/$edit_id/tracks/$track" -H 'Content-Type: application/json' -d "$release" >/dev/null
call POST "$api/edits/$edit_id:commit" >/dev/null
committed=1
printf 'event=play_upload status=published package=%s track=%s version_code=%s\n' \
  "$PLAY_PACKAGE" "$track" "$version_code" >&2
