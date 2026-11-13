//! The read and edit side of the GitHub relay driver: object reads with their comments, patches, comment edits and
//! deletions, the marker search and the maintainer lookup (the rest of the `RouterForge` trait).
//!
//! Same discipline as the write side: typed methods only, no route or verb from outside, and a status is reported as
//! [`Error::Http`] so the caller can tell a definitive 404/410 (the object is gone) from a refusal or an outage.
//! The reads here turn exactly 404 and 410 into `None`/`true`; nothing else does.

use crate::relay::{api, Error, GithubRelay, Repo, Result};
use cfrg::relay::{
    forge::parse_rfc3339,
    merge::Patch,
    model::{Actor, CommentState, IssueState, ObjectState, Snap},
};
use serde::{Deserialize, Serialize};

/// Comment pages read per object (100 each); more than this is an error, never a silent cut.
pub const MAX_COMMENT_PAGES: u32 = 10;
/// Pages (100 each, newest first) the marker search looks at.
pub const MARKER_SEARCH_PAGES: u32 = 2;

#[derive(Deserialize)]
struct RawUser {
    id: u64,
    login: String,
}
#[derive(Deserialize)]
struct RawLabel {
    name: String,
}
#[derive(Deserialize)]
struct RawIssue {
    number: u64,
    html_url: String,
    user: RawUser,
    title: String,
    body: Option<String>,
    state: String,
    #[serde(default)]
    labels: Vec<RawLabel>,
    #[serde(default)]
    assignees: Vec<RawUser>,
    updated_at: String,
    node_id: String,
    pull_request: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct RawComment {
    id: u64,
    html_url: String,
    body: Option<String>,
    user: RawUser,
    created_at: String,
}
#[derive(Deserialize)]
struct RawRepo {
    id: u64,
}
#[derive(Deserialize)]
struct RawPermission {
    #[serde(default)]
    role_name: String,
    #[serde(default)]
    permission: String,
}
#[derive(Deserialize)]
struct Ignored {}

#[derive(Serialize)]
struct EditBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
}
#[derive(Serialize)]
struct BodyOnly<'a> {
    body: &'a str,
}
#[derive(Serialize)]
struct Assignees<'a> {
    assignees: &'a [String],
}

fn state_of(raw: &RawIssue) -> IssueState {
    if raw.state == "closed" {
        IssueState::Closed
    } else {
        IssueState::Open
    }
}

fn object_of(raw: RawIssue, comments: Vec<CommentState>) -> ObjectState {
    ObjectState {
        number: raw.number,
        url: raw.html_url.clone(),
        author: Actor {
            id: raw.user.id.to_string(),
            login: raw.user.login.clone(),
        },
        snap: Snap {
            title: raw.title.clone(),
            body: raw.body.clone().unwrap_or_default(),
            state: Some(state_of(&raw)),
            labels: raw.labels.iter().map(|l| l.name.clone()).collect(),
            assignees: raw.assignees.iter().map(|u| u.login.clone()).collect(),
        },
        // GitHub has no confidential issues.
        confidential: false,
        comments,
        updated_at: parse_rfc3339(&raw.updated_at),
    }
}

/// Percent-encodes one path segment (a label name or a login).
fn seg(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn gone(e: &Error) -> bool {
    matches!(e.status(), Some(404 | 410))
}

impl GithubRelay {
    async fn issue_raw(&self, repo: &Repo, number: u64) -> Result<Option<RawIssue>> {
        match self
            .crab_for(repo)
            .await?
            .get::<RawIssue, _, _>(format!("{}/issues/{number}", repo.path()), None::<&()>)
            .await
            .map_err(api)
        {
            Ok(raw) => Ok(Some(raw)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// One issue with all its comments in creation order; `None` only on a definitive 404/410. A pull request
    /// answered under an issue number is an `Http` 422-style rejection, never `None`.
    pub async fn issue_read(&self, repo: &Repo, number: u64) -> Result<Option<ObjectState>> {
        self.conversation(repo, number, false).await
    }

    /// A pull request's title, text, author and comments (the issue side of the number); an issue answered under
    /// a pull request number is the same kind of rejection.
    pub async fn pull_conversation(&self, repo: &Repo, number: u64) -> Result<Option<ObjectState>> {
        self.conversation(repo, number, true).await
    }

    async fn conversation(
        &self,
        repo: &Repo,
        number: u64,
        pull: bool,
    ) -> Result<Option<ObjectState>> {
        let Some(raw) = self.issue_raw(repo, number).await? else {
            return Ok(None);
        };
        if raw.pull_request.is_some() != pull {
            return Err(Error::Http {
                status: 422,
                message: format!(
                    "#{number} is {}a pull request",
                    if pull { "not " } else { "" }
                ),
            });
        }
        let mut comments = Vec::new();
        for page in 1..=MAX_COMMENT_PAGES {
            let batch: Vec<RawComment> = match self
                .crab_for(repo)
                .await?
                .get(
                    format!("{}/issues/{number}/comments", repo.path()),
                    Some(&[("per_page", "100".to_string()), ("page", page.to_string())]),
                )
                .await
                .map_err(api)
            {
                Ok(b) => b,
                // The issue vanished between the two reads.
                Err(e) if gone(&e) => return Ok(None),
                Err(e) => return Err(e),
            };
            let last = batch.len() < 100;
            comments.extend(batch.into_iter().map(|c| CommentState {
                id: c.id,
                url: c.html_url,
                body: c.body.unwrap_or_default(),
                author: Actor {
                    id: c.user.id.to_string(),
                    login: c.user.login,
                },
                created_at: parse_rfc3339(&c.created_at),
            }));
            if last {
                return Ok(Some(object_of(raw, comments)));
            }
        }
        Err(Error::Api(format!(
            "issue #{number} has more than {} comments",
            MAX_COMMENT_PAGES * 100
        )))
    }

    /// The newest issues (open and closed, no pull requests, no comments), for the marker search.
    pub async fn issues_recent(&self, repo: &Repo) -> Result<Vec<ObjectState>> {
        let mut out = Vec::new();
        for page in 1..=MARKER_SEARCH_PAGES {
            let batch: Vec<RawIssue> = self
                .crab_for(repo)
                .await?
                .get(
                    format!("{}/issues", repo.path()),
                    Some(&[
                        ("state", "all".to_string()),
                        ("sort", "created".to_string()),
                        ("direction", "desc".to_string()),
                        ("per_page", "100".to_string()),
                        ("page", page.to_string()),
                    ]),
                )
                .await
                .map_err(api)?;
            let last = batch.len() < 100;
            out.extend(
                batch
                    .into_iter()
                    .filter(|i| i.pull_request.is_none())
                    .map(|i| object_of(i, Vec::new())),
            );
            if last {
                break;
            }
        }
        Ok(out)
    }

    /// Applies a patch: title, body and state in one `PATCH`, then labels and assignees.
    pub async fn issue_edit(&self, repo: &Repo, number: u64, patch: &Patch) -> Result<()> {
        if patch.title.is_some() || patch.body.is_some() || patch.state.is_some() {
            let body = EditBody {
                title: patch.title.as_deref(),
                body: patch.body.as_deref(),
                state: patch.state.map(|s| match s {
                    IssueState::Open => "open",
                    IssueState::Closed => "closed",
                }),
            };
            let _: Ignored = self
                .crab_for(repo)
                .await?
                .patch(format!("{}/issues/{number}", repo.path()), Some(&body))
                .await
                .map_err(api)?;
        }
        if !patch.labels_add.is_empty() {
            let labels: Vec<String> = patch.labels_add.iter().cloned().collect();
            self.labels_add(repo, number, &labels).await?;
        }
        for label in &patch.labels_remove {
            // An absent label is already removed.
            match self
                .delete_ok(
                    repo,
                    &format!("{}/issues/{number}/labels/{}", repo.path(), seg(label)),
                )
                .await
            {
                Ok(_) => {}
                Err(e) => return Err(e),
            }
        }
        if !patch.assignees_add.is_empty() {
            let who: Vec<String> = patch.assignees_add.iter().cloned().collect();
            let _: serde_json::Value = self
                .crab_for(repo)
                .await?
                .post(
                    format!("{}/issues/{number}/assignees", repo.path()),
                    Some(&Assignees { assignees: &who }),
                )
                .await
                .map_err(api)?;
        }
        if !patch.assignees_remove.is_empty() {
            let who: Vec<String> = patch.assignees_remove.iter().cloned().collect();
            let route = format!("{}/issues/{number}/assignees", repo.path());
            let uri = self.crab_uri(&route)?;
            let resp = self
                .crab_for(repo)
                .await?
                ._delete(uri, Some(&Assignees { assignees: &who }))
                .await
                .map_err(api)?;
            octocrab::map_github_error(resp).await.map_err(api)?;
        }
        Ok(())
    }

    pub async fn comment_edit(&self, repo: &Repo, id: u64, body: &str) -> Result<()> {
        let _: Ignored = self
            .crab_for(repo)
            .await?
            .patch(
                format!("{}/issues/comments/{id}", repo.path()),
                Some(&BodyOnly { body }),
            )
            .await
            .map_err(api)?;
        Ok(())
    }

    /// `true` when the comment is deleted or was already gone (404/410).
    pub async fn comment_delete(&self, repo: &Repo, id: u64) -> Result<bool> {
        self.delete_ok(repo, &format!("{}/issues/comments/{id}", repo.path()))
            .await
    }

    /// Deletes an issue through the GraphQL `deleteIssue` mutation (REST cannot). `true` when it is deleted or was
    /// already gone. The App needs admin rights for this; without them GitHub says no and the error is passed up.
    pub async fn issue_delete(&self, repo: &Repo, number: u64) -> Result<bool> {
        let Some(raw) = self.issue_raw(repo, number).await? else {
            return Ok(true);
        };
        let payload = serde_json::json!({
            "query": "mutation($id: ID!) { deleteIssue(input: {issueId: $id}) { clientMutationId } }",
            "variables": { "id": raw.node_id },
        });
        match self
            .crab_for(repo)
            .await?
            .graphql::<serde_json::Value>(&payload)
            .await
        {
            Ok(_) => Ok(true),
            Err(octocrab::Error::Graphql { source, .. }) => {
                let text = source.to_string();
                if text.contains("NOT_FOUND") {
                    Ok(true)
                } else {
                    Err(Error::Http {
                        status: 403,
                        message: format!("deleteIssue: {text}"),
                    })
                }
            }
            Err(e) => Err(api(e)),
        }
    }

    /// Is `login` an admin or maintainer of the repository? A 404 (not a collaborator) is `false`.
    pub async fn is_maintainer(&self, repo: &Repo, login: &str) -> Result<bool> {
        match self
            .crab_for(repo)
            .await?
            .get::<RawPermission, _, _>(
                format!("{}/collaborators/{}/permission", repo.path(), seg(login)),
                None::<&()>,
            )
            .await
            .map_err(api)
        {
            Ok(p) => Ok(matches!(p.role_name.as_str(), "admin" | "maintain")
                || (p.role_name.is_empty() && p.permission == "admin")),
            Err(e) if gone(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The immutable repository id of a path, `None` on a definitive 404/410.
    pub async fn repo_id(&self, repo: &Repo) -> Result<Option<u64>> {
        match self
            .crab_for(repo)
            .await?
            .get::<RawRepo, _, _>(repo.path(), None::<&()>)
            .await
            .map_err(api)
        {
            Ok(r) => Ok(Some(r.id)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn crab_uri(&self, route: &str) -> Result<String> {
        // Same base as every other call: `base_uri` plus the route.
        Ok(format!("{}{route}", self.base))
    }

    /// `DELETE` where a 404/410 means "already gone": `true` for either outcome of success.
    async fn delete_ok(&self, repo: &Repo, route: &str) -> Result<bool> {
        let uri = self.crab_uri(route)?;
        let resp = self
            .crab_for(repo)
            .await?
            ._delete(uri, None::<&()>)
            .await
            .map_err(api)?;
        match octocrab::map_github_error(resp).await.map_err(api) {
            Ok(_) => Ok(true),
            Err(e) if gone(&e) => Ok(true),
            Err(e) => Err(e),
        }
    }
}

/// A pull request as the head flow needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullInfo {
    pub number: u64,
    pub html_url: String,
    /// `open` or `closed`.
    pub state: String,
    pub merged: bool,
    pub head_sha: String,
    /// The source branch name.
    pub head_ref: String,
    /// The base branch name.
    pub base_ref: String,
}

#[derive(Deserialize)]
struct RawHead {
    sha: String,
    #[serde(rename = "ref", default)]
    r#ref: String,
}
#[derive(Deserialize)]
struct RawBase {
    #[serde(rename = "ref", default)]
    r#ref: String,
}
#[derive(Deserialize)]
struct RawPull {
    number: u64,
    html_url: String,
    state: String,
    #[serde(default)]
    merged: bool,
    head: RawHead,
    base: Option<RawBase>,
}

impl GithubRelay {
    /// One pull request: state, merged flag and head sha; `None` on a definitive 404/410.
    pub async fn pull_read(&self, repo: &Repo, number: u64) -> Result<Option<PullInfo>> {
        match self
            .crab_for(repo)
            .await?
            .get::<RawPull, _, _>(format!("{}/pulls/{number}", repo.path()), None::<&()>)
            .await
            .map_err(api)
        {
            Ok(p) => Ok(Some(PullInfo {
                number: p.number,
                html_url: p.html_url,
                state: p.state,
                merged: p.merged,
                head_sha: p.head.sha,
                head_ref: p.head.r#ref,
                base_ref: p.base.map(|b| b.r#ref).unwrap_or_default(),
            })),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl GithubRelay {
    /// The pull requests (any state, newest first) whose head is `owner:branch` inside the same repository.
    pub async fn pulls_from_branch(&self, repo: &Repo, branch: &str) -> Result<Vec<PullInfo>> {
        crate::relay::check_ref_part(branch)?;
        let owner = repo.path();
        let owner = owner.trim_start_matches("/repos/");
        let owner = owner.split('/').next().unwrap_or("");
        let raw: Vec<RawPull> = self
            .crab_for(repo)
            .await?
            .get(
                format!("{}/pulls", repo.path()),
                Some(&[
                    ("state", "all".to_string()),
                    ("sort", "created".to_string()),
                    ("direction", "desc".to_string()),
                    ("per_page", "10".to_string()),
                    ("head", format!("{owner}:{branch}")),
                ]),
            )
            .await
            .map_err(api)?;
        Ok(raw
            .into_iter()
            .map(|p| PullInfo {
                number: p.number,
                html_url: p.html_url,
                state: p.state,
                merged: p.merged,
                head_sha: p.head.sha,
                head_ref: p.head.r#ref,
                base_ref: p.base.map(|b| b.r#ref).unwrap_or_default(),
            })
            .collect())
    }

    /// `true` when the branch is deleted or was already gone (404/410, or 422 for a ref that does not exist).
    pub async fn branch_delete(&self, repo: &Repo, branch: &str) -> Result<bool> {
        crate::relay::check_ref_part(branch)?;
        let route = format!("{}/git/refs/heads/{branch}", repo.path());
        let uri = self.crab_uri(&route)?;
        let resp = self
            .crab_for(repo)
            .await?
            ._delete(uri, None::<&()>)
            .await
            .map_err(api)?;
        match octocrab::map_github_error(resp).await.map_err(api) {
            Ok(_) => Ok(true),
            Err(e) if gone(&e) || e.status() == Some(422) => Ok(true),
            Err(e) => Err(e),
        }
    }
}
