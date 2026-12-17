#!/bin/bash
# Runs as root at boot, before the job (image/macos/README.md). It keeps the job's machine off the Mac, the networks
# the Mac is in and the private ranges, the way a Linux job's guest does: the Runner lists them in the share's
# `blocked` file. Then it hands the job's JIT config to the job's user, who has no sudo and so can't undo the
# filter. Anything missing or malformed powers the machine off without running the job.
# The JIT config is a secret: it is copied, never printed.
set -u
LOG=/var/log/cf-start.log
exec >>"$LOG" 2>&1
off() { echo "$(date -u +%FT%TZ) $1, powering off"; /sbin/shutdown -h now; exit 1; }

share=""
for _ in $(seq 1 120); do
  for d in "/Volumes/My Shared Files" "/Volumes/My Shared Files/"*; do
    [ -f "$d/jitconfig" ] && [ ! -L "$d/jitconfig" ] && [ -f "$d/blocked" ] && [ ! -L "$d/blocked" ] && { share=$d; break 2; }
  done
  sleep 1
done
[ -n "$share" ] || off "no job handed in within 120 s"

# One IPv4 network per line, nothing else.
cidr='^([0-9]{1,3}\.){3}[0-9]{1,3}/([0-9]|[12][0-9]|3[0-2])$'
blocked=$(cat "$share/blocked")
[ -n "$blocked" ] || off "an empty blocked list"
while IFS= read -r line; do
  [[ $line =~ $cidr ]] || off "a malformed line in the blocked list"
done <<<"$blocked"

route=""
for _ in $(seq 1 60); do
  route=$(route -n get default 2>/dev/null) && [ -n "$(awk '/gateway:/{print $2}' <<<"$route")" ] && break
  route=""
  sleep 1
done
[ -n "$route" ] || off "no network within 60 s"
gateway=$(awk '/gateway:/{print $2}' <<<"$route")
iface=$(awk '/interface:/{print $2}' <<<"$route")
[[ $gateway =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] || off "a gateway that is not IPv4"
[[ $iface =~ ^[a-z]+[0-9]+$ ]] || off "an unexpected interface name"

# Addresses and DHCP from the NAT's gateway; nothing else on its network or in the list; IPv4 out to the rest.
# No IPv6, which the list doesn't cover. Nothing comes in that the guest didn't start.
# The rules are /etc/pf.conf itself, so anything that loads that file (Apple's com.apple.pfctl, which the image
# disables) loads them again, and a watch below powers the machine off if the loaded rules ever change.
rules=/etc/pf.conf
{
  echo "table <blocked> const { $(tr '\n' ' ' <<<"$blocked") }"
  echo "set skip on lo0"
  echo "block drop all"
  echo "pass out quick on $iface inet proto udp from any port 68 to { 255.255.255.255 $gateway } port 67 keep state"
  echo "pass in quick on $iface inet proto udp from $gateway port 67 to any port 68"
  echo "pass out quick on $iface inet proto { udp tcp } to $gateway port 53 keep state"
  echo "block drop out quick inet to ($iface:network)"
  echo "block drop out quick inet to <blocked>"
  echo "pass out quick on $iface inet keep state"
} >"$rules"
chmod 600 "$rules"
pfctl -q -f "$rules" || off "pf refused the rules"
pfctl -q -e 2>/dev/null
pfctl -s info | grep -q 'Status: Enabled' || off "pf is not on"
loaded=$(pfctl -sr 2>/dev/null | shasum -a 256)
pfctl -sr 2>/dev/null | grep -qx 'block drop out quick inet from any to <blocked>' || off "pf did not load the rules"

# The folder is root's until the config is in it, so nothing can be planted in it on the way.
install -d -o root -g wheel -m 700 /var/run/cf-job || off "no job folder"
install -o root -g wheel -m 400 "$share/jitconfig" /var/run/cf-job/jitconfig || off "the config didn't copy"
chown runner:staff /var/run/cf-job/jitconfig /var/run/cf-job || off "the config didn't go to the job's user"
# The job needs nothing more from the Mac; it never sees the share.
diskutil unmount force "/Volumes/My Shared Files" >/dev/null 2>&1 || umount -f "/Volumes/My Shared Files" 2>/dev/null ||
  echo "$(date -u +%FT%TZ) the share stayed mounted"
touch /var/run/cf-ready
echo "$(date -u +%FT%TZ) filter on, job handed over"

# Until the machine powers off: rules other than these, or pf off, end the job.
while sleep 5; do
  [ "$(pfctl -sr 2>/dev/null | shasum -a 256)" = "$loaded" ] || off "the pf rules changed"
  pfctl -s info 2>/dev/null | grep -q 'Status: Enabled' || off "pf went off"
done
