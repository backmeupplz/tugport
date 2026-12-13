//! Incoming webhooks: per-service deploy URLs (also Easypanel's `/api/deploy/<token>`)
//! and push events from Git hosts.

use super::{ApiError, ApiResult, check_ref};
use crate::app::AppState;
use crate::deploy::{self, Request};
use crate::model::Source;
use crate::{git, store, util};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct HookQuery {
    #[serde(rename = "ref")]
    git_ref: Option<String>,
}

pub async fn deploy_hook(State(app): State<AppState>, Path(token): Path<String>, Query(q): Query<HookQuery>, headers: HeaderMap, body: Bytes) -> ApiResult<Json<Value>> {
    let id: Option<String> = app.db.row("SELECT id FROM services WHERE deploy_token_hash = ?1", [util::sha256_hex(token.trim())], |r| r.get(0))?;
    let Some(id) = id else {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        return Err(ApiError::not_found("unknown deploy hook"));
    };
    let s = store::service(&app, &id)?.ok_or_else(|| ApiError::not_found("unknown deploy hook"))?;
    check_ref(q.git_ref.as_deref())?;
    let mut req = Request { trigger: "webhook".into(), actor: Some("deploy hook".into()), git_ref: q.git_ref, ..Default::default() };
    // Easypanel pointed GitHub webhooks at this URL: only pushes to the deployed branch count.
    if headers.contains_key("x-github-event") {
        let push = git::parse_push(&headers, &body).filter(|p| matches!(&s.spec.source, Source::Git { branch, .. } if *branch == p.branch));
        let Some(push) = push else {
            return Ok(Json(json!({ "ignored": "not a push to the deployed branch" })));
        };
        // The body is not signed, so it only says that the branch moved: the deploy fetches the
        // branch itself rather than a commit named in the body (which could be any commit).
        let actor = (!push.pusher.is_empty()).then_some(push.pusher);
        req = Request { trigger: "push".into(), actor, git_ref: Some(push.branch), ..Default::default() };
    }
    let did = deploy::enqueue(&app, &s, req)?;
    app.audit(None, "deploy.webhook", Some(&s.project_id), Some(&s.id), Some(&s.name), Some(&did));
    Ok(Json(json!({ "deploy_id": did })))
}

pub async fn git_hook(State(app): State<AppState>, Path(provider_id): Path<String>, headers: HeaderMap, body: Bytes) -> ApiResult<Json<Value>> {
    let p = super::git::provider_or_404(&app, &provider_id)?;
    if !git::verify_webhook(&p, &headers, &body) {
        return Err(ApiError::unauthorized("the webhook signature does not match"));
    }
    let Some(push) = git::parse_push(&headers, &body) else {
        return Ok(Json(json!({ "ignored": "not a branch push" })));
    };
    Ok(Json(json!({ "deploys": deploy_push(&app, &p.id, &push, None)? })))
}

/// Where the last push handled on a branch is kept: the catch-up compares the branch with it.
fn handled_key(provider_id: &str, repo: &str, branch: &str) -> String {
    format!("push-handled:{provider_id}:{}:{branch}", repo.to_lowercase())
}

/// One push decision at a time, so the catch-up never acts on a branch a webhook just moved.
static PUSHES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Deploy a push to the services that follow its branch with auto-deploy on, except those whose
/// current deploy is already that commit, and remember it as handled. The catch-up passes the
/// handled head it compared with, and does nothing when a webhook has moved it since.
fn deploy_push(app: &AppState, provider_id: &str, push: &git::Push, catch_up_from: Option<&str>) -> anyhow::Result<Vec<Value>> {
    let _one = util::lock(&PUSHES);
    let key = handled_key(provider_id, &push.repo, &push.branch);
    let handled = app.db.get_state(&key)?;
    if catch_up_from.is_some() && handled.as_deref() != catch_up_from {
        return Ok(vec![]);
    }
    // A webhook that does not start where the last handled push ended follows a lost one, whose
    // files it does not list: every follower is deployed. (A late webhook for the handled push is
    // no gap; one older than the handled push still counts as one.)
    let gap = catch_up_from.is_none() && !push.before.is_empty() && handled.as_deref().is_some_and(|h| h != push.before && h != push.sha);
    let changed = if gap { None } else { push.changed.as_deref() };
    let skip = push.message.contains("[skip deploy]") || push.message.contains("[skip ci]");
    let (mut started, mut followed) = (vec![], false);
    for s in store::services(app, None)? {
        let Source::Git { provider: Some(sp), repo, branch, watch_paths, auto_deploy: true, .. } = &s.spec.source else { continue };
        if sp != provider_id || !repo.eq_ignore_ascii_case(&push.repo) || branch != &push.branch {
            continue;
        }
        followed = true;
        if skip || !git::push_touches(watch_paths, changed) || current_commit(app, &s.id)?.as_deref() == Some(push.sha.as_str()) {
            continue;
        }
        let req = Request {
            trigger: "push".into(),
            actor: (!push.pusher.is_empty()).then(|| push.pusher.clone()),
            git_ref: Some(push.branch.clone()),
            commit_sha: Some(push.sha.clone()),
            commit_message: Some(push.message.clone()),
            ..Default::default()
        };
        let did = deploy::enqueue(app, &s, req)?;
        started.push(json!({ "service": format!("{}.{}", s.project, s.name), "deploy_id": did }));
    }
    if followed {
        app.db.set_state(&key, &push.sha)?;
    }
    Ok(started)
}

/// The commit of the service's newest deploy that is queued, running or live (not one that was
/// cancelled, superseded or failed): a second webhook for it, or a late one, deploys nothing.
fn current_commit(app: &AppState, service_id: &str) -> anyhow::Result<Option<String>> {
    let newest = app.db.row(
        "SELECT commit_sha, status FROM deploys WHERE service_id = ?1 AND status NOT IN ('cancelled', 'superseded') ORDER BY created_at DESC, rowid DESC LIMIT 1",
        [service_id],
        |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
    )?;
    Ok(newest.filter(|(_, status)| status != "failed").and_then(|(sha, _)| sha))
}

/// Git hosts send a push webhook once: Forgejo gives up after 5 seconds and never retries, which a
/// busy server misses now and then. So every followed branch is also compared with the last push
/// handled on it, and a head that no webhook announced within a whole round is deployed as if one had.
pub async fn catch_up(app: AppState) {
    // Branch key -> the unannounced head seen last round.
    let mut pending = HashMap::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
        if let Err(e) = catch_up_round(&app, &mut pending).await {
            tracing::warn!("catching up on pushes: {e:#}");
        }
    }
}

/// A followed branch: provider, repository, branch, and whether a follower has watch paths.
type Followed = (String, String, String, bool);

async fn catch_up_round(app: &AppState, pending: &mut HashMap<String, String>) -> anyhow::Result<()> {
    let mut branches: HashMap<String, Followed> = HashMap::new();
    for s in store::services(app, None)? {
        let Source::Git { provider: Some(p), repo, branch, watch_paths, auto_deploy: true, .. } = &s.spec.source else { continue };
        let b = branches.entry(handled_key(p, repo, branch)).or_insert_with(|| (p.clone(), repo.clone(), branch.clone(), false));
        b.3 |= !watch_paths.is_empty();
    }
    // A branch followed again later starts over, instead of deploying from where it was left.
    let known: Vec<String> = app.db.rows("SELECT key FROM state WHERE key LIKE 'push-handled:%'", [], |r| r.get(0))?;
    for key in known.iter().filter(|k| !branches.contains_key(*k)) {
        app.db.del_state(key)?;
    }
    pending.retain(|k, _| branches.contains_key(k));
    for (key, b) in branches {
        if let Err(e) = catch_up_branch(app, pending, &key, &b).await {
            tracing::warn!("catching up on {} {}: {e:#}", b.1, b.2);
        }
    }
    Ok(())
}

async fn catch_up_branch(app: &AppState, pending: &mut HashMap<String, String>, key: &str, (pid, repo, branch, watched): &Followed) -> anyhow::Result<()> {
    let Some(p) = git::provider(app, pid)? else { return Ok(()) };
    // Read before asking the provider: a webhook that lands meanwhile moves it, and the deploy
    // below then sees that and stands down.
    let handled = app.db.get_state(key)?;
    let (sha, message) = match git::branch_head(&p, repo, branch).await {
        Ok(head) => head,
        // A deleted branch or a provider that is down: nothing to do until it answers.
        Err(e) => {
            tracing::debug!("catch-up: no head for {repo} {branch}: {e:#}");
            return Ok(());
        }
    };
    // A branch seen for the first time has nothing to catch up on.
    let Some(handled) = handled else {
        return app.db.set_state(key, &sha);
    };
    if handled == sha {
        pending.remove(key);
        return Ok(());
    }
    // The webhook gets a whole round to arrive first.
    if pending.get(key) != Some(&sha) {
        pending.insert(key.to_string(), sha);
        return Ok(());
    }
    // A failed comparison leaves the head pending for the next round.
    let changed = if *watched { git::changed_files(&p, repo, &handled, &sha).await? } else { None };
    pending.remove(key);
    let push = git::Push { repo: repo.clone(), branch: branch.clone(), sha, before: handled.clone(), message, pusher: String::new(), changed };
    let started = deploy_push(app, pid, &push, Some(&handled))?;
    tracing::info!("{repo} {branch} moved to {} without a webhook: {} deploy(s)", &push.sha[..7], started.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A push whose webhook never arrives still deploys, once, after a round; one whose webhook
    /// arrives is not deployed again, and `[skip deploy]` and watch paths hold as for webhooks.
    #[tokio::test]
    async fn deploys_pushes_whose_webhook_never_arrived() {
        let head = Arc::new(Mutex::new(("a".repeat(40), "first".to_string())));
        let (h, files) = (head.clone(), Arc::new(Mutex::new(vec!["web/x.ts".to_string()])));
        // Runs while the provider answers for the branch: a webhook landing mid-round.
        type During = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
        let during: During = Default::default();
        let d = during.clone();
        let f = files.clone();
        let forgejo = axum::Router::new()
            .route("/api/v1/repos/O/R/branches/main", axum::routing::get(move || {
                if let Some(webhook) = d.lock().unwrap().take() {
                    webhook();
                }
                let (id, message) = h.lock().unwrap().clone();
                async move { Json(json!({ "name": "main", "commit": { "id": id, "message": message } })) }
            }))
            .route("/api/v1/repos/O/R/compare/{range}", axum::routing::get(move || {
                let files: Vec<Value> = f.lock().unwrap().iter().map(|n| json!({ "filename": n })).collect();
                async move { Json(json!({ "files": files })) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, forgejo).await });

        let app = crate::app::App::test();
        let pid = git::save_provider(&app, None, git::Kind::Forgejo, "forgejo", &base, &json!({ "token": "t", "webhook_secret": "s" })).unwrap();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        for (id, watch) in [("web", json!([])), ("api", json!(["api/"]))] {
            let spec = json!({ "source": { "type": "git", "provider": pid, "repo": "O/R", "branch": "main", "watch_paths": watch } });
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?1, 'app', ?2, 0, 0)", [id, &spec.to_string()]).unwrap();
        }
        let deploys = |sha: &str| app.db.rows("SELECT service_id FROM deploys WHERE commit_sha = ?1 ORDER BY service_id", [sha], |r| r.get::<_, String>(0)).unwrap();
        let mut pending = HashMap::new();
        let mut round = async || catch_up_round(&app, &mut pending).await.unwrap();
        let set = |sha: &str, msg: &str| *head.lock().unwrap() = (sha.repeat(40), msg.to_string());

        // The branch as first seen is not deployed.
        round().await;
        assert!(deploys(&"a".repeat(40)).is_empty());
        // B lands with no webhook: a round for the webhook, then the catch-up (web only: api's watch path is untouched).
        set("b", "second");
        round().await;
        assert!(deploys(&"b".repeat(40)).is_empty());
        round().await;
        assert_eq!(deploys(&"b".repeat(40)), ["web"]);
        round().await;
        assert_eq!(deploys(&"b".repeat(40)), ["web"], "deployed once");
        // B's late webhook is no gap (the catch-up handled B): api, whose paths B left alone, is not built.
        app.db.exec("UPDATE deploys SET status = 'live'", []).unwrap();
        let late = git::Push { repo: "o/r".into(), branch: "main".into(), sha: "b".repeat(40), before: "a".repeat(40), message: "second".into(), pusher: "n".into(), changed: Some(vec!["web/x.ts".into()]) };
        assert!(deploy_push(&app, &pid, &late, None).unwrap().is_empty());

        // C's webhook arrives within the round: deployed by it alone.
        set("c", "third");
        *files.lock().unwrap() = vec!["api/main.rs".into()];
        round().await;
        let hook = |sha: &str, before: &str, changed: &[&str]| git::Push {
            repo: "o/r".into(),
            branch: "main".into(),
            sha: sha.repeat(40),
            before: before.repeat(40),
            message: "pushed".into(),
            pusher: "n".into(),
            changed: Some(changed.iter().map(|f| f.to_string()).collect()),
        };
        assert_eq!(deploy_push(&app, &pid, &hook("c", "b", &["api/main.rs"]), None).unwrap().len(), 2);
        round().await;
        round().await;
        assert_eq!(deploys(&"c".repeat(40)), ["api", "web"]);

        // D says [skip deploy]; E touches api, which now deploys too.
        set("d", "hold [skip deploy]");
        round().await;
        round().await;
        assert!(deploys(&"d".repeat(40)).is_empty());
        set("e", "fourth");
        round().await;
        round().await;
        assert_eq!(deploys(&"e".repeat(40)), ["api", "web"]);

        // A late or repeated webhook for what is already deployed deploys nothing.
        app.db.exec("UPDATE deploys SET status = 'live'", []).unwrap();
        assert!(deploy_push(&app, &pid, &hook("e", "d", &["api/main.rs"]), None).unwrap().is_empty());
        // A catch-up that a webhook overtook (the branch's handled head moved) deploys nothing.
        let stale = hook("x", "d", &[]);
        assert!(deploy_push(&app, &pid, &stale, Some(&"d".repeat(40))).unwrap().is_empty());

        // The branch is reset to B, an older commit, and that webhook is lost: B deploys again.
        set("b", "second");
        round().await;
        round().await;
        assert_eq!(deploys(&"b".repeat(40)), ["api", "web", "web"]);

        // F (touching api) is lost, then 1's webhook lists only web: both deploy, F's files unknown.
        set("f", "fifth");
        round().await;
        assert_eq!(deploy_push(&app, &pid, &hook("1", "f", &["web/x.ts"]), None).unwrap().len(), 2);
        set("1", "sixth");
        round().await;
        round().await;
        assert_eq!(deploys(&"1".repeat(40)), ["api", "web"]);
        assert!(deploys(&"f".repeat(40)).is_empty());

        // 3 is lost; 4's webhook lands while the next round asks for the head (still 3): 3 is not deployed over 4.
        set("3", "seventh");
        round().await;
        let (a2, p2) = (app.clone(), pid.clone());
        *during.lock().unwrap() = Some(Box::new(move || {
            deploy_push(&a2, &p2, &git::Push { repo: "o/r".into(), branch: "main".into(), sha: "4".repeat(40), before: "3".repeat(40), message: "eighth".into(), pusher: "n".into(), changed: None }, None).unwrap();
        }));
        round().await;
        assert_eq!(deploys(&"4".repeat(40)), ["api", "web"]);
        assert!(deploys(&"3".repeat(40)).is_empty());
        set("4", "eighth");

        // A superseded deploy of a commit is not what runs: its webhook still deploys.
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, commit_sha, created_at) VALUES ('old', 'web', 'superseded', 'push', ?1, 9999999999)", ["2".repeat(40)]).unwrap();
        assert_eq!(deploy_push(&app, &pid, &hook("2", "4", &["web/x.ts"]), None).unwrap().len(), 1);

        // A branch no service follows any more is forgotten.
        app.db.exec("DELETE FROM services", []).unwrap();
        round().await;
        assert!(app.db.get_state(&handled_key(&pid, "o/r", "main")).unwrap().is_none());
    }
}
