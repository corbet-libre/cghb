//! Typed write capabilities for the relay, through GitHub App authentication.
//!
//! The GitHub App `relay-bot` holds Metadata read, Contents write, Issues
//! write and Pull requests write and nothing else (Bridge design, section 8).
//! [`octocrab`] mints and refreshes the installation token (JWT, then
//! `POST /app/installations/{id}/access_tokens`); this module only exposes the
//! operations the relay needs. There is deliberately no public method that
//! takes a route, a verb or a free-form body.
//!
//! The API is async (octocrab is); a sync caller wraps it in a runtime.

use std::fmt;

use octocrab::models::{AppId, InstallationId};
use octocrab::Octocrab;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

/// Prefix of every branch the relay creates on a GitHub copy.
pub const RELAY_BRANCH_PREFIX: &str = "cforge/";

/// The message of a 404 for a repository that does not exist while the App IS installed on its owner.
pub const REPOSITORY_ABSENT: &str = "repository not found (the App is installed on the owner)";
/// The message of a 404 for an owner that does not have the App installed.
pub const APP_NOT_INSTALLED: &str = "the GitHub App is not installed on the owner";

/// Errors of the relay driver.
#[derive(Debug)]
pub enum Error {
    /// An argument failed validation before any request was made.
    Invalid(String),
    /// The request failed before or without an HTTP answer. The text never contains a credential.
    Api(String),
    /// GitHub answered with this status. The text never contains a credential.
    Http { status: u16, message: String },
}

impl Error {
    /// The HTTP status of the answer, when there was one.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Invalid(m) => write!(f, "invalid argument: {m}"),
            Error::Api(m) => write!(f, "github api: {m}"),
            Error::Http { status, message } => write!(f, "github api: {message} ({status})"),
        }
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn api(e: octocrab::Error) -> Error {
    // Only the variant's own message: never the request headers.
    match &e {
        octocrab::Error::GitHub { source, .. } => Error::Http {
            status: source.status_code.as_u16(),
            message: source.message.clone(),
        },
        other => Error::Api(other.to_string()),
    }
}

/// A string that never prints itself.
#[derive(Clone)]
pub struct Redacted(String);
impl Redacted {
    pub fn new(value: impl Into<String>) -> Self {
        Redacted(value.into())
    }

    /// The value, for the one caller that must hand it to a git push. Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Redacted(..)")
    }
}

/// App identity: app id and the PEM private key. The installation is resolved per repository owner (the App is installed in many organisations).
#[derive(Clone, Debug)]
pub struct AppCredentials {
    pub app_id: u64,
    pub private_key_pem: Redacted,
}

/// `owner/name`, validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    owner: String,
    name: String,
}

impl Repo {
    pub fn parse(full: &str) -> Result<Self> {
        let ok = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        match full.split_once('/') {
            Some((o, n)) if ok(o) && ok(n) => Ok(Repo {
                owner: o.into(),
                name: n.into(),
            }),
            _ => Err(Error::Invalid(format!("repository `{full}`"))),
        }
    }
    pub(crate) fn path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Created {
    pub number: u64,
    pub html_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CommentRef {
    pub id: u64,
    pub html_url: String,
}

#[derive(Deserialize)]
struct RefObject {
    sha: String,
}
#[derive(Deserialize)]
struct RefBody {
    object: RefObject,
}
#[derive(Deserialize)]
struct Ignored {}

#[derive(Serialize)]
struct IssueBody<'a> {
    title: &'a str,
    body: &'a str,
    labels: &'a [String],
}
#[derive(Serialize)]
struct CommentBody<'a> {
    body: &'a str,
}
#[derive(Serialize)]
struct LabelsBody<'a> {
    labels: &'a [String],
}
#[derive(Serialize)]
struct StateBody {
    state: &'static str,
}
#[derive(Serialize)]
struct RefCreate<'a> {
    #[serde(rename = "ref")]
    name: String,
    sha: &'a str,
}
#[derive(Serialize)]
struct PullBody<'a> {
    title: &'a str,
    head: &'a str,
    base: &'a str,
    body: &'a str,
}

/// The relay's GitHub driver.
pub struct GithubRelay {
    /// Authenticated as the App itself (JWT): only used to resolve installations.
    app: Octocrab,
    /// Installation clients by repository owner, resolved on first use (`GET /repos/{owner}/{repo}/installation`), kept in memory.
    installations: Mutex<HashMap<String, Octocrab>>,
    pub(crate) base: String,
}

impl fmt::Debug for GithubRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GithubRelay(..)")
    }
}

impl GithubRelay {
    /// Authenticates as the App. `base_uri` is `https://api.github.com` except in tests. The installation of each
    /// repository owner is resolved on first use and cached in memory: no installation id is configured anywhere.
    pub fn new(creds: &AppCredentials, base_uri: &str) -> Result<Self> {
        let app = Octocrab::builder()
            .base_uri(base_uri)
            .map_err(api)?
            .app_from_rsa_pem(AppId(creds.app_id), creds.private_key_pem.0.as_bytes())
            .map_err(api)?
            .build()
            .map_err(api)?;
        Ok(GithubRelay {
            app,
            installations: Mutex::new(HashMap::new()),
            base: base_uri.trim_end_matches('/').to_owned(),
        })
    }

    /// The client of the App installation that covers `repo`'s owner (resolved once per owner).
    pub(crate) async fn crab_for(&self, repo: &Repo) -> Result<Octocrab> {
        #[derive(Deserialize)]
        struct Inst {
            id: u64,
        }
        if let Some(c) = self
            .installations
            .lock()
            .expect("installation cache")
            .get(&repo.owner)
        {
            return Ok(c.clone());
        }
        let inst: Inst = match self
            .app
            .get(format!("{}/installation", repo.path()), None::<&()>)
            .await
        {
            Ok(inst) => inst,
            Err(e) => {
                let e = api(e);
                if e.status() != Some(404) {
                    return Err(e);
                }
                // GitHub answers 404 for a repository that does not exist AND for an owner without the App. The
                // owner-level lookup tells them apart: an installed owner means the repository is absent.
                let owner = &repo.owner;
                let mut installed = false;
                for kind in ["orgs", "users"] {
                    let probe: std::result::Result<Inst, _> = self
                        .app
                        .get(format!("/{kind}/{owner}/installation"), None::<&()>)
                        .await;
                    if probe.is_ok() {
                        installed = true;
                        break;
                    }
                }
                return Err(Error::Http {
                    status: 404,
                    message: if installed {
                        REPOSITORY_ABSENT
                    } else {
                        APP_NOT_INSTALLED
                    }
                    .into(),
                });
            }
        };
        let crab = self
            .app
            .installation(InstallationId(inst.id))
            .map_err(api)?;
        self.installations
            .lock()
            .expect("installation cache")
            .insert(repo.owner.clone(), crab.clone());
        Ok(crab)
    }

    /// The installation access token for `repo`'s owner (valid about one hour; octocrab caches and renews it). For `git push`
    /// over HTTPS: the only holder of the App key stays this driver.
    pub async fn installation_token(&self, repo: &Repo) -> Result<Redacted> {
        use secrecy::ExposeSecret;
        let t = self
            .crab_for(repo)
            .await?
            .installation_token()
            .await
            .map_err(api)?;
        Ok(Redacted::new(t.expose_secret()))
    }

    /// Metadata read: the commit a branch points at.
    pub async fn branch_head(&self, repo: &Repo, branch: &str) -> Result<String> {
        check_ref_part(branch)?;
        let r: RefBody = self
            .crab_for(repo)
            .await?
            .get(
                format!("{}/git/ref/heads/{branch}", repo.path()),
                None::<&()>,
            )
            .await
            .map_err(api)?;
        Ok(r.object.sha)
    }

    /// Contents write: a new `cforge/...` branch at `sha`.
    pub async fn branch_create(&self, repo: &Repo, branch: &str, sha: &str) -> Result<()> {
        check_ref_part(branch)?;
        if !branch.starts_with(RELAY_BRANCH_PREFIX) {
            return Err(Error::Invalid(format!(
                "relay branches start with `{RELAY_BRANCH_PREFIX}`"
            )));
        }
        let body = RefCreate {
            name: format!("refs/heads/{branch}"),
            sha,
        };
        let _: Ignored = self
            .crab_for(repo)
            .await?
            .post(format!("{}/git/refs", repo.path()), Some(&body))
            .await
            .map_err(api)?;
        Ok(())
    }

    pub async fn issue_create(
        &self,
        repo: &Repo,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<Created> {
        self.crab_for(repo)
            .await?
            .post(
                format!("{}/issues", repo.path()),
                Some(&IssueBody {
                    title,
                    body,
                    labels,
                }),
            )
            .await
            .map_err(api)
    }

    pub async fn comment(&self, repo: &Repo, number: u64, body: &str) -> Result<CommentRef> {
        self.crab_for(repo)
            .await?
            .post(
                format!("{}/issues/{number}/comments", repo.path()),
                Some(&CommentBody { body }),
            )
            .await
            .map_err(api)
    }

    pub async fn labels_add(&self, repo: &Repo, number: u64, labels: &[String]) -> Result<()> {
        let _: serde_json::Value = self
            .crab_for(repo)
            .await?
            .post(
                format!("{}/issues/{number}/labels", repo.path()),
                Some(&LabelsBody { labels }),
            )
            .await
            .map_err(api)?;
        Ok(())
    }

    pub async fn issue_close(&self, repo: &Repo, number: u64) -> Result<()> {
        let _: Ignored = self
            .crab_for(repo)
            .await?
            .patch(
                format!("{}/issues/{number}", repo.path()),
                Some(&StateBody { state: "closed" }),
            )
            .await
            .map_err(api)?;
        Ok(())
    }

    pub async fn pull_open(
        &self,
        repo: &Repo,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<Created> {
        check_ref_part(base)?;
        self.crab_for(repo)
            .await?
            .post(
                format!("{}/pulls", repo.path()),
                Some(&PullBody {
                    title,
                    head,
                    base,
                    body,
                }),
            )
            .await
            .map_err(api)
    }

    pub async fn pull_close(&self, repo: &Repo, number: u64) -> Result<()> {
        let _: Ignored = self
            .crab_for(repo)
            .await?
            .patch(
                format!("{}/pulls/{number}", repo.path()),
                Some(&StateBody { state: "closed" }),
            )
            .await
            .map_err(api)?;
        Ok(())
    }
}

pub(crate) fn check_ref_part(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !name.contains("..")
        && !name.contains("//")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!("ref name `{name}`")))
    }
}
