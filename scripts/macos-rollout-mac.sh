#!/bin/bash
# macOS jobs (cf-macos-gpu) on one Mac: installs a macOS image bundle (image/macos/build.sh made it) into the store,
# then sets the `macos` settings with scripts/settings-mac.sh, which swaps the Runner's configuration file and waits
# until the Runner started again on it and offers cf-macos-gpu. Run as the Mac's own user, on the Mac:
#
#   scripts/macos-rollout-mac.sh <bundle folder> <version> [cpus]
#
# It ends once the Runner started again on the new file, or says why not: settings the Runner refuses (nothing
# changes), a file it would not start on (the file goes back), or a wait for the machines that ran out.
set -euo pipefail
BUNDLE=${1:?the bundle folder, <work>/bundles/<version>}
VERSION=${2:?the image version, macos-YYYY.MM.DD-<build>[-n]}
CPUS=${3:-4}
STORE=${MACOS_STORE:-/Volumes/External/codefusion-runner/macos}
MAX_JOBS=1

[ -f "$BUNDLE/manifest.json" ] || { echo "no manifest.json in $BUNDLE"; exit 1; }
PLIST=$HOME/Library/LaunchAgents/cc.codefusion.vm-runner.plist
[ -f "$PLIST" ] || { echo "no Runner installed here ($PLIST)"; exit 1; }
CONFIG=$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments' "$PLIST" | awk 'found { sub(/^ +/, ""); print; exit } $1 == "--config" { found = 1 }')
[ -f "$CONFIG" ] || { echo "the Runner's config file is not where launchd says: $CONFIG"; exit 1; }
STATE=$(plutil -extract state_dir raw -o - "$CONFIG")
RUNNER=$STATE/bin/codefusion-runner
LOG=$STATE/logs/runner.log
echo "Runner $("$RUNNER" version), config $CONFIG"
# `help` exits 1, and grep -q would stop reading early; neither may count as "no macOS jobs" under pipefail.
commands=$("$RUNNER" help 2>&1 || true)
grep -q 'macos-image install' <<<"$commands" || { echo "this Runner has no macOS jobs yet (update it first)"; exit 1; }

# The new settings, with the manifest's hash pinned: the install and every readiness check refuse another manifest.
SHA=$(shasum -a 256 "$BUNDLE/manifest.json" | cut -d' ' -f1)
MACOS="{\"store\":\"$STORE\",\"image\":\"$VERSION\",\"image_sha256\":\"$SHA\",\"max_jobs\":$MAX_JOBS,\"cpus\":$CPUS}"

# The image, checked against its manifest by the Runner as it installs it into the store those settings name; one
# already there and verified stays.
if [ -f "$STORE/images/$VERSION/verified" ]; then
  echo "image $VERSION is already in $STORE"
else
  WORK=$(mktemp -d)
  trap 'rm -rf "$WORK"' EXIT
  cp -p "$CONFIG" "$WORK/config.json"
  plutil -remove macos "$WORK/config.json" 2>/dev/null || true
  plutil -insert macos -json "$MACOS" "$WORK/config.json"
  "$RUNNER" macos-image install "$BUNDLE" --version "$VERSION" --config "$WORK/config.json"
  rm -rf "$WORK"
fi

"$(dirname "$0")/settings-mac.sh" "macos=$MACOS"
