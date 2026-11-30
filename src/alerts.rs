//! Alerts: thresholds that hold for a while, crash loops, out-of-memory kills and replicas that
//! stay unhealthy.

use crate::app::{App, AppState};
use crate::metrics::{Snapshot, percent};
use crate::{runtime, store, util};
use rusqlite::params;
use std::collections::{HashMap, VecDeque};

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
/// neither forgets the backoff nor the recovery notice it owes.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq)]
struct Sick {
    /// When this spell began; None once it recovered (kept a while for the backoff).
    since: Option<i64>,
    notified: bool,
    restarts: u32,
    last_restart: i64,
}

#[derive(Debug, Default, PartialEq)]
struct Act {
    notify: bool,
    recovered: bool,
    restart: bool,
}

/// One look at a service. `healthy`: Some(false) when a live replica is unhealthy, Some(true)
/// when every listed one passes (or has no check), None while one starts or none is listed.
/// Restarts follow `hold` apart at first, then twice as far each time up to an hour, and the
/// count is forgotten only after an hour without one.
fn step(st: Option<Sick>, healthy: Option<bool>, now: i64, hold: i64, restart: bool) -> (Option<Sick>, Act) {
    let mut act = Act::default();
    match healthy {
        Some(false) => {
            let mut st = st.unwrap_or_default();
            let since = *st.since.get_or_insert(now);
            if now - since >= hold {
                act.notify = !st.notified;
                st.notified = true;
                let wait = (hold << st.restarts.min(6)).min(3600.max(hold));
                if restart && (st.restarts == 0 || now - st.last_restart >= wait) {
                    act.restart = true;
                    st.restarts += 1;
                    st.last_restart = now;
                }
            }
            (Some(st), act)
        }
        Some(true) => {
            let st = st.unwrap_or_default();
            act.recovered = st.notified;
            let keep = st.restarts > 0 && now - st.last_restart < 3600;
            (keep.then_some(Sick { since: None, notified: false, ..st }), act)
        }
        // Nothing fails now, though not all pass: a spell that never got to its notice is over.
        None => match st {
            Some(st) if !st.notified && st.since.is_some() => {
                let st = Sick { since: None, ..st };
                ((st != Sick::default()).then_some(st), act)
            }
            st => (st, act),
        },
    }
}

/// Live replicas whose Docker health check keeps failing: a notice after `alerts.for_minutes`,
/// another once they pass again, and a restart when the service has `health.restart_unhealthy`.
pub async fn watch_health(app: AppState) {
    util::every(30, "watching replica health", || health_tick(&app)).await;
}

async fn health_tick(app: &AppState) -> anyhow::Result<()> {
    let listing = runtime::all_replicas(app).await?;
    let hold = i64::from(app.settings().alerts.for_minutes.max(1)) * 60;
    for s in store::services(app, None)? {
        let key = format!("unhealthy:{}", s.id);
        let st: Option<Sick> = app.db.state::<String>(&key).and_then(|v| serde_json::from_str(&v).ok());
        // Deploys check health themselves; a stopped or asleep service has nothing to check.
        if s.kind == "compose" || app.deployer.busy(&s.id) {
            continue;
        }
        if crate::nodes::stopped(app, &s.id) {
            if st.is_some() {
                app.db.del_state(&key)?;
            }
            continue;
        }
        let live = runtime::live_deploy(app, &s.id);
        let all: Vec<&runtime::Replica> = listing.get(&s.id).into_iter().flatten().filter(|r| live.as_deref().is_none_or(|l| r.deploy == l)).collect();
        let sick: Vec<&runtime::Replica> = all.iter().copied().filter(|r| r.state == "running" && r.health.as_deref() == Some("unhealthy")).collect();
        // Recovered only once every replica runs and passes: not while one is down, starting
        // after a restart or on a server that can't be listed.
        let unlisted = app.db.state::<String>(&format!("nodes:{}", s.id)).is_some_and(|n| n.split(',').any(|id| !crate::nodes::online(app, id)));
        let healthy = if !sick.is_empty() {
            Some(false)
        } else if all.is_empty() || unlisted || all.iter().any(|r| r.state != "running" || r.health.as_deref() == Some("starting")) {
            None
        } else {
            Some(true)
        };
        if st.is_none() && healthy != Some(false) {
            continue;
        }
        let (next, act) = step(st, healthy, util::now(), hold, s.spec.health.restart_unhealthy);
        // Before the restart, which can start a new check log.
        let out = if act.notify { last_check_output(app, sick[0]).await } else { None };
        let tried = if act.restart { restart(app, &s, live.as_deref(), &sick).await } else { None };
        // Stopped, put to sleep or deployed meanwhile: nothing to say or count yet; the next tick
        // looks again. A failed restart does count, so it isn't retried every tick.
        if act.restart && tried.is_none() {
            continue;
        }
        let restarted = tried == Some(true);
        match next {
            Some(n) if Some(n) != st => app.db.set_state(&key, &serde_json::to_string(&n)?)?,
            None => app.db.del_state(&key)?,
            _ => {}
        }
        let names = sick.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ");
        if act.notify {
            let mut body = format!("Failing its health check for {}: {names}.", count(hold / 60, "minute"));
            if let Some(out) = out {
                body.push_str(&format!(" The last check said: {out}"));
            }
            if restarted {
                body.push_str(if sick.len() == 1 { "\nTugport restarted it." } else { "\nTugport restarted them." });
            } else if !s.spec.health.restart_unhealthy {
                body.push_str("\nTurn on restarts in its health check settings to have Tugport restart it.");
            }
            crate::notify::event(app, "service.unhealthy", &format!("{}/{} is unhealthy", s.project, s.name), &body, Some(&s)).await;
        }
        if act.recovered {
            let restarts = st.map_or(0, |st| st.restarts);
            let body = if restarts > 0 { format!("It passes its health check again after {}.", count(restarts.into(), "restart")) } else { "It passes its health check again.".into() };
            crate::notify::event(app, "service.unhealthy.recovered", &format!("{}/{} is healthy again", s.project, s.name), &body, Some(&s)).await;
        }
    }
    Ok(())
}

/// Restart `sick` replicas unless the service was stopped, put to sleep or deployed meanwhile
/// (None); Some(true) when one restarted. Under the same turn as starts, stops and wake-ups, since Docker's restart
/// also starts a stopped container.
async fn restart(app: &App, s: &store::Service, live: Option<&str>, sick: &[&runtime::Replica]) -> Option<bool> {
    let gate = crate::sleep::turn(&s.id);
    let _turn = gate.lock().await;
    let mut tried = None;
    for r in sick {
        // Before each one: a deploy doesn't wait for this turn, so this only narrows the race
        // with a stop-first rollout to one container's restart.
        if crate::nodes::stopped(app, &s.id) || app.deployer.busy(&s.id) || runtime::live_deploy(app, &s.id).as_deref() != live {
            break;
        }
        tracing::warn!("{}/{}: restarting {}, which stays unhealthy", s.project, s.name, r.name);
        let ok = match runtime::restart(app, &r.node, &r.id).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("restarting {}: {e:#}", r.name);
                false
            }
        };
        tried = Some(tried == Some(true) || ok);
    }
    tried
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

    #[test]
    fn unhealthy_replicas_notify_restart_with_backoff_and_recover() {
        let hold = 300;
        // Not yet for `hold`: nothing.
        let (st, act) = step(None, Some(false), 0, hold, true);
        assert_eq!(act, Act::default());
        // After it: one notice and a restart.
        let (st, act) = step(st, Some(false), 300, hold, true);
        assert_eq!(act, Act { notify: true, recovered: false, restart: true });
        // Starting again after the restart is no recovery and changes nothing.
        let (st, act) = step(st, None, 330, hold, true);
        assert_eq!((act, st.map(|s| s.restarts)), (Act::default(), Some(1)));
        // Still failing: no second notice, and the next restart waits twice as long.
        let (st, act) = step(st, Some(false), 599, hold, true);
        assert_eq!(act, Act::default());
        let (st, act) = step(st, Some(false), 900, hold, true);
        assert_eq!(act, Act { notify: false, recovered: false, restart: true });
        let (st, act) = step(st, Some(false), 900 + 1199, hold, true);
        assert!(!act.restart);
        let (st, act) = step(st, Some(false), 900 + 1200, hold, true);
        assert!(act.restart);
        // Recovered: one notice; the restart count stays for the backoff, then goes.
        let (st, act) = step(st, Some(true), 2200, hold, true);
        assert_eq!(act, Act { notify: false, recovered: true, restart: false });
        assert_eq!(st.map(|s| (s.since, s.notified, s.restarts)), Some((None, false, 3)));
        let (st2, act) = step(st, Some(true), 2300, hold, true);
        assert_eq!((act, st2), (Act::default(), st));
        // Failing again soon: a new notice after `hold`, its restart backed off by the count.
        let (st3, act) = step(st, Some(false), 2400, hold, true);
        assert_eq!(act, Act::default());
        let (st3, act) = step(st3, Some(false), 2700, hold, true);
        assert_eq!(act, Act { notify: true, recovered: false, restart: false });
        let (_, act) = step(st3, Some(false), 2100 + 2400, hold, true);
        assert!(act.restart);
        assert_eq!(step(st, Some(true), 2100 + 3600, hold, true).0, None);
        // A spell that ends before its notice with a replica down or starting is over: the next
        // one waits for `hold` again.
        let (st, _) = step(None, Some(false), 0, hold, true);
        let (st, act) = step(st, None, 200, hold, true);
        assert_eq!((st, act), (None, Act::default()));
        let (st, act) = step(st, Some(false), 250, hold, true);
        assert_eq!((st.and_then(|s| s.since), act), (Some(250), Act::default()));
        // Once notified, it stays until it passes again.
        let (st, _) = step(st, Some(false), 550, hold, true);
        assert_eq!(step(st, None, 600, hold, true).0, st);
        // Without restarts: only the notices, and nothing kept after recovery.
        let (st, _) = step(None, Some(false), 0, hold, false);
        let (st, act) = step(st, Some(false), 300, hold, false);
        assert_eq!(act, Act { notify: true, recovered: false, restart: false });
        assert_eq!(step(st, Some(true), 400, hold, false), (None, Act { notify: false, recovered: true, restart: false }));
    }
}
