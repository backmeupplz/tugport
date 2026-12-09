//! Image auto-update (off by default): services that run a registry image redeploy when
//! their tag moves, or move to a newer version with the same major number.

use crate::app::{App, AppState};
use crate::deploy::{self, Request};
use crate::model::{Source, UpdatePolicy};
use crate::{registry, runtime, store, util};
use anyhow::Result;

pub async fn run(app: AppState) {
    util::every(60, "auto-update", || tick(app.clone())).await
}

async fn tick(app: AppState) -> Result<()> {
    for mut s in store::services(&app, None)? {
        let au = &s.spec.auto_update;
        let (true, Source::Image { image }) = (au.enabled, &s.spec.source) else { continue };
        let key = format!("autoupdate:{}", s.id);
        let now = util::now();
        if now.saturating_sub(app.db.state(&key).unwrap_or(0)) < i64::from(au.interval_minutes.max(5)) * 60 {
            continue;
        }
        let _ = app.db.set_state(&key, &now.to_string());
        let (reason, new_image) = match check(&app, &s, image, au.policy).await {
            Ok(Some(found)) => found,
            Ok(None) if matches!(au.policy, UpdatePolicy::SameMajor) && retry_failed(&app, &s.id) => (format!("retrying {image} after a failed deploy"), None),
            Ok(None) => continue,
            Err(e) => {
                tracing::debug!("auto-update check for {} failed: {e:#}", s.name);
                continue;
            }
        };
        if let Some(image) = new_image {
            s.spec.source = Source::Image { image };
            if let Err(e) = store::save_spec(&app, &s.id, &s.spec) {
                tracing::warn!("auto-update could not save {}: {e:#}", s.name);
                continue;
            }
            let _ = app.db.set_state(&retries_key(&s.id), "0");
        }
        let req = Request { trigger: "autoupdate".into(), actor: Some("auto-update".into()), ..Default::default() };
        match deploy::enqueue(&app, &s, req) {
            Ok(id) => {
                tracing::info!("auto-update: {}/{} {reason}", s.project, s.name);
                app.audit(None, "deploy.autoupdate", Some(&s.project_id), Some(&s.id), Some(&s.name), Some(&id));
            }
            Err(e) => tracing::warn!("auto-update deploy for {} failed to queue: {e:#}", s.name),
        }
    }
    Ok(())
}

/// Retries of a failed auto-update to one tag, after its first deploy.
const RETRIES: u32 = 5;

/// Retries spent on the tag auto-update last moved the service to.
fn retries_key(service_id: &str) -> String {
    format!("autoupdate-retries:{service_id}")
}

/// The newest deploy is an auto-update whose pull failed (no image recorded): the spec already names
/// the new tag (the registry can have only some platforms of it yet), so `check` finds nothing newer
/// and the service would stay on the old image. Deploy the spec again each interval, up to `RETRIES`
/// times per tag, unless someone stopped the service or put it to sleep. A tag that pulled but
/// failed later (say, unhealthy) is not retried: each try could stop a stop-first service again.
/// Counts the retry it allows.
fn retry_failed(app: &App, service_id: &str) -> bool {
    let newest = deploy::recent(app, service_id, 1).unwrap_or_default();
    let tries: u32 = app.db.state(&retries_key(service_id)).unwrap_or(0);
    let retry = newest.first().is_some_and(|d| d.status == "failed" && d.trigger == "autoupdate" && d.image.is_none()) && tries < RETRIES && !crate::nodes::stopped(app, service_id);
    retry && app.db.set_state(&retries_key(service_id), &(tries + 1).to_string()).is_ok()
}

/// Returns why to update and, for version bumps, the new image.
async fn check(app: &App, s: &store::Service, image: &str, policy: UpdatePolicy) -> Result<Option<(String, Option<String>)>> {
    match policy {
        UpdatePolicy::Digest => {
            let remote = registry::remote_digest(app, image).await?;
            let running = runtime::replicas(app, &s.id).await?.into_iter().next().map(|r| r.image);
            let local = app.docker.inspect_image(running.as_deref().unwrap_or(image)).await.ok().and_then(|i| i.repo_digests).unwrap_or_default();
            if local.iter().any(|d| d.ends_with(&remote)) {
                return Ok(None);
            }
            Ok(Some((format!("{image} has a new image ({})", remote.chars().take(19).collect::<String>()), None)))
        }
        UpdatePolicy::SameMajor => {
            let (repo, tag) = runtime::split_image(image);
            let tags = registry::tags(app, image).await?;
            Ok(registry::newer_same_major(tag, &tags).map(|t| (format!("{tag} -> {t}"), Some(format!("{repo}:{t}")))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_auto_update_pull_is_retried() {
        let app = App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'blogs', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'blog', 'app', '{}', 0, 0)", []).unwrap();
        let add = |id: &str, status: &str, trigger: &str, image: Option<&str>, at: i64| {
            app.db
                .exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES (?1, 's', ?2, ?3, ?4, ?5)", rusqlite::params![id, status, trigger, image, at])
                .unwrap();
        };
        add("old", "live", "manual", Some("ghost:6.81.0"), 1);
        assert!(!retry_failed(&app, "s"), "a live service is left alone");
        // The pull of the new tag failed, so the deploy never recorded an image.
        add("pull", "failed", "autoupdate", None, 2);
        assert!(retry_failed(&app, "s"));
        add("again", "cancelled", "autoupdate", None, 3);
        assert!(!retry_failed(&app, "s"), "a cancel stops the retries");
        add("push", "failed", "manual", None, 4);
        assert!(!retry_failed(&app, "s"), "someone else's failed deploy is theirs to retry");
        add("queued", "queued", "autoupdate", None, 5);
        assert!(!retry_failed(&app, "s"), "a deploy under way is left to finish");
        // Moving to a new tag resets the count, as `tick` does when it saves one.
        let new_tag = |id: &str, at: i64| {
            app.db.set_state(&retries_key("s"), "0").unwrap();
            add(id, "failed", "autoupdate", None, at);
        };
        new_tag("6.82", 6);
        for i in 0..=RETRIES {
            assert_eq!(retry_failed(&app, "s"), i < RETRIES, "retry {}", i + 1);
            add(&format!("retry{i}"), "failed", "autoupdate", None, 7 + i64::from(i));
        }
        assert!(!retry_failed(&app, "s"), "a tag that keeps failing is given up on");
        new_tag("6.83", 20);
        assert!(retry_failed(&app, "s"), "the next tag gets its own retries");
        add("fixed", "live", "autoupdate", Some("ghost:6.83.0"), 21);
        assert!(!retry_failed(&app, "s"));
        new_tag("6.84", 22);
        add("unhealthy", "failed", "autoupdate", Some("ghost:6.84.0"), 23);
        assert!(!retry_failed(&app, "s"), "a tag that pulled but failed later is not retried");
        new_tag("6.85", 24);
        app.db.set_state("stopped:s", "1").unwrap();
        assert!(!retry_failed(&app, "s"), "a stopped service stays stopped");
    }
}
