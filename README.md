# CodeFusion Runner

A Rust program for macOS and Linux (arm64 and x86_64) that runs GitHub Actions jobs, each in its own small virtual machine that is
gone when the job ends. It runs CodeFusion's CI on CodeFusion's own machines.

The idea: a Mac opens a job slot only when it has the memory for it. The job gets a fixed amount of memory and CPU,
and when it ends the whole machine goes away, so an idle Mac holds nothing for CI.

Two programs here are called a runner. `codefusion-runner`, the Runner, is this one and runs on the Mac. The Actions
runner is GitHub's own program (`actions/runner`), which runs inside each virtual machine and talks to GitHub.

This repository is public and holds no secrets. It has no licence file: the code is published to be read and built,
not yet to be reused.

## State

The Runner takes jobs from GitHub and runs each in a machine of its own, as a service of the Mac. It has run so
against a fake GitHub and a fake console with real machines (`cargo xtask it --only service`), and on 2026-10-11
its first jobs from the real GitHub on a Mac laptop: one that passed, one that failed and one cancelled while it
ran, each in a machine that was gone when the job ended. What is there:

- the service (`codefusion-runner daemon`, kept running by launchd on a Mac and by systemd on Linux): it reads which repositories and `runs-on`
  labels to serve, from the workflows on each default branch and from the jobs GitHub has queued (a pull request's
  new workflow or labels; `docs/github-protocol.md`), keeps a scale set and a session at GitHub for each, and for every job GitHub assigns asks the
  budget for memory, starts a machine and registers an Actions runner for that one job. When the job ends, however
  it ends, the machine is destroyed, the registration removed, the memory given back, and the console told once,
- sizes from the label: `cf-2g`, `cf-4g`, `cf-6g`, `cf-8g`; `self-hosted` alone is 4 GB. A machine is counted as
  its size and 192 MB, of which what it already holds of the Mac's memory counts as given. A 16 GB Mac nobody
  works on runs two `cf-4g` at once when its own programs leave it about 10.4 GB available (twice 4.2 GB and its
  2 GB floor); one somebody works on runs them only while the person is away,
- nothing stays behind: a Runner that starts finds the machines of the one before, goes on with those that run and
  removes what is left of the others, on the Mac and at GitHub,
- never more machines than GitHub assigned jobs, and no machine stopped while its job runs. A machine idle for 10
  minutes, or found surplus, asks GitHub to remove its registration, and only GitHub's answer stops it: a removal
  means no job came, a refusal means one did, since a job's start can go missing with GitHub's messages. For the
  same reason a machine that came up and ended with no word of a job still counts as one for about two and a half
  minutes (the minute GitHub's word may come late, then the removal and its answer); in that time a newly queued
  job may wait for a machine that would have fit (`docs/job-state.md`),
- a job in its own virtual machine (`codefusion-runner vm`): one Linux machine per job with a fixed amount of memory
  and CPU, no swap and nothing that gives memory back while it runs. The job runs in a container in that machine as
  the image's user; its `sudo` makes it root of the container, not of the machine. When the job ends the machine and
  its disk are gone, and the end is named: `ok`, `failed`, `oom`, `timeout`, `cancelled`, an eviction, a lost guest
  or a boot that failed,
- the limits a job cannot move: its memory (a job that runs out is stopped inside its machine and ends `oom`, the
  Mac's memory stays where it was), and its time (a deadline, 20 s for the job to end by itself, then by force),
- what a job reaches: the internet, and names through the Mac's gateway. Not the Mac, the networks the Mac is in,
  other jobs' machines, private, tailnet and metadata addresses, or anything over IPv6,
- Docker for a job that asks for it with `cf-docker`, in a repository the Mac's `docker_repos` lists (private ones
  only): a daemon of the job's own in a sandbox beside its container, so `docker build`, `docker run` and
  `docker compose` work as on GitHub's runners. Its containers, privileged ones too, reach what the job reaches and
  nothing more, and are root of the sandbox, not of the machine. One Docker job at a time per Mac
  (`docker_max_jobs`); `docs/docker.md` says how and why,
- a cache per repository for private Linux VM jobs, npm's cache, pnpm's store and Docker's data, that only its default branch
  writes; jobs at once each write a copy of their own (`docs/cache.md`),
- macOS for a job that asks for it with `cf-macos-gpu`, on a Mac with `macos` settings: a macOS machine with a GPU
  (Apple's paravirtualized one, 1920x1080), from an image in a store of its own. Apple lets a Mac run two macOS
  machines at once, so a Mac runs one or two such jobs (`macos.max_jobs`). See "macOS jobs" below,
- host labels, for a job that must run on a kind of host: `runs-on: [cf-8g, cf-macos]` runs only on a host whose
  `labels` has `cf-macos`. A host label is `cf-` and a name that is no label jobs ask for by itself (a size,
  `cf-docker`); alone it names no size, so it goes beside a size or `self-hosted`. Each host has its system's by default (`cf-macos`, `cf-linux`).
  A repository variable read with `fromJSON` may hold the list: `runs-on: ${{ fromJSON(vars.CI_RUNNER_HEAVY ||
  '"ubuntu-latest"') }}` with `CI_RUNNER_HEAVY` set to `["cf-8g","cf-macos"]`. Without `fromJSON` GitHub reads the
  variable as one label, so the Runner does too,
- the guest: Alpine's `linux-virt` kernel and an initramfs whose PID 1 is the supervisor, built reproducibly by
  `cargo xtask guest` and embedded in the binary,
- images: an Ed25519 signature over `SHA256SUMS`, every hash and size checked, the root filesystem in parts below
  GitHub's 2 GB asset limit. `image install` verifies a release in a folder of its own before a machine boots from
  it, and refuses one older than the newest it has accepted,
- reports to the CodeFusion Console: the Mac's state every minute, and each job's start and end within a second
  or two. While the console is away up to 500 job events wait in a file and arrive later, each once. Jobs that
  wait while a machine of their size fits are in the report with how long and why, and warned of in the log after
  a minute.

`docs/MAP.md` says where things are and how a job's machine is put together.

## Run it on a Mac

The Runner is a launchd agent of the person logged in: no root, no password, nothing outside the home folder. It
takes no job between a start of the Mac and the log-in, so a Mac that runs jobs logs in by itself.

A configuration file says what the Mac is:

```json
{
  "machine": "mac-a-vm",
  "state_dir": "/Users/someone/Library/Application Support/codefusion-runner",
  "image": "image-2026.10.10-21",
  "console": "https://console.example",
  "use": "dedicated"
}
```

- `machine` names the Mac at GitHub and at the console. Its scale sets and Actions runners carry it, so no other
  Runner may have the same name.
- `state_dir` holds everything the Runner keeps and is on the Mac's own disk.
- `console` is the console the Mac enrols with. It alone holds the Runners App's key: the Mac gets read tokens from
  it, renewed at half their life, and asks it for its scale sets, sessions and one-job Actions runners. No machine
  holds the key, a registration token or the Actions service's admin token. The console's tokens serve once the owner
  turns them on on the machine's page.
- `use` is `dedicated` for a Mac nobody works on and `workstation` for someone's own.
- Optional: `repos` (serve only these), `public_repos` (public ones, on purpose), `deadline_minutes` (360),
  `github_api`, `build_folder` (see the update below), `docker_repos` (the private repositories whose `cf-docker`
  jobs get Docker), `docker_max_jobs` (1), `cache_gb` (30; 0 for no cache), `labels` (the host labels this host has, 8 at most; `["cf-macos"]`
  on a Mac, `["cf-linux"]` on Linux) and `only_labels` (labels of `labels` the host is kept for: it then serves only
  the jobs that ask for one of them, so a host with `"labels": ["cf-linux", "cf-ops"], "only_labels": ["cf-ops"]`
  is always free for `runs-on: [cf-2g, cf-ops]`, and the tests go elsewhere).
- Optional: `macos` (`{"store": "/Volumes/External/codefusion-runner/macos", "image": "v1",
  "image_sha256": "<sha256>"}`) for macOS jobs, below.
- Optional: `first_labels` (`["cf-ops", "cf-gate"]`): host labels whose jobs go first. `cf-ops` is for a host's
  plan and apply, `cf-gate` for the seconds a whole CI run waits for: the job that chooses what runs and the one that
  gives the verdict. Every shared host that `only_labels` keeps for nothing else serves `cf-gate` for its private
  repositories, named in `labels` or not; a public repository gets none, as a fork's pull request could name it and go
  first. A job that asks for one starts before
  every job in line and, when the host's slots are full, on one machine beyond `max_machines` and the memory and CPU
  caps. It never stops a running job and never takes the memory the Mac keeps for itself. `[]` turns it off.
- Optional: `hold_seconds` (120; 0 to 300): how long a job GitHub assigned that cannot start yet holds the host.
  Until then nothing starts past it and room is made for it; after, other jobs start beside it while it keeps its
  place in line and starts first once room comes. 0 holds nothing; above 300, GitHub takes the job back anyway. A
  job put first (`first_labels`) holds a host that does not overcommit its CPUs until it fits, and a deploy
  (`cf-deploy`, `cf-deploy-4g`) holds every host until it fits: `hold_seconds` does not apply to it, nor to
  a merge job (`cf-merge-4g` and the like). On a host that
  overcommits, a deploy that lacks only CPUs holds nobody, as any job there. Once jobs of one size
  have been passed for 10 minutes, room is made for that size again until one starts, for 30 minutes at most, then
  none for 30 minutes. Its place still counts in what the host offers GitHub then, though it is past 10 minutes. A
  job GitHub takes back and hands here again within 10 minutes loses neither; the cost is that room made for a job
  that never comes back holds the other sizes back for those 10 minutes. So a job that
  smaller ones keep passing starts within the hold, 10 minutes and one smaller job's length, about 22 minutes with
  10-minute jobs, plus however long GitHub takes to hand it back. Main-branch and merge-batch jobs too: they wait up to
  the hold, 10 minutes and one job's length, where they used to hold the host until they fit. A restart forgets
  the 10 minutes and may add one more such wait. The console's report carries the value in force as `holdSeconds`.
  A Runner older than this one refuses a configuration file that names `hold_seconds`: set it only once the host
  runs this version, and take it out before going back. `codefusion-runner status` and the console's report
  (`waitingJobs`) name each job in line: its size, since when it waits, what it lacks, and whether it holds the host.
- Optional, for a host with a small disk, in GB of 2^30 bytes at the file system of `state_dir`: `disk_hold_gb` (no
  job starts with less free; 25), `disk_stop_gb` (with less free the job that wrote the most is stopped, and no job
  starts even when what the system would free meets the hold; 5, and never above `disk_hold_gb`, which lowers it when
  set alone) and `job_disk_gb` (each job's disk, 4 to 512; 40). A hold the file system can never meet, or a job's disk
  larger than it, is refused. `check` prints the disk line.
- Optional, on a Mac whose own disk is small: `job_disk_dir` (`"/Volumes/External/codefusion-runner/jobs"`), the folder
  Linux jobs' disks and their templates go in instead of `state_dir`. It must be absolute, without `..`, reached through
  no link, on APFS (a job's disk is a free clone of its template), and this user's alone (`chmod 700`), on a volume that
  does not ignore ownership, as external disks often do (`sudo diskutil enableOwnership /Volumes/External` turns that
  off); the Runner makes it when the volume is there. It may not hold or be inside `state_dir` or the macOS store.
  `job_disk_gb` is checked against that volume when the Runner starts with it mounted, and `disk_hold_gb` and
  `disk_stop_gb` hold for both volumes: the free disk is the less free of the two. `install` refuses while the volume is
  not there, since none of these checks can run. While the folder is not ready (the volume is not mounted, say), the
  Runner runs but offers no Linux job, and the console's page says why; it looks again every 30 seconds and offers them
  once the folder is back, with no restart. A job whose disk goes away with its volume ends as failed, with the reason
  in its record and log, and its machine is stopped. `check` prints where the disks go and the volume's free space, or
  why no Linux job would run. On Linux, put `state_dir` where the disks should go instead: the setting is refused there.
- The file names where the console's token goes, so one that others can write is refused
  (`chmod go-w` it). Keep it in a folder that stays and is not `state_dir` (which `--purge` deletes): the agent
  reads it at every start.
- A running Runner takes up a changed file by itself, as an update does: it looks every 30 seconds, and when a
  Runner could start on the new file (it is read as above and its `image` is installed), it takes no new job until
  no machine stands, then starts again on it. The console's page says what it waits for. A file no Runner could start
  on (one that names a console before `enroll`, an image not installed, another `state_dir` or `machine`, which only
  `install` changes) changes nothing; a wait that outlasts the update's limit (50 minutes) gives up on that version
  of the file, and the Runner takes jobs again. Both stay on the console's page (`settingsError`) until the file
  changes. So `image install` the image first, then name it here; `scripts/docker-rollout-mac.sh` does both.
- `scripts/settings-mac.sh key=<json> ...` changes settings this way on a Mac, such as
  `scripts/settings-mac.sh disk_stop_gb=10 job_disk_gb=24` (`key=` removes one): it changes a copy, has `check` accept
  it, swaps it in and waits for the Runner to start again on it. A file the Runner would not start on goes back, unless
  it changed again meanwhile. Settings the file already holds change nothing. Each key given that the console's own
  settings hold is said, as `host-setup.sh` says them: the file's value applies once the console clears its own.
- The console's `settings` command never writes this file. Its changes go into `console-settings.json` in `state_dir`
  (this user's alone, written whole), which the Runner reads over this file when it starts: a key there wins, and
  taking it out there (`null` from the console) brings this file's value back. A change is taken only when a Runner
  could start on the two together, else it is refused with the reason and nothing is written. `maxJobs`,
  `idleMinutes`, `minFreeMemoryPercent`, `ciMemoryGb`, `ciCpus`, `vcpus` (`{"cf-4g": 2}`) and `cpuOvercommitPercent`
  apply at the next start of a job, with no restart: a machine that runs keeps the memory and vCPUs it was given, a
  lower number starts nothing new until the running machines fit it, and a higher one starts more at once. `labels`,
  `onlyLabels`, `repos` and `maxJobHours` are kept the same way, and the Runner starts again on them once no machine
  stands. An empty `repos` from the console is refused, as in this file it serves every private repository: `null`
  gives this file's list back. The report's `limits` say each setting's value, whether it comes from the console,
  this file or the default (`sources`), and this file's value under each the console set (`hostValues`). Values the
  console wrote into this file before there was `console-settings.json` stay and count as this file's.
- The Runner always starts. When it cannot use `console-settings.json` (cut short, no JSON, a key or value it does not
  take, larger than 64 KiB, or a value this file no longer allows), it starts on this file alone, keeps the console's
  as `console-settings.set-aside.json` beside it (in place of one kept aside before) and says why in the log and in the report
  (`consoleSettingsNotApplied`), until the console's next change writes a fresh one. A file it cannot read at all
  stays where it is, and the Runner runs without it until it starts again.
- Optional: `console_limits` (`{"ci_memory_gb": 30, "ci_cpus": 8}`), the most CI memory and CPUs the console may set.
  The console may always lower them. Without it, the most is this file's `ci_memory_gb` and `ci_cpus`, and without
  those, what the Runner gives CI by default. The CPU overcommit is not bounded by it.

The Mac needs Rust to build the Runner (below) and nothing else. Images are public, so a Mac without `gh` fetches a
release with `curl -fLO https://github.com/codefusion-cc/runner/releases/download/<v>/<file>` for `Image`,
`image.json`, `initramfs.cpio.gz`, `SHA256SUMS`, `SHA256SUMS.sig` and every `rootfs.erofs.NNN`, into an empty folder.
An x86_64 Linux host takes the amd64 release of the same build instead, `amd64-image-<date>-<run>` beside
`image-<date>-<run>`, whose kernel is `vmlinux`. Each image names the architecture it is built for, signed, and
`image install` refuses another's.

```sh
codefusion-runner image install <folder> --version <v> --state-dir <state_dir>
codefusion-runner enroll --config <file>           # the console's one-time code on standard input
codefusion-runner check --config <file> --github   # what is missing, and what GitHub shows this Mac
codefusion-runner install --config <file>
```

`install` copies the program to `<state_dir>/bin`, writes `~/Library/LaunchAgents/cc.codefusion.vm-runner.plist` and
starts the agent. The Runner's log is `<state_dir>/logs/runner.log` (10 MB, then one older file beside it); what
launchd itself says is in `launchd.log` there.

What the log says between a start and a job, each once and again when it changes:

```
the Runner starts version="0.1.0+446125c0a1b2" machine=mac-host
a scale set at GitHub set=mac-host--cf-4g-177a1a95 id=10 repo=org/app labels=cf-4g size="cf-4g"
a session is open: the Runner listens for this scale set's jobs set=mac-host--cf-4g-177a1a95
the host is closed: a new job waits why="calming" opens_in_s=60
the host is open: a new job gets a machine
job started runner=mac-host-j1766ef2 job=build at=2026-10-11T09:54:18Z heard_after_s=41
```

A Mac opens after a minute in which nothing was wrong with it, and a job that comes sooner waits for that. `why`
is the budget's word for what closes it: `calming`, `memory-pressure`, `swapping`, `under-floor`, `thermal`,
`battery`, `disk`, `no-reading`, `paused` and so on. `job started` is written when GitHub says so, which may be most
of a minute after the start: `at` is the start by GitHub's time and `heard_after_s` how late its word came.

`version` prints the package's version and the commit the program was built at (`codefusion-runner
0.1.0+446125c0a1b2`, with `-dirty` after it when the sources it was built from differ from that commit), the text
the log's first line and the console have too. `check` ends its list with the memory at that moment: `now: 2.30 GiB
of memory available, 0.30 GiB above the floor of 2.00 GiB; no machine fits beside what runs`. That is the budget's
own arithmetic, so it says what a Runner on this Mac would decide, short of the calm minute.

`enroll` typed at a terminal asks for the code and does not show it while it is typed or pasted. The code is the one
the console's Add a machine shows, made for exactly this `machine`. Do not put it on a command line (`echo <code> |
…` stays in the shell's history); a script hands it over on standard input from where it keeps it.

The state folder (images, scratch disks, machine files, the Runner's copy) is marked as skipped by Time Machine, the way
`tmutil addexclusion <folder>` does it, by the daemon at every start and by `enroll`, `install` and `image install`;
so is `job_disk_dir`, by the daemon each time it finds the folder ready. A Mac that cannot set the mark logs a line and
goes on. A cache folder the Runner makes later goes through `cf_host_macos::exclude_from_backup` as it is made.

One Runner works over a state folder at a time: a second `daemon` over the same one ends at once and says so.

To update by hand, build the new version and run its `install` again. It refuses while a machine stands, so a job is
never cut off by an update. A Runner installed so updates itself when the console asks (`update`), from a checkout of its
own. The config's `build_folder` names that checkout, an absolute path not on an external volume, and the Runner must
have been built there. The checkout stays at a commit (`git checkout --detach`), not on a branch, and has no changes of
its own. Otherwise `update` touches nothing and says why: a person's checkout is never fetched into or moved. The
update fetches `main`, checks it out at its commit and builds it while jobs run. `update-to` (`{"commit": "<hex>"}`, 7 to
40 lowercase hex characters) builds that commit instead, only when it is on the `main` just fetched and has the commit
that runs; a commit of a branch or a pull request, one older than the running one, or a short name of more than one
object is refused. Both take no new job until no machine stands and no slot promised to GitHub is left, then
install and start again. A machine whose Actions runner still waits for a job 2 minutes after it started is not
waited for: its registration's removal is asked for, and it stops when GitHub takes it. The 2 minutes let a job GitHub
handed out before the wait reach it. One that got a job in that moment keeps it, and the update waits for that job. A
lost answer to the removal is read as a job that ran (`docs/job-state.md`, "What stays open"). New settings wait the
same way. A new program that does not stay up for a minute three times is replaced by the one before, and the console
hears why; a start that ends as asked (a signal, `restart`) does not count. `restart` ends the Runner at once and
launchd (systemd on Linux) starts it again; machines that run go on and are adopted. A Runner that has not ended 55
seconds after a SIGTERM or SIGINT (a call that never returns holds its loop) ends at once, under launchd's 60 and
systemd's 90, and says so in its log.

A Linux Runner installed from a release (`host-setup.sh --version`, no `build_folder`) builds nothing: it lists only
`update-to`, and the console names the commit. It takes that commit's release of this repository, `runner-<version>`
(`0.1.0-<12 hex>`), from GitHub's API with no token: the release must be published by `github-actions[bot]`, made at
the whole commit, on `main` and newer than the commit that runs (GitHub's compare). It fetches `SHA256SUMS` and
`codefusion-runner-linux-amd64` or `-arm64` for its own architecture, checks the program against its line, asks it its
`version`, which must run on this host and name the commit, and then drains, installs and checks the start as a build
does. A commit whose release is not out yet is waited for up to 45 minutes, asked every 3; a commit with no release,
an older one, a checksum that does not match, a missing file, a program of another architecture or a disk with no
room leaves the running program as it was and says why. GitHub answers 60 reads an hour to an address without a
token; a used-up limit is waited out, at most 15 minutes a read. Releases are not signed: the checksum guards against a
broken download, HTTPS against anyone between the host and GitHub, and the publisher's name against a release someone
made by hand; anyone with write access to this repository can still publish or replace one. "Runner release" puts out
a commit only once its push's CI, Image when it made one, and "Runner build" are green on main
(`scripts/release-gate.sh`), the rule the console rolls out by, plus the build; a commit whose build failed has no
release, and its `update-to` is refused. A Runner installed from a release before this could not update itself: one
`host-setup.sh install --version` of a newer release puts in one that can.

A configuration written before the console held the App's key names `app_dir`, a folder with the key (`app.pem`)
beside `app.json`. While the key file is there the Runner signs with it and makes its scale set calls itself, as before,
and at each look at GitHub asks the console's scale set calls for its scale sets of a repository it serves. Once one
answered, it deletes `<app_dir>/app.pem` (a link alone, not what it points to), takes `app_dir` out of the file, keeps
the rest, and starts again through the console. Until then the console's report says why the key stays
(`appKeyKept`): a console from before those calls, GitHub through the console off for the host, a console that fails
or does not answer. A host whose file names no console, or that holds no token for it, keeps the key. A key file still
there afterwards (one that could not be deleted, or what a link pointed to) is named in the report (`appKeyFile`) until
it is gone.

`test-run` runs a developer's test suite in one machine of the image CI jobs get, instead of on their laptop. The Runner
takes it like a main-branch job GitHub assigned: before the CI jobs that wait, never stopping one that runs, waiting for
room as long as the command's `waitS` allows, and `busy: …` while the Mac takes no new job or has a test run on it. The
machine runs the agent embedded in the Runner (`crates/daemon/src/test_run/agent.mjs`), which fetches the commit from the
console as git bundles, runs the suite and sends its output to the console itself. The console's page and job events
show it as a job of workflow `test-remote` on a machine named `tr-…`; nothing of it is registered at GitHub.

`log-tail` (`{"lines": 1 to 500, "contains": "<text>"}`) sends the console the newest lines of the Runner's own log,
`<state>/logs/runner.log`, at most 64 KiB of them. Before anything leaves the host, every secret the Runner holds or
held in the last day, every value of its environment variables named `*_TOKEN`, `*_KEY`, `*_SECRET` or `*_PASSWORD`,
and the shapes of secrets it knows (GitHub's tokens, JWTs, `Authorization` values) are replaced with `[removed]`;
`contains` is matched after that. Neither the Runner nor a process it starts leaves a core dump, which would put its
secrets on disk.

Before anything Docker comes to a host, the Runner checks that Docker starts in its job machines: at its start, once
the budget gives a slot, it boots one machine of the smallest size with Docker, which waits two minutes for `docker
info`. Until that check ends Docker is unknown and nothing is refused. A check whose machine ended for something
else (the host slept or ran short, someone stopped it) answers nothing and boots again after ten minutes. A failed
check is tried again every six hours, and meanwhile the host serves no `cf-docker` label set and answers a `test-run`
with Docker `never: Docker does not start in this machine's job VMs (<why>)`, which the console hands on to another
machine. A failure is kept in the records' folder (`docker-check.failed`) and holds across a restart until a check
passes; a pass is not kept, so the Runner checks again at every start. The console's report carries the last check in `status.docker`: `{"ok": false, "checkedAt":
"2026-10-18T08:00:00Z", "why": "docker info did not answer in 2 minutes (exit 1); cf-supervisor: the Docker sandbox
ended: exit status: 70"}`, `{"ok": true, "checkedAt": "…"}` after a pass, and nothing before the first check ended.

### macOS jobs

`runs-on: [self-hosted, cf-8g, cf-macos-gpu]` runs a job in a macOS machine of its own: Apple's Virtualization
framework with its GPU, a display of 1920x1080 that no window shows, NAT, a keyboard and a pointer. `cf-macos-gpu`
alone is a machine of 8 GB. Each job boots from APFS clones of the image's disk and auxiliary storage, with a new
machine identifier, so nothing of one job is in the next. The guest gets one read-only shared folder with two files,
each 0400: `jitconfig`, the job's one-job registration, and `blocked`, the IPv4 networks the job may not reach, one
`a.b.c.d/n` a line: the private and special ranges a Linux guest blocks, then `127.0.0.0/8`, then the networks this
host is in (a local network, a VPN). The image's root LaunchDaemon loads a firewall that blocks each before the job's
user logs in, and a guest without the file runs no job. The job's user is a standard one without sudo. The image
starts GitHub's Actions runner with `jitconfig` at log-in and powers the machine off when the job is done. At the
deadline or a stop the guest is asked to shut down, stopped after 20 s (a Linux job's grace) and its process killed
after 10 s more, before the daemon's own kill. A machine that does not start (Apple's two machines taken by something
else, an image this Mac cannot run) fails the job with the framework's reason, once.

```json
"macos": { "store": "/Volumes/External/codefusion-runner/macos", "image": "v1",
           "image_sha256": "<shasum -a 256 manifest.json>", "max_jobs": 1, "cpus": 4 }
```

- `store`: an absolute folder on an APFS volume, which may be another volume than `state_dir`'s. It holds
  `images/<version>/` and each running job's `jobs/<job>/`. The disk settings hold for its volume too: each clone
  may grow to its image's whole size, so a macOS job starts only with that much free above the hold, besides what
  running ones may still grow by, and its vm-host reports the blocks its clones own (APFS's private size, not those
  still shared with the image), so the job that fills the volume is the one stopped.
- `image`: the image every macOS job runs. `image_sha256`: the SHA-256 of that image's `manifest.json`, which names
  every other file's: the owner's word for which image it is. `max_jobs`: 1 or 2 (1).
- `cpus`: each macOS machine's vCPUs, whatever its size: from 2 to the CPUs CI may use on the host (`ci_cpus`, or
  the default), 4 when left out. The budget counts them against those CPUs as it counts a Linux machine's, so a
  Linux job that would take the sum past them waits while a macOS job runs. A larger or smaller number is refused
  when the settings load.
- The host adds `cf-macos-gpu` to its `labels` itself, and offers it only while the store's volume is mounted, the
  store is the Runner user's alone (0700), and the image is installed, verified, the one `image_sha256` names and no
  newer than the Mac's macOS.
  It looks every 30 seconds; while something is missing the console's report says what in `status.macosGpu`
  (`{"ok": false, "why": "the volume /Volumes/External of the macOS store is not mounted"}`, `{"ok": true, "image":
  "v1 (macOS 26.1)"}` once offered). Each look has a thread of its own that the Runner does not wait for: macOS
  holds every open on a removable volume until the Runner's program is allowed there, and asks only at the Mac's
  screen. A look that has not ended after 30 seconds is a store that does not answer: until it ends, `cf-macos-gpu` is
  not offered, the report says so, no other look starts, and Linux jobs and reports go on. Allow
  `codefusion-runner` under Privacy & Security, Files and Folders, at the Mac. macOS knows a program signed ad hoc by
  its hash, so a store on a removable volume may ask again after each update; a store on the Mac's own disk never asks.
  A host that keeps a code-signing identity of its own (a self-signed one will do) names it in
  `~/.config/codefusion-runner/signing.json` (`{"identity", "keychain", "keychain_password_file"}`, the last two
  optional): `cargo xtask build`, and so each update, then signs with it and the identifier `cc.codefusion.runner`,
  and one grant holds across updates. The build signs a test copy before compiling. A locked keychain is unlocked in
  the build's own process (the password goes on no command line) for each `codesign` alone and locked right after; one
  already unlocked stays so. Without `keychain`, the identity must be in a keychain that stays unlocked. The password
  file must be mode 0600, and the key must let codesign use it without a dialog (`security set-key-partition-list -S
  apple-tool:,apple: -s <keychain>`). A config, password or key that cannot sign fails the build at its start rather
  than signing ad hoc.
- At every look, whether the image passes or not, the Runner ends a macOS machine whose vm-host is gone (by its
  process, only while that very process runs) and removes that job's folder with its clones and registration, while
  the store is the Runner user's alone; the daemon does the same for a job the moment it sees its vm-host gone. A
  machine whose process cannot be written into its folder is killed at once and its job fails.
- A stop gives the guest the grace it names to shut down; the deadline gives it 20 seconds. A guest that writes more than
  16 MiB to its console is stopped by force and its job lost, as a Linux one is.

An image is a folder with `disk.img`, `aux.img`, `hardware-model.bin` and `manifest.json`: `{"version", "macos_version",
"macos_build", "runner_version", "files": {"<name>": {"sha256", "size"}}}`; other fields are read past.
`macos-image install` refuses a manifest whose SHA-256 is not the settings' `image_sha256`, then clones each file
into the store when the folder is on the same volume and copies it otherwise, checking its size and SHA-256 as it
goes. It refuses a file the manifest does not name, one missing, a link, a mismatch and an image newer than the Mac.
One install runs at a time.

```sh
codefusion-runner macos-image install <folder> --version v1 --config <file>
```

`scripts/macos-rollout-mac.sh <bundle folder> <version> [cpus]` does both on a Mac: it installs the bundle, adds the
`macos` settings with the manifest's SHA-256 with `scripts/settings-mac.sh`, and waits until the Runner says whether
it offers macOS jobs.

`uninstall` stops the agent and every machine, removes every scale set and registration at GitHub and says what it
could not remove; `--leave` also tells the console the Mac is gone, `--purge` deletes the state folder with its images.

### Deploy jobs

Two size labels are for deploys: `cf-deploy` (a `cf-2g` machine) and `cf-deploy-4g` (a `cf-4g` machine, with a
host's `vcpus` for `cf-4g`). A deploy job has its own machine and never receives the repository cache disk. It goes first: before
every job in line but those of `first_labels`, and a job of another size that waits never holds the host against a
deploy that fits, nor does a job behind it that waits for CPUs alone. A deploy that does not fit holds the host until
it fits, on every host: `hold_seconds` does not apply to it. On a host that overcommits its CPUs, while all it lacks is
CPUs it holds nobody, as any job there; once others take its memory it holds the host again until it fits. A deploy size passed for 10 minutes has room made for it again, as any size does. Room
made for another size never takes a machine kept for deploys. Its scale set offers room before the others'
once the Runner has read that a deploy is queued.
Until then its offer costs the other sets no room, so a repository whose queue is not read, or cannot be, is always
offered up to one machine more than there is room for: a deploy and another job assigned at once leave one waiting.

GitHub may hold a queued deploy back though a host offers it room. Once the host's deploy and merge sets went first for
two minutes and were handed none, they stop going before the others for ten minutes, so the host works on. A set that
GitHub hands a job goes first again at once, and one whose newest deploy has not had two minutes itself does after two.
The two minutes count anew once none went first for two minutes, so deploys that other hosts took cost a later one
nothing; several within two minutes of each other share them.

Every shared host whose jobs run in machines, and that `only_labels` keeps for no other labels, serves both labels for
every private repository it serves, whether a workflow names them yet or not. A public repository gets neither: a
fork's pull request could name them and go ahead of every job. Its workflows or queue naming one is a problem line in
the report, and a fork's queued deploy job counts for nothing. A repository that turns public loses its deploy sets at
the next look. A container host (`"sandbox": "container"`) and a trusted host serve neither, even when a workflow
names one: a deploy job holds deploy tokens, so it never runs beside the host's kernel. An idle deploy set costs a
host, per repository, two more scale sets, each with a session and a long poll held open, and no REST call: the queue
is read once per repository.

A workflow moves a job onto them through a repository variable that falls back to today's label, so nothing waits for
a host while the fleet updates:

```yaml
runs-on: ${{ vars.CI_RUNNER_DEPLOY || 'cf-2g' }}
```

`cf-merge-2g`, `cf-merge-4g` and `cf-merge-6g` are machines of `cf-2g`, `cf-4g` and `cf-6g` in everything, the cache
disk too, but their jobs go before ordinary ones and behind deploys, and their sets offer room as a deploy's do. They
are for few and short jobs that others wait for: a queue of them that never empties leaves ordinary jobs only what they
do not take. In a public repository they go before nobody. Name them only once every host runs a Runner that knows them,
and with a console that names their sizes to a host (`makeRoomFor`): on a host the queue keeps full, a merge job waits
without it.

A `runs-on` may also ask about its run (`needs.scope.outputs.merge == 'true' && fromJSON(vars.X) || 'cf-2g'`): every
label set it can come to stands before a run asks for it, ordinary sizes too. A variable that holds a list needs
`fromJSON`. When a variable changes, a job already queued keeps its old labels: a host with room keeps their set until
30 minutes after the last such job, a full one makes it again once it has room.

Set `CI_RUNNER_DEPLOY` to `cf-deploy` only once every host runs a Runner that knows the labels. A job on a label no host
serves waits at GitHub, and an older Runner reads `cf-deploy` as a host label it does not have.

Jobs of the trusted runner group (production deploys, npm publish) stay where they are: these labels change nothing
for them, and no host serves a runner group or trust level it does not serve today.

## Run it on Linux

On Linux (arm64 or x86_64, KVM, systemd, cgroup v2; Debian 12 and Ubuntu 24.04 are known to work) the Runner is a unit of the
user's own systemd, `codefusion-runner.service`, run by a user of its own. Each job's vm-host runs in a systemd scope
of its own whose cgroup is delegated to it, so machines live through a restart or an update of the Runner and are
adopted. Nobody sits at such a host: `use` is `dedicated` or left out (`workstation` is refused), and the budget keeps half a
gigabyte for the host and runs machines on its fast cores.

A host runs guests of its own architecture, and `cargo xtask build` picks the kernel, the guest's supervisor and
cloud-hypervisor for it. On a cloud VM KVM means nested virtualization: on Google Cloud an Intel N2 or C3 machine
made with `--enable-nested-virtualization` (AMD and Arm machines there offer none), and `check` says so when
`/dev/kvm` is missing.

A fresh host does all of this unattended with `scripts/host-setup.sh`, as root from a clone of this repository, with
the one-time code the console's Add a machine shows in a file only root reads. It takes its GitHub tokens from the
console, so no App key goes on it; run again (a reboot's startup script), it only makes sure the service runs.

```sh
sudo scripts/host-setup.sh --machine <name> --console <url> --code-file <file>
```

A run leaves the console's settings (`console-settings.json`) as they are and prints one line for each it holds over
the host's file, such as `ci_memory_gb: the console set 24; the host's 30 applies once the console clears it`.

The script's head lists its options (`--home`, `--image`, `--ref`, `--version`, `--check`). It reads GitHub's API for
the image with `GITHUB_TOKEN` when that is set, and waits out GitHub's rate limit as the answer says. A `--version` is
a minimum: an enrolled host whose Runner updated itself to a newer commit of main keeps it, and the run says so;
when GitHub cannot say which is newer, the run fails and changes nothing. By hand, once, as root (Ubuntu 24.04
also needs the line about user namespaces):

```sh
sudo apt install passt git curl build-essential pkg-config libssl-dev
sudo useradd --create-home --home-dir /data/codefusion-runner --shell /bin/bash codefusion-runner
sudo usermod -aG kvm codefusion-runner
sudo loginctl enable-linger codefusion-runner
echo kernel.apparmor_restrict_unprivileged_userns=0 | sudo tee /etc/sysctl.d/60-codefusion-runner.conf && sudo sysctl --system
```

The home is where the images, the job disks and the build go, so it is on a disk with room (20 GB and more), not on
one mounted `noexec`, in a file system that opens files for direct I/O (ext4, xfs and btrfs do, and `check` says when
it does not): a job's disk is written past the host's page cache. Lingering starts the user's systemd with the host and keeps it running without a login.

Then as that user (`sudo -iu codefusion-runner`): Rust from rustup, the sources in a checkout of the Runner's own, and

```sh
git clone https://github.com/codefusion-cc/runner ~/runner && cd ~/runner && git checkout --detach
cargo xtask build
```

The configuration is the Mac's without `use`, in `~/.config/codefusion-runner/config.json`, `state_dir`
`~/.local/state/codefusion-runner` and `build_folder` `~/runner`, each as an absolute path. Then, with the image
fetched as above:

```sh
target/release/codefusion-runner image install <folder> --version <v> --state-dir <state_dir>
target/release/codefusion-runner enroll --config <file>
target/release/codefusion-runner check --config <file> --github
target/release/codefusion-runner install --config <file>
```

The Runner takes the first `pasta` on its `PATH`. Prefer one from 2025 or newer; where the distribution's is older
(Debian 12 ships 2023-03), build it from upstream as the Runner's user, at a tagged release whose name ends in the
commit it was made from, and put it first on the unit's `PATH` with a drop-in that `install` leaves alone:

```sh
git clone --depth 1 --branch <tag> https://passt.top/passt ~/src/passt && cd ~/src/passt && make
install -D -m 0755 -T passt ~/.local/bin/pasta
mkdir -p ~/.config/systemd/user/codefusion-runner.service.d
printf '[Service]\nEnvironment=PATH=%s/.local/bin:/usr/local/bin:/usr/bin:/bin\n' "$HOME" \
  > ~/.config/systemd/user/codefusion-runner.service.d/pasta.conf
systemctl --user daemon-reload && systemctl --user restart codefusion-runner
```

A job's machine on Linux has a network device with an MTU of 65520, not Ethernet's 1500: its link ends at pasta on
the same host, and large frames keep downloads fast on a busy host. TCP is not affected by it. A job that sizes UDP
packets by the device's MTU has to set one itself: `wg-quick` without `MTU =` would pick 65440, so give a WireGuard
tunnel in a job `MTU = 1420`.

`check` lists what Linux needs and the command that brings what is missing: `/dev/kvm` open to the user, lingering,
memory and pids handed on to the user's systemd, user namespaces, pasta, a state folder that may run programs, and a
build that carries cloud-hypervisor. `install` copies the program to `<state_dir>/bin`, writes
`~/.config/systemd/user/codefusion-runner.service` (below `$XDG_CONFIG_HOME` when the user's systemd has it set),
enables and starts it. Under `sudo -iu` the Runner finds the user's systemd in `/run/user/<uid>` by itself.

The log is `<state_dir>/logs/runner.log`, and what the Runner printed before it opened it is in `systemd.log` beside it.

```sh
systemctl --user status codefusion-runner
systemctl --user restart codefusion-runner
journalctl --user -u codefusion-runner     # when systemd started and stopped it
```

`uninstall`, `update` and `restart` work as on a Mac.

A host without KVM runs each job in a container of its own instead (`docs/containers.md`): `--sandbox container`
sets up the Runner user's rootless Podman and its image, and the host takes only private repositories' `cf-container`
jobs, with no Docker.

```sh
sudo scripts/host-setup.sh --machine <name> --console <url> --code-file <file> --sandbox container
```

## Jobs through the console (experimental)

The owner can opt a shared host into the console queue. GitHub through the console must be on first.
The switch is per machine and off by default. A trusted host ignores it. The machine needs a console
that understands the poll's repository and deployment limits before enabling this in a mixed pool.

On a report with `queue: true`, the Runner closes scale set listeners and polls `/agent/runners/queue/next`.
GitHub still chooses the job for each one-job registration. The host checks its repository list,
labels, job size, local holds and budget before starting it. It reports held and declined registrations
on the next poll. The console can revoke idle registrations. A job that has already started keeps running.
Discovery still verifies repository access, skipping workflow, variable and queued job listings.

After two minutes of queue failures the host serves scale sets and probes the queue with no room.
Five minutes of successful probes bring it back. Turning the switch off brings scale sets back on
the next report. Both paths need the console for GitHub credentials. A total console outage can
stop new jobs. Start with one shared host and check wait times and registration cleanup before expanding.

## Experimental settings

Each is off unless the configuration file sets it, and with it off the Runner does what it did before it.

- `cpu_overcommit_percent` (100 to 200, off at 100): the vCPUs of all machines may add up to that share of the CPUs CI
  may use, rounded down (`"cpu_overcommit_percent": 150` lets 6 CPUs carry 9 vCPUs); one machine still never has more
  vCPUs than those CPUs. A machine that takes the sum past the CPUs starts only while the cores the host was busy with
  over the last 10 seconds (`/proc/stat` across all its cores, time a cloud hypervisor took counted busy), with every
  vCPU of that machine and of the machines started in those 10 seconds counted as half a busy core, stay within 90% of
  the CPUs CI may use: on 8 CPUs a 2-vCPU machine starts up to 77% busy and a 4-vCPU one up to 65%. Otherwise it
  waits, and the console's sizes say `cpus-busy`. On such a host a job GitHub assigned that waits only for CPUs, its
  memory there, does not stop other sizes from starting, as long as they leave it that memory for the hold, and for
  2 minutes at least; it starts the moment the cores let it, before anything newer. A job that waits for memory
  holds the host as on any other, for `hold_seconds` at most. No running job is ever stopped for CPU. The cost: jobs
  on a fuller host run slower, and timing-sensitive tests may fail; setting 100 brings back the behavior before the
  overcommit. A Linux host nobody works at only: a Mac (its slow cores break job timeouts, and a person may need the cores)
  and a trusted host refuse it. The report carries the value in force as `cpuOvercommitPercent` (100 where it is off).
  A `settings` command with `cpuOvercommitPercent` changes the limit for new jobs. The console's pages still show
  `cpus-busy` as "not free now", heimforge's host inventory does not carry it, and it has not been measured on a real
  host, which comes before any host turns it on. An older Runner refuses a file that names it, so take it out before
  going back to one.
- `deploy_reserve` (`{"cf-deploy-4g": 1}`, off when empty or left out): machines kept for deploy jobs. Their memory
  and vCPUs count as taken for every other job, which waits with `kept-for-deploys` when only they are in its way; a
  size they always keep out is not offered at all. A running deploy books a kept machine first. A `cf-deploy` may use a
  kept `cf-deploy-4g` machine, and the rest of it stays kept; a `cf-deploy-4g` never counts on a kept `cf-deploy`. Kept
  vCPUs count as machines about to start on a host that overcommits its CPUs, and kept machines count against
  `max_machines`. Counts go from 0 to 8. A reserve the host could never hold at once is refused at start with the
  numbers, and so is one beside which a size the host runs would never fit, or that leaves no machine for other jobs.
  A container host or a trusted host refuses it. The console's sizes and `status` name the kept machines and how many
  are free. A full host whose only room is a kept machine reads GitHub's queue every 10 minutes, not every minute: a
  deploy goes to its set's polls without a read, but one of labels no workflow on main names, or one GitHub holds
  back, needs one. Still missing: the console's `settings` command does not set it.

  The way back: an older Runner refuses a file that names `deploy_reserve`, and it cannot read a deploy machine's
  record, so it would kill a deploy that runs. The console's `update-to` never installs a commit older than the running
  one, and every update waits for all machines to end first, deploys too. To go back by hand: take `deploy_reserve`
  out of the host file, pause the host and let its deploy jobs end, then install the older build.
- `overcommit_wait_percent` (10 to 100, 40 unless set): with `cpu_overcommit_percent` above 100, a machine that takes
  the vCPUs past the CPUs also waits while the running machines' vCPUs waited for the host's CPUs more than this share
  of the time. Each vm-host reads its machine's wait from the kernel (`cpu.pressure` of its cgroup, the share of the
  last 10 seconds) about every 10 seconds; each machine counts with the mean of its readings of the last 30 seconds,
  once it has two, and the machines are weighed by their vCPUs. A machine in its first 10 seconds is left out, and so
  is what it reads in its first 20 (its boot's stall). The figure counts only while the machines that said have at
  least half the vCPUs of the others: a reading that is missing or older than 30 seconds stops nothing, and with no
  machine running nothing is stopped. Once over the limit, the host opens again only when the figure falls 5 points
  under it, so a wait that hovers at the limit does not open and close it at every look; with no figure it is open.
  A container host's machines (`"sandbox": "container"`) read no wait yet, so there it stops nothing. Both this and
  the 90% busy rule must allow a start. A job put first (`first_labels`) and a deploy (`cf-deploy`, `cf-deploy-4g`, on a kept machine or not) are held to the busy rule only; main-branch jobs wait on it like any other. A job that
  waits for it keeps its place, holds no other size back, and starts at the first look after the wait falls to the
  reopen figure, 5 points under the limit; a change of settings keeps a closed host closed unless it changes this
  limit or ends the overcommit. The console's sizes say `cpus-waiting`, and the host's report carries the figure
  (`host.cpuWait`, in hundredths of a percent, with why and where it opens again while it is over the limit) and the
  limit (`status.overcommitWaitPercent`, 100 where the host does not overcommit). 100 stops nothing. 40 is a first
  figure, to be corrected from `host.cpuWait` beside the jobs each host runs at once. Of 2,550 job records, 290 Google
  jobs have an OVH baseline; by each job's peak wait over its life, under 30% they took 1.03 times the OVH median, 30
  to 45% 1.34, 45 to 60% 1.40 with 7% not green, 60 to 75% 1.88 with 15% not green, over 75% 2.1 with two of three
  failed. The rule judges a 30-second mean across the running machines, which can never pass the highest of their
  peaks and usually runs under it, so the limit sits under the bucket where jobs slow down. Without an overcommit it
  changes nothing, so going back to 100 needs no other edit; a trusted host refuses it. An older Runner refuses a
  file that names it, so take it out before going back to one.

### Updates that keep machines running (unfinished)

Today every `update` and `update-to` waits for all machines to end, up to the rest of the longest job. A `restart`
does not: the next service adopts the machines that run. The update waits only because a vm-host of the build before
and a service of the build after (or the other way round, when a new build is taken back) must read what the other
wrote. What is in so far changes nothing a host does:

- `VMHOST_CONTRACT` (`crates/vmhost/src/contract.rs`) numbers what a service and a vm-host of another build share:
  the state file, the control socket, the job request on its standard input, the `.pid` note, the folders, the
  command lines and the programs a vm-host starts. The record's `RULES` numbers the record. A field added that the
  other side may ignore keeps a number: one that may be left out and that the type leaves out when it holds nothing
  (`skip_serializing_if`). Any other change raises it, a new field written as `null` and a default changed among
  them. A new field's absence must mean what a build without the field meant. No guard can check that; a reviewer
  must.
- `codefusion-runner version --contract` prints both numbers after the version's line. An update reads them from the
  new program and logs whether they are this build's (`shares_contract`). A program that fails that (a build from
  before answers with its usage) is asked its plain version and counts as "not the same", and so does one that says
  a line the reader does not know.
- Guards: tests write each shared shape with every field and whether it may be left out, its least sample as the
  type writes it, every value of each enum a field names, each path and command line out and compare it with
  `crates/vmhost/contract/<part>-<number>.txt` and `crates/daemon/contract/records-<rules>.txt`, whose SHA-256 the
  code keeps beside the number. A change that only adds keeps the number: every kept line is there byte for byte,
  and each new one is a field that may be left out (or below a new one that may be, or the values of an enum only new
  fields name). `CF_CONTRACT_WRITE=1` then writes the file over, and the new hash goes beside the number. Any other
  change fails until the number is raised. Never edit a kept file; one written over for a change since taken back is
  restored with `git checkout`. Raising `VMHOST_CONTRACT`, as the guard says it (`RULES` the same, with its one part):
  1. raise it to the next number in `crates/vmhost/src/contract.rs`;
  2. empty `VM_HOST_FIXTURE_SHA256` and `SANDBOX_FIXTURE_SHA256` there;
  3. delete `crates/vmhost/contract/vm-host-<old>.txt` and `sandbox-<old>.txt` in the same change (git keeps them,
     and the guard refuses a file of another number left beside the new one);
  4. run `cargo test -p cf-daemon --lib contract_guard` and `cargo test -p cf-vmm-ch --test contract` with
     `CF_CONTRACT_WRITE=1`: each writes its file under the new number and fails naming its hash;
  5. put each hash in its constant and run both again without `CF_CONTRACT_WRITE`.

Still missing before an update may restart at once: the switch itself (an argument of `update-to` the console sends
per machine, and the command's name in what the Runner says it takes); the short wait for promised jobs and booting
machines only; an install over running machines; telling an old vm-host after its program was renamed over (on Linux
`/proc/<pid>/exe` then ends in "(deleted)", so a silent one would be taken for gone and never killed); and programs
kept per build, so that a machine booting a second time in an old vm-host does not start the new build's sandbox and
cloud-hypervisor. This list goes when the feature is done.

## Build and try it

You need an Apple silicon Mac and Rust (`rustup`).

```sh
cargo xtask build     # guest image, release binary, signed with the virtualization entitlement
target/release/codefusion-runner boot-proof
```

The embedded kernel and initramfs are signed with a key made for that build, which only shows that the binary is
whole. Images a machine downloads are signed with the project's key, whose public half is
`crates/image/trusted-key.txt`.

Checks, as CI runs them:

```sh
cargo fmt --all --check
cargo xtask guest
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p cf-supervisor --target aarch64-unknown-linux-musl --bins -- -D warnings
cargo clippy -p cf-supervisor --target x86_64-unknown-linux-musl --bins -- -D warnings
CF_REQUIRE_EMBEDDED=1 cargo test --workspace
cargo deny check
```

and on a Linux host (arm64 or x86_64, as CI runs both) with pasta (`apt install passt`), OpenSSL's headers (`apt install pkg-config libssl-dev`)
and user namespaces (on Ubuntu 24.04, `sysctl kernel.apparmor_restrict_unprivileged_userns=0`), for the crates CI
lists in `LINUX_CRATES`, the service's among them:

```sh
cargo clippy -p cf-host-linux -p cf-vmm-ch -p cf-vmhost -p cf-daemon -p codefusion-runner --all-targets -- -D warnings
cargo test -p cf-host-linux -p cf-vmm-ch -p cf-vmhost -p cf-daemon -p codefusion-runner
cargo run -p cf-host-linux --example linux-probe
```

`cargo test -p cf-daemon --test scopes` starts a stand-in vm-host the way the service does, in a scope of the user's
systemd, and checks that it claims the scope's cgroup; without a systemd of the user's it says so and passes, unless
`CF_REQUIRE_USER_MANAGER` is set.

CI cannot boot a machine, so the jobs in real machines run on a Mac of your own, or on a Linux host with
KVM, in a cgroup delegated to you (`systemd-run --user --scope -p Delegate=yes cargo xtask it`):

```sh
gh release download <image tag> -R codefusion-cc/runner -D target/it/release
cargo xtask build && cargo xtask it
```

On Linux, `systemd-run --user --scope -p Delegate=yes cargo test -p cf-vmm-ch --test kvm` checks how a real
machine ends (a panic, a stop, a kill, an out-of-memory in its cgroup, a monitor that dies).

`it` installs nothing and calls neither GitHub nor a console: its `service` and `commands` scenarios run against
fakes of both on the Mac itself.
