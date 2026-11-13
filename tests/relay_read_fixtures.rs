//! Recorded-fixture tests for the read and edit side of the GitHub relay driver (GitHub's documented response
//! shapes; no live call was made).

use cfrg::relay::{merge::Patch, model::IssueState};
use cghb::relay::{AppCredentials, Error, GithubRelay, Redacted, Repo};
use serde_json::json;
use wiremock::matchers::{body_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = include_str!("fixtures/test-app-key.pem");

fn fx(name: &str) -> serde_json::Value {
    let p = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

async fn server() -> (MockServer, GithubRelay, Repo) {
    let s = MockServer::start().await;
    // The installation is resolved from the repository owner with the App JWT; no installation id is configured.
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 7 })))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/7/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(fx("access_token.json")))
        .mount(&s)
        .await;
    let creds = AppCredentials {
        app_id: 99,
        private_key_pem: Redacted::new(KEY),
    };
    let relay = GithubRelay::new(&creds, &s.uri()).unwrap();
    (s, relay, Repo::parse("example-labs/demo").unwrap())
}

fn status(code: u16, f: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(fx(f))
}

const ISSUE: &str = "/repos/example-labs/demo/issues/42";

#[tokio::test]
async fn read_returns_the_object_with_its_comments() {
    let (s, r, repo) = server().await;
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(status(200, "issue_get.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{ISSUE}/comments")))
        .respond_with(status(200, "issue_comments.json"))
        .mount(&s)
        .await;
    let o = r.issue_read(&repo, 42).await.unwrap().expect("found");
    assert_eq!(
        (o.number, o.author.id.as_str(), o.author.login.as_str()),
        (42, "1001", "octocat")
    );
    assert_eq!(o.snap.state, Some(IssueState::Closed));
    assert_eq!(o.snap.labels.len(), 2);
    assert!(o.snap.assignees.contains("hubot"));
    assert_eq!(o.updated_at, 1_794_562_200);
    assert_eq!(
        o.comments.iter().map(|c| c.id).collect::<Vec<_>>(),
        [501, 502]
    );
    assert_eq!(o.comments[1].body, "", "a null body is empty");
    assert_eq!(o.comments[1].author.id, "77");
}

#[tokio::test]
async fn only_a_definitive_404_or_410_is_gone() {
    for (code, gone) in [
        (404, true),
        (410, true),
        (403, false),
        (500, false),
        (429, false),
    ] {
        let (s, r, repo) = server().await;
        Mock::given(method("GET"))
            .and(path(ISSUE))
            .respond_with(ResponseTemplate::new(code).set_body_json(json!({"message": "x"})))
            .mount(&s)
            .await;
        let got = r.issue_read(&repo, 42).await;
        if gone {
            assert!(matches!(got, Ok(None)), "{code}");
        } else {
            assert_eq!(
                got.unwrap_err().status(),
                Some(code),
                "{code} must stay an error"
            );
        }
    }
}

#[tokio::test]
async fn a_pull_request_is_not_an_issue() {
    let (s, r, repo) = server().await;
    let mut pr = fx("issue_get.json");
    pr["pull_request"] = json!({"url": "x"});
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(ResponseTemplate::new(200).set_body_json(pr))
        .mount(&s)
        .await;
    assert!(r.issue_read(&repo, 42).await.is_err());
}

#[tokio::test]
async fn edit_patches_state_title_labels_and_assignees() {
    let (s, r, repo) = server().await;
    Mock::given(method("PATCH"))
        .and(path(ISSUE))
        .and(body_json(json!({"title": "New", "state": "open"})))
        .respond_with(status(200, "issue_create.json"))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{ISSUE}/labels")))
        .and(body_json(json!({"labels": ["bug"]})))
        .respond_with(status(200, "labels_add.json"))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("{ISSUE}/labels/needs%20info")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{ISSUE}/assignees")))
        .and(body_json(json!({"assignees": ["hubot"]})))
        .respond_with(status(201, "issue_create.json"))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("{ISSUE}/assignees")))
        .and(body_json(json!({"assignees": ["octocat"]})))
        .respond_with(status(200, "issue_create.json"))
        .expect(1)
        .mount(&s)
        .await;
    let patch = Patch {
        title: Some("New".into()),
        state: Some(IssueState::Open),
        labels_add: ["bug".to_string()].into(),
        labels_remove: ["needs info".to_string()].into(),
        assignees_add: ["hubot".to_string()].into(),
        assignees_remove: ["octocat".to_string()].into(),
        ..Default::default()
    };
    r.issue_edit(&repo, 42, &patch).await.unwrap();
}

#[tokio::test]
async fn comment_edit_and_delete() {
    let (s, r, repo) = server().await;
    Mock::given(method("PATCH"))
        .and(path("/repos/example-labs/demo/issues/comments/501"))
        .and(body_json(json!({"body": "edited"})))
        .respond_with(status(200, "comment_create.json"))
        .expect(1)
        .mount(&s)
        .await;
    r.comment_edit(&repo, 501, "edited").await.unwrap();
    Mock::given(method("DELETE"))
        .and(path("/repos/example-labs/demo/issues/comments/501"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/example-labs/demo/issues/comments/502"))
        .respond_with(status(404, "error_404.json"))
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/example-labs/demo/issues/comments/503"))
        .respond_with(status(403, "error_403.json"))
        .mount(&s)
        .await;
    assert!(r.comment_delete(&repo, 501).await.unwrap());
    assert!(
        r.comment_delete(&repo, 502).await.unwrap(),
        "already gone counts as deleted"
    );
    assert_eq!(
        r.comment_delete(&repo, 503).await.unwrap_err().status(),
        Some(403)
    );
}

#[tokio::test]
async fn issue_delete_uses_the_node_id_and_treats_a_missing_issue_as_deleted() {
    let (s, r, repo) = server().await;
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(status(200, "issue_get.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/issues/9"))
        .respond_with(status(404, "error_404.json"))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(wiremock::matchers::body_string_contains("I_kwDOFIXTURE"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"deleteIssue": {"clientMutationId": null}}})),
        )
        .expect(1)
        .mount(&s)
        .await;
    assert!(r.issue_delete(&repo, 42).await.unwrap());
    assert!(r.issue_delete(&repo, 9).await.unwrap());
}

#[tokio::test]
async fn recent_issues_skip_pull_requests_and_find_the_marker() {
    let (s, r, repo) = server().await;
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/issues"))
        .and(query_param("state", "all"))
        .and(query_param("sort", "created"))
        .respond_with(status(200, "issues_recent.json"))
        .mount(&s)
        .await;
    let found = r.issues_recent(&repo).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].number, found[0].author.id.as_str()), (44, "77"));
    assert!(cfrg::relay::forge::has_marker_line(
        &found[0].snap.body,
        "<!-- cforge:marker -->"
    ));
}

#[tokio::test]
async fn maintainer_lookup_and_repo_id() {
    let (s, r, repo) = server().await;
    for (user, file) in [
        ("octocat", "permission_maintain.json"),
        ("hubot", "permission_write.json"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/repos/example-labs/demo/collaborators/{user}/permission"
            )))
            .respond_with(status(200, file))
            .mount(&s)
            .await;
    }
    Mock::given(method("GET"))
        .and(path(
            "/repos/example-labs/demo/collaborators/stranger/permission",
        ))
        .respond_with(status(404, "error_404.json"))
        .mount(&s)
        .await;
    assert!(r.is_maintainer(&repo, "octocat").await.unwrap());
    assert!(!r.is_maintainer(&repo, "hubot").await.unwrap());
    assert!(!r.is_maintainer(&repo, "stranger").await.unwrap());
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo"))
        .respond_with(status(200, "repo_get.json"))
        .mount(&s)
        .await;
    assert_eq!(r.repo_id(&repo).await.unwrap(), Some(987_654));
    let other = Repo::parse("example-labs/ghost").unwrap();
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/ghost"))
        .respond_with(status(404, "error_404.json"))
        .mount(&s)
        .await;
    assert_eq!(r.repo_id(&other).await.unwrap(), None);
}

#[tokio::test]
async fn errors_never_show_a_credential() {
    let (s, r, repo) = server().await;
    Mock::given(method("GET"))
        .and(path(ISSUE))
        .respond_with(status(403, "error_403.json"))
        .mount(&s)
        .await;
    let e: Error = r.issue_read(&repo, 42).await.unwrap_err();
    let shown = format!("{e} {e:?} {r:?}");
    assert!(!shown.contains("BEGIN") && !shown.contains("eyJ") && !shown.contains("ghs_"));
}

#[tokio::test]
async fn pull_read_reports_state_merged_and_head() {
    let (s, r, repo) = server().await;
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/pulls/43"))
        .respond_with(status(200, "pull_get.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/pulls/44"))
        .respond_with(status(404, "error_404.json"))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/pulls/45"))
        .respond_with(status(403, "error_403.json"))
        .mount(&s)
        .await;
    let p = r.pull_read(&repo, 43).await.unwrap().expect("found");
    assert_eq!(
        (p.state.as_str(), p.merged, p.head_sha.as_str()),
        ("closed", true, "aa218f56b14c9653891f9e74264a383fa43fefbd")
    );
    assert!(r.pull_read(&repo, 44).await.unwrap().is_none());
    assert_eq!(
        r.pull_read(&repo, 45).await.unwrap_err().status(),
        Some(403)
    );
}

#[tokio::test]
async fn heads_flow_pull_list_and_branch_delete() {
    let (s, r, repo) = server().await;
    Mock::given(method("GET"))
        .and(path("/repos/example-labs/demo/pulls"))
        .and(query_param("head", "example-labs:cforge/gl-12"))
        .and(query_param("state", "all"))
        .respond_with(status(200, "pull_list.json"))
        .mount(&s)
        .await;
    let pulls = r.pulls_from_branch(&repo, "cforge/gl-12").await.unwrap();
    assert_eq!(
        (pulls[0].number, pulls[0].state.as_str(), pulls[0].merged),
        (43, "open", false)
    );
    assert!(r.pulls_from_branch(&repo, "a/../b").await.is_err());

    Mock::given(method("DELETE"))
        .and(path("/repos/example-labs/demo/git/refs/heads/cforge/gl-12"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/example-labs/demo/git/refs/heads/absent"))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(json!({"message": "Reference does not exist"})),
        )
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/example-labs/demo/git/refs/heads/protected"))
        .respond_with(status(403, "error_403.json"))
        .mount(&s)
        .await;
    assert!(r.branch_delete(&repo, "cforge/gl-12").await.unwrap());
    assert!(r.branch_delete(&repo, "absent").await.unwrap());
    assert_eq!(
        r.branch_delete(&repo, "protected")
            .await
            .unwrap_err()
            .status(),
        Some(403)
    );
}
