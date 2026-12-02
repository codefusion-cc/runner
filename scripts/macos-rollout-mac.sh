#!/bin/bash
# macOS jobs (cf-macos-gpu) on one Mac: installs a macOS image bundle (image/macos/build.sh made it) into the store,
# then adds the `macos` settings to the Runner's configuration file. The running Runner takes the new file up by
# itself: it takes no new job until no machine stands, then starts again on it (README, the configuration), and
# offers cf-macos-gpu once the store and the image are ready. Run as the Mac's own user, on the Mac:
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
WAIT_MINUTES=55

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
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
NEXT=$CONFIG.next
cp -p "$CONFIG" "$NEXT"
plutil -remove macos "$NEXT" 2>/dev/null || true
plutil -insert macos -json "{\"store\":\"$STORE\",\"image\":\"$VERSION\",\"image_sha256\":\"$SHA\",\"max_jobs\":$MAX_JOBS,\"cpus\":$CPUS}" "$NEXT"

# The image, checked against its manifest by the Runner as it installs it; one already there and verified stays.
if [ -f "$STORE/images/$VERSION/verified" ]; then
  echo "image $VERSION is already in $STORE"
else
  "$RUNNER" macos-image install "$BUNDLE" --version "$VERSION" --config "$NEXT"
fi

if ! "$RUNNER" check --config "$NEXT" > "$WORK/check.txt" 2>&1; then
  rm -f "$NEXT"
  echo "not changed: the Runner refused the new settings:"
  tail -20 "$WORK/check.txt"
  exit 1
fi

# Swapped in; the running Runner looks every 30 seconds.
cp -p "$CONFIG" "$CONFIG.before-macos"
lines=$(wc -l < "$LOG" | tr -d ' ')
mv "$NEXT" "$CONFIG"
# The newest new line that holds `$1`, or nothing; a line not there yet must not end the script under pipefail.
said() { tail -n +"$((lines + 1))" "$LOG" | grep -F "$1" | tail -1 || true; }
for minute in $(seq 1 "$WAIT_MINUTES"); do
  sleep 60
  # The start itself: the "new settings" line also says "then the Runner starts again".
  if [ -n "$(said 'the Runner starts version=')" ]; then
    rm -f "$CONFIG.before-macos"
    # Its first look at the store: macOS may hold the store's volume until the program is allowed there, and asks
    # only at the Mac's screen. The look says within seconds; Linux jobs go on whatever it says.
    for _ in $(seq 1 12); do
      if [ -n "$(said 'macOS jobs run here')" ]; then
        echo "done: the Runner started again and offers cf-macos-gpu with $VERSION ($CPUS CPUs)"
        exit 0
      fi
      not=$(said 'macOS jobs do not run here')
      if [ -n "$not" ]; then
        echo "the Runner started again, but offers no macOS jobs: $not"
        case $not in *"does not answer"*)
          echo "allow codefusion-runner at the Mac's screen (System Settings, Privacy & Security, Files and Folders)";;
        esac
        exit 1
      fi
      sleep 5
    done
    echo "the Runner started again and has not said whether it offers macOS jobs; see the console's status.macosGpu"
    exit 1
  fi
  unusable=$(said 'no Runner could start on it')
  if [ -n "$unusable" ]; then
    mv "$CONFIG.before-macos" "$CONFIG"
    echo "not changed: the Runner would not start on the new file, which went back: $unusable"
    exit 1
  fi
  if [ "$minute" = 2 ] && [ -z "$(said 'new settings')" ]; then
    mv "$CONFIG.before-macos" "$CONFIG"
    echo "not changed: this Runner does not take up a changed file by itself (update it first); the file went back"
    exit 1
  fi
  gave_up=$(said 'new settings were not taken up')
  if [ -n "$gave_up" ]; then
    echo "waiting gave up: $gave_up. The new file stays; the Runner takes it up when it next starts, or when the file changes."
    exit 1
  fi
  [ $((minute % 5)) = 0 ] && echo "still waiting for the machines that stand to end ($minute min)"
done
echo "still waiting after $WAIT_MINUTES minutes; the new file stays and the Runner takes it up once no machine stands"
exit 1
