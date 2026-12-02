#!/bin/bash
# Runs the one job this machine was started for, as the job's user, then powers the machine off
# (image/macos/README.md). cf-start.sh, as root, turns on the network filter first and hands over the JIT config.
# The config is a secret: it goes to the runner's argument alone, never to this log.
set -u
LOG="$HOME/Library/Logs/cf-job.log"
mkdir -p "$HOME/Library/Logs"
exec >>"$LOG" 2>&1
off() { echo "$(date -u +%FT%TZ) $1, powering off"; sudo -n /sbin/shutdown -h now; exit "${2:-0}"; }

for _ in $(seq 1 240); do
  [ -e /var/run/cf-ready ] && break
  sleep 1
done
[ -e /var/run/cf-ready ] || off "the machine wasn't made ready within 240 s" 1

JIT=$(cat /var/run/cf-job/jitconfig 2>/dev/null)
rm -f /var/run/cf-job/jitconfig
[ -n "$JIT" ] || off "no job config" 1
echo "$(date -u +%FT%TZ) job starting"
cd "$HOME/actions-runner" || off "no actions runner" 1
./run.sh --jitconfig "$JIT"
off "job ended with $?"
