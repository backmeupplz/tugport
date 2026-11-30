//! Alerts: thresholds that hold for a while, crash loops, out-of-memory kills and replicas that
//! stay unhealthy.

use crate::app::{App, AppState};
use crate::metrics::{Snapshot, percent};
use crate::{runtime, store, util};
use rusqlite::params;
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Threshold alerts for a server's snapshot (`node` None = the panel's own server).
pub async fn evaluate(app: &App, node: Option<&crate::nodes::NodeHandle>, s: &Snapshot) {
    let a = app.settings().alerts;
    let memory = percent(s.memory.used, s.memory.total);
    let mut checks: Vec<(String, bool, String)> = vec![
        ("cpu".into(), s.cpu > a.cpu_percent, format!("CPU is at {:.0}%", s.cpu)),
        ("memory".into(), memory > a.memory_percent, format!("Memory is at {:.0}%", memory)),
    ];
    for d in &s.disks {
        let p = percent(d.used, d.total);
        checks.push((format!("disk:{}", d.mount), p > a.disk_percent, format!("Disk {} is {:.0}% full", d.mount, p)));
    }
    for g in &s.gpus {
        if let Some(t) = g.temp {
            checks.push((format!("gpu-temp:{}", g.index), t > a.gpu_temp_c, format!("GPU {} ({}) is at {:.0}°C", g.index, g.name, t)));
        }
    }
    let now = util::now();
    for (key, firing, msg) in checks {
        let (key, msg) = match node {
            Some(n) => (format!("{}:{key}", n.id), format!("{}: {msg}", n.name)),
            None => (key, msg),
        };
        let row: Option<(i64, Option<i64>)> = app.db.row("SELECT since, last_notified FROM alerts WHERE key = ?1", [&key], |r| Ok((r.get(0)?, r.get(1)?))).ok().flatten();
        match (firing, row) {
            (true, None) => {
                let _ = app.db.exec("INSERT INTO alerts (key, firing, since, message) VALUES (?1, 1, ?2, ?3)", params![key, now, msg]);
            }
            (true, Some((since, None))) if now - since >= a.for_minutes as i64 * 60 => {
                crate::notify::event(app, "alert", &format!("Alert: {msg}"), &format!("It has lasted {} minutes.", (now - since) / 60), None).await;
                let _ = app.db.exec("UPDATE alerts SET last_notified = ?1, message = ?2 WHERE key = ?3", params![now, msg, key]);
                app.emit("alert", None, None, serde_json::json!({ "key": key, "message": msg, "firing": true }));
            }
            (false, Some((_, notified))) => {
                if notified.is_some() {
                    crate::notify::event(app, "alert", &format!("Resolved: {key}"), "Back to normal.", None).await;
                    app.emit("alert", None, None, serde_json::json!({ "key": key, "firing": false }));
                }
                let _ = app.db.exec("DELETE FROM alerts WHERE key = ?1", [&key]);
            }
            _ => {}
        }
    }
}

/// Crash loops (3+ exits in 10 minutes) and out-of-memory kills of managed containers.
pub async fn watch_events(app: AppState) {
    crate::nodes::for_each_node(app, |app, node| watch_on(app, node.docker.clone())).await;
}

async fn watch_on(app: AppState, docker: bollard::Docker) {
    use futures_util::StreamExt;
    let mut exits: HashMap<String, VecDeque<i64>> = HashMap::new();
    let mut quiet_until: HashMap<String, i64> = HashMap::new();
    // Containers being stopped on purpose (Docker sends them a kill first): their exit is no crash.
    let mut stopping: HashMap<String, i64> = HashMap::new();
    let mut filters = runtime::managed();
    filters.insert("type".into(), vec!["container".into()]);
    let mut events = docker.events(Some(bollard::query_parameters::EventsOptions { filters: Some(filters), ..Default::default() }));
    while let Some(Ok(e)) = events.next().await {
        let action = e.action.unwrap_or_default();
        let status = matches!(action.as_str(), "start" | "die" | "oom" | "pause" | "unpause") || action.starts_with("health_status");
        if !status && action != "kill" {
            continue;
        }
        let attrs = e.actor.and_then(|a| a.attributes).unwrap_or_default();
        let Some(service_id) = attrs.get(runtime::L_SERVICE).cloned() else { continue };
        let name = attrs.get("name").cloned().unwrap_or_default();
        let Ok(Some(s)) = store::service(&app, &service_id) else { continue };
        let now = util::now();
        match action.as_str() {
            "kill" => {
                stopping.retain(|_, t| now - *t < 120);
                stopping.insert(name.clone(), now);
            }
            "oom" => {
                crate::notify::event(&app, "service.oom", &format!("{}/{} ran out of memory", s.project, s.name), &format!("Container {name} was killed for using too much memory."), Some(&s)).await;
            }
            "die" => {
                let code = attrs.get("exitCode").cloned().unwrap_or_default();
                let deliberate = stopping.remove(&name).is_some_and(|t| now - t < 120);
                if code != "0" && !deliberate {
                    *util::lock(&app.metrics.restarts).entry(service_id.clone()).or_default() += 1;
                    let q = exits.entry(service_id.clone()).or_default();
                    q.push_back(now);
                    while q.front().is_some_and(|t| now - t > 600) {
                        q.pop_front();
                    }
                    if q.len() >= 3 && quiet_until.get(&service_id).is_none_or(|t| *t < now) {
                        quiet_until.insert(service_id.clone(), now + 1800);
                        crate::notify::event(
                            &app,
                            "service.crashing",
                            &format!("{}/{} keeps crashing", s.project, s.name),
                            &format!("It exited {} times in 10 minutes (last exit code {code}).", q.len()),
                            Some(&s),
                        )
                        .await;
                    }
                }
            }
            _ => {}
        }
        if status {
            status_changed(&app, &s, &action, &name);
        }
    }
}

/// Tell watchers the service's state after one of its containers changed.
fn status_changed(app: &AppState, s: &store::Service, event: &str, container: &str) {
    let (app, s, event, container) = (app.clone(), s.clone(), event.to_string(), container.to_string());
    tokio::spawn(async move {
        let st = runtime::service_status(&app, &s).await;
        let data = serde_json::json!({ "event": event, "container": container, "state": st["state"], "running": st["running"], "desired": st["desired"] });
        app.emit("service.status", Some(&s.project_id), Some(&s.id), data);
    });
}

/// A service whose live replicas fail their Docker health check, kept in `state` so an upgrade
/// neither forgets the backoff nor the notice it owes. Defaults fill in what 0.1.58 didn't keep.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Sick {
    /// The replicas failing now (container ids), each since when: only those failing for `hold`
    /// are named and restarted.
    failing: BTreeMap<String, i64>,
    /// When one last failed: a notified spell ends once none has for `hold`, even with one down.
    last_failed: i64,
    notified: bool,
    restarts: u32,
    last_restart: i64,
    /// The live deploy this was about: a new one starts afresh.
    deploy: Option<String>,
}

/// What one look at a service's live replicas found.
#[derive(Debug, PartialEq)]
enum Look {
    /// These (container ids) run and fail their check.
    Failing(Vec<String>),
    /// None fails, and one is starting (for a while only: its check then passes or fails).
    Starting,
    /// None fails, though one is down or on a server that can't be listed (perhaps for good).
    Down,
    /// Every one runs and passes (or has no check).
    Passing,
}

#[derive(Debug, Default, PartialEq)]
struct Act {
    notify: bool,
    /// Those failing for `hold` (container ids).
    held: Vec<String>,
    restart: bool,
    /// A notified spell ended: every replica passes again,
    recovered: bool,
    /// none has failed for `hold` though not all run,
    quiet: bool,
    /// or a new deploy replaced them.
    replaced: bool,
}

/// One look at a service whose live deploy is `live`. Restarts follow `hold` apart at first,
/// then twice as far each time up to an hour, and the count is forgotten after an hour without
/// one, or with a new deploy.
fn step(st: Option<Sick>, look: &Look, live: Option<&str>, now: i64, hold: i64, restart: bool) -> (Option<Sick>, Act) {
    let mut act = Act::default();
    let mut st = match st {
        Some(st) if st.deploy.is_some() && st.deploy.as_deref() != live => {
            act.replaced = st.notified;
            Sick::default()
        }
        st => st.unwrap_or_default(),
    };
    st.deploy = live.map(str::to_string);
    // Kept by 0.1.58, which didn't record it: count from now.
    if st.notified && st.last_failed == 0 {
        st.last_failed = now;
    }
    match look {
        Look::Failing(ids) => {
            st.failing.retain(|id, _| ids.contains(id));
            for id in ids {
                st.failing.entry(id.clone()).or_insert(now);
            }
            st.last_failed = now;
            act.held = st.failing.iter().filter(|(_, since)| now - **since >= hold).map(|(id, _)| id.clone()).collect();
            if !act.held.is_empty() {
                // A new spell an hour after the last restart backs off from the start again.
                if !st.notified && now - st.last_restart >= 3600 {
                    st.restarts = 0;
                }
                act.notify = !st.notified;
                st.notified = true;
                let wait = (hold << st.restarts.min(6)).min(3600.max(hold));
                if restart && (st.restarts == 0 || now - st.last_restart >= wait) {
                    act.restart = true;
                    st.restarts += 1;
                    st.last_restart = now;
                }
            }
        }
        // Nothing fails now: a spell that never got to its notice is over; a notified one once
        // every replica passes, or none has failed for `hold` (not while one is starting, as
        // after a restart).
        _ => {
            st.failing.clear();
            if st.notified && (*look == Look::Passing || (*look == Look::Down && now - st.last_failed >= hold)) {
                st.notified = false;
                act.recovered = *look == Look::Passing;
                act.quiet = !act.recovered;
            }
        }
    }
    if !st.notified && st.failing.is_empty() && now - st.last_restart >= 3600 {
        st.restarts = 0;
    }
    let kept = st.notified || !st.failing.is_empty() || st.restarts > 0;
    (kept.then_some(st), act)
}

/// Live replicas whose Docker health check keeps failing: a notice after `alerts.for_minutes`,
/// another once they pass again, and a restart when the service has `health.restart_unhealthy`.
pub async fn watch_health(app: AppState) {
    util::every(30, "watching replica health", || health_tick(&app)).await;
}

async fn health_tick(app: &AppState) -> anyhow::Result<()> {
    let listing = runtime::all_replicas(app).await?;
    let hold = i64::from(app.settings().alerts.for_minutes.max(1)) * 60;
    // Side by side: one service's slow restart doesn't hold up the others' notices, nor does
    // one's error end the rest.
    let looks = store::services(app, None)?.into_iter().map(|s| {
        let reps = listing.get(&s.id).map(Vec::as_slice).unwrap_or_default();
        async move {
            if let Err(e) = check_health(app, &s, reps, hold).await {
                tracing::warn!("watching the health of {}/{}: {e:#}", s.project, s.name);
            }
        }
    });
    futures_util::future::join_all(looks).await;
    Ok(())
}

async fn check_health(app: &AppState, s: &store::Service, reps: &[runtime::Replica], hold: i64) -> anyhow::Result<()> {
    let key = format!("unhealthy:{}", s.id);
    let st: Option<Sick> = app.db.state::<String>(&key).and_then(|v| serde_json::from_str(&v).ok());
    // Deploys check health themselves; a stopped or asleep service has nothing to check.
    if s.kind == "compose" || app.deployer.busy(&s.id) {
        return Ok(());
    }
    if crate::nodes::stopped(app, &s.id) {
        if st.is_some() {
            app.db.del_state(&key)?;
        }
        return Ok(());
    }
    let live = runtime::live_deploy(app, &s.id);
    let all: Vec<&runtime::Replica> = reps.iter().filter(|r| live.as_deref().is_none_or(|l| r.deploy == l)).collect();
    let sick: Vec<&runtime::Replica> = all.iter().copied().filter(|r| failing(r)).collect();
    let unlisted = app.db.state::<String>(&format!("nodes:{}", s.id)).is_some_and(|n| n.split(',').any(|id| !crate::nodes::online(app, id)));
    let look = look_at(&all, unlisted);
    if st.is_none() && !matches!(look, Look::Failing(_)) {
        return Ok(());
    }
    let (next, act) = step(st.clone(), &look, live.as_deref(), util::now(), hold, s.spec.health.restart_unhealthy);
    let held: Vec<&runtime::Replica> = sick.iter().copied().filter(|r| act.held.contains(&r.id)).collect();
    // Before the restart, which can start a new check log.
    let out = match held.first() {
        Some(r) if act.notify => last_check_output(app, r).await,
        _ => None,
    };
    let restarted = if act.restart { restart(app, s, live.as_deref(), &held).await } else { Some(vec![]) };
    // Stopped, put to sleep or deployed meanwhile: nothing to say or count yet; the next look
    // decides again. A failed restart does count, so it isn't retried every tick.
    let Some(restarted) = restarted else { return Ok(()) };
    match &next {
        Some(n) if next != st => app.db.set_state(&key, &serde_json::to_string(n)?)?,
        None if st.is_some() => app.db.del_state(&key)?,
        _ => {}
    }
    let what = format!("{}/{}", s.project, s.name);
    if act.replaced {
        crate::notify::event(app, "service.unhealthy.recovered", &format!("{what} was deployed again"), "A new deploy replaced the replicas that failed their health check. Tugport watches the new ones from scratch.", Some(s)).await;
    }
    if act.notify {
        let names = held.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ");
        let mut body = format!("Failing its health check for {}: {names}.", count(hold / 60, "minute"));
        if let Some(out) = out {
            body.push_str(&format!(" The last check said: {out}"));
        }
        if !restarted.is_empty() {
            body.push_str(&format!("\nTugport restarted {}.", restarted.join(", ")));
        } else if !s.spec.health.restart_unhealthy {
            body.push_str("\nTurn on restarts in its health check settings to have Tugport restart it.");
        }
        crate::notify::event(app, "service.unhealthy", &format!("{what} is unhealthy"), &body, Some(s)).await;
    }
    if act.recovered {
        let restarts = st.map_or(0, |st| st.restarts);
        let body = if restarts > 0 { format!("It passes its health check again after {}.", count(restarts.into(), "restart")) } else { "It passes its health check again.".into() };
        crate::notify::event(app, "service.unhealthy.recovered", &format!("{what} is healthy again"), &body, Some(s)).await;
    }
    if act.quiet {
        let body = format!(
            "None of its replicas has failed its health check for {}, but not all of them run or can be listed, so it may not be healthy yet.",
            count(hold / 60, "minute")
        );
        crate::notify::event(app, "service.unhealthy.recovered", &format!("{what} no longer fails its health check"), &body, Some(s)).await;
    }
    Ok(())
}

fn failing(r: &runtime::Replica) -> bool {
    r.state == "running" && r.health.as_deref() == Some("unhealthy")
}

/// Passing only once every replica runs and passes: not while one is down, starting after a
/// restart or on a server that can't be listed (`unlisted`). Starting comes first: it passes or
/// fails within a while, whereas one may stay down.
fn look_at(all: &[&runtime::Replica], unlisted: bool) -> Look {
    if all.iter().any(|r| failing(r)) {
        Look::Failing(all.iter().filter(|r| failing(r)).map(|r| r.id.clone()).collect())
    } else if all.iter().any(|r| r.state == "running" && r.health.as_deref() == Some("starting")) {
        Look::Starting
    } else if all.is_empty() || unlisted || all.iter().any(|r| r.state != "running") {
        Look::Down
    } else {
        Look::Passing
    }
}

/// Restart `sick` replicas unless the service was stopped, put to sleep or deployed meanwhile
/// (None); the names of those that restarted. Under the same turn as starts, stops, wake-ups and
/// stop-first rollouts, since Docker's restart also starts a stopped container. Not cut short:
/// Docker takes as long as the container's stop allows, and giving the turn up while it
/// restarts would let a rollout stop the old version under it.
pub(crate) async fn restart(app: &App, s: &store::Service, live: Option<&str>, sick: &[&runtime::Replica]) -> Option<Vec<String>> {
    let gate = crate::sleep::turn(&s.id);
    // Not for long: a rollout or a start may hold it for minutes, and the tick waits for every
    // service (the next look tries again).
    let Ok(_turn) = tokio::time::timeout(std::time::Duration::from_secs(10), gate.lock()).await else { return None };
    // A deploy queued meanwhile waits for this turn before it stops anything.
    if crate::nodes::stopped(app, &s.id) || app.deployer.busy(&s.id) || runtime::live_deploy(app, &s.id).as_deref() != live {
        return None;
    }
    let mut restarted = vec![];
    for r in sick {
        // A stop waits for this turn: don't keep it waiting through the rest, nor say anything.
        if crate::nodes::stopped(app, &s.id) {
            return None;
        }
        tracing::warn!("{}/{}: restarting {}, which stays unhealthy", s.project, s.name, r.name);
        match runtime::restart(app, &r.node, &r.id).await {
            Ok(()) => restarted.push(r.name.clone()),
            Err(e) => tracing::warn!("restarting {}: {e:#}", r.name),
        }
    }
    Some(restarted)
}

fn count(n: i64, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// What a replica's latest health check printed, shortened.
async fn last_check_output(app: &App, r: &runtime::Replica) -> Option<String> {
    let i = app.docker_on(&r.node).ok()?.inspect_container(&r.id, None::<bollard::query_parameters::InspectContainerOptions>).await.ok()?;
    let out = i.state?.health?.log?.pop()?.output?;
    let out: String = out.trim().chars().take(300).collect();
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failing_now(ids: &[&str]) -> Look {
        Look::Failing(ids.iter().map(|i| i.to_string()).collect())
    }

    fn held(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|i| i.to_string()).collect()
    }

    #[test]
    fn unhealthy_replicas_notify_restart_with_backoff_and_recover() {
        let (hold, d) = (300, Some("d1"));
        let a = || failing_now(&["a"]);
        // Not yet for `hold`: nothing.
        let (st, act) = step(None, &a(), d, 0, hold, true);
        assert_eq!(act, Act::default());
        // After it: one notice and a restart.
        let (st, act) = step(st, &a(), d, 300, hold, true);
        assert_eq!(act, Act { notify: true, held: held(&["a"]), restart: true, ..Act::default() });
        // Starting again after the restart is no recovery and changes nothing, however long.
        let (st, act) = step(st, &Look::Starting, d, 330, hold, true);
        assert_eq!((act, st.as_ref().map(|s| s.restarts)), (Act::default(), Some(1)));
        let (st, act) = step(st, &Look::Starting, d, 330 + 2 * hold, hold, true);
        assert_eq!((act, st.as_ref().map(|s| s.notified)), (Act::default(), Some(true)));
        // Failing again: no second notice, and the next restart waits for `hold` since it
        // failed again and twice as long since the last one.
        let (st, act) = step(st, &a(), d, 600, hold, true);
        assert_eq!(act, Act::default());
        let (st, act) = step(st, &a(), d, 900, hold, true);
        assert_eq!(act, Act { held: held(&["a"]), restart: true, ..Act::default() });
        let (st, act) = step(st, &a(), d, 900 + 1199, hold, true);
        assert!(!act.restart);
        let (st, act) = step(st, &a(), d, 900 + 1200, hold, true);
        assert!(act.restart);
        // Recovered: one notice; the restart count stays for the backoff, then goes.
        let (st, act) = step(st, &Look::Passing, d, 2200, hold, true);
        assert_eq!(act, Act { recovered: true, ..Act::default() });
        let kept = st.clone().unwrap();
        assert_eq!((kept.failing.len(), kept.notified, kept.restarts), (0, false, 3));
        let (st2, act) = step(st.clone(), &Look::Passing, d, 2300, hold, true);
        assert_eq!((act, &st2), (Act::default(), &st));
        // Failing again soon: a new notice after `hold`, its restart backed off by the count.
        let (st3, act) = step(st.clone(), &a(), d, 2400, hold, true);
        assert_eq!(act, Act::default());
        let (st3, act) = step(st3, &a(), d, 2700, hold, true);
        assert_eq!(act, Act { notify: true, held: held(&["a"]), ..Act::default() });
        let (_, act) = step(st3, &a(), d, 2100 + 2400, hold, true);
        assert!(act.restart);
        assert_eq!(step(st.clone(), &Look::Passing, d, 2100 + 3600, hold, true).0, None);
        // Also while one is down or starting.
        assert_eq!(step(st.clone(), &Look::Down, d, 2100 + 3600, hold, true).0, None);
        // A spell that ends before its notice with a replica down or starting is over: the next
        // one waits for `hold` again.
        let (st, _) = step(None, &a(), d, 0, hold, true);
        let (st, act) = step(st, &Look::Starting, d, 200, hold, true);
        assert_eq!((&st, act), (&None, Act::default()));
        let (st, act) = step(st, &a(), d, 250, hold, true);
        assert_eq!((st.as_ref().map(|s| s.failing["a"]), act), (Some(250), Act::default()));
        // Without restarts: only the notices, and nothing kept after recovery.
        let (st, _) = step(None, &a(), d, 0, hold, false);
        let (st, act) = step(st, &a(), d, 300, hold, false);
        assert_eq!(act, Act { notify: true, held: held(&["a"]), ..Act::default() });
        assert_eq!(step(st, &Look::Passing, d, 400, hold, false), (None, Act { recovered: true, ..Act::default() }));
    }

    /// A new spell an hour after the last restart doesn't inherit the old spell's backoff.
    #[test]
    fn a_new_spell_forgets_old_restarts() {
        let (hold, d) = (300, Some("d1"));
        let st = Some(Sick { restarts: 6, deploy: Some("d1".into()), ..Sick::default() });
        let (st, _) = step(st, &failing_now(&["a"]), d, 3540, hold, true);
        let (st, act) = step(st, &failing_now(&["a"]), d, 3840, hold, true);
        assert_eq!((act.restart, st.map(|s| s.restarts)), (true, Some(1)));
    }

    /// One that only just failed is neither named nor restarted with one that failed for `hold`.
    #[test]
    fn each_replica_is_held_for_itself() {
        let (hold, d) = (300, Some("d1"));
        let (st, _) = step(None, &failing_now(&["a"]), d, 0, hold, true);
        let (st, act) = step(st, &failing_now(&["a", "b"]), d, 300, hold, true);
        assert_eq!((act.notify, act.held, act.restart), (true, held(&["a"]), true));
        // `a` restarts and starts; `b` keeps failing and is restarted once the backoff allows.
        let (st, act) = step(st, &failing_now(&["b"]), d, 330, hold, true);
        assert_eq!(act, Act::default());
        let (st, act) = step(st, &failing_now(&["b"]), d, 600, hold, true);
        assert_eq!((act.notify, act.held, act.restart), (false, held(&["b"]), false));
        let (_, act) = step(st, &failing_now(&["b"]), d, 900, hold, true);
        assert_eq!((act.held, act.restart), (held(&["b"]), true));
    }

    /// A notified spell with a replica that stays down (stopped by a wake-up, its server offline)
    /// ends once none has failed for `hold`, and the next one gets its notice again.
    #[test]
    fn a_spell_with_a_replica_down_ends() {
        let (hold, d) = (300, Some("d1"));
        let (st, _) = step(None, &failing_now(&["a"]), d, 0, hold, false);
        let (st, _) = step(st, &failing_now(&["a"]), d, 300, hold, false);
        let (st, act) = step(st, &Look::Down, d, 599, hold, false);
        assert_eq!(act, Act::default());
        let (st, act) = step(st, &Look::Down, d, 600, hold, false);
        assert_eq!((st.clone(), act), (None, Act { quiet: true, ..Act::default() }));
        let (st, _) = step(st, &failing_now(&["a"]), d, 700, hold, false);
        assert!(step(st, &failing_now(&["a"]), d, 1000, hold, false).1.notify);
    }

    /// A new live deploy starts afresh, with the notice the old one owed.
    #[test]
    fn a_new_deploy_starts_afresh() {
        let hold = 300;
        let (st, _) = step(None, &failing_now(&["a"]), Some("d1"), 0, hold, true);
        let (st, _) = step(st, &failing_now(&["a"]), Some("d1"), 300, hold, true);
        assert_eq!(step(st.clone(), &Look::Passing, Some("d2"), 330, hold, true), (None, Act { replaced: true, recovered: false, ..Act::default() }));
        let (st, act) = step(st, &failing_now(&["b"]), Some("d2"), 330, hold, true);
        assert_eq!((act, st.map(|s| (s.restarts, s.failing["b"]))), (Act { replaced: true, ..Act::default() }, Some((0, 330))));
    }

    #[test]
    fn replicas_are_looked_at() {
        let rep = |id: &str, state: &str, health: Option<&str>| runtime::Replica { id: id.into(), state: state.into(), health: health.map(Into::into), ..Default::default() };
        let (ok, sick, starting, down) = (rep("a", "running", Some("healthy")), rep("b", "running", Some("unhealthy")), rep("c", "running", Some("starting")), rep("d", "exited", None));
        assert_eq!(look_at(&[&ok, &sick, &starting, &down], false), failing_now(&["b"]));
        assert_eq!(look_at(&[&ok, &starting, &down], false), Look::Starting);
        assert_eq!(look_at(&[&ok, &down], false), Look::Down);
        assert_eq!(look_at(&[&ok], true), Look::Down);
        assert_eq!(look_at(&[], false), Look::Down);
        assert_eq!(look_at(&[&ok, &rep("e", "running", None)], false), Look::Passing);
    }

    /// What 0.1.58 kept still counts: a notified spell keeps its notice and backoff.
    #[test]
    fn state_from_before_parses() {
        let st: Sick = serde_json::from_str(r#"{"since":100,"notified":true,"restarts":2,"last_restart":200}"#).unwrap();
        assert_eq!((st.notified, st.restarts, st.last_restart, st.deploy.clone()), (true, 2, 200, None));
        let (_, act) = step(Some(st.clone()), &Look::Passing, Some("d1"), 300, 300, true);
        assert_eq!(act, Act { recovered: true, ..Act::default() });
        // Down right after the upgrade: `hold` from then before it ends.
        let (st, act) = step(Some(st), &Look::Down, Some("d1"), 1000, 300, true);
        assert_eq!((act, st.as_ref().map(|s| s.last_failed)), (Act::default(), Some(1000)));
        assert!(step(st, &Look::Down, Some("d1"), 1300, 300, true).1.quiet);
    }
}
