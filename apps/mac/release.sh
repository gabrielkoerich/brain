#!/bin/bash
# Builds brain.app, signs it with a Developer ID, has Apple notarize it and zips it. The release
# workflow and the owner's Mac run the same script, and the README lists the variables it reads
set -euo pipefail
version=${1:?usage: release.sh VERSION OUT_ZIP}
zip=${2:?usage: release.sh VERSION OUT_ZIP}
[ "${zip:0:1}" = / ] || zip="$PWD/$zip"
here=$(cd "$(dirname "$0")" && pwd)
identity=${IDENTITY:-Developer ID Application: Gabriel Koerich (ZEY9Z684DK)}
team=$(printf '%s' "$identity" | /usr/bin/sed -n 's/.*(\([A-Z0-9]*\))$/\1/p')

# Absolute paths for the system tools, since a workflow step can prepend to PATH
umask 077
dir=$(/usr/bin/mktemp -d)
keychain=""
cleanup() {
  [ -z "$keychain" ] || /usr/bin/security delete-keychain "$keychain" 2>/dev/null || true
  /bin/rm -rf "$dir"
}
trap cleanup EXIT

# The build runs tools from PATH, so it runs first and without the signing secrets in its environment
app="$dir/brain.app"
/usr/bin/env -u P12 -u P12_PASSWORD -u NOTARY_KEY -u NOTARY_KEY_ID -u NOTARY_ISSUER_ID "$here/build.sh" "$version" "$app"

sign_args=()
if [ -n "${P12:-}" ]; then
  : "${P12_PASSWORD:?P12 is set and P12_PASSWORD is not}"
  keychain="$dir/sign.keychain-db"
  pass=$(/usr/bin/uuidgen)
  /usr/bin/security create-keychain -p "$pass" "$keychain"
  /usr/bin/security set-keychain-settings -lut 900 "$keychain"
  /usr/bin/security unlock-keychain -p "$pass" "$keychain"
  printf '%s' "$P12" | /usr/bin/base64 --decode > "$dir/id.p12"
  # -x keeps the private key from being exported out of the keychain again
  /usr/bin/security import "$dir/id.p12" -k "$keychain" -P "$P12_PASSWORD" -x -T /usr/bin/codesign
  /bin/rm -f "$dir/id.p12"
  /usr/bin/security set-key-partition-list -S apple-tool:,apple: -s -k "$pass" "$keychain" > /dev/null
  # codesign looks in the search list. The user's own keychains stay in it for the runner's other jobs
  # shellcheck disable=SC2046
  /usr/bin/security list-keychains -d user -s "$keychain" $(/usr/bin/security list-keychains -d user | /usr/bin/tr -d '"')
  sign_args=(--keychain "$keychain")
fi

# Notarization asks for the hardened runtime, and the timestamp outlives the certificate
/usr/bin/codesign --force --options runtime --timestamp --identifier com.gabrielkoerich.brain.app \
  --sign "$identity" ${sign_args[@]+"${sign_args[@]}"} "$app"
/usr/bin/codesign --verify --strict --verbose=2 "$app"
/usr/bin/codesign -dv "$app" 2> "$dir/sig.txt"
/usr/bin/grep -q "runtime" "$dir/sig.txt"
/usr/bin/grep -q "TeamIdentifier=$team" "$dir/sig.txt"

if [ -n "${NOTARY_KEY:-}" ]; then
  : "${NOTARY_KEY_ID:?NOTARY_KEY is set and NOTARY_KEY_ID is not}"
  : "${NOTARY_ISSUER_ID:?NOTARY_KEY is set and NOTARY_ISSUER_ID is not}"
  printf '%s' "$NOTARY_KEY" > "$dir/notary.p8"
  /usr/bin/ditto -c -k --keepParent "$app" "$dir/notary.zip"
  /usr/bin/xcrun notarytool submit "$dir/notary.zip" --key "$dir/notary.p8" \
    --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID" --wait --timeout 30m | /usr/bin/tee "$dir/notary.log"
  /bin/rm -f "$dir/notary.p8"
  /usr/bin/grep -q "status: Accepted" "$dir/notary.log"
  # The stapled ticket lets Gatekeeper open the app offline. Without stapler it checks online
  if /usr/bin/xcrun --find stapler > /dev/null 2>&1; then
    /usr/bin/xcrun stapler staple "$app"
  else
    echo "no stapler on this machine, the app is notarized and not stapled"
  fi
elif [ "${ALLOW_UNNOTARIZED:-}" = 1 ]; then
  echo "NOT notarized: Gatekeeper refuses this app on another Mac"
else
  echo "NOTARY_KEY is not set, and a release must be notarized. Set ALLOW_UNNOTARIZED=1 for a local try" >&2
  exit 1
fi

/bin/mkdir -p "$(dirname "$zip")"
/bin/rm -f "$zip"
/usr/bin/ditto -c -k --keepParent "$app" "$zip"
echo "wrote $zip, version ${version#v}, $(/usr/bin/shasum -a 256 "$zip" | /usr/bin/cut -d' ' -f1)"
