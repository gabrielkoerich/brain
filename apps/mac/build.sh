#!/bin/bash
# Builds brain.app at OUT, stamped with VERSION. Signed ad hoc, or with IDENTITY when it is given,
# such as "Developer ID Application: Name (TEAM)", so macOS keeps the app's permissions across builds
set -euo pipefail
version=${1:?usage: build.sh VERSION OUT [IDENTITY]}
out=${2:?usage: build.sh VERSION OUT [IDENTITY]}
identity=${3:--}
[ "${out:0:1}" = / ] || out="$PWD/$out"
here=$(cd "$(dirname "$0")" && pwd)

# A CPATH that names another SDK's headers breaks the build of every system module
unset CPATH
swift build -c release --package-path "$here"
mkdir -p "$out/Contents/MacOS"
cp "$here/.build/release/BrainApp" "$out/Contents/MacOS/"
cp "$here/Info.plist" "$out/Contents/"
plutil -replace CFBundleShortVersionString -string "${version#v}" "$out/Contents/Info.plist"

codesign -s "$identity" --force --options runtime "$out"
echo "built $out, version ${version#v}"
