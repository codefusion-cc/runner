//! A fake CodeFusion Console at the HTTP edge, for tests: the runner protocol's `enroll`, `report` and `leave`, and
//! GitHub through the console (`github/read`, `github/registration`, `github/jit`, made by an attached
//! [`cf_fake_github::FakeGithub`]: [`FakeConsole::serve_github`], [`FakeConsole::set_broker`]), over real sockets, with the checks of the console's own code (`worker/runners/agent.ts` and `protocol.ts`) in the same
//! order, with the same statuses and bounds.
//!
//! Tests drive it ([`FakeConsole::add_code`], [`FakeConsole::pause`], [`FakeConsole::queue_command`]), make it
//! misbehave ([`FakeConsole::down`], [`FakeConsole::slow_next`], [`FakeConsole::fail_next`], [`FakeConsole::accept_then_drop_next`],
//! [`FakeConsole::answer_next`]) and read what it saw ([`FakeConsole::reports`], [`FakeConsole::job_events`],
//! [`FakeConsole::github_calls`]). It is written from the console's code and not
//! from the client's types, so the client's wire format is checked against the contract and not against itself.
//!
//! What it leaves out: Cloudflare Access in front of the path, the delivery windows of commands (a command comes
//! with every answer until a result names it), and the console's history, samples and audit log.

mod github;
mod scaleset;
mod schema;

pub use github::{GithubCall, JIT_PER_MACHINE, JIT_PER_REPO, JIT_WINDOW_S, REUSE_MIN_S};
pub use scaleset::{
    ADMIN_REUSE_S, AuditRow, GITHUB_DEADLINE, JIT_RUNNERS_PER_WINDOW, RATE_WINDOW_S, REMOVALS_PER_WINDOW,
    SESSIONS_PER_WINDOW, SETS_PER_WINDOW,
};

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use cf_fake_github::FakeGithub;
use cf_fake_github::httpd::{Handler, Reply, Request, Server};
use rand::Rng as _;
use serde_json::{Value, json};

/// The largest request body the console reads: 512 KiB.
pub const MAX_BODY: usize = 512 * 1024;

const PREFIX: &str = "/agent/runners/";
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";

struct Code {
    /// The Mac it was made for. The console binds every code to a name; a code made with [`FakeConsole::add_code`]
    /// has none and takes any.
    machine: Option<String>,
    used: bool,
}

struct Machine {
    id: u64,
    name: String,
    token: String,
    /// The system as the console keeps it: what the last connect request said, then what the last report that named
    /// one said ([`schema::os`]).
    os: Option<&'static str>,
    /// `runner_machines.broker`: whether the owner turned GitHub through the console on for it. Off at first.
    broker: bool,
}

struct Pending {
    id: String,
    kind: String,
    args: Option<Value>,
    machine: Option<String>,
    done_by: HashSet<u64>,
}

#[derive(Default)]
struct Faults {
    down: bool,
    /// Down for everything but the `github/…` routes.
    reports_down: bool,
    /// Calls left, the status, and the `Retry-After` it says.
    fail: Option<(u32, u16, Option<u32>)>,
    drop_before: u32,
    drop_after: u32,
    /// As `drop_after`, for calls other than the `github/…` ones.
    drop_after_reports: u32,
    /// What every scale set call is answered instead, while set.
    scaleset: Option<Reply>,
    /// The next scale set call to this route, and how long the console takes before it asks GitHub.
    slow: Option<(String, Duration)>,
}

#[derive(Default)]
struct State {
    codes: Vec<(String, Code)>,
    machines: Vec<Machine>,
    next_machine: u64,
    tokens: Vec<String>,
    enrollments: Vec<Value>,
    reports: Vec<Value>,
    events: Vec<Value>,
    left: Vec<String>,
    commands: Vec<Pending>,
    /// Commands the console stopped sending (a test run that ended or was cancelled), by id.
    withdrawn: HashSet<String>,
    calls: usize,
    /// Calls taken and not yet answered.
    in_flight: usize,
    /// Scale set calls [`Faults::slow`] held.
    slowed: usize,
    paused: bool,
    /// The size the answers name the Mac to make room for.
    make_room_for: Option<String>,
    /// The answers' `probes` and `probeEverySeconds`, as the console sends them to a probing host; none when unset.
    probes: Option<(Value, u64)>,
    /// What the answers to a Mac say in `chase`, by the Mac's name: a Mac not named gets no `chase` key.
    chase: HashMap<String, Value>,
    central: HashSet<String>,
    polls: Vec<Value>,
    offers: std::collections::VecDeque<Reply>,
    watched: bool,
    faults: Faults,
    /// The Runners App's installations, as the console reaches them with its key; none until a test attaches one.
    github: Option<FakeGithub>,
    /// The Runners App's installations, when a test set them: by default the fake GitHub's.
    installations: Option<Vec<(i64, String)>>,
    kept: Vec<github::Kept>,
    attempts: Vec<github::Attempt>,
    github_calls: Vec<GithubCall>,
    /// What the next `github/…` call that passes the token and body checks is answered instead.
    override_next: Option<Reply>,
    /// A console before `refused` was read: kept read tokens are handed out again whatever a read names.
    ignore_refused: bool,
    /// What the scale set routes keep: ownership rows, admin tokens, rate counters, the audit.
    scalesets: scaleset::Scalesets,
}

/// A running fake console. It stops when dropped.
pub struct FakeConsole {
    state: Arc<Mutex<State>>,
    server: Server,
}

fn error(status: u16, message: &str) -> Reply {
    Reply::status_json(status, &json!({ "error": message }))
}

/// A refusal with the code a Runner tells it apart by (agent.ts `refusal`), such as `broker_off`.
fn coded(status: u16, message: &str, code: &str) -> Reply {
    Reply::status_json(status, &json!({ "error": message, "code": code }))
}

/// A call the console took, counted until it is answered or its caller went away.
struct InFlight(Arc<Mutex<State>>);

impl InFlight {
    fn new(state: &Arc<Mutex<State>>) -> InFlight {
        state.lock().unwrap_or_else(|e| e.into_inner()).in_flight += 1;
        InFlight(state.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).in_flight -= 1;
    }
}

fn take(counter: &mut u32) -> bool {
    if *counter == 0 {
        return false;
    }
    *counter -= 1;
    true
}

/// A request's body as the console reads it: the content type, the size, then JSON (`agent.ts` `body` and
/// `http.ts` `readBody`).
fn json_body(request: &Request) -> Result<Value, Reply> {
    // agent.ts: `startsWith('application/json')`, case-sensitive.
    if !request
        .header("content-type")
        .is_some_and(|t| t.starts_with("application/json"))
    {
        return Err(error(415, "Expected JSON"));
    }
    // http.ts readBytes: a Content-Length over the limit, or a body that reads over it, is a 413.
    let declared = request
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if declared > MAX_BODY || request.body.len() > MAX_BODY {
        return Err(error(413, "Request too large"));
    }
    // http.ts readBody: TextDecoder drops a byte order mark and replaces bad UTF-8; JSON.parse failing is a 400.
    let text = String::from_utf8_lossy(&request.body);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).map_err(|_| error(400, "Expected a JSON object"))
}

fn token_shaped(token: &str) -> bool {
    token.strip_prefix("cfr_").is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn new_token() -> String {
    let mut rng = rand::rng();
    let tail: String = (0..43)
        .map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]))
        .collect();
    format!("cfr_{tail}")
}

impl State {
    /// agent.ts `machineOf`: the Mac a bearer token belongs to, or a 401.
    fn machine_of(&self, request: &Request) -> Result<u64, Reply> {
        let token = request
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|t| token_shaped(t));
        token
            .and_then(|t| self.machines.iter().find(|m| m.token == t))
            .map(|m| m.id)
            .ok_or_else(|| error(401, "Unknown token"))
    }

    fn route(&mut self, request: &Request) -> Reply {
        // agent.ts handleAgent: the method first, then the path.
        if request.method != "POST" {
            return error(405, "Use POST");
        }
        match request.path.strip_prefix(PREFIX) {
            Some("enroll") => self.enroll(request),
            Some("report") => self.report(request),
            Some("leave") => self.leave(request),
            Some("queue/next") => {
                let id = match self.machine_of(request) {
                    Ok(id) => id,
                    Err(reply) => return reply,
                };
                if !self
                    .machines
                    .iter()
                    .any(|m| m.id == id && self.central.contains(&m.name))
                {
                    return error(403, "queue off");
                }
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(reply) => return reply,
                };
                self.polls.push(body);
                self.offers
                    .pop_front()
                    .unwrap_or_else(|| Reply::json(&json!({"offers": [], "revoke": [], "pollAfterS": 0})))
            }
            Some(route @ ("github/read" | "github/registration" | "github/jit")) => {
                self.github(&route["github/".len()..], request)
            }
            _ => error(404, "Not found"),
        }
    }

    /// agent.ts `enroll`.
    fn enroll(&mut self, request: &Request) -> Reply {
        let body = match json_body(request) {
            Ok(body) => body,
            Err(reply) => return reply,
        };
        if let Err(problem) = schema::hello(&body) {
            return error(
                400,
                &format!("Not a connect request this console reads: {problem}"),
            );
        }
        self.enrollments.push(body.clone());
        let code = body["code"].as_str().unwrap_or("").trim().to_string();
        let machine = body["machine"].as_str().unwrap_or("").to_string();
        let refused = "This code isn't valid: it was used, it expired, or it was cancelled. Make a new one on the console's Runners page.";
        let Some((_, entry)) = self.codes.iter_mut().find(|(c, e)| *c == code && !e.used) else {
            return error(401, refused);
        };
        // A code connects the Mac it was made for, and no other.
        if let Some(name) = entry.machine.as_ref().filter(|name| **name != machine) {
            return error(
                403,
                &format!(
                    "This code is for {name}, and this Mac is {machine}. Make a code for {machine}; this one still works for {name}."
                ),
            );
        }
        entry.used = true;
        let token = new_token();
        self.tokens.push(token.clone());
        match self.machines.iter_mut().find(|m| m.name == machine) {
            // A Mac connecting again under its name keeps its row; the old token stops working.
            Some(existing) => {
                existing.token = token.clone();
                existing.os = schema::os(&body);
            }
            None => {
                self.next_machine += 1;
                self.machines.push(Machine {
                    id: self.next_machine,
                    name: machine.clone(),
                    token: token.clone(),
                    os: schema::os(&body),
                    broker: false,
                });
            }
        }
        Reply::json(&json!({ "token": token, "name": machine }))
    }

    /// agent.ts `ingestReport`.
    fn report(&mut self, request: &Request) -> Reply {
        // `ingestReport(env, await machineOf(...), await body(...))`: the token is checked before the body.
        let machine = match self.machine_of(request) {
            Ok(machine) => machine,
            Err(reply) => return reply,
        };
        let body = match json_body(request) {
            Ok(body) => body,
            Err(reply) => return reply,
        };
        if let Err(problem) = schema::report(&body) {
            return error(400, &format!("Not a report this console reads: {problem}"));
        }
        self.reports.push(body.clone());
        if let Some(jobs) = body["jobs"].as_array() {
            self.events.extend(jobs.iter().cloned());
        }
        for result in body["results"].as_array().into_iter().flatten() {
            let id = result["id"].as_str().unwrap_or("");
            for command in self.commands.iter_mut().filter(|c| c.id == id) {
                if command
                    .machine
                    .as_deref()
                    .is_none_or(|name| self.machines.iter().any(|m| m.id == machine && m.name == name))
                {
                    command.done_by.insert(machine);
                }
            }
        }
        // A report that names no system the console knows keeps the one it has (`os = COALESCE(?, os)`).
        if let Some(os) = schema::os(&body)
            && let Some(row) = self.machines.iter_mut().find(|m| m.id == machine)
        {
            row.os = Some(os);
        }
        // A Mac renamed on the Mac is renamed here too, unless another Mac has the name.
        let wanted = body["status"]["machine"].as_str().unwrap_or("").to_string();
        if !self.machines.iter().any(|m| m.name == wanted)
            && let Some(row) = self.machines.iter_mut().find(|m| m.id == machine)
        {
            row.name = wanted;
        }
        let name = self
            .machines
            .iter()
            .find(|m| m.id == machine)
            .map(|m| m.name.clone())
            .unwrap_or_default();
        let commands: Vec<Value> = self
            .commands
            .iter()
            .filter(|c| {
                c.machine.as_deref().is_none_or(|m| m == name)
                    && !c.done_by.contains(&machine)
                    && !self.withdrawn.contains(&c.id)
            })
            .map(|c| match &c.args {
                Some(args) => json!({ "id": c.id, "kind": c.kind, "args": args }),
                None => json!({ "id": c.id, "kind": c.kind }),
            })
            .collect();
        // REPORT_WATCHED_S while a command waits or the page is watched, REPORT_IDLE_S otherwise.
        let quick = !commands.is_empty() || self.watched;
        let mut answer =
            json!({ "paused": self.paused, "reportEvery": if quick { 5 } else { 60 }, "commands": commands });
        if let Some(size) = &self.make_room_for {
            answer["makeRoomFor"] = json!(size);
        }
        // runners/agent.ts: only while a world's a2sProbe is on, and only to a host that probes.
        if let Some((targets, every)) = &self.probes {
            answer["probes"] = targets.clone();
            answer["probeEverySeconds"] = json!(every);
        }
        if self.central.contains(&name) {
            answer["queue"] = json!(true);
        }
        if let Some(chase) = self.chase.get(&name) {
            answer["chase"] = chase.clone();
        }
        Reply::json(&answer)
    }

    /// agent.ts `leave`: the Mac goes from the console; its token stops working with its row.
    fn leave(&mut self, request: &Request) -> Reply {
        let machine = match self.machine_of(request) {
            Ok(machine) => machine,
            Err(reply) => return reply,
        };
        if let Some(at) = self.machines.iter().position(|m| m.id == machine) {
            let gone = self.machines.remove(at);
            self.left.push(gone.name);
            self.scalesets.forget(machine);
        }
        Reply::json(&json!({ "ok": true }))
    }
}

impl FakeConsole {
    /// Starts a console on a free port of the loopback interface, with no codes and no Macs.
    pub async fn start() -> FakeConsole {
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let handler: Handler = Arc::new(move |request| {
            let state = shared.clone();
            Box::pin(async move { FakeConsole::handle(&state, request).await })
        });
        FakeConsole {
            state,
            server: Server::start(handler).await,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn handle(state: &Arc<Mutex<State>>, request: Request) -> Reply {
        let _flying = InFlight::new(state);
        let github_route = request.path.starts_with(&format!("{PREFIX}github/"));
        let mut slow = None;
        let step = {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            state.calls += 1;
            if state.faults.down || (state.faults.reports_down && !github_route) {
                return error(503, "The console is down");
            }
            if take(&mut state.faults.drop_before) {
                return Reply::Drop;
            }
            if let Some((left, status, wait)) = state.faults.fail {
                state.faults.fail = (left > 1).then_some((left - 1, status, wait));
                let reply = error(status, "The console fails on purpose");
                return match wait {
                    Some(s) => reply.with_header("retry-after", &s.to_string()),
                    None => reply,
                };
            }
            if let Some(reply) = &state.faults.scaleset
                && request.path.starts_with(scaleset::PREFIX)
            {
                return reply.clone();
            }
            match request.path.strip_prefix(scaleset::PREFIX) {
                Some(route) if request.method == "POST" => {
                    if state
                        .faults
                        .slow
                        .as_ref()
                        .is_some_and(|(slowed, _)| slowed == route)
                    {
                        slow = state.faults.slow.take().map(|(_, wait)| wait);
                        state.slowed += 1;
                    }
                    state.scaleset_begin(route, &request)
                }
                _ => scaleset::Step::Done(state.route(&request)),
            }
        };
        // GitHub is asked with no lock held.
        let reply = match step {
            scaleset::Step::Done(reply) => reply,
            scaleset::Step::Call(call) => {
                if let Some(wait) = slow {
                    tokio::time::sleep(wait).await;
                }
                scaleset::run(state, *call).await
            }
        };
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let taken = matches!(&reply, Reply::Response { status: 200, .. });
        if taken && take(&mut state.faults.drop_after) {
            return Reply::Drop;
        }
        if taken && !github_route && take(&mut state.faults.drop_after_reports) {
            return Reply::Drop;
        }
        reply
    }

    /// `http://127.0.0.1:port`, the base address a client takes.
    pub fn url(&self) -> String {
        self.server.url()
    }

    /// Makes a one-time code that connects a Mac of any name. (The console makes every code for one name and answers
    /// 403 to another Mac; [`FakeConsole::add_code_for`] does that.)
    pub fn add_code(&self, code: &str) {
        self.lock().codes.push((
            code.trim().to_string(),
            Code {
                machine: None,
                used: false,
            },
        ));
    }

    /// Makes a one-time code for the Mac `machine` only, as the console does.
    pub fn add_code_for(&self, code: &str, machine: &str) {
        self.lock().codes.push((
            code.trim().to_string(),
            Code {
                machine: Some(machine.to_string()),
                used: false,
            },
        ));
    }

    /// While down, every call is answered 503 before anything else is looked at.
    pub fn down(&self, down: bool) {
        self.lock().faults.down = down;
    }

    /// Whether [`FakeConsole::down`] has the console down.
    pub fn is_down(&self) -> bool {
        self.lock().faults.down
    }

    /// While down, every call but a `github/…` one is answered 503: reports and job events wait while the console
    /// still gives the host its GitHub tokens and makes its scale set calls.
    pub fn reports_down(&self, down: bool) {
        self.lock().faults.reports_down = down;
    }

    /// While `answer` is set, every scale set call (`github/scaleset/…`) is answered it, before anything else is
    /// looked at: [`FakeConsole::no_scaleset_calls`] for a console from before them, a 5xx for one that fails,
    /// [`Reply::Hang`] for one that never answers. `None` serves them again.
    pub fn scaleset_answer(&self, answer: Option<Reply>) {
        self.lock().faults.scaleset = answer;
    }

    /// The next scale set call to `route` (such as `session/open`) waits `wait` before the console asks GitHub: a
    /// console that is slow while the Runner that asked dies and the next one starts.
    pub fn slow_next(&self, route: &str, wait: Duration) {
        self.lock().faults.slow = Some((route.to_string(), wait));
    }

    /// How many scale set calls [`FakeConsole::slow_next`] held so far.
    pub fn slowed(&self) -> usize {
        self.lock().slowed
    }

    /// Waits until the console answered every call it took: what it still asks GitHub for a caller ends first.
    /// Panics after a minute, as a console that never ends a call would hang the test.
    pub async fn quiet(&self) {
        let began = std::time::Instant::now();
        while self.lock().in_flight > 0 {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the console still answers {} calls after a minute",
                self.lock().in_flight
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What a console from before the scale set calls answers them: the 404 of a route it does not know, with no
    /// code (agent.ts `handleAgent`).
    pub fn no_scaleset_calls() -> Reply {
        error(404, "Not found")
    }

    /// The next `n` calls are answered `status` with an `error` text, before anything else is looked at.
    pub fn fail_next(&self, n: u32, status: u16) {
        self.lock().faults.fail = (n > 0).then_some((n, status, None));
    }

    /// As [`FakeConsole::fail_next`], with `Retry-After: retry_after_s`, as the console's 503 while GitHub is busy.
    pub fn fail_next_waiting(&self, n: u32, status: u16, retry_after_s: u32) {
        self.lock().faults.fail = (n > 0).then_some((n, status, Some(retry_after_s)));
    }

    /// The next `github/…` call that passes the machine's token and the body checks is answered `reply` and nothing
    /// is made: a console that broke its contract, or one in front of a GitHub that answered nonsense.
    pub fn answer_next(&self, reply: Reply) {
        self.lock().override_next = Some(reply);
    }

    /// The Runners App the console holds: its tokens are made by `github`, as the console makes them with the key.
    pub fn serve_github(&self, github: FakeGithub) {
        self.lock().github = Some(github);
    }

    /// The installations of the console's Runners App, each with its account: another App than the one of the key on
    /// the machine, so other IDs. Their read tokens read every repository of the fake GitHub.
    pub fn set_installations(&self, installations: &[(i64, &str)]) {
        self.lock().installations = Some(
            installations
                .iter()
                .map(|(id, account)| (*id, account.to_string()))
                .collect(),
        );
    }

    /// Turns GitHub through the console on or off for the machine named `machine`, as the owner does on its page.
    /// Turning it off forgets the tokens kept for it and revokes its read tokens at GitHub. Returns whether a machine
    /// of that name is connected.
    pub fn set_broker(&self, machine: &str, on: bool) -> bool {
        let mut state = self.lock();
        let Some(row) = state.machines.iter_mut().find(|m| m.name == machine) else {
            return false;
        };
        row.broker = on;
        let id = row.id;
        if !on {
            state.broker_off(id);
        }
        true
    }

    /// Whether a read's `refused` is ignored, as a console that predates it does: a kept read token GitHub refused is
    /// handed out again until less than 40 minutes of it are left.
    pub fn ignore_refused(&self, ignore: bool) {
        self.lock().ignore_refused = ignore;
    }

    /// Every `github/…` call that passed the machine's token and the body checks, in order, with its answer's status.
    /// A scale set call's route is `scaleset/<route>`, such as `scaleset/session/open`.
    pub fn github_calls(&self) -> Vec<GithubCall> {
        self.lock().github_calls.clone()
    }

    /// The audit rows of the scale set routes (`runner_scaleset_calls`), in order.
    pub fn scaleset_audit(&self) -> Vec<AuditRow> {
        self.lock().scalesets.audit()
    }

    /// The `Retry-After` of the scale set routes' `github_busy` when GitHub named none: the console says 30 seconds,
    /// which a suite that makes GitHub fail on purpose shortens.
    pub fn github_busy_wait(&self, seconds: u32) {
        self.lock().scalesets.set_busy_wait(seconds.clamp(1, 3600));
    }

    /// Forgets the admin tokens kept for the scale set routes, as the console's prune of expired ones does.
    pub fn forget_admin_tokens(&self) {
        self.lock().scalesets.forget_admins();
    }

    /// The next `n` calls get a closed connection and nothing else, and the console does nothing with them.
    pub fn drop_before_next(&self, n: u32) {
        self.lock().faults.drop_before = n;
    }

    /// The next `n` calls that the console accepts are taken (kept, a code spent) and never answered: the connection
    /// closes without a byte.
    pub fn accept_then_drop_next(&self, n: u32) {
        self.lock().faults.drop_after = n;
    }

    /// As [`FakeConsole::accept_then_drop_next`], for calls other than the `github/…` ones: a report or a batch of job
    /// events is taken and its answer lost, while the host's GitHub calls go on.
    pub fn accept_then_drop_next_report(&self, n: u32) {
        self.lock().faults.drop_after_reports = n;
    }

    /// Whether the console says every Mac is paused in its answers.
    pub fn pause(&self, paused: bool) {
        self.lock().paused = paused;
    }

    /// The size the answers name the Mac to make room for (`makeRoomFor`), or none.
    pub fn make_room_for(&self, size: Option<&str>) {
        self.lock().make_room_for = size.map(String::from);
    }

    /// The game servers the answers ask the host to look at (`probes`, as sent: a list of `{name, host, port,
    /// kind}`) and how often, or none (the field left out, as a console with every a2sProbe off sends it). The
    /// console reads a report's `probeResults` loosely and never refuses one for them, and so does this.
    pub fn probes(&self, targets: Option<(Value, u64)>) {
        self.lock().probes = targets;
    }

    /// Switches one machine to or from the console queue on its next report.
    pub fn central(&self, machine: &str, on: bool) {
        let mut state = self.lock();
        if on {
            state.central.insert(machine.to_string());
        } else {
            state.central.remove(machine);
        }
    }

    /// The next reply to a queue poll.
    pub fn queue_reply(&self, reply: Reply) {
        self.lock().offers.push_back(reply);
    }

    /// The bodies received at queue/next.
    pub fn polls(&self) -> Vec<Value> {
        self.lock().polls.clone()
    }

    /// What the answers to the Mac named `machine` say in `chase`, as it is written here: `None` leaves the key out,
    /// `Some(Value::Null)` is `null`, a group is `{"repo": …, "labels": [...]}`, and anything else goes as it is.
    pub fn chase(&self, machine: &str, chase: Option<Value>) {
        let mut state = self.lock();
        match chase {
            Some(chase) => state.chase.insert(machine.to_string(), chase),
            None => state.chase.remove(machine),
        };
    }

    /// Names the Mac `machine` for the held jobs of `repo` with these `labels` (`chase`), with no size or job.
    pub fn chase_group(&self, machine: &str, repo: &str, labels: &[&str]) {
        self.chase(machine, Some(json!({ "repo": repo, "labels": labels })));
    }

    /// Whether someone watches the console's page: `reportEvery` is 5 instead of 60.
    pub fn watch(&self, watched: bool) {
        self.lock().watched = watched;
    }

    /// Queues a command for every Mac; it comes with each answer until a report carries a result with its id. Returns
    /// the id.
    pub fn queue_command(&self, kind: &str, args: Option<Value>) -> String {
        self.queue(None, kind, args)
    }

    /// Queues a command for the Mac named `machine` only. Returns the id.
    pub fn queue_command_for(&self, machine: &str, kind: &str, args: Option<Value>) -> String {
        self.queue(Some(machine.to_string()), kind, args)
    }

    /// Queues a command for every Mac under an id of the test's choosing, as a console that broke its own contract
    /// would send one: the real one makes the ids itself.
    pub fn queue_command_as(&self, id: &str, kind: &str, args: Option<Value>) {
        self.lock().commands.push(Pending {
            id: id.to_string(),
            kind: kind.to_string(),
            args,
            machine: None,
            done_by: HashSet::new(),
        });
    }

    /// Stops sending a command, as the console does with a test run that ended or was cancelled before any result.
    pub fn withdraw_command(&self, id: &str) {
        self.lock().withdrawn.insert(id.to_string());
    }

    fn queue(&self, machine: Option<String>, kind: &str, args: Option<Value>) -> String {
        let mut state = self.lock();
        let id = format!("cmd-{}", state.commands.len() + 1);
        state.commands.push(Pending {
            id: id.clone(),
            kind: kind.to_string(),
            args,
            machine,
            done_by: HashSet::new(),
        });
        id
    }

    /// Every report the console accepted, as the JSON it received. A refused one is not here: the console keeps
    /// nothing of it.
    pub fn reports(&self) -> Vec<Value> {
        self.lock().reports.clone()
    }

    /// Every job event of every accepted report, in the order received, duplicates included, as received (so with
    /// the fields the console drops today).
    pub fn job_events(&self) -> Vec<Value> {
        self.lock().events.clone()
    }

    /// The `id` of each of [`FakeConsole::job_events`], in the same order (empty for an event without one).
    pub fn job_event_ids(&self) -> Vec<String> {
        self.lock()
            .events
            .iter()
            .map(|e| e["id"].as_str().unwrap_or("").to_string())
            .collect()
    }

    /// Every connect request the console read as valid, as received, whether its code was good or not.
    pub fn enrollments(&self) -> Vec<Value> {
        self.lock().enrollments.clone()
    }

    /// Every token the console issued, in order. A Mac that enrols again gets a new one and loses the old one.
    pub fn tokens(&self) -> Vec<String> {
        self.lock().tokens.clone()
    }

    /// The names of the Macs that left.
    pub fn left(&self) -> Vec<String> {
        self.lock().left.clone()
    }

    /// The names of the Macs that are connected now.
    pub fn machines(&self) -> Vec<String> {
        self.lock().machines.iter().map(|m| m.name.clone()).collect()
    }

    /// The system the console keeps for this machine: `macos`, `linux`, or none when it was not said or is one the
    /// console does not know.
    pub fn os_of(&self, machine: &str) -> Option<String> {
        self.lock()
            .machines
            .iter()
            .find(|m| m.name == machine)
            .and_then(|m| m.os)
            .map(String::from)
    }

    /// How many requests arrived, refused ones and faults included.
    pub fn calls(&self) -> usize {
        self.lock().calls
    }
}
