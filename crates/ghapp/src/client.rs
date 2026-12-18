use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use cf_secret::Secret;
use cf_workflows::LabelSet;
use reqwest::Method;
use reqwest::header::ETAG;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::calls::Group;
use crate::error::{Error, RateBudget};
use crate::http::{Http, Response, rate_budget};
use crate::rest::{Installed, MAX_PAGES, Rest, decode};
use crate::source::TokenSource;

/// GitHub's REST API.
pub const API: &str = "https://api.github.com";

/// One account the App is installed on.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Installation {
    /// The installation's ID.
    pub id: i64,
}

/// A workflow run as GitHub keeps it: where its code came from, which is not always where its workflow file did (a
/// reusable workflow at another ref runs the caller's code).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    /// The branch of the code the run checked out; none for some events.
    pub head_branch: Option<String>,
    /// The repository of that code, `owner/name`: a fork's for a pull request from one.
    pub head_repository: Option<String>,
    /// `push`, `pull_request` and so on.
    pub event: String,
    /// The commit the run checked out. A tag's run names the tag in `head_branch`, so only this says whose code it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// Whether `head_sha` is on the repository's default branch, the branch GitHub names now: the Runner learns it
    /// after reading the run ([`GitHubApp::commit_on_branch`]); GitHub's answer alone never sets it.
    #[serde(default)]
    pub on_default_branch: bool,
}

/// A repository the App may serve.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Repo {
    /// GitHub's number for it; 0 when GitHub did not say.
    #[serde(default)]
    pub id: u64,
    /// `owner/name`.
    pub full_name: String,
    /// Changes with every push, so workflows need reading again only when it does.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub pushed_at: Option<OffsetDateTime>,
    /// The repository's page, which the scale set client takes as its scope.
    #[serde(default)]
    pub html_url: String,
    /// Whether the repository is private.
    #[serde(default)]
    pub private: bool,
    /// Whether it is archived.
    #[serde(default)]
    pub archived: bool,
    /// Whether it is disabled.
    #[serde(default)]
    pub disabled: bool,
    /// Its default branch, whose pushes may write its jobs' cache.
    #[serde(default)]
    pub default_branch: Option<String>,
}

/// How many runs' jobs one look reads, the oldest first: their jobs have waited longest.
pub const WAITING_RUNS: usize = 10;
/// How many runs one listing names, GitHub's most: the oldest of them are read.
pub const RUNS_LISTED: usize = 100;
/// How many jobs of one run are read: one page.
pub const JOBS_PAGE: usize = 100;
/// The most distinct label sets kept of one run.
pub const MAX_RUN_SETS: usize = 16;
/// The longest ETag kept to ask with again.
const MAX_ETAG_BYTES: usize = 256;

/// A job GitHub has not finished, of a label set these Actions runners serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingJob {
    /// Its ID.
    pub id: i64,
    /// The set its labels ask for ([`LabelSet::served`]).
    pub set: LabelSet,
    /// When it was queued, in seconds since 1970.
    pub created: i64,
    /// Whether its run is a pull request's from another repository, a fork: on a public repository, a stranger's
    /// code. A run that names no head repository counts as one.
    pub from_fork: bool,
    /// The run's jobs of this set that wait for an Actions runner (`queued`): when each was queued, in seconds since
    /// 1970, and its ID, the oldest first. A job GitHub assigned to a scale set stays `queued` until its Actions
    /// runner takes it.
    pub queued: Vec<(i64, i64)>,
}

/// The runner group every repository has. A repository's own Actions runners and the Runner's scale sets are in it.
pub const DEFAULT_RUNNER_GROUP: i64 = 1;

/// An Actions runner registered for one job outside any scale set ([`GitHubApp::generate_jit_config`]).
#[derive(Debug)]
pub struct PlainJit {
    /// GitHub's ID for it.
    pub id: i64,
    /// What the Actions runner starts with. A credential: it never reaches a log.
    pub encoded: Secret<String>,
}

/// What one look at a repository's queue found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Waiting {
    /// The jobs.
    pub jobs: Vec<WaitingJob>,
    /// What the bounds left out.
    pub left_out: Vec<String>,
}

/// A run in a listing of queued or running runs.
#[derive(Clone)]
struct Run {
    id: i64,
    /// When it last changed. It moves with the run's status, not when one of its jobs starts or ends while the run
    /// is under way (run 42595725821 kept 09:45:03 while its jobs started until 09:46:12), and not always with its
    /// status either: run 44852909274 kept 01:55:00 while it went from queued to under way and back, its jobs ran
    /// until 03:56, and three more were queued at 03:51.
    updated: String,
    from_fork: bool,
}

/// A page of a listing of runs: how many there are, and the newest [`RUNS_LISTED`].
struct Listing {
    total: usize,
    runs: Vec<Run>,
}

/// A page of a repository's runs, read as a [`Listing`].
fn read_runs(repo: &str, response: &Response) -> Result<Listing, Error> {
    #[derive(Deserialize)]
    struct Head {
        full_name: String,
    }
    #[derive(Deserialize)]
    struct RunJson {
        id: i64,
        #[serde(default)]
        updated_at: String,
        head_repository: Option<Head>,
    }
    #[derive(Deserialize)]
    struct Runs {
        total_count: usize,
        workflow_runs: Vec<RunJson>,
    }
    let page: Runs = decode("workflow runs", response)?;
    Ok(Listing {
        total: page.total_count,
        runs: page
            .workflow_runs
            .into_iter()
            .map(|r| Run {
                id: r.id,
                updated: r.updated_at,
                from_fork: !r
                    .head_repository
                    .is_some_and(|head| head.full_name.eq_ignore_ascii_case(repo)),
            })
            .collect(),
    })
}

/// What a run's jobs read as: the newest unfinished job of each distinct label set served, with the set's queued
/// ones, at most [`MAX_RUN_SETS`] of them, and what the bounds left out.
struct RunRead {
    jobs: Vec<WaitingJob>,
    left_out: Vec<String>,
}

/// A page of a run's jobs, read as a [`RunRead`]. A job of labels these Actions runners do not serve is left to
/// others: it is not kept, and needs no word.
fn read_jobs(run: &Run, response: &Response) -> Result<RunRead, Error> {
    #[derive(Deserialize)]
    struct Job {
        id: i64,
        status: String,
        labels: Vec<String>,
        created_at: String,
    }
    #[derive(Deserialize)]
    struct Jobs {
        total_count: usize,
        jobs: Vec<Job>,
    }
    let page: Jobs = decode("workflow run jobs", response)?;
    let mut left_out = Vec::new();
    if page.total_count > page.jobs.len() {
        left_out.push(format!(
            "run {}: {} jobs, the first {} read",
            run.id,
            page.total_count,
            page.jobs.len()
        ));
    }
    let mut sets: BTreeMap<LabelSet, WaitingJob> = BTreeMap::new();
    for job in page.jobs.into_iter().filter(|j| j.status != "completed") {
        let Some(set) = LabelSet::served(&job.labels) else {
            continue;
        };
        let created = OffsetDateTime::parse(&job.created_at, &Rfc3339)
            .map_err(|e| Error::Decode {
                what: "workflow run jobs".into(),
                why: format!("created_at: {e}"),
            })?
            .unix_timestamp();
        let kept = sets.entry(set.clone()).or_insert_with(|| WaitingJob {
            id: job.id,
            set,
            created,
            from_fork: run.from_fork,
            queued: Vec::new(),
        });
        if job.id > kept.id {
            (kept.id, kept.created) = (job.id, created);
        }
        if job.status == "queued" {
            kept.queued.push((created, job.id));
        }
    }
    for job in sets.values_mut() {
        job.queued.sort_unstable();
    }
    let mut jobs: Vec<WaitingJob> = sets.into_values().collect();
    jobs.sort_by_key(|job| std::cmp::Reverse(job.id));
    if jobs.len() > MAX_RUN_SETS {
        left_out.push(format!(
            "run {}: {} label sets, the newest {MAX_RUN_SETS} kept",
            run.id,
            jobs.len()
        ));
        jobs.truncate(MAX_RUN_SETS);
    }
    Ok(RunRead { jobs, left_out })
}

/// An answer's ETag, when it has one short enough to keep; empty when not.
fn etag_of(response: &Response) -> String {
    response
        .headers
        .get(ETAG)
        .and_then(|tag| tag.to_str().ok())
        .filter(|tag| tag.len() <= MAX_ETAG_BYTES)
        .unwrap_or_default()
        .to_string()
}

/// A repository's workflow file contents by blob hash.
type Blobs = HashMap<String, Arc<Vec<u8>>>;

/// A file in a listing of `.github/workflows`.
#[derive(Deserialize)]
struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default)]
    size: u64,
}

/// An answer kept with its ETag.
type Tagged<T> = (String, Arc<T>);

/// What a repository's workflows last read as: the listing of its folder with the ETag to ask for it again (none when
/// GitHub sent no tag), and each file's content by blob hash.
#[derive(Clone, Default)]
struct Workflows {
    listing: Option<Tagged<Vec<Entry>>>,
    blobs: Blobs,
}

/// A page of a listing of variables, and the address of the next page when there is one.
struct VariablesPage {
    variables: Vec<(String, String)>,
    next: Option<String>,
}

/// What a repository's queue last read as: what is needed to ask GitHub whether it changed, and what it was.
#[derive(Default)]
struct QueueCache {
    /// Each listing's last page by path, with its ETag.
    listings: HashMap<String, Tagged<Listing>>,
    /// Each run's jobs by run ID, with the ETag to ask for them again.
    runs: HashMap<i64, RunJobs>,
}

/// A run's jobs as last read.
struct RunJobs {
    /// The run's `updated_at` when they were read.
    updated: String,
    /// The ETag of the answer they were read from; empty when it had none.
    etag: String,
    read: Arc<RunRead>,
}

struct Inner {
    rest: Rest,
    source: Arc<dyn TokenSource>,
    /// What each repository's workflows last read as.
    workflows: Mutex<HashMap<String, Workflows>>,
    /// Each listing of variables by repository and path, as last read with its ETag, when it was one page.
    variables: Mutex<HashMap<(String, String), Tagged<VariablesPage>>>,
    /// What each repository's queue last read as.
    queue: Mutex<HashMap<String, QueueCache>>,
    /// What GitHub's answer to the latest call of each installation that said it said of its rate limit, with the
    /// number of that call ([`Inner::calls`]): the latest call sent, not the latest answer, so an answer to a call
    /// sent before a refusal for the limit never reads as calls left once the refusal came.
    budgets: Mutex<BTreeMap<i64, (u64, RateBudget)>>,
    /// The installation calls sent so far, in order.
    calls: AtomicU64,
}

/// A GitHub App's REST client. Cheap to clone; safe to share. Its tokens come from a [`TokenSource`]: the CodeFusion
/// Console. It keeps workflow files by their blob hash, and asks for the listings it reads again with the ETag of
/// their last answer, so polling repositories costs little.
#[derive(Clone)]
pub struct GitHubApp {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GitHubApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubApp")
            .field("api", &self.inner.rest.api)
            .finish_non_exhaustive()
    }
}

impl GitHubApp {
    /// A client whose tokens come from `source` (the console's). `api` is the REST API root the tokens are for.
    pub fn with_source(source: Arc<dyn TokenSource>, api: &str, http: Http) -> GitHubApp {
        GitHubApp {
            inner: Arc::new(Inner {
                rest: Rest::new(api, http),
                source,
                workflows: Mutex::new(HashMap::new()),
                variables: Mutex::new(HashMap::new()),
                queue: Mutex::new(HashMap::new()),
                budgets: Mutex::new(BTreeMap::new()),
                calls: AtomicU64::new(0),
            }),
        }
    }

    /// What GitHub's latest answer to a call of each installation said of its rate limit: the calls left, the limit,
    /// and when it resets. An installation no answer said it of is not named. A refusal for the rate limit leaves no
    /// call, whatever its headers count, until the wait it names is over.
    pub fn rate_budgets(&self) -> BTreeMap<i64, RateBudget> {
        self.inner
            .budgets
            .lock()
            .expect("budgets")
            .iter()
            .map(|(&installation, &(_, budget))| (installation, budget))
            .collect()
    }

    /// Keeps what an answer to call `call` of `installation` said of its rate limit; an answer that said nothing of
    /// it changes nothing, nor does one to a call sent before the one whose answer is kept.
    fn heard(&self, installation: i64, call: u64, answer: &Result<Response, Error>) {
        let told = match answer {
            Ok(response) => rate_budget(&response.headers),
            Err(Error::Status(refused)) if refused.is_rate_limited() => {
                // Calls work again once the wait GitHub named is over: a secondary limit's comes before the hour's
                // reset its headers name.
                let reset = match refused.retry_after {
                    Some(wait) => Some(
                        refused
                            .server_time
                            .unwrap_or_else(|| self.now_epoch())
                            .saturating_add(i64::try_from(wait.as_secs()).unwrap_or(i64::MAX)),
                    ),
                    None => refused.rate.as_ref().map(|rate| rate.reset),
                };
                reset.map(|reset| RateBudget {
                    remaining: 0,
                    limit: refused.rate.as_ref().and_then(|rate| rate.limit),
                    reset,
                })
            }
            Err(Error::Status(refused)) => refused.rate.as_deref().copied(),
            Err(_) => None,
        };
        if let Some(told) = told {
            let mut budgets = self.inner.budgets.lock().expect("budgets");
            if budgets.get(&installation).is_none_or(|&(kept, _)| kept < call) {
                budgets.insert(installation, (call, told));
            }
        }
    }

    /// The REST API root.
    pub fn api(&self) -> &str {
        &self.inner.rest.api
    }

    /// The HTTP client the calls go through.
    pub fn http(&self) -> &Http {
        &self.inner.rest.http
    }

    /// GitHub's clock minus this machine's, in seconds, as the token source learned it (0 when it did not).
    pub fn clock_skew_secs(&self) -> i64 {
        self.inner.source.clock_skew_secs()
    }

    /// GitHub's time as this machine knows it, in seconds since the epoch: its own clock plus that offset. What
    /// the expiry of a token GitHub issued is compared with.
    pub fn now_epoch(&self) -> i64 {
        self.inner.source.now_epoch()
    }

    /// A call authenticated with an installation token; a 401 drops the token and tries once with a new one.
    async fn as_installation(
        &self,
        (installation, group): (i64, Group),
        repo: Option<&str>,
        method: Method,
        path: &str,
    ) -> Result<Response, Error> {
        self.as_installation_with((installation, group), repo, method, path, None)
            .await
    }

    /// [`Self::as_installation`] with `If-None-Match`.
    async fn as_installation_with(
        &self,
        (installation, group): (i64, Group),
        repo: Option<&str>,
        method: Method,
        path: &str,
        etag: Option<&str>,
    ) -> Result<Response, Error> {
        let call = self.inner.calls.fetch_add(1, Ordering::Relaxed);
        let answer = self
            .inner
            .rest
            .as_installation(
                Installed {
                    source: &*self.inner.source,
                    installation,
                    repo,
                },
                group,
                method,
                path,
                etag,
                None,
            )
            .await;
        self.heard(installation, call, &answer);
        answer
    }

    /// Every page of an installation's listing `first` from page `from` on, `read` of its pages read already. A
    /// listing of more than [`MAX_PAGES`] pages is [`Error::Refused`]: one that names a next page for ever is not
    /// read for ever.
    async fn pages(
        &self,
        installation: (i64, Group),
        repo: Option<&str>,
        first: &str,
        (from, read): (&str, usize),
    ) -> Result<Vec<Response>, Error> {
        let mut pages = vec![];
        let mut next = Some(from.to_string());
        while let Some(page) = next {
            if read + pages.len() >= MAX_PAGES {
                return Err(Rest::too_many_pages(first));
            }
            let response = self
                .as_installation(installation, repo, Method::GET, &page)
                .await?;
            next = self.inner.rest.next_page(&response);
            pages.push(response);
        }
        Ok(pages)
    }

    /// Lists every account the App is installed on, as the token source has them.
    pub async fn installations(&self) -> Result<Vec<Installation>, Error> {
        self.inner.source.installations().await
    }

    /// A token that reads an installation's repositories, as the token source keeps it.
    pub async fn installation_token(&self, installation: i64) -> Result<Secret<String>, Error> {
        self.inner.source.token(installation, None).await
    }

    /// Registers an Actions runner for one job with a repository, outside any scale set, in the repository's default
    /// runner group: GitHub hands it any queued job of the repository whose labels it has. It carries exactly
    /// `labels`; GitHub adds none (probe L, `docs/github-protocol.md`).
    pub async fn generate_jit_config(
        &self,
        installation: i64,
        repo: &str,
        name: &str,
        labels: &[String],
    ) -> Result<PlainJit, Error> {
        self.inner
            .source
            .generate_jit_config(installation, repo, name, labels)
            .await
    }

    /// Whether a registered Actions runner of a repository has a job, by GitHub's own record. `None` when GitHub no
    /// longer has it: a one-job Actions runner unregisters itself once its job is over.
    pub async fn runner_busy(
        &self,
        installation: i64,
        repo: &str,
        runner_id: i64,
    ) -> Result<Option<bool>, Error> {
        #[derive(Deserialize)]
        struct RunnerState {
            busy: bool,
        }
        let path = format!("/repos/{repo}/actions/runners/{runner_id}");
        match self
            .as_installation((installation, Group::Runners), Some(repo), Method::GET, &path)
            .await
        {
            Ok(response) => Ok(Some(decode::<RunnerState>("Actions runner", &response)?.busy)),
            Err(Error::Status(s)) if s.status == 404 => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// What GitHub says of a workflow run of a repository: the branch and repository its code came from and its
    /// event. `None` when GitHub has no such run.
    pub async fn workflow_run(
        &self,
        installation: i64,
        repo: &str,
        run_id: i64,
    ) -> Result<Option<WorkflowRun>, Error> {
        #[derive(Deserialize)]
        struct Named {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Run {
            head_branch: Option<String>,
            head_repository: Option<Named>,
            #[serde(default)]
            event: String,
            head_sha: Option<String>,
        }
        let path = format!("/repos/{repo}/actions/runs/{run_id}");
        match self
            .as_installation((installation, Group::Other), Some(repo), Method::GET, &path)
            .await
        {
            Ok(response) => {
                let run = decode::<Run>("workflow run", &response)?;
                Ok(Some(WorkflowRun {
                    head_branch: run.head_branch,
                    head_repository: run.head_repository.map(|named| named.full_name),
                    event: run.event,
                    head_sha: run.head_sha,
                    on_default_branch: false,
                }))
            }
            Err(Error::Status(s)) if s.status == 404 => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether `sha` is on `branch` of a repository: its tip or behind it. A branch GitHub does not have, or a name
    /// that is not a plain branch name, is `false`.
    pub async fn commit_on_branch(
        &self,
        installation: i64,
        repo: &str,
        branch: &str,
        sha: &str,
    ) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Branch {
            commit: Commit,
        }
        #[derive(Deserialize)]
        struct Compare {
            status: String,
        }
        let plain = |name: &str| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        };
        if !plain(branch) || sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(false);
        }
        let path = format!("/repos/{repo}/branches/{branch}");
        let tip = match self
            .as_installation((installation, Group::Other), Some(repo), Method::GET, &path)
            .await
        {
            Ok(response) => decode::<Branch>("branch", &response)?.commit.sha,
            Err(Error::Status(s)) if s.status == 404 => return Ok(false),
            Err(e) => return Err(e),
        };
        if tip.eq_ignore_ascii_case(sha) {
            return Ok(true);
        }
        // Two commits, never names: a tag of the branch's name cannot stand in for it.
        let path = format!("/repos/{repo}/compare/{sha}...{tip}");
        match self
            .as_installation((installation, Group::Other), Some(repo), Method::GET, &path)
            .await
        {
            Ok(response) => Ok(matches!(
                decode::<Compare>("comparison", &response)?.status.as_str(),
                "ahead" | "identical"
            )),
            Err(Error::Status(s)) if s.status == 404 => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Lists the repositories an installation gives the App.
    pub async fn repositories(&self, installation: i64) -> Result<Vec<Repo>, Error> {
        Ok(self.repositories_dated(installation).await?.0)
    }

    /// [`GitHubApp::repositories`], with GitHub's clock when it answered the first page (its `Date`, seconds since
    /// 1970), when the answer had one.
    pub async fn repositories_dated(&self, installation: i64) -> Result<(Vec<Repo>, Option<i64>), Error> {
        #[derive(Deserialize)]
        struct Page {
            repositories: Vec<Repo>,
        }
        let mut all = vec![];
        let first = "/installation/repositories?per_page=100";
        let pages = self
            .pages((installation, Group::Repositories), None, first, (first, 0))
            .await?;
        let dated = pages
            .first()
            .and_then(|page| crate::http::server_time(&page.headers));
        for page in pages {
            all.extend(decode::<Page>("repositories", &page)?.repositories);
        }
        Ok((all, dated))
    }

    /// The workflow files on the repository's default branch by file name; none when it has no `.github/workflows`
    /// folder. The folder's listing is asked for with the ETag of its last answer, so an unchanged folder costs a
    /// 304, which does not count against the rate limit. A file is fetched only when its content changed since the
    /// last call, and one over `max_file_bytes` (what the reader of the files would refuse anyway) not at all. Any
    /// other failure is an error, not "no workflows": that would drop the repository's Actions runners. A failure
    /// leaves what was read before as it was, for the next call to ask with.
    pub async fn workflow_files(
        &self,
        installation: i64,
        repo: &str,
        max_file_bytes: u64,
    ) -> Result<BTreeMap<String, Vec<u8>>, Error> {
        #[derive(Deserialize)]
        struct Blob {
            content: String,
            encoding: String,
        }
        let known = self
            .inner
            .workflows
            .lock()
            .expect("workflows")
            .get(repo)
            .cloned()
            .unwrap_or_default();
        let path = format!("/repos/{repo}/contents/.github/workflows");
        let (tag, entries) = match self
            .read_if(
                (installation, Group::Workflows),
                repo,
                &path,
                known.listing.as_ref(),
                |listing| decode::<Vec<Entry>>("workflow listing", listing),
            )
            .await
        {
            Ok(read) => read,
            Err(Error::Status(s)) if s.status == 404 => {
                self.inner.workflows.lock().expect("workflows").remove(repo);
                return Ok(BTreeMap::new());
            }
            Err(e) => return Err(e),
        };
        let mut files = BTreeMap::new();
        let mut current = HashMap::new();
        for e in entries.iter() {
            let yaml = e.name.ends_with(".yml") || e.name.ends_with(".yaml");
            if e.kind != "file" || !yaml || e.size > max_file_bytes {
                continue;
            }
            let content = match known.blobs.get(&e.sha) {
                Some(c) => c.clone(),
                None => {
                    let response = self
                        .as_installation(
                            (installation, Group::Workflows),
                            Some(repo),
                            Method::GET,
                            &format!("/repos/{repo}/git/blobs/{}", e.sha),
                        )
                        .await?;
                    let blob: Blob = decode("workflow file", &response)?;
                    if blob.encoding != "base64" {
                        return Err(Error::Decode {
                            what: format!("{repo}/{}", e.name),
                            why: format!("unexpected encoding {:?}", blob.encoding),
                        });
                    }
                    let clean: String = blob.content.chars().filter(|c| !c.is_whitespace()).collect();
                    let bytes = STANDARD.decode(clean).map_err(|err| Error::Decode {
                        what: format!("{repo}/{}", e.name),
                        why: err.to_string(),
                    })?;
                    // The listing's size is a claim; what counts is what came.
                    if bytes.len() as u64 > max_file_bytes {
                        continue;
                    }
                    Arc::new(bytes)
                }
            };
            current.insert(e.sha.clone(), content.clone());
            files.insert(e.name.clone(), content.as_ref().clone());
        }
        self.inner.workflows.lock().expect("workflows").insert(
            repo.to_string(),
            Workflows {
                listing: (!tag.is_empty()).then_some((tag, entries)),
                blobs: current,
            },
        );
        Ok(files)
    }

    /// The repository's Actions variables, the organization's that reach it included. Needs the App's `Variables`
    /// permission: without it GitHub answers 403 (or 404), which comes back as the error so the caller can say
    /// what is missing. Organization variables are best effort: a refusal there leaves them out, but a rate limit
    /// is no refusal and comes back as the error. Each listing of one page is asked for again with the ETag of its
    /// last answer, so unchanged variables cost a 304.
    pub async fn variables(&self, installation: i64, repo: &str) -> Result<BTreeMap<String, String>, Error> {
        let mut vars = BTreeMap::new();
        for (path, required) in [
            (
                format!("/repos/{repo}/actions/organization-variables?per_page=30"),
                false,
            ),
            (format!("/repos/{repo}/actions/variables?per_page=30"), true),
        ] {
            let listed = match self.variables_at(installation, repo, &path).await {
                Ok(listed) => listed,
                Err(Error::Status(s)) if !required && s.is_refused_access() => continue,
                Err(e) => return Err(e),
            };
            vars.extend(listed);
        }
        Ok(vars)
    }

    /// Every variable of one listing. A listing of one page is kept with its ETag and asked for with it again; one of
    /// more pages is read whole each time, since a later page may change while the first does not.
    async fn variables_at(
        &self,
        installation: i64,
        repo: &str,
        path: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        #[derive(Deserialize)]
        struct Variable {
            name: String,
            value: String,
        }
        #[derive(Deserialize)]
        struct Page {
            variables: Vec<Variable>,
        }
        let read = |response: &Response| -> Result<Vec<(String, String)>, Error> {
            Ok(decode::<Page>("variables", response)?
                .variables
                .into_iter()
                .map(|v| (v.name, v.value))
                .collect())
        };
        let key = (repo.to_string(), path.to_string());
        let known = self.inner.variables.lock().expect("variables").get(&key).cloned();
        let (tag, first) = self
            .read_if(
                (installation, Group::Variables),
                repo,
                path,
                known.as_ref(),
                |response| {
                    Ok(VariablesPage {
                        variables: read(response)?,
                        next: self.inner.rest.next_page(response),
                    })
                },
            )
            .await?;
        let mut all = first.variables.clone();
        let cache = |kept: Option<Tagged<VariablesPage>>| {
            let mut variables = self.inner.variables.lock().expect("variables");
            match kept {
                Some(kept) => variables.insert(key.clone(), kept),
                None => variables.remove(&key),
            };
        };
        match first.next.clone() {
            Some(next) => {
                cache(None);
                for page in self
                    .pages((installation, Group::Variables), Some(repo), path, (&next, 1))
                    .await?
                {
                    all.extend(read(&page)?);
                }
            }
            None => cache((!tag.is_empty()).then_some((tag, first))),
        }
        Ok(all)
    }

    /// The jobs of a repository GitHub has not finished, from its queued and running workflow runs, of the label
    /// sets these Actions runners serve ([`LabelSet::served`]): the oldest [`WAITING_RUNS`] of the newest [`RUNS_LISTED`]
    /// runs, whose jobs have waited longest, one page of each
    /// run's jobs, and of each run the newest job of each distinct set, at most [`MAX_RUN_SETS`].
    /// [`Waiting::left_out`] says what the bounds left out.
    ///
    /// The listings name the ETag of their last answer, so a queue that did not change costs 304s, which do not
    /// count against the rate limit. A run's jobs are asked for again, with their ETag, when its `updated_at` moved,
    /// on every look while it is queued, and on every look while a run under way had a job queued when they were
    /// last read: its `updated_at` does not move when one of its jobs starts or ends ([`Run::updated`]), and a run
    /// reads as queued again, as it did, once those that ran ended and others wait, so a job read as queued would
    /// wait on here after it ran. A queued run whose jobs did not change costs a 304. Those of a run under way with
    /// none queued are kept while its `updated_at` stays: the jobs of a running run change with each step, so each
    /// of those reads is answered in full and counts against the rate limit. Needs the App's
    /// `Actions: read` permission: without it GitHub answers 403 (or 404), which comes back as the error. Any failure
    /// is an error, not an empty queue; only a run gone between its listing and the read of its jobs is left out.
    pub async fn waiting_jobs(&self, installation: i64, repo: &str) -> Result<Waiting, Error> {
        // Taken out while the look lasts: a look that fails forgets it, and the next one asks without ETags.
        let mut last = self
            .inner
            .queue
            .lock()
            .expect("queue")
            .remove(repo)
            .unwrap_or_default();
        let listing_of = |status: &str| {
            format!(
                "/repos/{repo}/actions/runs?status={status}&per_page={RUNS_LISTED}&exclude_pull_requests=true"
            )
        };
        let (queued, running) = (listing_of("queued"), listing_of("in_progress"));
        let (queued_page, running_page) = tokio::join!(
            self.listing(installation, repo, &queued, &last),
            self.listing(installation, repo, &running, &last)
        );
        let mut now = QueueCache::default();
        let mut total = 0;
        let mut runs = Vec::new();
        for (rank, (path, (tag, page))) in [(queued, queued_page?), (running, running_page?)]
            .into_iter()
            .enumerate()
        {
            total += page.total;
            runs.extend(page.runs.iter().map(|run| (rank, run.clone())));
            if !tag.is_empty() {
                now.listings.insert(path, (tag, page));
            }
        }
        // Queued runs first, which have a job that waits, then those under way, each the oldest first; a run in both
        // listings (it started between them) once, as queued.
        runs.sort_unstable_by_key(|(rank, run)| (*rank, run.id));
        let mut seen = std::collections::HashSet::new();
        let mut runs: Vec<(bool, Run)> = runs
            .into_iter()
            .filter_map(|(rank, run)| seen.insert(run.id).then_some((rank == 1, run)))
            .collect();
        let mut waiting = Waiting::default();
        if total.max(runs.len()) > WAITING_RUNS {
            waiting.left_out.push(format!(
                "{} runs waiting, the oldest {WAITING_RUNS} read",
                total.max(runs.len())
            ));
            runs.truncate(WAITING_RUNS);
        }
        for (under_way, run) in runs {
            let jobs = match last.runs.remove(&run.id) {
                Some(known)
                    if under_way
                        && !run.updated.is_empty()
                        && known.updated == run.updated
                        && known.read.jobs.iter().all(|job| job.queued.is_empty()) =>
                {
                    known
                }
                known => match self.run_jobs(installation, repo, &run, known).await {
                    Ok(jobs) => jobs,
                    Err(Error::Status(s)) if s.status == 404 => continue,
                    Err(e) => return Err(e),
                },
            };
            waiting.jobs.extend(jobs.read.jobs.iter().cloned());
            waiting.left_out.extend(jobs.read.left_out.iter().cloned());
            now.runs.insert(run.id, jobs);
        }
        self.inner
            .queue
            .lock()
            .expect("queue")
            .insert(repo.to_string(), now);
        Ok(waiting)
    }

    /// Forgets what the queues, workflows and variables of the repositories `keep` turns down last read as.
    pub fn forget_repos(&self, keep: impl Fn(&str) -> bool) {
        let inner = &self.inner;
        inner.queue.lock().expect("queue").retain(|repo, _| keep(repo));
        inner
            .workflows
            .lock()
            .expect("workflows")
            .retain(|repo, _| keep(repo));
        inner
            .variables
            .lock()
            .expect("variables")
            .retain(|(repo, _), _| keep(repo));
    }

    /// A page of a listing of runs and its ETag: GitHub's, or the last one when GitHub says it is unchanged.
    async fn listing(
        &self,
        installation: i64,
        repo: &str,
        path: &str,
        last: &QueueCache,
    ) -> Result<Tagged<Listing>, Error> {
        self.read_if(
            (installation, Group::Queue),
            repo,
            path,
            last.listings.get(path),
            |response| read_runs(repo, response),
        )
        .await
    }

    /// A GET whose answer is kept with its ETag: GitHub's answer as `read` reads it with its ETag (empty when it has
    /// none), or `known` when GitHub says it is unchanged since. An error changes nothing the caller keeps.
    async fn read_if<T>(
        &self,
        installation: (i64, Group),
        repo: &str,
        path: &str,
        known: Option<&Tagged<T>>,
        read: impl FnOnce(&Response) -> Result<T, Error>,
    ) -> Result<Tagged<T>, Error> {
        let etag = known.map(|(tag, _)| tag.as_str()).filter(|tag| !tag.is_empty());
        match self.get_if(installation, repo, path, etag).await? {
            Some(response) => Ok((etag_of(&response), Arc::new(read(&response)?))),
            None => {
                let (tag, read) = known.expect("a 304 answers a known ETag");
                Ok((tag.clone(), read.clone()))
            }
        }
    }

    /// A run's jobs: GitHub's, or the last ones when GitHub says they are unchanged.
    async fn run_jobs(
        &self,
        installation: i64,
        repo: &str,
        run: &Run,
        known: Option<RunJobs>,
    ) -> Result<RunJobs, Error> {
        let path = format!(
            "/repos/{repo}/actions/runs/{}/jobs?filter=latest&per_page={JOBS_PAGE}",
            run.id
        );
        let etag = known
            .as_ref()
            .map(|k| k.etag.as_str())
            .filter(|tag| !tag.is_empty());
        let (etag, read) = match self
            .get_if((installation, Group::Queue), repo, &path, etag)
            .await?
        {
            Some(response) => (etag_of(&response), Arc::new(read_jobs(run, &response)?)),
            None => {
                let known = known.expect("a 304 answers a known ETag");
                (known.etag, known.read)
            }
        };
        Ok(RunJobs {
            updated: run.updated.clone(),
            etag,
            read,
        })
    }

    /// A GET as an installation that names the ETag of the answer known: `None` when GitHub says it is unchanged.
    async fn get_if(
        &self,
        installation: (i64, Group),
        repo: &str,
        path: &str,
        etag: Option<&str>,
    ) -> Result<Option<Response>, Error> {
        match self
            .as_installation_with(installation, Some(repo), Method::GET, path, etag)
            .await
        {
            Ok(response) => Ok(Some(response)),
            Err(Error::Status(s)) if s.status == 304 && etag.is_some() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The App's installation that covers a repository.
    pub async fn repo_installation(&self, repo: &str) -> Result<i64, Error> {
        self.inner.source.repo_installation(repo).await
    }
}
