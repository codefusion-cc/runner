#!/bin/bash
# Builds the macOS guest image on the Mac that will run it, into a bundle that
# `codefusion-runner macos-image install` takes (README.md). One heavy command: about an hour.
# Usage: build.sh <work folder on an APFS volume> [version]
set -euo pipefail

# Pinned: the restore image, the tools that build it, and the Actions runner baked in.
MACOS_VERSION=26.6.2
MACOS_BUILD=25G83
IPSW_URL=https://updates.cdn-apple.com/2026SummerFCS/fullrestores/140-75212/A2A24B94-1FC1-45A3-93F7-C51B02AF1F4D/UniversalMac_26.6.2_25G83_Restore.ipsw
IPSW_SHA256=885503b7f4b06609e9a512f2befd40f59730640a3f1233e3892d60affdd51c95
TART_VERSION=2.42.0
TART_SHA256=a95dda214b5f676298430d665a8174992e6b300dd20c653385b60481ae819ddf
PACKER_VERSION=1.16.3
PACKER_SHA256=ff6184d8c9c633c177d6b6e96965cf735fdfb797d9401d14ab0d7644850a2e08
RUNNER_VERSION=2.338.2
ZSTD_VERSION=1.5.7
ZSTD_SHA256=eb33e51f49a15e023950cd7825ca74a4a2b43db8354825ac24fc1b7ee09e6fa3
RUNNER_SHA256=25a065af409ffa317ab4d5a3b614dd15fc9c40f2172bc1b35a1b1258e919a388

WORK=${1:?usage: build.sh <work folder> [version]}
VERSION=${2:-macos-$(date -u +%Y.%m.%d)-$MACOS_BUILD}
HERE=$(cd "$(dirname "$0")" && pwd)
say() { printf '* %s\n' "$*"; }
fail() { printf 'build.sh: %s\n' "$*" >&2; exit 1; }

[[ $VERSION =~ ^macos-[0-9]{4}\.[0-9]{2}\.[0-9]{2}-[A-Za-z0-9]+(-[0-9]+)?$ ]] || fail "version $VERSION: macos-YYYY.MM.DD-<build>[-n]"
[ "$(uname -m)" = arm64 ] || fail "a macOS guest needs an Apple silicon Mac"
mkdir -p "$WORK"
diskutil info "$(df "$WORK" | awk 'NR==2{print $1}')" | grep -q 'APFS' || fail "$WORK is not on an APFS volume"

# The guest's macOS can't be newer than the host's: Virtualization.framework refuses to boot it.
host=$(sw_vers -productVersion)
newest=$(printf '%s\n%s\n' "$host" "$MACOS_VERSION" | sort -V | tail -1)
[ "$newest" = "$host" ] || fail "the image's macOS $MACOS_VERSION is newer than this Mac's $host"

# One heavy command at a time: wait while the Mac is busy or the owner's game runs.
while :; do
  load=$(sysctl -n vm.loadavg | awk '{print int($2)}')
  if [ "$load" -ge 16 ]; then say "load $load, waiting"; sleep 60; continue; fi
  if pgrep -qi valheim; then say "Valheim is running, waiting"; sleep 300; continue; fi
  break
done

TOOLS=$WORK/tools DL=$WORK/dl
export TART_HOME=$WORK/tart-home PACKER_PLUGIN_PATH=$WORK/packer-plugins PACKER_CACHE_DIR=$WORK/packer-cache
mkdir -p "$TOOLS" "$DL" "$TART_HOME" "$PACKER_PLUGIN_PATH"

if [ ! -x "$TOOLS/tart.app/Contents/MacOS/tart" ]; then
  say "tart $TART_VERSION (build only)"
  curl -fsSL -o "$DL/tart.tar.gz" "https://github.com/openai/tart/releases/download/$TART_VERSION/tart.tar.gz"
  echo "$TART_SHA256  $DL/tart.tar.gz" | shasum -a 256 -c -
  tar -xzf "$DL/tart.tar.gz" -C "$TOOLS"
fi
if [ ! -x "$TOOLS/packer" ]; then
  say "packer $PACKER_VERSION"
  zip=packer_${PACKER_VERSION}_darwin_arm64.zip
  curl -fsSL -o "$DL/$zip" "https://releases.hashicorp.com/packer/$PACKER_VERSION/$zip"
  echo "$PACKER_SHA256  $DL/$zip" | shasum -a 256 -c -
  unzip -oq "$DL/$zip" -d "$TOOLS"
fi
export PATH="$TOOLS/tart.app/Contents/MacOS:$TOOLS:$PATH"
[ "$(tart --version)" = "$TART_VERSION" ] || fail "tart $(tart --version), not $TART_VERSION"

IPSW=$DL/$(basename "$IPSW_URL")
if [ ! -f "$IPSW" ]; then
  say "restore image $MACOS_VERSION ($MACOS_BUILD)"
  curl -fL -sS -o "$IPSW.part" "$IPSW_URL" && mv "$IPSW.part" "$IPSW"
fi
got=$(shasum -a 256 "$IPSW" | cut -d' ' -f1)
[ "$got" = "$IPSW_SHA256" ] || fail "the restore image's sha256 is $got, not $IPSW_SHA256"

# Stage 1, Setup Assistant (about 25 minutes), is kept and reused while its template and restore image stay the same.
cd "$HERE"
BASE=base-$MACOS_BUILD-$(shasum -a 256 base.pkr.hcl | cut -c1-12)
packer init base.pkr.hcl
# It is built under another name and renamed when done, so a build that was killed half way is never taken for it.
if ! tart get "$BASE" >/dev/null 2>&1; then
  say "stage 1: $BASE"
  tart delete "$BASE-partial" 2>/dev/null || true
  packer build -var "ipsw=$IPSW" -var "vm_name=$BASE-partial" base.pkr.hcl
  tart rename "$BASE-partial" "$BASE"
fi

NAME=build-$VERSION
tart delete "$NAME" 2>/dev/null || true
trap 'tart delete "$NAME" 2>/dev/null || true' EXIT
say "stage 2: $NAME from $BASE"
packer build -var "base=$BASE" -var "vm_name=$NAME" -var "runner_version=$RUNNER_VERSION" \
  -var "runner_sha256=$RUNNER_SHA256" -var "zstd_version=$ZSTD_VERSION" -var "zstd_sha256=$ZSTD_SHA256" macos.pkr.hcl

say "bundle $VERSION"
VM=$TART_HOME/vms/$NAME OUT=$WORK/bundles/$VERSION
rm -rf "$OUT" && mkdir -p "$OUT"
cp -c "$VM/disk.img" "$OUT/disk.img"
cp -c "$VM/nvram.bin" "$OUT/aux.img"
python3 - "$VM/config.json" "$OUT" "$VERSION" "$MACOS_VERSION" "$MACOS_BUILD" "$got" "$RUNNER_VERSION" <<'PY'
import base64, hashlib, json, os, sys
config, out, version, macos, build, ipsw, runner = sys.argv[1:]
c = json.load(open(config))
open(os.path.join(out, "hardware-model.bin"), "wb").write(base64.b64decode(c["hardwareModel"]))
files = {}
for name in ("disk.img", "aux.img", "hardware-model.bin"):
    h = hashlib.sha256()
    with open(os.path.join(out, name), "rb") as f:
        for chunk in iter(lambda: f.read(1 << 24), b""):
            h.update(chunk)
    files[name] = {"sha256": h.hexdigest(), "size": os.path.getsize(os.path.join(out, name))}
manifest = {"version": version, "macos_version": macos, "macos_build": build, "ipsw_sha256": ipsw,
            "runner_version": runner, "files": files}
json.dump(manifest, open(os.path.join(out, "manifest.json"), "w"), indent=2, sort_keys=True)
print(json.dumps(manifest, indent=2, sort_keys=True))
PY
say "done: $OUT"
