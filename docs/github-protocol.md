# What GitHub's scale set service does, as seen

The Runner's tests run against `cf-fake-github`, and a fake that is kinder than GitHub hides bugs. This page holds
what was seen at GitHub, so each rule of the fake (`Options::auto_assign` in `crates/fake-github/src/github.rs`) can
be checked against it. `crates/scaleset/tests/github_rules.rs` checks the fake against each rule through the real
client.

## The probes

Probes run against `codefusion-cc/runner-probe`, a private repository kept for them: reuse it, with a scale set made
for the probe and removed at the end, instead of making a new repository.

Run 2026-10-12 against a throwaway repository with one `workflow_dispatch` workflow and one scale set made for the
probe, deleted at the end. A Python script spoke the protocol by hand: a session, long polls with a chosen
`X-ScaleSetMaxCapacity`, and no Actions runner ever ran a job. Every job was cancelled at the end. `cap` below is
the capacity the poll offered; it counts the jobs already assigned, as the Runner's does.

| Probe | What was done | What GitHub did |
|---|---|---|
| A | A job queued while the polls offered 0; then polls with room, same session | Assigned 144 s after it was queued, 82 s after room appeared, with no event in between |
| C | Session refreshed (`PATCH`) | Answered with `"statistics": null` |
| D | A job cancelled while no poll waited; session deleted and opened again | The `JobCompleted` (`canceled`) came on the new session's first poll; message ids went on across sessions |
| E | A job queued while the polls offered 0; session opened again 20 s later; the new session polled with room | Not assigned in 60 s. The job queued next (F) was assigned to a poll that offered 0, against the room of the poll before it |
| F | Session opened again after polls with room; the new session polled with no room beyond its assigned job | Not assigned |
| G | Polls with room, nothing else | Assigned 148 s after it was queued, 65 s after room appeared |
| H | REST `GET /repos/{owner}/{repo}/actions/runners/{id}` of a JIT registration | `{"busy": false, "status": "offline", ...}`; 404 once removed. The agents API showed no assigned request |
| I1 | Scale set updated unchanged after polls with room | Not assigned in 45 s |
| I2 | The same, a second job | Assigned 18 s after the update, 40 s after it was queued: an update, or GitHub's own look |
| J1 | An Actions runner registered and removed after polls with room | Assigned before the registration, 27 s after it was queued, against room only the newest poll offered |
| J2 | The same, a second job | Nothing for 105 s; then the job assigned in J1 and never acquired came back as `JobCompleted` `canceled` (taken back after 5 minutes), and both waiting jobs were assigned at once |
| J3 | The same, a third job | Not assigned in 3 minutes |
| K | A job queued 457 s while the polls offered 0, then room | Assigned 222 s after room came |

Run 2026-10-17 the same way, by a Rust program, against `runner-probe` (then `runner-probe-held`) and a scale set made for the probe;
from K2 on, two more scale sets of the same labels polled with 0 beside it, as on a host that serves several. Each
call came 20 to 150 s after room appeared. A try counts only when the job was still held at the call: in about half
of them GitHub assigned it by itself first, 4 to 102 s after room appeared.

| Probe | What was done | What GitHub did |
|---|---|---|
| K2 | A job queued while the polls offered 0, then room, nothing else | Not assigned 706 s after room came |
| L1 | Scale set updated unchanged (`PATCH`) | Assigned 23 s and 29 s after the call; not in 120 s at the third try |
| L2 | Session refreshed (`PATCH`) | Assigned 14 s after the call, then 45 s after |
| L3 | Session deleted and opened again | Assigned 13 s after the call, then not in 120 s |
| L4 | An Actions runner of the scale set registered (`generatejitconfig`), never started | Not assigned in 120 s |
| M | REST `POST /repos/{owner}/{repo}/actions/runners/generate-jitconfig` with a name, `runner_group_id: 1` and labels | 201. The Actions runner carries exactly the labels given, no default ones, is online within seconds of starting (`ghcr.io/actions/actions-runner`), and its removal by the agents API (`DELETE .../pools/0/agents/{id}`) answers 204 while it is idle; the REST view says 404 after. Its process does not end by itself after the removal |
| N | Such an Actions runner started while the job was held, five tries | Each time GitHub looked 4 to 5 s after it came online and handed the job to the scale set, not to it; it was then removed with 204 |

Every count in every probe said `totalAvailableJobs: 0` while a job waited unassigned.

A Mac host's log of the same day agrees: at 18:39 a slot freed while the other scale sets' newest polls offered 0,
and nothing was assigned until a job was queued elsewhere at 18:52:50, two seconds before a burst of assignments.

## The rules the fake keeps

| Rule | Evidence | Seen or inferred |
|---|---|---|
| GitHub looks at its queue when a job is queued, ends, is cancelled or taken back | E/F, I2, J2, a Mac host at 18:52:50 | Seen for a queued job and a take-back; inferred for an end and a cancel |
| It also looks by itself, at moments nobody can predict: within 30 s of room, or not in 3 minutes, or 13 minutes on a Mac host. The fake looks only when a test says so (`github_looks`) | A, G, I2, J1, J3, K, the Mac host 18:39 to 18:52 | Seen; the pattern behind the moments is unknown |
| No call to the scale set service makes it look every time: not a session opened, refreshed or opened again, not a scale set updated, not an Actions runner of a scale set registered | E, F, I1, J1 to J3, L1 to L4 | Seen; the assignments that followed a call came 13 to 45 s later, as GitHub's own looks do, and each call also failed once |
| An Actions runner registered outside any scale set makes it look as it comes online, and the job may go to a scale set rather than to it. The fake looks when a test says it came online (`runner_online`) | N | Seen five times of five |
| Such an Actions runner carries exactly the labels it was registered with, and takes a queued job of its repository whose labels it has | M | Seen for the labels; that it takes such a job is GitHub's documented meaning, and in N the scale set got the job first |
| A look gives each scale set with a session as many jobs as the smaller room of its last two polls leaves | E (the poll before the newest), J1 (the newest alone) | Which poll GitHub reads is inferred; the smaller of the two is no kinder than either reading |
| A session's opening hands out nothing | E, F | Seen |
| The counts never name a job GitHub holds | every probe | Seen |
| A session that ends or is forgotten takes its pending messages with it, and messages queued while there is none are lost | D kept one across a delete | GitHub was kinder in D; one sample is no promise, so the fake drops them |
| A refresh (`PATCH`) brings no counts | C | Seen |
| An assignment never acquired is taken back after 5 minutes as `JobCompleted` `canceled`, and queued again | J2, a Mac host at 18:57:52 | Seen; that it is queued again is inferred from J2, where it was handed out again at once |
| The REST view of an Actions runner says whether it is busy, and 404 once it is gone | H | Seen for an idle one; `busy: true` for a running job is GitHub's documented meaning, not probed. How fresh it is was not probed: the fake can answer one read behind (`set_rest_stale`), never from before the registration's own answer |

## What follows for the Runner

- A scale set has one message session at a time, and GitHub refuses another (409, `RunnerScaleSetSessionExistsException`,
  the console's `session_exists`) until the open one is deleted or dropped, which GitHub does some 25 minutes after its
  last poll (seen 2026-12-05 on a remade VM). The service names a session only by its id: there is no call that lists a
  scale set's sessions or replaces one, and the `ownerName` an opening sends lets no owner take its own over (GitHub's
  client, actions/scaleset `session_client.go`, has only `POST /sessions`, `PATCH` and `DELETE /sessions/{id}`). So the
  Runner ends its sessions when it stops, all at once and within `SESSIONS_END_WITHIN`, records each open one in the
  state folder (`crates/daemon/src/sessions.rs`), and at its start ends one a Runner before left recorded before it
  opens its own. A machine whose state folder is new (a VM remade on a fresh disk) holds no record and waits as
  before. Deleting the scale set would end its session too, but what that does to jobs GitHub assigned to it was never
  probed, so the Runner does not.
- No call to the scale set service makes GitHub hand over a job it holds. A Mac whose room comes back gets the job
  at GitHub's next look: the next job queued or ended in the repository, or GitHub's own, which can take many
  minutes (K2). So a job that waited two minutes while its scale set's polls showed room for as long, or found it offered by
  another scale set's poll while the offer went round those with jobs queued, gets an Actions
  runner of its own (`held.rs`): registered for its repository outside the scale set, with exactly the scale set's
  labels (M), in a slot the budget gives as to any job. Its arrival makes GitHub look (N); the job goes to the scale
  set or to it. Whichever gets it runs it. The other waits for nothing, so at the next look at the queue that finds
  no job it could take, or after five minutes, its registration's removal is asked for; GitHub answers 204 only for
  one that ran no job, and 422 for one that took it (`docs/job-state.md`). A scale set gets one at a time and one in
  five minutes at most, and a paused or full host none. It carries all the set's labels, so GitHub could give it a
  queued job of the repository that asks for only some of them and wants another size: while one waits, it gets
  none, and the log says why. The console's report names the held jobs per repository and
  label set (`heldJobs`, with the oldest one's REST job ID), and how each Actions runner of its own ended
  (`ownRunnerEnds`: it took a job, waited out its five minutes, or its set's queue held none it could take).
- What a host can say of a job, for the console to follow it across hosts (`JobRef`): the scale set messages name
  a job by its repository, run (`workflowRunId`, REST `run_id`), name (`jobDisplayName`, REST `name`) and request
  (`runnerRequestId`, which no REST field or webhook carries; an assignment leaves it 0), never by its REST job ID;
  the REST read of the queue names the job ID and not its request. So a waiting job carries its run and name, and a
  held one its job ID, and the two are not tied together here. A take-back and a cancel come as the same
  `JobCompleted` `canceled` with no Actions runner (J2): the report's `leftJobs` reads one four minutes or more after
  the assignment as a take-back, and the job's later webhooks tell them apart for certain.
- GitHub hands a job only to a scale set whose polls show room, and takes back one that waits in line unacquired after
  five minutes. A larger size on a Mac that keeps running smaller jobs would never show room, and its job never come.
  So the Runner makes room for it (`making.rs`): smaller sizes are held back while it waits, for `hold_seconds` at most
  (2 minutes unless set), and again once the size has been passed for ten minutes, until one starts, and its scale
  set offers a place in line while GitHub has the job back, or after its polls found no room for ten minutes. That
  place is a Mac's own call only for a scale set no other kind of host serves (a host label such as `cf-macos`): a
  place for a job a Linux host of the pool could run now would win it from that host, so such a set gets one only for
  the size the console names, as on a headless host, and room made for its job ends once GitHub takes the job back.
- A deploy on a host the queue keeps full needs a place, not room. As a machine's job ends, GitHub looks at its queue
  and hands that machine's own scale set its next job against the polls that still counted the ended one (inferred:
  the end is among the looks above, and the smaller room of the last two polls is read). The deploy set's poll can show
  the room only after that, so with jobs of the same set queued a deploy waiting at GitHub never gets in, however long
  (previews waited 8 to 15 minutes on 2026-12-05, a set with 20 jobs and more queued). So the console names a deploy
  size (`makeRoomFor`: `cf-deploy` or `cf-deploy-4g`) to one host, and that host's deploy set offers a place in line
  whatever sizes the host runs, also when the host overcommits its CPUs and only the vCPUs our machines book keep the
  deploy out (not cores busy with other work or machines waiting for them). GitHub hands
  the deploy there at its next look; it goes first in line (`Budget::line`), and the room the next machine
  leaves is its own while the job GitHub hands that machine's set waits behind it. One place at a time: none while a
  deploy of the size waits there. No room is made for a deploy, so a place no job comes to, a name taken back and a
  take-back hold nothing back; a deploy already in line stays first when the name goes, and one GitHub takes back after
  five minutes is handed to the same place at once if its set still offers it (J2).
- A message lost with a session cannot be asked for again. The Runner asks the REST view of each Actions runner it
  believes awaits a job before a session opens (`reconcile`), and before it removes the registration of a machine
  that ended unheard (`Service::sweep`). A removal's own answer is evidence too: 204 only for a registration that held
  no job, 422 under a job, 404 once a one-job Actions runner removed its own. What each answer proves, and what is
  written before what is done, is `docs/job-state.md`. The App has `actions: read`, so the result of a job whose
  `JobCompleted` was lost could be read from the job's REST view; the Runner does not read it yet.
- A scale set is made for each label set the workflows on a repository's default branch ask for, and for each one the
  jobs GitHub has queued or runs ask for that those workflows do not name: a pull request's new workflow or labels
  would otherwise wait for ever. The Runner reads them with `actions: read`, about once a minute while it could act on
  what it finds: it takes jobs (no pause, no hold closes it) and one more machine of some size fits, or a scale set's
  polls offer room, or an Actions runner of its own waits for a job (a read that finds nothing it could take retires
  it). A host that is paused, closed or full reads no queue and names no held job, and its next read comes as soon as
  it has room, but never less than a minute after the one before (`held::QueueLooks`); the sets of queued jobs it
  serves stay as they are meanwhile
  (`GET /repos/{repo}/actions/runs?status=queued`, the same with `in_progress`, then `/actions/runs/{id}/jobs`): the
  10 of the newest 100 runs, queued ones before those under way and each the oldest first, and one page of each run's jobs. A listing names the ETag of its last answer, so a queue that did
  not change costs 304s, which GitHub does not count against the rate limit; the jobs of a run under way whose
  `updated_at` did not change and that had none queued are not asked for again, and all others are asked for with
  their ETag. A run's `updated_at` stays put while its jobs start and end, and a run reads as queued again once those
  that ran ended and others wait: run 44852909274 kept 01:55:00 and read queued while its jobs ran until 03:56. A job's labels
  pass the same rules as a workflow's (`LabelSet::served`), and such a set is served for 30 minutes after a job of
  it was last seen queued or running, 8 of a repository and 32 of a host at most, the newest first. On a public
  repository, a pull request's from a fork (its run's `head_repository` is another, or none) makes no set: it is a
  stranger's code, and runs only on the default branch's sets. Without the permission, or when GitHub does not
  answer, only the default branch's sets are served, the console hears why, and no set a queued job had is closed
  for it for up to 24 hours, the longest GitHub lets a job wait.
- The workflows' listing and both listings of variables are asked for with their ETag too. GitHub's rate limit (a 403
  with `x-ratelimit-remaining: 0`, a 403 with `Retry-After` for a secondary limit, or a 429) holds back every other
  call of that installation until the reset it names, at least 10 seconds and at most an hour away, plus up to 30
  seconds at random, so hosts that share an installation do not ask again in one second; the next look comes then,
  not at the next discovery. What was read before the limit is served at once, and the console hears which
  repositories were not read and when they will be. A rate-limited 403 is never read as a missing permission:
  variables refused so keep the sets they made, and a repository is never served with empty ones. A Runner started
  again while the limit holds serves the scale sets GitHub still has under its name for the repositories it could
  not read, until a look reads them. When the first call, the installation's list of repositories, is the one refused
  for the rate limit, with GitHub's signature (403 or 429, a message naming a rate limit, `x-ratelimit-remaining: 0`
  or `Retry-After`, and no word of a refused access; a 401, a 403 that refuses access even on the last unit, a 404, a
  5xx or no answer stay as they were), the Runner takes the list it kept in `<state>/github-cache.json` from its last
  read, if that was at most 90 minutes ago by GitHub's clock (the `Date` of the list's answer and of the
  refusal): the limit resets hourly, and 90 minutes covers one reset missed. The list goes through the host's rules
  as a list read from GitHub does, and only the scale sets GitHub still has under the host's name are served. Every
  repository the list says is private and the host serves is asked again with no token (`GET /repos/{repo}`, on the
  address's own limit for strangers), ten a look at most, the oldest answer first, each answer standing 30 minutes
  and a failed question held for the wait GitHub named, else 5 minutes: one GitHub shows to anyone is not served and
  the sets it has close at once; one GitHub does not answer about starts nothing, and a set it already has runs on
  while the list is at most 90 minutes old. Once a look served an installation from the kept list, any later refusal
  of its list (a fault, no answer, a refused token or access) or of the App's installations keeps that list in force
  for the sets it serves, and starts nothing. Past 90 minutes the list starts nothing, and a set it keeps closes
  unless GitHub said within 30 minutes that its repository is as the list says; one the ten-a-look bound kept from
  being asked closes once GitHub's last answer about it is 35 minutes old (30, and one look). A job already running
  ends as usual. Ages are on GitHub's clock: a refusal with no `Date` (a dropped connection, the console out of
  reach) moves this host's clock by the offset of the last answer that had one, and a list dated after GitHub's now
  once sets were served from it counts as past its age. So a set served from the kept list closes at most 130
  minutes after the list was read by GitHub's clock, plus the length of the look that closes it, whatever GitHub
  answers, unless GitHub keeps saying its repository is private: confirmed at 89, the answer stands to 119, the set
  stays unasked to 124, and the next look comes within 5. A set
  served from a list read in this run of the host keeps the rule before kept lists and runs on until a list is read. The console's `discoveryError` and
  `codefusion-runner status` say `serving from a list read at 17:02Z; GitHub's limit resets at 17:25Z`.
- Every REST answer names the installation's rate limit (`x-ratelimit-remaining`, `-limit`, `-reset`); the Runner
  keeps what the answer to the latest call of each installation said (`GitHubApp::rate_budgets`, a refusal for the
  limit as none left until its wait is over, never undone by an answer to a call sent before it) and reports it as
  `githubRateLimits` until its reset passes.
- Every try of a REST call is counted where `Http` answers it (`cf_ghapp::GithubCalls`, one per process, from the
  Runner's start), per credential (an installation's token, the App's own JWT, no token) and group of endpoints named
  by the call site (`repositories`, `workflows`, `variables`, `queue`, `runners`, `tokens`, `releases`, `visibility`,
  `other`): `counted` (any answer but a 304 and a refusal for the limit), `notModified` (304) and `refused` (the
  limit's 403 or 429). A try with no answer counts in none. The report carries the totals as `githubCalls`, so the
  console sees which host spends an installation's limit on what. The Actions service's calls (sessions, messages,
  `runner-registration`) and a release file's download are not REST calls and are not counted.
- Which job goes first is the Runner's to choose only among the jobs it holds: those that wait for room on the Mac,
  across its scale sets, and the offers of one message. Within one scale set, GitHub chooses which assigned job each
  Actions runner gets. A job message names its repository, its name, its run, the run's event and its workflow file at
  a ref (`jobWorkflowRef`, `owner/repo/.github/workflows/ci.yml@refs/heads/main`); it names no head branch and no run
  attempt. The one `JobAssigned` kept from the probes (`cf-scaleset`'s `types.rs`) shows none of them, perhaps only
  because it was cut short; a job whose message names none of them waits as a pull request's would (`turns.rs`). A job that should never wait behind pull requests runs on labels of its own. A deploy asks for `cf-deploy` or `cf-deploy-4g`: it waits only behind jobs put first, and its scale set offers
  room before the others' once the queue read shows a deploy queued, since that read, not the job message, is what
  the Runner knows before GitHub hands a job over.
