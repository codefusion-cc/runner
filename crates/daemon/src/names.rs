use cf_ghapp::Repo;
use cf_workflows::{LabelSet, POOL_LABEL};
use sha2::{Digest, Sha256};

/// Lowercases `text`, joins its runs of letters and digits with single dashes, and cuts it to at most `max` bytes
/// (0: no limit) without a dash at either end. Machine names and scale set names are made of slugs.
pub fn slug(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c);
        } else {
            pending_dash = true;
        }
    }
    if max > 0 && out.len() > max {
        out.truncate(max);
        out.truncate(out.trim_end_matches('-').len());
    }
    out
}

/// Turns a host name like `Build-Mac-2.local` into a short lowercase name like `build-mac-2`.
pub fn machine_name(hostname: &str) -> String {
    let name = slug(hostname.strip_suffix(".local").unwrap_or(hostname), 24);
    if name.is_empty() { "mac".into() } else { name }
}

/// Names an Actions runner after the machine, with a random part that never is all digits: some workflows read a
/// number from the end of the Actions runner name.
pub fn runner_name(machine: &str, random: u32) -> String {
    format!("{machine}-j{:07x}", random & 0x0fff_ffff)
}

/// The name an Actions runner's machine has on this Mac: the random part of the Actions runner's name, which is
/// what a vm-host allows (32 plain characters at most) whatever the Mac is called.
pub fn job_name(runner: &str) -> &str {
    runner.rsplit('-').next().unwrap_or(runner)
}

/// Names a machine's scale set for one repository's label set: the machine, a double dash (which machine names
/// never contain, so `mac-a` never claims the sets of `mac-a-2`), the labels for a person to read, and a hash of the
/// repository and the whole set, so that two repositories that ask for the same labels, and two sets whose labels
/// read the same, never share a name.
pub fn scale_set_name(machine: &str, repo: &str, set: &LabelSet) -> String {
    let parts: Vec<String> = set
        .labels()
        .iter()
        .filter(|l| !matches!(l.as_str(), POOL_LABEL | "linux" | "arm64"))
        .map(|l| slug(l, 0))
        .filter(|s| !s.is_empty())
        .collect();
    let mut name = format!("{machine}-");
    if !parts.is_empty() {
        name.push('-');
        name.push_str(&parts.join("-"));
    }
    if name.len() > 46 {
        name.truncate(46);
        name.truncate(name.trim_end_matches('-').len());
    }
    let mut hash = Sha256::new();
    hash.update(repo.to_lowercase().as_bytes());
    hash.update([0]);
    hash.update(set.key().as_bytes());
    let sum = hash.finalize();
    format!("{name}-{:02x}{:02x}{:02x}{:02x}", sum[0], sum[1], sum[2], sum[3])
}

/// Which repositories the Runner takes jobs from.
#[derive(Debug, Clone)]
pub struct ServePolicy {
    /// Serve only these `owner/name` repositories; empty serves every private repository the App can see.
    pub repos: Vec<String>,
    /// Public repositories to serve on purpose: their jobs can be a stranger's code.
    pub public_repos: Vec<String>,
    /// The repositories whose `cf-docker` jobs get a Docker daemon: private ones only, whatever else is listed.
    pub docker_repos: Vec<String>,
    /// The most Docker jobs at once ([`crate::machines::MachineConfig::docker_max_jobs`]).
    pub docker_max_jobs: usize,
    /// How many bytes jobs' caches may hold together; 0 keeps none.
    pub cache_bytes: u64,
    /// The host labels this host has ([`cf_workflows::is_host_label`]): a set that asks for others is left to
    /// the hosts that have them.
    pub host_labels: Vec<String>,
    /// The host labels it keeps itself for: when not empty, only a set that asks for one of them is served.
    pub only_labels: Vec<String>,
    /// Labels whose scale sets' jobs go first ([`crate::first`]): before every other job in line, with room for one
    /// machine of their size beyond the counts. Empty: none does.
    pub first_labels: Vec<String>,
    /// Whether this host serves the deploy sets (`cf-deploy`, `cf-deploy-4g`): every served repository gets them,
    /// whether its workflows name them or not. Off, no set that asks for a deploy label is served, named or not: a
    /// container host and a trusted host never serve one, since a deploy job holds deploy tokens and runs in a machine
    /// of its own on a shared host.
    pub deploy_sets: bool,
    /// A trusted host's rules (`cf_trusted`): it serves their repository alone, with no scale set but one Actions
    /// runner of the label `trusted` at a time, and its machines refuse every job the rules do not accept. None on a
    /// shared host.
    pub trusted: Option<cf_trusted::Policy>,
    /// The macOS settings (`cf-macos-gpu`): none on a host that runs no macOS job.
    pub macos: Option<cf_vmhost::macos::MacOsSettings>,
    /// Where Linux jobs' disks go when not in the state folder (`job_disk_dir`): while that folder is not ready, no
    /// Linux job is served.
    pub job_disks: Option<cf_vmhost::JobDisks>,
}

impl Default for ServePolicy {
    fn default() -> Self {
        ServePolicy {
            repos: Vec::new(),
            public_repos: Vec::new(),
            docker_repos: Vec::new(),
            docker_max_jobs: 1,
            cache_bytes: 0,
            host_labels: Vec::new(),
            only_labels: Vec::new(),
            first_labels: Vec::new(),
            deploy_sets: false,
            trusted: None,
            macos: None,
            job_disks: None,
        }
    }
}

impl ServePolicy {
    /// Whether the Runner takes jobs from a repository: an active one, private or listed as public, and in the
    /// list when there is one.
    pub fn serves(&self, repo: &Repo) -> bool {
        if repo.archived || repo.disabled {
            return false;
        }
        if let Some(trusted) = &self.trusted {
            // Whether it is public or private: its jobs are main's own, and the machines refuse every other.
            return trusted
                .repository()
                .is_ok_and(|name| name.eq_ignore_ascii_case(&repo.full_name));
        }
        if !repo.private && !listed(&self.public_repos, repo) {
            return false;
        }
        self.repos.is_empty() || listed(&self.repos, repo) || listed(&self.public_repos, repo)
    }

    /// Whether a repository's `cf-docker` jobs are served: on a shared host, one the Runner serves, private, and in
    /// [`ServePolicy::docker_repos`]. A public repository never is, even listed: anyone can open a pull request
    /// there, and a Docker job is the most a job can do on a machine.
    pub fn serves_docker(&self, repo: &Repo) -> bool {
        self.trusted.is_none() && repo.private && self.serves(repo) && listed(&self.docker_repos, repo)
    }

    /// Whether this host serves a label set: it has every host label the set asks for, and the set asks for one it
    /// keeps itself for, when it keeps any.
    pub fn serves_labels(&self, set: &LabelSet) -> bool {
        self.labels_refusal(set).is_none()
    }

    /// Why this host leaves a label set to others for its host labels, or none when it serves it
    /// ([`ServePolicy::serves_labels`]).
    pub fn labels_refusal(&self, set: &LabelSet) -> Option<&'static str> {
        if !self.deploy_sets
            && set
                .labels()
                .iter()
                .any(|label| cf_workflows::is_deploy_label(label))
        {
            return Some("this host serves no deploy jobs");
        }
        // Both lowercase: a LabelSet's and the config's own, which takes no other.
        if !set
            .host_labels()
            .all(|wanted| self.host_labels.iter().any(|label| label == wanted))
        {
            return Some("it asks for host labels this host does not have");
        }
        if !self.only_labels.is_empty()
            && !set
                .host_labels()
                .any(|wanted| self.only_labels.iter().any(|label| label == wanted))
        {
            return Some("it asks for none of the host labels this host is kept for");
        }
        None
    }
}

/// Whether a list of `owner/name` repositories names this one; GitHub's names ignore case.
fn listed(list: &[String], repo: &Repo) -> bool {
    list.iter().any(|name| name.eq_ignore_ascii_case(&repo.full_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn repo(name: &str, private: bool) -> Repo {
        Repo {
            id: 1,
            full_name: name.into(),
            pushed_at: None,
            html_url: String::new(),
            private,
            archived: false,
            disabled: false,
            default_branch: Some("main".into()),
        }
    }

    proptest! {
        #[test]
        fn a_runner_name_never_ends_in_a_number(random in any::<u32>()) {
            let name = runner_name("build-mac-2", random);
            let last = name.rsplit('-').next().unwrap();
            prop_assert!(name.starts_with("build-mac-2-j"));
            prop_assert_eq!(last.len(), 8);
            prop_assert!(last.chars().any(|c| !c.is_ascii_digit()));
            prop_assert!(name.len() <= 64);
        }

        #[test]
        fn a_slug_has_only_lowercase_letters_digits_and_inner_dashes(text in ".{0,80}", max in 0usize..40) {
            let s = slug(&text, max);
            prop_assert!(s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
            prop_assert!(!s.starts_with('-') && !s.ends_with('-') && !s.contains("--"));
            if max > 0 { prop_assert!(s.len() <= max); }
        }
    }

    #[test]
    fn runner_names_at_the_edges() {
        assert_eq!(runner_name("m", 0), "m-j0000000");
        assert_eq!(runner_name("m", u32::MAX), "m-jfffffff");
    }

    #[test]
    fn machine_names_come_from_host_names() {
        assert_eq!(machine_name("Build-Mac-2.local"), "build-mac-2");
        assert_eq!(machine_name("Ünïcode Host"), "n-code-host");
        assert_eq!(machine_name("...local"), "mac");
        assert_eq!(machine_name(""), "mac");
        assert_eq!(machine_name(&"a".repeat(100)).len(), 24);
    }

    #[test]
    fn scale_set_names_tell_sets_and_repositories_apart_and_machines_never_claim_each_others() {
        let plain = LabelSet::new(["self-hosted", "cf-2g"]);
        let other = LabelSet::new(["self-hosted", "cf-4g"]);
        let a = scale_set_name("mac-a", "org/app", &plain);
        assert!(a.starts_with("mac-a--cf-2g-"), "{a}");
        assert_ne!(a, scale_set_name("mac-a", "org/app", &other));
        assert_ne!(
            a,
            scale_set_name("mac-a", "org/shop", &plain),
            "two repositories that ask for the same labels"
        );
        assert_ne!(
            scale_set_name("mac-a", "org/a", &LabelSet::new(["self-hosted", "b"])),
            scale_set_name("mac-a", "org/a-b", &LabelSet::new(["self-hosted"])),
        );
        assert_ne!(a, scale_set_name("mac-a-2", "org/app", &plain));
        assert!(
            !scale_set_name("mac-a-2", "org/app", &plain).starts_with("mac-a--"),
            "mac-a must not claim the sets of mac-a-2"
        );
        assert_eq!(
            a,
            scale_set_name("mac-a", "Org/App", &LabelSet::new(["CF-2G", "Self-Hosted"])),
            "case and order do not matter"
        );
        let long = scale_set_name(
            &"m".repeat(24),
            "org/app",
            &LabelSet::new(["self-hosted", &"x".repeat(80)]),
        );
        assert!(long.len() <= 55, "{long}");
        assert!(long.starts_with(&format!("{}--x", "m".repeat(24))), "{long}");
    }

    #[test]
    fn only_private_repositories_in_the_list_are_served() {
        let open = ServePolicy::default();
        assert!(open.serves(&repo("org/app", true)));
        assert!(
            !open.serves(&repo("org/public", false)),
            "a public repository's jobs can be a stranger's code"
        );
        let mut archived = repo("org/old", true);
        archived.archived = true;
        assert!(!open.serves(&archived));
        let mut disabled = repo("org/off", true);
        disabled.disabled = true;
        assert!(!open.serves(&disabled));
        let listed = ServePolicy {
            repos: vec!["Org/App".into()],
            ..ServePolicy::default()
        };
        assert!(listed.serves(&repo("org/app", true)));
        assert!(!listed.serves(&repo("org/other", true)));
        let on_purpose = ServePolicy {
            public_repos: vec!["org/public".into()],
            ..ServePolicy::default()
        };
        assert!(on_purpose.serves(&repo("org/public", false)));
        assert!(on_purpose.serves(&repo("org/app", true)));
    }

    #[test]
    fn a_trusted_host_serves_its_one_repository_public_or_private_and_never_docker() {
        let trusted = ServePolicy {
            docker_repos: vec!["codefusion-cc/codefusion".into()],
            trusted: Some(cf_trusted::Policy::defaults()),
            ..ServePolicy::default()
        };
        for private in [true, false] {
            assert!(
                trusted.serves(&repo("Codefusion-cc/CodeFusion", private)),
                "{private}"
            );
            assert!(
                !trusted.serves_docker(&repo("codefusion-cc/codefusion", private)),
                "{private}"
            );
            assert!(
                !trusted.serves(&repo("codefusion-cc/other", private)),
                "{private}"
            );
            assert!(!trusted.serves(&repo("someone/codefusion", private)), "{private}");
        }
        let mut archived = repo("codefusion-cc/codefusion", true);
        archived.archived = true;
        assert!(!trusted.serves(&archived));
        let other = ServePolicy {
            trusted: Some(cf_trusted::Policy::new(
                serde_json::json!({ "repository": "org/app", "allow": {} }),
            )),
            ..ServePolicy::default()
        };
        assert!(
            other.serves(&repo("org/app", true)),
            "an empty allow-list still serves, to refuse"
        );
        assert!(!other.serves(&repo("codefusion-cc/codefusion", true)));
        let broken = ServePolicy {
            trusted: Some(cf_trusted::Policy::new(
                serde_json::json!({ "repository": "no-slash" }),
            )),
            ..ServePolicy::default()
        };
        assert!(!broken.serves(&repo("codefusion-cc/codefusion", true)));
        assert!(!broken.serves(&repo("no-slash", true)));
    }

    #[test]
    fn docker_is_for_listed_private_repositories_only() {
        let policy = ServePolicy {
            public_repos: vec!["org/public".into()],
            docker_repos: vec!["Org/Shop".into(), "org/public".into(), "org/gone".into()],
            ..ServePolicy::default()
        };
        assert!(policy.serves_docker(&repo("org/shop", true)), "listed, any case");
        assert!(
            !policy.serves_docker(&repo("org/app", true)),
            "served, not listed"
        );
        assert!(
            !policy.serves_docker(&repo("org/public", false)),
            "a public repository never gets Docker, even listed twice"
        );
        let mut archived = repo("org/gone", true);
        archived.archived = true;
        assert!(!policy.serves_docker(&archived), "listed but not served");
        let narrow = ServePolicy {
            repos: vec!["org/app".into()],
            docker_repos: vec!["org/shop".into()],
            ..ServePolicy::default()
        };
        assert!(
            !narrow.serves_docker(&repo("org/shop", true)),
            "listed for Docker, not served at all"
        );
        assert!(
            !ServePolicy::default().serves_docker(&repo("org/shop", true)),
            "no list, no Docker"
        );
        assert_eq!(ServePolicy::default().docker_max_jobs, 1);
    }

    #[test]
    fn a_set_with_host_labels_is_served_only_by_a_host_that_has_them_all() {
        let mac = ServePolicy {
            host_labels: vec!["cf-macos".into(), "cf-studio".into()],
            ..ServePolicy::default()
        };
        let set = |labels: &[&str]| LabelSet::new(labels);
        for labels in [
            &["cf-8g"][..],
            &["cf-8g", "cf-macos"],
            &["CF-8G", "CF-MACOS"],
            &["self-hosted", "cf-macos", "cf-studio"],
            &["cf-8g", "heyhubs"],
            &["cf-docker", "cf-macos"],
        ] {
            assert!(mac.serves_labels(&set(labels)), "{labels:?}");
        }
        for labels in [
            &["cf-8g", "cf-linux"][..],
            &["cf-8g", "cf-macos", "cf-linux"],
            &["cf-8g", "cf-spare"],
        ] {
            assert!(!mac.serves_labels(&set(labels)), "{labels:?}");
        }
        // A host with no labels serves only the sets that ask for none.
        assert!(ServePolicy::default().serves_labels(&set(&["cf-8g"])));
        assert!(!ServePolicy::default().serves_labels(&set(&["cf-8g", "cf-macos"])));
    }

    #[test]
    fn a_host_that_keeps_itself_for_a_label_serves_only_the_sets_that_ask_for_it() {
        let ops = ServePolicy {
            host_labels: vec!["cf-linux".into(), "cf-ops".into()],
            only_labels: vec!["cf-ops".into()],
            ..ServePolicy::default()
        };
        let set = |labels: &[&str]| LabelSet::new(labels);
        for labels in [
            &["cf-2g", "cf-ops"][..],
            &["CF-2G", "CF-OPS"],
            &["cf-4g", "cf-linux", "cf-ops"],
            &["self-hosted", "cf-ops"],
        ] {
            assert!(ops.serves_labels(&set(labels)), "{labels:?}");
        }
        for labels in [
            &["cf-2g"][..],
            &["self-hosted"],
            &["cf-2g", "self-hosted"],
            &["cf-2g", "cf-linux"],
            &["cf-docker"],
            &["cf-2g", "cf-ops", "cf-macos"],
        ] {
            assert!(!ops.serves_labels(&set(labels)), "{labels:?}");
        }
        assert_eq!(
            ops.labels_refusal(&set(&["cf-2g"])),
            Some("it asks for none of the host labels this host is kept for")
        );
        assert_eq!(
            ops.labels_refusal(&set(&["cf-2g", "cf-ops", "cf-macos"])),
            Some("it asks for host labels this host does not have")
        );
    }
}
