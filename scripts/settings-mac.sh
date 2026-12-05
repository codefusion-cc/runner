#!/bin/bash
# Changes settings of the Runner on one Mac, as code: sets each `key=<json>` given at the top of the Runner's
# configuration file (`key=` removes the key), has the Runner check the new file, then swaps it in. The running Runner
# takes the new file up by itself: it takes no new job until no machine stands, then starts again on it (README, the
# configuration). Run as the Mac's own user, on the Mac:
#
#   scripts/settings-mac.sh disk_stop_gb=10 job_disk_gb=24
#
# It ends once the Runner started again on the new file, or says why not: settings the Runner refuses (nothing
# changes), a file it would not start on (the file goes back), or a wait for the machines that ran out. When the
# settings set `macos` or a key in it, it also waits for the Runner to say whether it offers macOS jobs. Settings the file
# already holds change nothing. A file that changed again while the script waited never goes back: a person, the
# Runner taking its App key out, or a Runner older than its console's own file taking the console's settings may write
# it. Each key given that the console's settings (console-settings.json in the state folder) hold over the file is
# said, as host-setup.sh says them: the file's value applies only once the console clears its own.
set -euo pipefail
# console_overrides, from the script Linux hosts run; sourced, it only defines its functions.
# shellcheck source=scripts/host-setup.sh
source "$(dirname "${BASH_SOURCE[0]}")/host-setup.sh"
trap - ERR EXIT TERM HUP INT
set +E
[ $# -gt 0 ] || { echo "no settings: give key=<json> pairs, such as disk_stop_gb=10"; exit 1; }
# A key is a setting's name, or a path into one such as macos.cpus: plutil reads dots as that path.
for pair in "$@"; do
  [[ $pair =~ ^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)*= ]] || { echo "not a setting: $pair (key=<json>, or key= to remove it)"; exit 1; }
done
WAIT_MINUTES=55

PLIST=$HOME/Library/LaunchAgents/cc.codefusion.vm-runner.plist
[ -f "$PLIST" ] || { echo "no Runner installed here ($PLIST)"; exit 1; }
CONFIG=$(/usr/libexec/PlistBuddy -c 'Print :ProgramArguments' "$PLIST" | awk 'found { sub(/^ +/, ""); print; exit } $1 == "--config" { found = 1 }')
[ -f "$CONFIG" ] || { echo "the Runner's config file is not where launchd says: $CONFIG"; exit 1; }
STATE=$(plutil -extract state_dir raw -o - "$CONFIG")
RUNNER=$STATE/bin/codefusion-runner
LOG=$STATE/logs/runner.log
echo "Runner $("$RUNNER" version), config $CONFIG"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
NEXT=$CONFIG.next
cp -p "$CONFIG" "$WORK/read"
cp -p "$CONFIG" "$NEXT"
macos=
for pair in "$@"; do
  key=${pair%%=*}
  value=${pair#*=}
  # Without macOS settings the Runner says nothing about macOS jobs.
  [ "${key%%.*}" = macos ] && [ -n "$value" ] && macos=1
  plutil -remove "$key" "$NEXT" 2>/dev/null || true
  if [ -n "$value" ] && ! plutil -insert "$key" -json "$value" "$NEXT" 2> "$WORK/plutil.txt"; then
    rm -f "$NEXT"
    echo "not changed: cannot set $key=$value: $(cat "$WORK/plutil.txt")"
    exit 1
  fi
done
# The console's settings over the keys given, one line each; this script never writes the console's file.
CONSOLE_FILE=$STATE/console-settings.json
if [ -f "$CONSOLE_FILE" ] && ! command -v jq > /dev/null; then
  echo "the console's settings ($CONSOLE_FILE) may hold over these keys; without jq they are not read here"
elif [ -f "$CONSOLE_FILE" ]; then
  keys=$(for pair in "$@"; do key=${pair%%=*}; printf '%s\n' "${key%%.*}"; done | jq -R . | jq -sc .)
  # One JSON object, as the Runner takes it, else null: an empty file or two values are no settings either.
  held=$(head -c 65537 "$CONSOLE_FILE" | jq -sc --argjson keys "$keys" \
    'if length == 1 and (.[0] | type) == "object" then .[0] | with_entries(select(.key as $k | $keys | index($k))) else null end' \
    2>/dev/null || echo null)
  console_overrides "$(jq -c . "$NEXT")" "$held"
fi
# The same settings again would change nothing the Runner reads, and plutil writes keys in no set order: so the files
# are compared as XML, whose keys it sorts.
same_settings() {
  local a b
  a=$(plutil -convert xml1 -o - "$1" 2>/dev/null) && b=$(plutil -convert xml1 -o - "$2" 2>/dev/null) && [ "$a" = "$b" ]
}
if same_settings "$NEXT" "$CONFIG"; then
  rm -f "$NEXT"
  echo "unchanged: the file already holds $*"
  exit 0
fi

if ! "$RUNNER" check --config "$NEXT" > "$WORK/check.txt" 2>&1; then
  rm -f "$NEXT"
  echo "not changed: the Runner refused the new settings:"
  tail -20 "$WORK/check.txt"
  exit 1
fi

# Swapped in, unless the file changed since it was read; the running Runner looks every 30 seconds.
if ! cmp -s "$CONFIG" "$WORK/read"; then
  rm -f "$NEXT"
  echo "not changed: the file changed while this ran (a person, the App key's take-out or an older Runner?); run it again"
  exit 1
fi
BEFORE=$CONFIG.before-settings
cp -p "$WORK/read" "$BEFORE"
cp -p "$NEXT" "$WORK/swapped"
lines=$(wc -l < "$LOG" | tr -d ' ')
mv "$NEXT" "$CONFIG"
# Puts the file before back, unless it changed again since the swap: then it stays, and so does the one before.
put_back() {
  if cmp -s "$CONFIG" "$WORK/swapped"; then
    mv "$BEFORE" "$CONFIG"
    echo "not changed: $1; the file went back"
  else
    echo "$1; the file changed again since the swap (a person, the App key's take-out or an older Runner?), so it stays, and the one before is at $BEFORE"
  fi
  exit 1
}
# The newest new line that holds `$1`, or nothing; a line not there yet must not end the script under pipefail.
said() { tail -n +"$((lines + 1))" "$LOG" | grep -F "$1" | tail -1 || true; }
for minute in $(seq 1 "$WAIT_MINUTES"); do
  sleep 60
  # The start itself: the "new settings" line also says "then the Runner starts again".
  if [ -n "$(said 'the Runner starts version=')" ]; then
    rm -f "$BEFORE"
    if [ -z "$macos" ]; then
      echo "done: the Runner started again on $*"
      exit 0
    fi
    # Its first look at the store: macOS may hold the store's volume until the program is allowed there, and asks
    # only at the Mac's screen. The look says within seconds; Linux jobs go on whatever it says.
    for _ in $(seq 1 12); do
      if [ -n "$(said 'macOS jobs run here')" ]; then
        echo "done: the Runner started again and offers cf-macos-gpu with $(plutil -extract macos.image raw -o - "$CONFIG") ($(plutil -extract macos.cpus raw -o - "$CONFIG") CPUs)"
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
    put_back "the Runner would not start on the new file: $unusable"
  fi
  if [ "$minute" = 2 ] && [ -z "$(said 'new settings')" ]; then
    put_back "this Runner does not take up a changed file by itself (update it first)"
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
