//! Deploys: one queue per service, cancel-or-queue policy, zero-downtime rollouts,
//! automatic rollback when the new version is unhealthy.

use crate::app::{App, AppState};
use crate::model::{DeployPolicy, Health, HealthKind, Source, Strategy};
use crate::runtime::{self, Replica};
use crate::secrets::Masker;
use crate::store::{self, Service};
use crate::util;
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::params;
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct Deployer {
    queues: Mutex<HashMap<String, Queue>>,
}

impl Deployer {
    /// No deploy is running or waiting.
    pub fn idle(&self) -> bool {
        util::lock(&self.queues).is_empty()
    }

    /// A deploy of this service is running or waiting (while a reload drains, for the next process).
    pub fn busy(&self, service_id: &str) -> bool {
        util::lock(&self.queues).contains_key(service_id)
    }

    /// The deploys running now.
    pub fn running(&self) -> Vec<String> {
        util::lock(&self.queues).values().filter_map(|q| q.running.as_ref().map(|(id, _)| id.clone())).collect()
    }

    /// Make a service look mid-deploy (or not) without running anything.
    #[cfg(test)]
    pub fn set_busy(&self, service_id: &str, busy: bool) {
        let mut queues = util::lock(&self.queues);
        if busy {
            queues.insert(service_id.into(), Queue { running: Some(("held".into(), CancellationToken::new())), ..Default::default() });
        } else {
            queues.remove(service_id);
        }
    }
}

#[derive(Default)]
struct Queue {
    running: Option<(String, CancellationToken)>,
    waiting: Option<String>,
    /// A reschedule gave way to a deploy queued with it: one runs after the queue if none of
    /// them puts a version live (which places the service anew). ponytail: lost if Tugport
    /// restarts meanwhile; the service then waits for its server or its next deploy.
    owed: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct Deploy {
    pub id: String,
    pub service_id: String,
    pub status: String,
    pub trigger: String,
    pub actor: Option<String>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    pub image: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// Built with no layer cache and freshly pulled base images.
    pub no_cache: bool,
    /// The deploy a Tugport restart cut off, which this one runs again.
    pub retry_of: Option<String>,
}

const SELECT: &str = "SELECT id, service_id, status, trigger, actor, ref, commit_sha, commit_message, image, error, created_at, started_at, finished_at, no_cache, retry_of FROM deploys";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Deploy> {
    Ok(Deploy {
        id: r.get(0)?,
        service_id: r.get(1)?,
        status: r.get(2)?,
        trigger: r.get(3)?,
        actor: r.get(4)?,
        git_ref: r.get(5)?,
        commit_sha: r.get(6)?,
        commit_message: r.get(7)?,
        image: r.get(8)?,
        error: r.get(9)?,
        created_at: r.get(10)?,
        started_at: r.get(11)?,
        finished_at: r.get(12)?,
        no_cache: r.get(13)?,
        retry_of: r.get(14)?,
    })
}

pub fn get(app: &App, id: &str) -> Result<Option<Deploy>> {
    Ok(app.db.row(&format!("{SELECT} WHERE id = ?1"), [id], row)?)
}

pub fn recent(app: &App, service_id: &str, limit: u32) -> Result<Vec<Deploy>> {
    Ok(app.db.rows(&format!("{SELECT} WHERE service_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT ?2"), params![service_id, limit], row)?)
}

/// The newest deploys of every service, newest first.
pub fn recent_all(app: &App, limit: u32) -> Result<Vec<Deploy>> {
    Ok(app.db.rows(&format!("{SELECT} ORDER BY created_at DESC, rowid DESC LIMIT ?1"), params![limit], row)?)
}

pub const FINAL: &[&str] = &["live", "failed", "cancelled", "superseded"];

#[derive(Default, Clone)]
pub struct Request {
    pub trigger: String,
    pub actor: Option<String>,
    pub git_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    /// Deploy this exact image (rollbacks) instead of building or pulling.
    pub image: Option<String>,
    /// Build without the layer cache and pull base images again.
    pub no_cache: bool,
}

fn set_status(app: &App, d: &str, status: &str, error: Option<&str>) {
    let now = util::now();
    let res = app.db.exec(
        "UPDATE deploys SET status = ?1, error = COALESCE(?2, error),
           started_at = CASE WHEN ?1 IN ('building', 'deploying') AND started_at IS NULL THEN ?3 ELSE started_at END,
           finished_at = CASE WHEN ?1 IN ('live', 'failed', 'cancelled', 'superseded') THEN ?3 ELSE finished_at END
         WHERE id = ?4",
        params![status, error, now, d],
    );
    if let Err(e) = res {
        tracing::error!("updating deploy {d}: {e}");
    }
}

fn announce(app: &App, s: &Service, d: &str, status: &str) {
    app.emit("deploy", Some(&s.project_id), Some(&s.id), serde_json::json!({ "deploy_id": d, "status": status }));
}

/// Set the status and tell the service's watchers.
fn transition(app: &App, s: &Service, d: &str, status: &str, error: Option<&str>) {
    set_status(app, d, status, error);
    announce(app, s, d, status);
}

/// Queue a deploy. With the cancel policy a running deploy is cancelled; either way
/// only the newest waiting deploy is kept.
pub fn enqueue(app: &AppState, s: &Service, req: Request) -> Result<String> {
    let id = insert(app, s, &req)?;
    let policy = s.spec.deploy_policy.unwrap_or(app.settings().deploy_policy);
    let mut queues = util::lock(&app.deployer.queues);
    let q = queues.entry(s.id.clone()).or_default();
    // While a reload drains, deploys wait for the next process: the exec would cut them off.
    if q.running.is_some() || crate::handoff::draining() {
        // A reschedule only places the service anew, which any deploy does: it neither cancels
        // a deploy (a push still building) nor replaces one waiting, and runs whatever is live then.
        let yields = req.trigger == "reschedule";
        let rescheduling = |d: &str| get(app, d).ok().flatten().is_some_and(|d| d.trigger == "reschedule");
        if yields && q.waiting.is_some() {
            q.owed = true;
            transition(app, s, &id, "superseded", Some("another deploy was already queued"));
            return Ok(id);
        }
        if let Some((running, token)) = &q.running
            && policy == DeployPolicy::Cancel
            && !yields
        {
            tracing::info!("deploy {id} cancels running deploy {running}");
            q.owed |= rescheduling(running);
            token.cancel();
        }
        if let Some(old) = q.waiting.replace(id.clone()) {
            q.owed |= rescheduling(&old);
            transition(app, s, &old, "superseded", Some("a newer deploy was queued"));
        }
        return Ok(id);
    }
    let token = CancellationToken::new();
    q.running = Some((id.clone(), token.clone()));
    drop(queues);
    tokio::spawn(worker(app.clone(), s.id.clone(), id.clone(), token));
    Ok(id)
}

/// Save a queued deploy and tell the service's watchers.
fn insert(app: &App, s: &Service, req: &Request) -> Result<String> {
    let id = util::id();
    app.db.exec(
        "INSERT INTO deploys (id, service_id, status, trigger, actor, ref, commit_sha, commit_message, image, created_at, no_cache) VALUES (?1, ?2, 'queued', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![id, s.id, req.trigger, req.actor, req.git_ref, req.commit_sha, req.commit_message, req.image, util::now(), req.no_cache],
    )?;
    announce(app, s, &id, "queued");
    Ok(id)
}

/// Cancel a running or waiting deploy.
pub fn cancel(app: &App, deploy_id: &str) -> bool {
    let mut queues = util::lock(&app.deployer.queues);
    for q in queues.values_mut() {
        if let Some((id, token)) = &q.running
            && id == deploy_id {
                token.cancel();
                return true;
            }
        if q.waiting.as_deref() == Some(deploy_id) {
            q.waiting = None;
            set_status(app, deploy_id, "cancelled", None);
            return true;
        }
    }
    false
}

pub fn cancel_all(app: &App, service_id: &str) {
    let mut queues = util::lock(&app.deployer.queues);
    if let Some(q) = queues.get_mut(service_id) {
        q.owed = false;
        if let Some(w) = q.waiting.take() {
            set_status(app, &w, "cancelled", None);
        }
        if let Some((_, t)) = &q.running {
            t.cancel();
        }
    }
}

async fn worker(app: AppState, service_id: String, mut deploy_id: String, mut token: CancellationToken) {
    loop {
        // A reload's exec would cut the deploy off: it stays queued (and waiting, so the service
        // counts as busy and it can be cancelled) for the next process.
        if crate::handoff::draining() {
            let mut queues = util::lock(&app.deployer.queues);
            let q = queues.entry(service_id).or_default();
            q.running = None;
            if token.is_cancelled() {
                set_status(&app, &deploy_id, "cancelled", None);
            } else if q.waiting.is_some() {
                set_status(&app, &deploy_id, "superseded", Some("a newer deploy was queued"));
            } else {
                q.waiting = Some(deploy_id);
            }
            return;
        }
        run(&app, &service_id, &deploy_id, token.clone()).await;
        let mut queues = util::lock(&app.deployer.queues);
        let q = queues.entry(service_id.clone()).or_default();
        match next_after(&app, q, &service_id, &deploy_id) {
            Some(next) => {
                token = CancellationToken::new();
                q.running = Some((next.clone(), token.clone()));
                deploy_id = next;
            }
            None => {
                queues.remove(&service_id);
                return;
            }
        }
    }
}

/// What a queue runs after `ran`: the deploy waiting, else the reschedule it owes when none of
/// its deploys went live.
fn next_after(app: &App, q: &mut Queue, service_id: &str, ran: &str) -> Option<String> {
    q.owed &= runtime::live_deploy(app, service_id).as_deref() != Some(ran);
    if let Some(next) = q.waiting.take() {
        return Some(next);
    }
    // Like `nodes::reschedule`: nothing starts a stopped service, and nothing live means nothing to move.
    if !std::mem::take(&mut q.owed) || crate::nodes::stopped(app, service_id) {
        return None;
    }
    let image = runtime::live_image(app, service_id)?;
    let s = store::service(app, service_id).ok().flatten()?;
    let req = Request { trigger: "reschedule".into(), image: Some(image), ..Default::default() };
    insert(app, &s, &req).inspect_err(|e| tracing::error!("queueing a reschedule of {}/{}: {e:#}", s.project, s.name)).ok()
}

/// Writes a deploy's log to disk and streams it to watchers, with secrets masked.
pub struct DeployLog {
    app: AppState,
    deploy_id: String,
    project_id: String,
    service_id: String,
    file: Mutex<Option<std::fs::File>>,
    masker: Masker,
}

impl DeployLog {
    fn new(app: &AppState, s: &Service, deploy_id: &str) -> Self {
        let file = std::fs::OpenOptions::new().create(true).append(true).open(log_path(app, deploy_id)).ok();
        DeployLog {
            app: app.clone(),
            deploy_id: deploy_id.into(),
            project_id: s.project_id.clone(),
            service_id: s.id.clone(),
            file: Mutex::new(file),
            masker: Masker::for_service(app, s),
        }
    }

    pub fn line(&self, text: &str) {
        let text = self.masker.mask(text.trim_end());
        let ts = util::now_ms();
        if let Some(f) = util::lock(&self.file).as_mut() {
            let _ = writeln!(f, "{ts}\t{text}");
        }
        self.app.emit(
            "deploy.log",
            Some(&self.project_id),
            Some(&self.service_id),
            serde_json::json!({ "deploy_id": self.deploy_id, "ts": ts, "line": text }),
        );
    }
}

fn log_path(app: &App, deploy_id: &str) -> std::path::PathBuf {
    app.paths.deploy_logs().join(format!("{deploy_id}.log"))
}

pub fn read_log(app: &App, deploy_id: &str) -> Vec<(i64, String)> {
    read_log_file(&log_path(app, deploy_id))
}

/// The `ts<TAB>line` lines of a log file (deploy and backup run logs).
pub fn read_log_file(path: &std::path::Path) -> Vec<(i64, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t').map(|(t, s)| (t.parse().unwrap_or(0), s.to_string())))
        .collect()
}

async fn run(app: &AppState, service_id: &str, deploy_id: &str, token: CancellationToken) {
    let Ok(Some(s)) = store::service(app, service_id) else { return };
    let Ok(Some(d)) = get(app, deploy_id) else { return };
    if FINAL.contains(&d.status.as_str()) {
        return;
    }
    // A reschedule only moves a running service: one stopped or put to sleep while it waited stays put.
    if d.trigger == "reschedule" && crate::nodes::stopped(app, service_id) {
        transition(app, &s, deploy_id, "cancelled", Some("the service was stopped"));
        return;
    }
    let log = DeployLog::new(app, &s, deploy_id);
    transition(app, &s, deploy_id, "building", None);
    crate::git::report(app, &s, &d, "pending", "Deploying").await;
    let started = std::time::Instant::now();
    // A stop-first rollout's or Compose stack's turn, which outlives a cancel until its cleanup is done.
    let mut turn = None;
    let result = tokio::select! {
        r = execute(app, &s, &d, &log, &mut turn) => r,
        _ = token.cancelled() => Err(anyhow!("cancelled")),
    };
    let cancelled = result.is_err() && token.is_cancelled();
    let turn = turn.filter(|_| cancelled);
    match result {
        Ok(()) => {
            log.line(&format!("Live after {:.1}s.", started.elapsed().as_secs_f32()));
            transition(app, &s, deploy_id, "live", None);
            crate::git::report(app, &s, &d, "success", "Live").await;
            crate::notify::event(app, "deploy.succeeded", &format!("{}/{} deployed", s.project, s.name), &summary(&d), Some(&s)).await;
        }
        Err(e) if cancelled => {
            log.line("Cancelled.");
            // Cancelled before the cleanup lets go of the turn: `current` then never returns a
            // create that lands after it.
            transition(app, &s, deploy_id, "cancelled", None);
            cleanup_after_cancel(app, &s, deploy_id, turn, &|l| log.line(l)).await;
            crate::git::report(app, &s, &d, "failure", "Cancelled").await;
            tracing::debug!("deploy {deploy_id} cancelled: {e}");
        }
        Err(e) => {
            let msg = format!("{e:#}");
            log.line(&format!("Deploy failed: {msg}"));
            transition(app, &s, deploy_id, "failed", Some(&msg));
            crate::git::report(app, &s, &d, "failure", "Deploy failed").await;
            crate::notify::event(app, "deploy.failed", &format!("{}/{} failed to deploy", s.project, s.name), &msg, Some(&s)).await;
        }
    }
    if s.kind == "compose" {
        crate::compose::drop_kept_images(app, &s).await;
    }
}

fn summary(d: &Deploy) -> String {
    let Some(sha) = &d.commit_sha else { return d.trigger.clone() };
    let short = sha.get(..7).unwrap_or(sha);
    match &d.commit_message {
        Some(m) => format!("{short} {}", m.lines().next().unwrap_or("")),
        None => short.to_string(),
    }
}

/// A stop-first rollout's or Compose stack's hold on the service: its turn, and the old replicas
/// that were up when it sent them a stop (or ran `up`, which stops what it recreates).
pub(crate) type Stopping = (crate::sleep::Held, Vec<Replica>);

/// After a cancel: drop this deploy's containers unless it already took traffic, and start again
/// only what the deploy stopped while it was up. Under the rollout's turn if it had one, or the
/// service's: a start or restart in between would start the old version next to the new one, or
/// one that is about to go.
pub(crate) async fn cleanup_after_cancel(app: &App, s: &Service, deploy_id: &str, turn: Option<Stopping>, log: &(dyn Fn(&str) + Sync)) {
    // The rest of the old version is left alone, down or not: a Compose stack's one-shot service
    // that exited on purpose must not run again.
    // A Compose stack's turn is taken right before `up`, so a cancel without one created nothing.
    let compose_up = s.kind == "compose" && turn.is_some();
    let (_turn, sent) = match turn {
        Some(stopping) => stopping,
        None => (crate::sleep::turn(&s.id).lock_owned().await, vec![]),
    };
    let live = runtime::live_deploy(app, &s.id);
    let went_live = live.as_deref() == Some(deploy_id);
    let reps = runtime::replicas(app, &s.id).await.unwrap_or_default();
    let start_again = |r: &Replica| {
        !went_live
            && sent.iter().any(|x| x.id == r.id)
            && !crate::nodes::stopped(app, &s.id)
            && if s.kind == "compose" {
                // `up` creates a service's new container before it stops the old one: a service it
                // had not reached keeps running untouched. What ran before `up` runs again, a failed
                // deploy's leftovers too.
                reps.iter().any(|n| n.deploy == deploy_id && n.compose_service == r.compose_service)
            } else {
                live.as_deref() == Some(r.deploy.as_str())
            }
    };
    let mut restarted = vec![];
    for r in &reps {
        // A deploy that went live keeps its containers; one that never took traffic loses them.
        if went_live != (r.deploy == deploy_id) {
            let _ = runtime::stop_and_remove(app, r, 10).await;
        } else if start_again(r) {
            // Cancelled after stopping what ran: start it again. Docker finishes a stop whose call
            // was dropped, and shows the container running until then.
            let _ = runtime::stop(app, &r.node, &r.id, 30).await;
            let _ = runtime::start(app, &r.node, &r.id).await;
            restarted.extend(r.compose_service.clone());
        }
    }
    if compose_up && !went_live {
        // Docker finishes the creates the killed `docker compose` had sent, a few ms after the
        // listing above. ponytail: a create still unfinished after ~2 s stays, but `current`
        // never starts it and the next `up` removes it.
        for _ in 0..4 {
            tokio::time::sleep(SETTLE).await;
            for r in runtime::replicas(app, &s.id).await.unwrap_or_default().into_iter().filter(|r| r.deploy == deploy_id) {
                let _ = runtime::stop_and_remove(app, &r, 10).await;
            }
        }
    }
    // `up` removed the old container of each service it recreated.
    if compose_up && !went_live && !sent.is_empty() && !crate::nodes::stopped(app, &s.id) {
        crate::compose::restore(app, s, &sent, &restarted, log).await;
    }
}

/// How long a Compose cancel's cleanup waits between its sweeps for late creates.
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 500 });

async fn execute(app: &AppState, s: &Service, d: &Deploy, log: &DeployLog, turn: &mut Option<Stopping>) -> Result<()> {
    if s.kind == "compose" {
        return crate::compose::deploy(app, s, d, log, turn).await;
    }
    let image = match (&requested_image(app, d), &s.spec.source) {
        (Some(image), _) => {
            let what = match d.trigger.as_str() {
                "rollback" => "Rolling back to",
                "migration" => "Taking over the running image",
                _ => "Deploying",
            };
            log.line(&format!("{what} {image}"));
            if app.docker.inspect_image(image).await.is_err() {
                runtime::pull(app, image, &|l| log.line(l)).await?;
            }
            image.clone()
        }
        (None, Source::Image { image }) => {
            log.line(&format!("Pulling {image}"));
            runtime::pull(app, image, &|l| log.line(l)).await?;
            image.clone()
        }
        (None, Source::Git { .. } | Source::Dockerfile { .. }) => crate::builder::build(app, s, d, log).await?,
        (None, Source::Compose { .. }) => return Err(anyhow!("this service is a Compose stack")),
    };
    app.db.exec("UPDATE deploys SET image = ?1 WHERE id = ?2", params![image, d.id])?;
    transition(app, s, &d.id, "deploying", None);
    rollout(app, s, &d.id, &image, log, turn).await
}

/// The image a deploy asked for. A reschedule's is the one live when it runs: a deploy it waited
/// for may have put a newer one live since it was queued.
fn requested_image(app: &App, d: &Deploy) -> Option<String> {
    if d.trigger == "reschedule" { runtime::live_image(app, &d.service_id).or_else(|| d.image.clone()) } else { d.image.clone() }
}

fn health_timeout(s: &Service) -> Duration {
    Duration::from_secs(s.spec.rollout.health_timeout_s.max(10).into())
}

fn containers(n: usize) -> String {
    format!("{n} container{}", if n == 1 { "" } else { "s" })
}

/// Replace the running replicas with `image`. A stop-first rollout puts the service's turn in `turn`.
async fn rollout(app: &AppState, s: &Service, deploy_id: &str, image: &str, log: &DeployLog, turn: &mut Option<Stopping>) -> Result<()> {
    let network = runtime::ensure_network(app, &s.project).await?;
    let img = runtime::image_info(app, image).await?;
    let mut old: Vec<Replica> = runtime::replicas(app, &s.id).await?.into_iter().filter(|r| r.deploy != deploy_id).collect();
    let n = crate::autoscale::replicas(app, s);
    let strategy = if !s.spec.ports.is_empty() || s.kind == "database" || s.spec.host_network { Strategy::StopFirst } else { s.spec.rollout.strategy };
    let timeout = health_timeout(s);
    let nodes = crate::nodes::place(app, s, n, &[]).await?;
    let mut distinct: Vec<&crate::nodes::NodeHandle> = vec![];
    for node in &nodes {
        if !distinct.iter().any(|d| d.id == node.id) {
            distinct.push(node);
        }
    }
    if crate::nodes::mesh_enabled(app) {
        log.line(&format!("Running on {}", distinct.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")));
    }
    for node in &distinct {
        crate::nodes::ship_image(app, node, s, image, &|l| log.line(l)).await?;
    }

    if strategy == Strategy::StopFirst {
        old = stop_old(app, s, deploy_id, &|l| log.line(l), turn).await?;
    }

    let mut created: Created = vec![];
    let result: Result<()> = async {
        {
            // A start-first rollout starts its containers under the service's turn too (not through
            // the health checks): not on a volume being restored, nor in the middle of a stop.
            let _starting = if turn.is_none() { Some(crate::sleep::wait_for_turn(&s.id, &|l| log.line(l)).await) } else { None };
            start_replicas(app, s, deploy_id, image, &img, &network, &nodes, 1, &mut created).await?;
        }
        log.line(&format!("Started {}; checking health", containers(created.len())));
        for (node, id, _) in &created {
            if let Err(e) = runtime::wait_healthy(app, s, node, id, &network, timeout, img.has_healthcheck, &|l| log.line(l)).await {
                for line in runtime::tail_logs(app, node, id, 30).await {
                    log.line(&format!("  | {line}"));
                }
                return Err(e.context("the new version is not healthy"));
            }
        }
        Ok(())
    }
    .await;

    if let Err(e) = result {
        for (node, id, name) in &created {
            let _ = runtime::remove(app, node, id, name).await;
        }
        // What ran before (not replicas of a stopped or sleeping service, which stay down).
        // Nor when it was stopped or put to sleep meanwhile.
        let serving: Vec<&Replica> = old.iter().filter(|r| matches!(r.state.as_str(), "running" | "restarting") && !crate::nodes::stopped(app, &s.id)).collect();
        if strategy == Strategy::StopFirst && !serving.is_empty() {
            log.line("Starting the previous version again");
            // Nothing serves unless it comes back healthy too, so say so when it doesn't. By the
            // check the old containers have, not the new spec's (often what failed).
            let problems: Vec<String> = futures_util::future::join_all(serving.iter().map(|r| async {
                runtime::start(app, &r.node, &r.id).await.context("it did not start")?;
                let check = runtime::docker_check(app, &r.node, &r.id).await;
                let mut was = s.clone();
                was.spec.health = Health { kind: if check == Some(false) { HealthKind::None } else { HealthKind::Auto }, ..Health::default() };
                runtime::wait_healthy(app, &was, &r.node, &r.id, &network, timeout, check == Some(true), &|_| log.line(&format!("Waiting for {} to become healthy again...", r.name))).await
            }))
            .await
            .into_iter()
            .zip(&serving)
            .filter_map(|(res, r)| res.err().map(|why| format!("{}: {why:#}", r.name)))
            .collect();
            if !problems.is_empty() {
                for p in &problems {
                    log.line(&format!("Warning: the previous version is not healthy: {p}"));
                }
                return Err(anyhow!("{e:#}; the previous version is not healthy either ({})", problems.join("; ")));
            }
            log.line("The previous version is healthy again.");
        } else if !serving.is_empty() {
            log.line("The previous version keeps serving traffic.");
        }
        return Err(e);
    }

    runtime::set_live_deploy(app, &s.id, deploy_id)?;
    app.db.set_state(&format!("exposed:{}", s.id), &serde_json::to_string(&img.exposed)?)?;
    app.db.set_state(&format!("nodes:{}", s.id), &distinct.iter().map(|d| d.id.as_str()).collect::<Vec<_>>().join(","))?;
    app.db.exec("DELETE FROM state WHERE key IN (?1, ?2)", [format!("stopped:{}", s.id), format!("asleep:{}", s.id)])?;
    crate::sleep::mark_active(app, &s.id);
    crate::proxy::reload(app);
    let serving_old = old.iter().filter(|r| r.state == "running").count();
    let drain = if strategy == Strategy::StartFirst && serving_old > 0 && !store::domains(app, Some(&s.id))?.is_empty() { s.spec.rollout.drain_s } else { 0 };
    if drain > 0 {
        log.line(&format!("Traffic switched; the old version finishes its requests for {drain}s, then goes away"));
    }
    // The new version serves now, so the deploy is done: the old one drains and is removed in the
    // background, and the next deploy can start meanwhile.
    let mut retired: Vec<String> = old.into_iter().map(|r| r.deploy).collect();
    retired.sort();
    retired.dedup();
    if !retired.is_empty() {
        tokio::spawn(retire(app.clone(), s.id.clone(), retired, drain));
    }
    Ok(())
}

/// (server, container id, container name) of replicas a rollout or scale-up started.
type Created = Vec<(String, String, String)>;

/// Create and start a replica of `deploy_id` on each of `nodes`, numbered from `first` (the first
/// replica publishes the ports), for a caller holding the service's turn, adding each to `created`.
#[allow(clippy::too_many_arguments)]
async fn start_replicas(app: &App, s: &Service, deploy_id: &str, image: &str, img: &runtime::ImageInfo, network: &str, nodes: &[std::sync::Arc<crate::nodes::NodeHandle>], first: u32, created: &mut Created) -> Result<()> {
    for (i, node) in (first..).zip(nodes) {
        let id = runtime::create_replica(app, node, s, deploy_id, i, image, img, network, i == 1).await?;
        created.push((node.id.clone(), id.clone(), runtime::container_name(s, deploy_id, i)));
        runtime::start(app, &node.id, &id).await?;
    }
    Ok(())
}

/// Stop the old version (every replica but `deploy_id`'s) for a stop-first rollout, under the
/// service's turn, which goes in `held` as soon as it is taken (for the rollout to hold until it
/// ends, and a cancel until its cleanup is done) with the replicas that were up when it sent them
/// a stop, and return the old version as it was listed under the turn. A start, restart, wake-up
/// or health-watcher restart under way finishes first, and one that comes later acts on what is
/// live by then. Nothing that holds a turn waits for a deploy.
pub(crate) async fn stop_old(app: &App, s: &Service, deploy_id: &str, log: &(dyn Fn(&str) + Sync), held: &mut Option<Stopping>) -> Result<Vec<Replica>> {
    let turn = crate::sleep::wait_for_turn(&s.id, log).await;
    let sent = &mut held.insert((turn, vec![])).1;
    let old: Vec<Replica> = runtime::replicas(app, &s.id).await?.into_iter().filter(|r| r.deploy != deploy_id).collect();
    if !old.is_empty() {
        log(&format!("Stopping the old version ({})", containers(old.len())));
    }
    // A failed stop must not end the rollout between stopping the old version and starting the
    // new one: `stop` kills what it could not stop, and if the old version still runs, the new
    // one fails to start or to become healthy and the old one keeps serving.
    for r in &old {
        // Only what runs is started again after a cancel; the stop is a no-op for the rest.
        if crate::sleep::up(r) {
            sent.push(r.clone());
        }
        if let Err(e) = runtime::stop(app, &r.node, &r.id, 30).await {
            log(&format!("Warning: could not stop {}: {e:#}", r.name));
        }
    }
    Ok(old)
}

/// After `drain_s`, remove the containers of the `retired` deploys, retrying for about half an hour.
/// Only those deploys: by then a newer deploy may be starting containers of its own. Replicas the
/// autoscaler added to the old version meanwhile belong to a retired deploy too.
async fn retire(app: AppState, service_id: String, retired: Vec<String>, drain_s: u32) {
    tokio::time::sleep(Duration::from_secs(drain_s.into())).await;
    for wait in [0, 30, 60, 120, 240, 480, 900] {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let result: Result<()> = async {
            for r in runtime::replicas(&app, &service_id).await?.iter().filter(|r| retired.contains(&r.deploy)) {
                runtime::stop_and_remove(&app, r, 30).await.with_context(|| format!("removing the old container {}", r.name))?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => return,
            Err(e) => tracing::warn!("{e:#} (service {service_id}); retrying"),
        }
    }
    tracing::error!("gave up removing the old containers of {service_id}; the next deploy removes them");
}

/// Run `want` replicas of the live version: start more next to the running ones, or take
/// the newest extras out of routing, let them finish their requests, and remove them.
pub async fn scale(app: &AppState, s: &Service, want: u32) -> Result<()> {
    let live = runtime::live_deploy(app, &s.id).ok_or_else(|| anyhow!("{} is not deployed", s.name))?;
    let image = get(app, &live)?.and_then(|d| d.image).ok_or_else(|| anyhow!("the live version has no image"))?;
    let mut reps: Vec<Replica> = runtime::replicas(app, &s.id).await?.into_iter().filter(|r| r.deploy == live).collect();
    let n = reps.len() as u32;
    // Starting more is under the service's turn, like every start: a stop-first rollout, a restore
    // or a stop under way would otherwise find a replica started next to what it does. Never waited
    // for: the autoscaler looks at every service in turn, and looks again soon. The image travels
    // before, which can take minutes.
    let gate = crate::sleep::turn(&s.id);
    let mut targets = vec![];
    let turn = if want > n {
        let existing: Vec<String> = reps.iter().map(|r| r.node.clone()).collect();
        targets = crate::nodes::place(app, s, want - n, &existing).await?;
        for node in &targets {
            crate::nodes::ship_image(app, node, s, &image, &|_| {}).await?;
        }
        let Ok(turn) = gate.try_lock() else { bail!("another operation on the service is under way") };
        if crate::nodes::stopped(app, &s.id) || app.deployer.busy(&s.id) || runtime::live_deploy(app, &s.id).as_deref() != Some(live.as_str()) {
            bail!("the service was stopped or deployed meanwhile");
        }
        Some(turn)
    } else {
        None
    };
    app.db.set_state(&format!("scale:{}", s.id), &want.to_string())?;
    if want > n {
        let network = runtime::ensure_network(app, &s.project).await?;
        let img = runtime::image_info(app, &image).await?;
        let next = reps.iter().map(|r| r.replica).max().unwrap_or(0) + 1;
        // Started under the turn, checked without it, like a start-first rollout: a stop or a
        // stop-first rollout waits for the starts only, not for the health checks too.
        let mut created: Created = vec![];
        let started = start_replicas(app, s, &live, &image, &img, &network, &targets, next, &mut created).await;
        drop(turn);
        // After a failed health check the healthy ones before it serve, and the rest are removed;
        // after a failed start, all of them (none was checked).
        let mut failed = started.err();
        for (node, id, name) in &created {
            if failed.is_none()
                && let Err(e) = runtime::wait_healthy(app, s, node, id, &network, health_timeout(s), img.has_healthcheck, &|_| {}).await
            {
                failed = Some(e);
            }
            if failed.is_some() {
                let _ = runtime::remove(app, node, id, name).await;
            }
        }
        crate::proxy::reload(app);
        if let Some(e) = failed {
            return Err(e.context("a new replica did not become healthy"));
        }
    } else if want < n {
        reps.sort_by_key(|r| std::cmp::Reverse(r.replica));
        reps.truncate((n - want) as usize);
        util::lock(&app.proxy.draining).extend(reps.iter().map(|r| r.id.clone()));
        crate::proxy::rebuild_now(app).await;
        tokio::time::sleep(Duration::from_secs(s.spec.rollout.drain_s.into())).await;
        let removed = async {
            for r in &reps {
                runtime::stop_and_remove(app, r, 30).await?;
            }
            anyhow::Ok(())
        }
        .await;
        let mut draining = util::lock(&app.proxy.draining);
        for r in &reps {
            draining.remove(&r.id);
        }
        removed?;
    }
    let nodes: std::collections::BTreeSet<String> = runtime::replicas(app, &s.id).await?.into_iter().filter(|r| r.deploy == live).map(|r| r.node).collect();
    // A deploy that went live meanwhile (a server's removal moving it) wrote where it runs.
    if runtime::live_deploy(app, &s.id).as_deref() != Some(live.as_str()) {
        return Ok(());
    }
    app.db.set_state(&format!("nodes:{}", s.id), &nodes.into_iter().collect::<Vec<_>>().join(","))?;
    Ok(())
}

/// Images of earlier successful deploys, newest first, for rollbacks.
pub fn previous_images(app: &App, service_id: &str, limit: u32) -> Result<Vec<(String, String)>> {
    Ok(app.db.rows(
        "SELECT id, image FROM deploys WHERE service_id = ?1 AND status = 'live' AND image IS NOT NULL ORDER BY created_at DESC LIMIT ?2",
        params![service_id, limit],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Triggers whose cut-off deploy is queued again. Replica, drain and migration deploys have their
/// own restart handling, which a second deploy would race; a cut `replication` deploy waits for
/// the service's next deploy.
const RETRIED: &[&str] = &["push", "webhook", "manual", "api", "agent", "rollback", "autoupdate", "reschedule"];

/// Deploys left mid-way by a crash or restart: mark them failed, and queue each again once (a
/// copy, unless a newer deploy of its service (not a reschedule, which gives way) is queued, running or done, or it is itself a retry, so a deploy that
/// takes Tugport down can't loop). Queued ones never started (a reload queues the deploys asked
/// for while it drains): all but the newest per service are superseded, and `resume_queued`
/// starts that one.
pub fn recover_interrupted(app: &App) -> Result<()> {
    let now = util::now();
    let cut: Vec<(String, String)> = app.db.rows(
        "SELECT id, trigger FROM deploys d WHERE status IN ('building', 'deploying') AND retry_of IS NULL AND NOT EXISTS (
           SELECT 1 FROM deploys n WHERE n.service_id = d.service_id AND n.status NOT IN ('cancelled', 'superseded')
             AND n.trigger != 'reschedule' AND (n.created_at > d.created_at OR (n.created_at = d.created_at AND n.rowid > d.rowid)))",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    for (old, trigger) in cut.iter().filter(|(_, t)| RETRIED.contains(&t.as_str())) {
        let id = util::id();
        // The image column holds what the cut deploy built or pulled: only rollbacks and reschedules asked for it.
        let mut conn = app.db.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO deploys (id, service_id, status, trigger, actor, ref, commit_sha, commit_message, image, created_at, no_cache, retry_of)
             SELECT ?1, service_id, 'queued', trigger, actor, ref, commit_sha, commit_message, CASE WHEN trigger IN ('rollback', 'reschedule') THEN image END, ?2, no_cache, id FROM deploys WHERE id = ?3",
            params![id, now, old],
        )?;
        tx.execute(
            "UPDATE deploys SET status = 'failed', error = ?1, finished_at = ?2 WHERE id = ?3",
            params![format!("Tugport restarted during this deploy; queued again as {id}"), now, old],
        )?;
        tx.commit()?;
        tracing::info!("queued {trigger} deploy {old} again as {id}: Tugport restarted during it");
    }
    app.db.exec(
        "UPDATE deploys SET status = 'failed', error = 'Tugport restarted during this deploy', finished_at = ?1 WHERE status IN ('building', 'deploying')",
        [now],
    )?;
    let queued: Vec<(String, String)> =
        app.db.rows("SELECT id, service_id FROM deploys WHERE status = 'queued' ORDER BY created_at, rowid", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut newest = HashMap::new();
    for (id, service_id) in queued {
        if let Some(old) = newest.insert(service_id, id) {
            set_status(app, &old, "superseded", Some("a newer deploy was queued"));
        }
    }
    Ok(())
}

/// Start the deploys `recover_interrupted` kept queued, once secrets and routes are restored.
pub fn resume_queued(app: &AppState) -> Result<()> {
    let queued: Vec<(String, String)> = app.db.rows("SELECT id, service_id FROM deploys WHERE status = 'queued'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for (id, service_id) in queued {
        let token = CancellationToken::new();
        util::lock(&app.deployer.queues).insert(service_id.clone(), Queue { running: Some((id.clone(), token.clone())), ..Default::default() });
        tokio::spawn(worker(app.clone(), service_id, id, token));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_shorten_any_sha() {
        let mut d = Deploy {
            id: "d".into(), service_id: "s".into(), status: "live".into(), trigger: "push".into(), actor: None, git_ref: None,
            commit_sha: Some("0123456789abcdef".into()), commit_message: Some("fix it\nbody".into()), image: None, error: None,
            created_at: 0, started_at: None, finished_at: None, no_cache: false, retry_of: None,
        };
        assert_eq!(summary(&d), "0123456 fix it");
        d.commit_sha = Some("ééééé".into());
        d.commit_message = None;
        assert_eq!(summary(&d), "ééééé");
    }

    #[tokio::test]
    async fn a_restart_queues_cut_deploys_again_once_and_keeps_the_newest_queued_one() {
        let dir = crate::testdir::dir().join(format!("tugport-test-{}", util::id()));
        let paths = crate::paths::Paths { etc: dir.join("etc"), data: dir.join("data"), run: dir.join("run") };
        std::fs::create_dir_all(&paths.data).unwrap();
        let db = crate::db::Db::open(&paths.db()).unwrap();
        let selflog = crate::logs::SelfLog::new(dir.join("self"));
        let docker = bollard::Docker::connect_with_custom_transport(
            |_: bollard::BollardRequest| async { Err(bollard::errors::Error::RequestTimeoutError) },
            Some("http://127.0.0.1:1"),
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let app = crate::app::App::new(paths, db, crate::crypto::Keyring::new(&[7; 32]), docker, selflog, 1).unwrap();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        for s in ["r", "s", "t", "u", "v", "w", "x", "y", "z"] {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?1, 'app', '{}', 0, 0)", [s]).unwrap();
        }
        // r: a reschedule queued behind a cut push gives way to its retry. s: a deploy queued during the drain is newer than the cut one. t: a cut push. u: a cut
        // retry. v: a cut replica deploy. w: a cut reschedule. x: the newer deploy was cancelled. y: a
        // same-second deploy saved after the cut one is newer. z: the newer deploy failed.
        for (id, s, status, trigger, at, retry_of) in [
            ("pushing", "r", "building", "push", 1, None),
            ("behind", "r", "queued", "reschedule", 2, None),
            ("cut", "s", "building", "push", 1, None),
            ("older", "s", "queued", "push", 2, None),
            ("newest", "s", "queued", "push", 3, None),
            ("done", "t", "live", "manual", 5, None),
            ("pushed", "t", "deploying", "push", 5, None),
            ("first", "u", "failed", "push", 1, None),
            ("again", "u", "building", "push", 2, Some("first")),
            ("copy", "v", "building", "replica", 1, None),
            ("moved", "w", "deploying", "reschedule", 1, None),
            ("kept", "x", "building", "push", 1, None),
            ("dropped", "x", "cancelled", "push", 2, None),
            ("cut2", "y", "building", "push", 4, None),
            ("later", "y", "queued", "push", 4, None),
            ("stale", "z", "building", "push", 1, None),
            ("broke", "z", "failed", "push", 2, None),
        ] {
            app.db
                .exec(
                    "INSERT INTO deploys (id, service_id, status, trigger, actor, ref, commit_sha, commit_message, image, created_at, no_cache, retry_of)
                     VALUES (?1, ?2, ?3, ?4, 'nikita', 'main', 'abc', 'fix it', 'built:1', ?5, 1, ?6)",
                    params![id, s, status, trigger, at, retry_of],
                )
                .unwrap();
        }
        recover_interrupted(&app).unwrap();
        let status = |id: &str| get(&app, id).unwrap().unwrap().status;
        let retries = |id: &str| app.db.rows(&format!("{SELECT} WHERE retry_of = ?1"), [id], row).unwrap();
        assert_eq!(status("cut"), "failed");
        assert_eq!(status("older"), "superseded");
        assert_eq!(status("newest"), "queued");
        for id in ["cut", "again", "copy", "cut2", "stale"] {
            assert_eq!(status(id), "failed");
            assert!(retries(id).is_empty(), "{id} is not queued again");
        }
        let [t] = &retries("pushed")[..] else { panic!("the cut push is queued again once") };
        assert_eq!(t.retry_of.as_deref(), Some("pushed"));
        assert_eq!((t.status.as_str(), t.trigger.as_str(), t.actor.as_deref(), t.git_ref.as_deref()), ("queued", "push", Some("nikita"), Some("main")));
        assert_eq!((t.commit_sha.as_deref(), t.commit_message.as_deref(), t.image.as_deref(), t.no_cache), (Some("abc"), Some("fix it"), None, true));
        let pushed = get(&app, "pushed").unwrap().unwrap();
        assert_eq!((pushed.status, pushed.error), ("failed".into(), Some(format!("Tugport restarted during this deploy; queued again as {}", t.id))));
        let [w] = &retries("moved")[..] else { panic!("the cut reschedule is queued again once") };
        assert_eq!(w.image.as_deref(), Some("built:1"), "a reschedule keeps its image");
        assert_eq!(retries("kept").len(), 1, "a cancelled newer deploy doesn't count");
        assert_eq!(retries("pushing").len(), 1, "a reschedule behind it doesn't count");
        assert_eq!(status("behind"), "superseded", "the retried push places the service anew");
        // Once: a second restart retries neither the originals nor anything else.
        recover_interrupted(&app).unwrap();
        assert_eq!(app.db.row("SELECT COUNT(*) FROM deploys WHERE retry_of IS NOT NULL", [], |r| r.get::<_, i64>(0)).unwrap(), Some(5));
        resume_queued(&app).unwrap();
        let queues = util::lock(&app.deployer.queues);
        let mut started: Vec<_> = queues.keys().cloned().collect();
        started.sort();
        assert_eq!(started, ["r", "s", "t", "w", "x", "y"], "the newest queued deploy of each service starts");
    }

    /// A reschedule queued behind a running deploy (a push still building) neither cancels it,
    /// even under the default cancel policy, nor replaces a deploy waiting behind it, and deploys
    /// the image that is live when it runs, not the one live when it was queued.
    #[tokio::test]
    async fn a_reschedule_waits_for_a_deploy_under_way() {
        let app = App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'web', 'app', '{}', 0, 0)", []).unwrap();
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES ('old', 's', 'live', 'push', 'web:1', 0)", []).unwrap();
        runtime::set_live_deploy(&app, "s", "old").unwrap();
        let s = store::service(&app, "s").unwrap().unwrap();
        assert_eq!(s.spec.deploy_policy.unwrap_or(app.settings().deploy_policy), DeployPolicy::Cancel);
        let reschedule = || enqueue(&app, &s, Request { trigger: "reschedule".into(), image: runtime::live_image(&app, "s"), ..Default::default() }).unwrap();
        app.deployer.set_busy("s", true);
        let token = util::lock(&app.deployer.queues)["s"].running.clone().unwrap().1;

        let moved = reschedule();
        assert!(!token.is_cancelled(), "the running deploy goes on");
        assert_eq!(util::lock(&app.deployer.queues)["s"].waiting.as_deref(), Some(moved.as_str()), "it waits its turn");

        // The push goes live meanwhile: the reschedule deploys it, not the image it was queued with.
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES ('new', 's', 'live', 'push', 'web:2', 1)", []).unwrap();
        runtime::set_live_deploy(&app, "s", "new").unwrap();
        let d = get(&app, &moved).unwrap().unwrap();
        assert_eq!(d.image.as_deref(), Some("web:1"));
        assert_eq!(requested_image(&app, &d).as_deref(), Some("web:2"));

        // A deploy already waiting places the service anew itself: a reschedule doesn't replace it.
        util::lock(&app.deployer.queues).get_mut("s").unwrap().waiting = Some("pushed".into());
        let late = reschedule();
        assert!(!token.is_cancelled());
        assert_eq!(util::lock(&app.deployer.queues)["s"].waiting.as_deref(), Some("pushed"), "the waiting deploy stays");
        assert_eq!(get(&app, &late).unwrap().unwrap().status, "superseded");
        assert!(util::lock(&app.deployer.queues)["s"].owed, "it is owed");

        // A newer deploy that cancels a running reschedule owes one too.
        util::lock(&app.deployer.queues).insert("s".into(), Queue { running: Some((moved.clone(), token.clone())), ..Default::default() });
        enqueue(&app, &s, Request { trigger: "push".into(), ..Default::default() }).unwrap();
        assert!(token.is_cancelled());
        assert!(util::lock(&app.deployer.queues)["s"].owed);

        // So does one that replaces a waiting reschedule.
        app.deployer.set_busy("s", true);
        let waiting = reschedule();
        enqueue(&app, &s, Request { trigger: "push".into(), ..Default::default() }).unwrap();
        assert_eq!(get(&app, &waiting).unwrap().unwrap().status, "superseded");
        assert!(util::lock(&app.deployer.queues)["s"].owed);

        // A reschedule that waited while the service was stopped leaves it stopped.
        app.db.set_state("stopped:s", "1").unwrap();
        let stopped = insert(&app, &s, &Request { trigger: "reschedule".into(), ..Default::default() }).unwrap();
        run(&app, "s", &stopped, CancellationToken::new()).await;
        assert_eq!(get(&app, &stopped).unwrap().unwrap().status, "cancelled");
        app.deployer.set_busy("s", false);
    }

    /// A queue owing a reschedule runs one when its deploys put nothing live, and only then.
    #[tokio::test]
    async fn an_owed_reschedule_runs_when_nothing_went_live() {
        let app = App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        for s in ["s", "t"] {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?1, 'app', '{}', 0, 0)", [s]).unwrap();
        }
        // s: the deploy it gave way to failed. t: it went live.
        for (id, s, status) in [("old", "s", "live"), ("failed", "s", "failed"), ("pushed", "t", "live")] {
            app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES (?1, ?2, ?3, 'push', 'web:1', 0)", [id, s, status]).unwrap();
        }
        runtime::set_live_deploy(&app, "s", "old").unwrap();
        runtime::set_live_deploy(&app, "t", "pushed").unwrap();
        let owing = || Queue { owed: true, ..Default::default() };
        let mut q = owing();
        let next = next_after(&app, &mut q, "s", "failed").expect("the failed deploy left it where it was");
        let d = get(&app, &next).unwrap().unwrap();
        assert_eq!((d.trigger.as_str(), d.status.as_str(), d.image.as_deref()), ("reschedule", "queued", Some("web:1")));
        assert!(!q.owed && next_after(&app, &mut q, "s", &next).is_none(), "owed once");
        assert_eq!(next_after(&app, &mut owing(), "t", "pushed"), None, "the live deploy placed it anew");
        // A deploy waiting runs first; the debt stays for after it.
        let mut q = Queue { waiting: Some("w".into()), ..owing() };
        assert_eq!(next_after(&app, &mut q, "s", "failed").as_deref(), Some("w"));
        assert!(q.owed);
        // Nothing starts a stopped service, and nothing is owed once its deploys are all cancelled.
        app.db.set_state("stopped:s", "1").unwrap();
        assert_eq!(next_after(&app, &mut owing(), "s", "failed"), None);
        app.db.del_state("stopped:s").unwrap();
        util::lock(&app.deployer.queues).insert("s".into(), owing());
        cancel_all(&app, "s");
        assert!(!util::lock(&app.deployer.queues)["s"].owed);
    }

    /// A Compose cancel mid-`up` removes the containers Docker finishes creating after its first
    /// listing, and `current` never returns a cancelled deploy's container, live ones it does. It
    /// starts again what `up` had reached, and only then restores what is gone.
    #[tokio::test]
    async fn a_compose_cancel_removes_creates_that_land_after_it_listed() {
        use axum::http::{Method, Uri};
        use std::sync::{Arc, Mutex};
        let of = |id: &str, deploy: &str, state: &str, svc: &str| {
            serde_json::json!({ "Id": id, "Names": [format!("/{id}")], "State": state, "Created": 0,
                "Labels": { "tugport.managed": "true", "tugport.service": "s", "tugport.deploy": deploy, "com.docker.compose.service": svc } })
        };
        let container = |id: &str, deploy: &str, state: &str| of(id, deploy, state, "web");
        // The live stack's container, and one a cancelled deploy left earlier.
        let listed = Arc::new(Mutex::new(vec![container("old", "d1", "running"), container("gone", "d0", "created")]));
        let late = Arc::new(Mutex::new(Some(container("late", "d2", "created"))));
        let removed = Arc::new(Mutex::new(vec![]));
        let started = Arc::new(Mutex::new(vec![]));
        let (l, la, rm, st) = (listed.clone(), late.clone(), removed.clone(), started.clone());
        let api = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let (l, la, rm, st) = (l.clone(), la.clone(), rm.clone(), st.clone());
            async move {
                let id = uri.path().trim_end_matches("/stop").trim_end_matches("/start").rsplit('/').next().unwrap_or_default().to_string();
                if uri.path().ends_with("/start") {
                    util::lock(&st).push(id);
                } else if method == Method::DELETE {
                    util::lock(&l).retain(|c| c["Id"] != id.as_str());
                    util::lock(&rm).push(id);
                } else if method == Method::GET {
                    let now = util::lock(&l).clone();
                    // Docker finishes the in-flight create right after the first listing.
                    if let Some(c) = util::lock(&la).take() {
                        util::lock(&l).push(c);
                    }
                    return axum::Json(now).into_response();
                }
                axum::http::StatusCode::NO_CONTENT.into_response()
            }
        });
        use axum::response::IntoResponse;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, api).await });
        let dir = crate::testdir::dir().join(format!("tugport-test-{}", util::id()));
        let paths = crate::paths::Paths { etc: dir.join("etc"), data: dir.join("data"), run: dir.join("run") };
        std::fs::create_dir_all(&paths.data).unwrap();
        let db = crate::db::Db::open(&paths.db()).unwrap();
        let docker = bollard::Docker::connect_with_http(&format!("http://{addr}"), 5, bollard::API_DEFAULT_VERSION).unwrap();
        let app = crate::app::App::new(paths, db, crate::crypto::Keyring::new(&[7; 32]), docker, crate::logs::SelfLog::new(dir.join("self")), 1).unwrap();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'web', 'compose', '{}', 0, 0)", []).unwrap();
        for (id, status) in [("d0", "cancelled"), ("d1", "live"), ("d2", "deploying")] {
            app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, created_at) VALUES (?1, 's', ?2, 'push', 0)", params![id, status]).unwrap();
        }
        runtime::set_live_deploy(&app, "s", "d1").unwrap();
        let s = store::service(&app, "s").unwrap().unwrap();
        let ids = |r: Vec<Replica>| r.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(runtime::current(&app, &s).await.unwrap()), ["old"]);
        assert_eq!(ids(runtime::current(&app, &s).await.unwrap()), ["old", "late"], "a running deploy's containers count");
        util::lock(&late).replace(container("late2", "d2", "created"));
        // A cancel before `up` (no turn yet) sends no creates and sweeps nothing late.
        cleanup_after_cancel(&app, &s, "d2", None, &|_| {}).await;
        assert_eq!(*util::lock(&removed), ["late"]);
        util::lock(&late).replace(container("late3", "d2", "created"));
        cleanup_after_cancel(&app, &s, "d2", Some((crate::sleep::turn("s").lock_owned().await, vec![])), &|_| {}).await;
        assert_eq!(*util::lock(&removed), ["late", "late2", "late3"]);
        assert_eq!(ids(runtime::replicas(&app, "s").await.unwrap()), ["old", "gone"]);
        // Mid-`up`: api's new container exists and its old one was stopped, cache's old one is gone
        // and web's was not reached. No live file was kept, so the restore can only say so.
        util::lock(&listed).extend([of("api-old", "d1", "exited", "api"), of("api-new", "d2", "created", "api")]);
        util::lock(&late).replace(container("late4", "d2", "created"));
        let ran = |id: &str, svc: &str| Replica { id: id.into(), node: "local".into(), compose_service: Some(svc.into()), state: "running".into(), ..Default::default() };
        let sent = vec![ran("old", "web"), ran("api-old", "api"), ran("cache-old", "cache")];
        let logs = Mutex::new(vec![]);
        cleanup_after_cancel(&app, &s, "d2", Some((crate::sleep::turn("s").lock_owned().await, sent)), &|l| util::lock(&logs).push((l.to_string(), util::lock(&removed).clone()))).await;
        assert_eq!(*util::lock(&started), ["api-old"], "web's old container is left alone");
        let logs = util::lock(&logs).clone();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].0, "Could not start api, cache again: no copy of the live version was kept, deploy again");
        assert_eq!(logs[0].1[3..], ["api-new", "late4"], "after the sweep");
        // dep (`restart: true`) is stopped for the restore, which fails: it is started again.
        let live = app.paths.sources().join("s");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("compose-live.yml"), "x-tugport-directory: /nonexistent\nservices:\n  db: {}\n  dep: {depends_on: {db: {restart: true}}}\n").unwrap();
        util::lock(&listed).push(of("dep-old", "d1", "exited", "dep"));
        let logs = Mutex::new(vec![]);
        cleanup_after_cancel(&app, &s, "d2", Some((crate::sleep::turn("s").lock_owned().await, vec![ran("dep-old", "dep")])), &|l| util::lock(&logs).push(l.to_string())).await;
        assert_eq!(*util::lock(&logs), ["Could not start dep again: the live version's folder is gone, deploy again"]);
        assert_eq!(*util::lock(&started), ["api-old", "dep-old"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
