# macOS guest image

The image that `cf-macos-gpu` jobs boot (see "macOS jobs" in the repository's README). It is macOS with the
Command Line Tools and GitHub's Actions runner, and it runs exactly one job per boot.

## What runs in the guest

- `cf-start.sh` runs as root at boot (`/Library/LaunchDaemons/cc.codefusion.start.plist`). It waits for the share's
  `jitconfig` and `blocked`, then writes pf rules to `/etc/pf.conf` and loads them. Out of the guest go only DHCP and
  DNS to the NAT's gateway, and IPv4 to anything that is not in `blocked` (the private ranges and every network the
  Mac is in) or on the NAT's own network. IPv6 is dropped, and nothing comes in unless the guest started it. It then
  copies the JIT config to the job's user and unmounts the share. A missing or malformed file powers the machine off.
  It stays running and powers the machine off if the loaded rules change or pf goes off; Apple's own pf loader
  (`com.apple.pfctl`) is disabled in the image.
- `cf-job.sh` runs in the session of `runner`, a standard user that logs in by itself (`cc.codefusion.job.plist` in
  `/Library/LaunchAgents`). It waits for `cf-start.sh`, runs the Actions runner with the JIT config and powers off.
  `runner` may run `sudo shutdown -h now` and nothing else as root, so a job can't turn the filter off.
  App Nap is off for `runner`, so a windowless browser's timers and frames are not throttled.
- Nothing listens: Screen Sharing and Remote Login (`com.openssh.sshd`) are disabled, and `admin`'s password is replaced with a random one
  that nobody keeps.
- The JIT config is never printed: `cf-start.sh` copies it, and `cf-job.sh` passes it only as the runner's argument.
  Their logs are `/var/log/cf-start.log` and `~runner/Library/Logs/cf-job.log`.

## Build

```sh
./build.sh /Volumes/External/Projects/runner-macos macos-2026.12.02-25G83
```

The first argument is a work folder on an APFS volume with about 80 GB free. The second is the version,
`macos-YYYY.MM.DD-<build>`, with `-n` added for a second build on one day. The bundle lands in
`<work>/bundles/<version>/`, ready for `codefusion-runner macos-image install`. The settings' `macos.image_sha256` is
the SHA-256 of its `manifest.json`.

The build runs in two stages:

1. `base.pkr.hcl` installs macOS from Apple's restore image and goes through Setup Assistant over VNC (about 25
   minutes). Its machine is kept as `base-<build>-<hash of base.pkr.hcl>` and used again while that file is
   unchanged.
2. `macos.pkr.hcl` clones it and adds the tools, the job's user and the scripts in `files/`. Tart's machine
   has no GPU to check, so a job proves it has one: `spectator/scripts/what-draws.mjs --gpu` in heimforge.

`build.sh` refuses to run on anything but an Apple silicon Mac, a guest macOS newer than the Mac's own, or a work
folder that isn't on APFS. It waits while the load is 16 or more, or while Valheim runs.

## Tart and Packer are used only to build

[Tart](https://github.com/openai/tart) and Packer with its Tart plugin make the image on the build Mac. Nothing
of them runs in CI or ships in the image: jobs boot through the Runner's own Virtualization framework code. Every
download is pinned at the head of `build.sh`: the restore image, Tart, Packer and its plugin, and the Actions runner,
each with its SHA-256 where the source publishes one. `base.pkr.hcl` comes from Cirrus Labs' MIT-licensed
`macos-image-templates`.

## Updating

- macOS: set `MACOS_VERSION`, `MACOS_BUILD`, `IPSW_URL` and `IPSW_SHA256` from Apple's list of restore images. The
  build Mac and every Mac that runs the image must run that version or newer.
- Actions runner: set `RUNNER_VERSION` and `RUNNER_SHA256` from the runner's release page. GitHub stops accepting
  runners that are too old, so update it at least every few months.
- Tart or Packer: set the version and the SHA-256 together.

After a build, install the bundle on each Mac, then set `macos.image` and `macos.image_sha256` in its settings.
