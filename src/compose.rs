//! Docker Compose stacks, run with the `docker compose` plugin that ships with Docker.
//!
//! Tugport writes its own copy of the compose file with labels, the project network
//! and log limits added, and passes the service's variables to compose for `${VAR}`
//! interpolation, exactly like a plain `docker compose up`.
// ponytail: variables reach compose containers through interpolation, so (unlike app
// services) they are visible in `docker inspect`; wrap each container with the init
// shim when that matters.

use crate::app::{App, AppState};
use crate::deploy::{Deploy, DeployLog};
use crate::model::Source;
use crate::runtime;
use crate::store::{self, Service};
use anyhow::{Context, Result, anyhow, bail};
use ipnet::IpNet;
use serde_yaml::{Mapping, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use tokio::process::Command;
use zeroize::Zeroizing;

/// Deploy the stack. Its start takes the service's turn, which goes in `turn` (for a cancel to
/// hold until its cleanup is done).
pub async fn deploy(app: &AppState, s: &Service, d: &Deploy, log: &DeployLog, turn: &mut Option<crate::deploy::Stopping>) -> Result<()> {
    let (dir, file) = match &s.spec.source {
        Source::Compose { yaml } => crate::builder::write_inline(app, s, "docker-compose.yml", yaml)?,
        Source::Git { .. } => {
            let (dir, _) = crate::git::checkout(app, s, d, &|l| log.line(l)).await?;
            let name = s.spec.compose.as_ref().map_or("docker-compose.yml", |c| c.file.as_str());
            let file = crate::util::inside(&dir, name).ok_or_else(|| anyhow!("the compose file {name} must be inside the repository"))?;
            (dir, file)
        }
        _ => bail!("Compose stacks come from pasted YAML or a Git repository"),
    };
    let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let network = runtime::ensure_network(app, &s.project).await?;
    let generated = dir.join(".tugport-compose.yml");

    let env = store::resolved_env(app, s)?;
    let compose = |args: &[&str]| {
        let mut c = command(s, &dir, &generated, &env);
        c.args(args);
        c
    };
    let render = async || rewrite(&text, s, &d.id, &network, &runtime::networks(&app.docker).await?);
    let mut yaml = render().await?;
    std::fs::write(&generated, &yaml)?;
    keep_images(app, s).await;
    log.line("Pulling images");
    crate::proc::run_streamed(compose(&["pull", "--ignore-buildable", "--quiet"]), &|l| log.line(l)).await?;
    // Built before the service's turn, which a wake-up, a start or a stop waits for. `up` keeps
    // `--build` (a cache hit by then): without it, a built service with `pull_policy: always`
    // would run the registry's image instead.
    log.line(if d.no_cache { "Building without the cache and with freshly pulled base images" } else { "Building" });
    let build: &[&str] = if d.no_cache { &["build", "--no-cache", "--pull"] } else { &["build"] };
    let since = chrono::Utc::now();
    crate::proc::run_streamed(compose(build), &|l| log.line(l)).await.context("the build failed")?;
    if d.no_cache {
        crate::builder::forget_older_cache(since, &|l| log.line(l)).await;
    }
    // Under the service's turn: not on a volume a restore has the stack stopped for, nor in the
    // middle of a start or stop.
    let held = crate::sleep::wait_for_turn(&s.id, &|l| log.line(l)).await;
    // What runs now, for a cancel to start again what `up` took down.
    let running = runtime::replicas(app, &s.id).await?.into_iter().filter(crate::sleep::up).collect();
    *turn = Some((held, running));
    log.line("Starting the stack");
    let line = |l: &str| log.line(l);
    let up = || crate::proc::run_streamed(compose(&["up", "-d", "--build", "--remove-orphans", "--wait", "--wait-timeout", "300"]), &line);
    let mut res = up().await;
    for _ in 0..3 {
        // Another network took a subnet picked for one of the stack's new networks meanwhile. If a
        // fresh pick writes the same file, the clash is with a subnet the stack pins itself.
        if !res.as_ref().is_err_and(|e| e.to_string().contains("Pool overlaps")) {
            break;
        }
        let Ok(again) = render().await else { break };
        if again == yaml {
            break;
        }
        log.line("A subnet picked for the stack's networks was taken meanwhile, picking another");
        std::fs::write(&generated, &again)?;
        yaml = again;
        res = up().await;
    }
    res.context("the stack did not become healthy")?;
    // Without it a cancel restores nothing, rather than an older version. With the folder its
    // relative paths point into, which a change of source moves.
    let live = format!("x-tugport-directory: {}\n{yaml}", serde_json::to_string(&dir.to_string_lossy())?);
    runtime::set_live_deploy(app, &s.id, &d.id)?;
    let tmp = live_file(app, s).with_extension("yml.tmp");
    if let Err(e) = std::fs::write(&tmp, live).and_then(|()| std::fs::rename(&tmp, live_file(app, s))) {
        log.line(&format!("Warning: could not keep the stack's file for a cancel to restore: {e}"));
        let _ = std::fs::remove_file(live_file(app, s));
    }
    crate::proxy::reload(app);
    Ok(())
}

/// `docker compose` on the stack in `dir`, with the compose file `file`.
fn command(s: &Service, dir: &Path, file: &Path, env: &BTreeMap<String, Zeroizing<String>>) -> Command {
    // Interpolation reads the stack's own .env only, never files named by COMPOSE_ENV_FILES.
    let dotenv = dir.join(".env");
    let env_file = if dotenv.is_file() { dotenv } else { PathBuf::from("/dev/null") };
    let mut c = Command::new("docker");
    c.args(["compose", "-p", &s.slug(), "-f"]).arg(file).arg("--project-directory").arg(dir).arg("--env-file").arg(&env_file).current_dir(dir);
    // The variables feed `${VAR}` interpolation; ones like PATH or DOCKER_CONFIG would steer docker itself.
    c.envs(crate::proc::tool_env(env));
    c
}

/// The generated file of the live deploy, kept outside the checkout (which the next deploy replaces).
fn live_file(app: &App, s: &Service) -> PathBuf {
    app.paths.sources().join(&s.id).join("compose-live.yml")
}

/// Where the images of the stack's running containers are kept while a deploy runs.
fn kept_repo(s: &Service) -> String {
    format!("tugport-keep-{}", s.id)
}

/// Keep the images of the stack's running containers under a tag of their own, for a cancel to
/// start them again: `pull` and `build` move the tags they go by, and Docker then forgets them.
async fn keep_images(app: &App, s: &Service) {
    drop_kept_images(app, s).await;
    let live = runtime::live_deploy(app, &s.id);
    for r in runtime::replicas(app, &s.id).await.unwrap_or_default().iter().filter(|r| crate::sleep::up(r) && live.as_deref() == Some(r.deploy.as_str())) {
        if let Some(svc) = &r.compose_service {
            let opts = bollard::query_parameters::TagImageOptionsBuilder::new().repo(&kept_repo(s)).tag(svc).build();
            let _ = app.docker.tag_image(&r.image_id, Some(opts)).await;
        }
    }
}

/// Untag what `keep_images` kept, once the deploy is over (restored containers keep their image).
pub async fn drop_kept_images(app: &App, s: &Service) {
    let filters = HashMap::from([("reference".to_string(), vec![kept_repo(s)])]);
    let opts = bollard::query_parameters::ListImagesOptions { filters: Some(filters), ..Default::default() };
    for i in app.docker.list_images(Some(opts)).await.unwrap_or_default() {
        for t in i.repo_tags.iter().filter(|t| t.starts_with(&format!("{}:", kept_repo(s)))) {
            let rm = bollard::query_parameters::RemoveImageOptions { force: true, noprune: false };
            let _ = app.docker.remove_image(t, Some(rm), None).await;
        }
    }
}

/// After a cancel during `up`, under the service's turn: create again, from the live deploy's
/// file, with the images kept for it and the anonymous volumes its containers had, the services
/// `up` recreated (it removed their old containers, and the cleanup the new ones), the ones in
/// `restarted` that would not start, and the services in the namespace of any of these or of
/// `restarted` (cut off from it).
// ponytail: the variables and the checkout's files are today's, not the live deploy's.
pub async fn restore(app: &App, s: &Service, ran: &[runtime::Replica], restarted: &[String], log: &(dyn Fn(&str) + Sync)) {
    let doc = std::fs::read_to_string(live_file(app, s)).ok().and_then(|t| parse(&t).ok());
    // Compose stops these first, and a stop it sent finishes after the cancel (the container shows
    // running until then): finish it, so `to_restore` sees them down.
    let stopping: Vec<_> = ran.iter().filter(|r| r.compose_service.as_deref().is_some_and(|n| restarts_with_dependency(doc.as_ref(), n))).collect();
    for r in &stopping {
        let _ = runtime::stop(app, &r.node, &r.id, 30).await;
    }
    if !create_again(app, s, ran, restarted, doc, log).await {
        // What `up` had not replaced yet runs again, rather than staying down.
        for r in stopping {
            let _ = runtime::start(app, &r.node, &r.id).await;
        }
    }
}

/// `restore`'s creates; false if they failed.
async fn create_again(app: &App, s: &Service, ran: &[runtime::Replica], restarted: &[String], mut doc: Option<Value>, log: &(dyn Fn(&str) + Sync)) -> bool {
    // Not an empty list: everything would look lost, and be created again.
    let left = match runtime::replicas(app, &s.id).await {
        Ok(left) => left,
        Err(e) => {
            log(&format!("Could not check what to start again: {e:#}"));
            return false;
        }
    };
    let names: Vec<String> = to_restore(ran, &left, restarted, doc.as_ref()).into_iter().map(String::from).collect();
    if names.is_empty() {
        return true;
    }
    let list = names.join(", ");
    let fail = |why: &str| {
        log(&format!("Could not start {list} again: {why}"));
        false
    };
    let Some(doc) = doc.as_mut() else { return fail("no copy of the live version was kept, deploy again") };
    let dir = doc.get("x-tugport-directory").and_then(Value::as_str).map(PathBuf::from);
    let Some(dir) = dir.filter(|d| d.is_dir()) else { return fail("the live version's folder is gone, deploy again") };
    let env = match store::resolved_env(app, s) {
        Ok(env) => env,
        Err(e) => return fail(&format!("{e:#}")),
    };
    let mut unkept = vec![];
    for n in &names {
        let tag = format!("{}:{n}", kept_repo(s));
        let image = app.docker.inspect_image(&tag).await.is_ok().then_some(tag.as_str());
        if image.is_none() {
            unkept.push(n.as_str());
        }
        // ponytail: a service with several replicas gets fresh anonymous volumes; compose has no
        // per-replica volumes to pin them with.
        let svc = doc.get("services").and_then(|m| m.get(n.as_str()));
        let scale = svc.and_then(|s| s.get("scale").or_else(|| s.get("deploy").and_then(|d| d.get("replicas")))).map_or(1, |v| v.as_u64().unwrap_or(0));
        let mine: Vec<_> = ran.iter().filter(|r| r.compose_service.as_deref() == Some(n.as_str())).collect();
        pin(doc, n, image, if let ([r], 1) = (&mine[..], scale) { &r.anon_volumes } else { &[] });
    }
    let file = app.paths.sources().join(&s.id).join("compose-restore.yml");
    if let Err(e) = serde_yaml::to_string(doc).map_err(anyhow::Error::from).and_then(|y| Ok(std::fs::write(&file, y)?)) {
        return fail(&format!("{e:#}"));
    }
    log(&format!("Starting {list} again on the live version"));
    if !unkept.is_empty() {
        log(&format!("{} start on the images they have now: theirs were not kept", unkept.join(", ")));
    }
    let mut c = command(s, &dir, &file, &env);
    c.args(["up", "-d", "--no-deps", "--no-build", "--pull", "never", "--force-recreate", "--"]).args(&names);
    let ok = crate::proc::output(c).await.map_err(|e| fail(&format!("{e:#}"))).is_ok();
    let _ = std::fs::remove_file(file);
    ok
}

/// Point service `n` of the compose file `doc` at `image` and at the existing volumes `vols`
/// (name, path in the container), in place of what it mounts at those paths.
fn pin(doc: &mut Value, n: &str, image: Option<&str>, vols: &[(String, String)]) {
    let Some(Value::Mapping(svc)) = doc.get_mut("services").and_then(|m| m.get_mut(n)) else { return };
    if let Some(image) = image {
        svc.insert("image".into(), image.into());
        svc.remove("build");
        svc.remove("pull_policy");
    }
    if vols.is_empty() {
        return;
    }
    let target = |v: &Value| match plain(v) {
        Value::String(s) => s.split(':').nth(1).or(Some(s)).map(|t| t.trim_end_matches('/').to_string()),
        m => str_at(m, "target").map(|t| t.trim_end_matches('/').to_string()),
    };
    let mut mounts: Vec<Value> = svc.get("volumes").map(|v| list(plain(v)).into_iter().cloned().collect()).unwrap_or_default();
    mounts.retain(|v| !vols.iter().any(|(_, p)| target(v).as_deref() == Some(p.trim_end_matches('/'))));
    mounts.extend(vols.iter().map(|(name, p)| Value::from(format!("{name}:{p}"))));
    svc.insert("volumes".into(), Value::Sequence(mounts));
    let Some(root) = doc.as_mapping_mut() else { return };
    if !root.get("volumes").is_some_and(Value::is_mapping) {
        root.insert("volumes".into(), Value::Mapping(Mapping::new()));
    }
    if let Some(Value::Mapping(top)) = root.get_mut("volumes") {
        for (name, _) in vols {
            top.insert(name.as_str().into(), serde_yaml::from_str("{external: true}").unwrap_or_default());
        }
    }
}

/// The services `restore` creates again, of those in `ran` that the live file `doc` still has:
/// the ones whose container is gone from `left` or (of `restarted`) is not up, and the services in
/// their namespace or in that of a `restarted` one (`network_mode: service:vpn`), and those not up
/// that `depends_on` a service with `restart: true` (compose stops them before it recreates that
/// one, which every deploy does).
fn to_restore<'a>(ran: &'a [runtime::Replica], left: &[runtime::Replica], restarted: &[String], doc: Option<&Value>) -> Vec<&'a str> {
    let known = doc.and_then(|d| d.get("services")).and_then(Value::as_mapping);
    let ran_here = || ran.iter().filter_map(|r| r.compose_service.as_deref()).filter(|n| known.is_none_or(|m| m.contains_key(*n)));
    let mut out: Vec<&str> = ran
        .iter()
        .filter(|r| match left.iter().find(|l| l.id == r.id) {
            None => true,
            Some(l) => !crate::sleep::up(l) && r.compose_service.as_ref().is_some_and(|n| restarted.contains(n)),
        })
        .filter_map(|r| r.compose_service.as_deref())
        .filter(|n| known.is_none_or(|m| m.contains_key(*n)))
        .collect();
    let down = |n: &str| ran.iter().filter(|r| r.compose_service.as_deref() == Some(n)).any(|r| left.iter().any(|l| l.id == r.id && !crate::sleep::up(l)));
    let joins = |n: &str, out: &[&str]| {
        let svc = known.and_then(|m| m.get(n)).map(plain);
        let hit = |v: &str| out.contains(&v) || restarted.iter().any(|r| r == v);
        let shares = ["network_mode", "pid", "ipc"].iter().any(|k| svc.and_then(|s| str_at(s, k)).and_then(|v| v.strip_prefix("service:")).is_some_and(hit));
        shares || down(n) && restarts_with_dependency(doc, n)
    };
    loop {
        let more: Vec<&str> = ran_here().filter(|n| !out.contains(n) && joins(n, &out)).collect();
        if more.is_empty() {
            break;
        }
        out.extend(more);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether service `n` of the compose file `doc` `depends_on` a service with `restart: true`.
fn restarts_with_dependency(doc: Option<&Value>, n: &str) -> bool {
    let deps = doc.and_then(|d| d.get("services")).and_then(|m| m.get(n)).map(plain).and_then(|s| s.get("depends_on")).map(plain).and_then(Value::as_mapping);
    deps.is_some_and(|d| d.values().any(|v| plain(v).get("restart").map(plain).and_then(Value::as_bool) == Some(true)))
}

/// Add Tugport labels, the project network and log limits to every compose service.
fn rewrite(text: &str, s: &Service, deploy_id: &str, network: &str, nets: &HashMap<String, Vec<IpNet>>) -> Result<String> {
    let mut doc = parse(text)?;
    // Tugport's own, in the file it keeps of the live deploy.
    if let Some(m) = doc.as_mapping_mut() {
        m.remove("x-tugport-directory");
    }
    if !s.spec.privileged {
        check_untrusted(&doc)?;
    }
    let services = doc.get_mut("services").and_then(|v| v.as_mapping_mut()).ok_or_else(|| anyhow!("the compose file has no services"))?;
    for (name, svc) in services.iter_mut() {
        let Some(svc) = svc.as_mapping_mut() else { continue };
        let Some(labels) = entry_map(svc, "labels") else { continue };
        // Only Tugport says which service a container belongs to (routing and logs follow it).
        labels.retain(|k, _| !k.as_str().is_some_and(|k| k.starts_with("tugport.")));
        for (k, v) in runtime::labels(s, deploy_id, "local") {
            labels.insert(k.into(), v.into());
        }
        if !svc.contains_key("logging") {
            let options = runtime::LOG_LIMITS.iter().map(|&(k, v)| (k.into(), v.into())).collect();
            svc.insert("logging".into(), Value::Mapping(Mapping::from_iter([("driver".into(), "json-file".into()), ("options".into(), Value::Mapping(options))])));
        }
        if !svc.contains_key("restart") {
            svc.insert("restart".into(), "unless-stopped".into());
        }
        // `x-tugport-project-network: false` keeps a service off the project network, for a sandbox
        // such as a CI runner whose jobs must not reach the project's databases or the host's other networks.
        let isolated = svc.remove("x-tugport-project-network") == Some(Value::Bool(false));
        if isolated || svc.contains_key("network_mode") {
            continue;
        }
        let alias = format!("{}-{}", s.name, name.as_str().unwrap_or_default());
        let nets = svc.entry("networks".into()).or_insert_with(|| Value::Sequence(vec!["default".into()]));
        if let Value::Sequence(list) = nets {
            *nets = Value::Mapping(list.drain(..).map(|n| (n, Value::Null)).collect());
        }
        if let Value::Mapping(m) = nets {
            m.insert(network.into(), Value::Mapping(Mapping::from_iter([("aliases".into(), Value::Sequence(vec![alias.into()]))])));
        }
    }
    let root = doc.as_mapping_mut().ok_or_else(|| anyhow!("the compose file is not a mapping"))?;
    let networks = root.entry("networks".into()).or_insert_with(|| Value::Mapping(Mapping::new()));
    if networks.is_null() {
        *networks = Value::Mapping(Mapping::new());
    }
    if let Value::Mapping(m) = networks {
        m.insert(network.into(), Value::Mapping(Mapping::from_iter([("external".into(), Value::Bool(true))])));
    }
    pin_subnets(&mut doc, &s.slug(), nets)?;
    Ok(serde_yaml::to_string(&doc)?)
}

/// Give the stack's own bridges a subnet from Tugport's pool, since Docker's default pools hold
/// only about 30 bridges. Compose recreates a network whose config changed, so one that exists
/// keeps what it was created with: its subnet from the pool, or nothing if it predates this.
fn pin_subnets(doc: &mut Value, project: &str, nets: &HashMap<String, Vec<IpNet>>) -> Result<()> {
    let mut used: Vec<IpNet> = nets.values().flatten().copied().collect();
    let uses_default = |svc: &Value| {
        svc.get("network_mode").is_none()
            && match svc.get("networks").map(plain) {
                None | Some(Value::Null) => true,
                Some(Value::Mapping(m)) => m.is_empty() || m.contains_key("default"),
                Some(v) => list(v).is_empty() || list(v).iter().any(|n| n.as_str() == Some("default")),
            }
    };
    let on_default = doc.get("services").and_then(Value::as_mapping).is_some_and(|m| m.values().any(|svc| uses_default(plain(svc))));
    let Some(Value::Mapping(networks)) = doc.get_mut("networks") else { return Ok(()) };
    // Subnets the file pins itself are taken too, whether or not their networks exist yet.
    let pinned = networks.values().filter_map(|n| plain(n).get("ipam")?.get("config")).flat_map(|c| list(plain(c)));
    used.extend(pinned.filter_map(|c| str_at(c, "subnet")?.parse::<IpNet>().ok()));
    if on_default && !networks.contains_key("default") {
        networks.insert("default".into(), Value::Null);
    }
    for (key, n) in networks.iter_mut() {
        let Some(key) = key.as_str() else { continue };
        if n.is_null() {
            *n = Value::Mapping(Mapping::new());
        }
        let Some(m) = n.as_mapping_mut() else { continue };
        let external = m.get("external").map(plain).is_some_and(|v| v != &Value::Bool(false));
        let bridge = matches!(m.get("driver").map(plain).and_then(Value::as_str), None | Some("bridge"));
        let ipv4 = m.get("enable_ipv4").map(plain) != Some(&Value::Bool(false));
        // Compose finds the live network by this name; one interpolated later isn't known here.
        let name = m.get("name").map(plain).and_then(Value::as_str).map_or_else(|| format!("{project}_{key}"), str::to_string);
        if external || !bridge || !ipv4 || m.contains_key("ipam") || name.contains('$') {
            continue;
        }
        let subnet = match nets.get(&name) {
            Some(subnets) => match subnets.iter().find(|s| matches!(s, IpNet::V4(v) if runtime::POOL.contains(v))) {
                Some(s) => *s,
                None => continue,
            },
            None => {
                let s = runtime::free_subnets(&used, 24).next().ok_or_else(|| anyhow!("every subnet of {} is taken", runtime::POOL))?;
                used.push(s);
                s
            }
        };
        let config = Mapping::from_iter([("subnet".into(), Value::String(subnet.to_string()))]);
        m.insert("ipam".into(), Value::Mapping(Mapping::from_iter([("config".into(), Value::Sequence(vec![Value::Mapping(config)]))])));
    }
    Ok(())
}

/// Without the service's privileged switch (which only admins with the destroy grant can turn
/// on), a stack may use only these keys. The others reach the host or other projects:
/// privileged mode, capabilities, devices, host namespaces, the Docker socket, providers that
/// run host programs... An allowlist, so keys that Compose adds later are refused, not missed.
const SERVICE_KEYS: &[&str] = &[
    "annotations", "attach", "blkio_config", "build", "cap_drop", "cgroup", "command", "configs", "container_name", "cpu_count",
    "cpu_percent", "cpu_period", "cpu_quota", "cpu_shares", "cpus", "cpuset", "depends_on", "deploy", "develop", "dns", "dns_opt",
    "dns_search", "domainname", "entrypoint", "env_file", "environment", "expose", "extends", "extra_hosts", "gpus", "group_add",
    "healthcheck", "hostname", "image", "init", "ipc", "label_file", "labels", "links", "logging", "mac_address", "mem_limit",
    "mem_reservation", "mem_swappiness", "memswap_limit", "network_mode", "networks", "pid", "pids_limit", "platform", "ports",
    "post_start", "pre_stop", "profiles", "pull_policy", "read_only", "restart", "scale", "secrets", "security_opt", "shm_size",
    "stdin_open", "stop_grace_period", "stop_signal", "storage_opt", "sysctls", "tmpfs", "tty", "ulimits", "user", "volumes",
    "volumes_from", "working_dir",
];
const BUILD_KEYS: &[&str] = &[
    "additional_contexts", "args", "cache_from", "context", "dockerfile", "dockerfile_inline", "extra_hosts", "labels", "network",
    "no_cache", "platforms", "pull", "secrets", "shm_size", "tags", "target", "ulimits",
];

/// Whether a Compose file can run without privileged mode (and why not); for migrations.
pub fn check_untrusted_text(text: &str) -> Result<()> {
    check_untrusted(&parse(text)?)
}

/// Compose applies `<<` merges itself, so check (and hand it) the merged document.
fn parse(text: &str) -> Result<Value> {
    let mut doc: Value = serde_yaml::from_str(text).context("the compose file is not valid YAML")?;
    doc.apply_merge().context("the compose file has an invalid `<<` merge")?;
    Ok(doc)
}

fn privileged(what: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{what} needs the stack's privileged mode, which an admin with the destroy grant can turn on")
}

/// Refuse what an unprivileged stack must not do. Values that decide where a mount or a file
/// comes from may not use `${VAR}`, since interpolation would change them after this check.
fn check_untrusted(doc: &Value) -> Result<()> {
    let root = doc.as_mapping().ok_or_else(|| anyhow!("the compose file is not a mapping"))?;
    for (k, v) in root {
        let v = plain(v);
        match key(k)? {
            "version" | "name" => {}
            "services" => {
                for (name, svc) in v.as_mapping().into_iter().flatten() {
                    check_service(plain(svc)).map_err(|e| anyhow!("service {}: {e}", key(name).unwrap_or("?")))?;
                }
            }
            "networks" => each(v, |name, n| {
                only(n, &["driver", "labels", "internal", "attachable", "enable_ipv4", "enable_ipv6"], &format!("network {name}"))?;
                match str_at(n, "driver") {
                    None | Some("bridge") => Ok(()),
                    Some(_) => Err(privileged(format_args!("network {name}'s driver"))),
                }
            })?,
            "volumes" => each(v, |name, vol| only(vol, &["labels"], &format!("volume {name}")))?,
            "secrets" | "configs" => each(v, |name, sc| {
                only(sc, &["file", "environment", "content", "labels"], name)?;
                str_at(sc, "file").map_or(Ok(()), rel)
            })?,
            k if k.starts_with("x-") => {}
            k => return Err(privileged(k)),
        }
    }
    Ok(())
}

fn check_service(svc: &Value) -> Result<()> {
    let Some(m) = svc.as_mapping() else { return Ok(()) };
    for (k, v) in m {
        let (k, v) = (key(k)?, plain(v));
        if k.starts_with("x-") || (k == "privileged" && *v == Value::Bool(false)) {
            continue;
        }
        if !SERVICE_KEYS.contains(&k) {
            return Err(privileged(k));
        }
        match k {
            "build" => check_build(v)?,
            "env_file" | "label_file" => {
                for f in list(v) {
                    rel(plain(f).as_str().or_else(|| str_at(plain(f), "path")).unwrap_or("$"))?;
                }
            }
            "extends" if str_at(v, "file").is_some() => return Err(privileged("extends from another file")),
            "volumes" => list(v).into_iter().try_for_each(check_mount)?,
            "volumes_from" => {
                for f in list(v) {
                    if plain(f).as_str().is_none_or(|f| f.contains('$') || f.starts_with("container:")) {
                        return Err(privileged("volumes_from a container outside the stack"));
                    }
                }
            }
            "network_mode" => allowed(v, &["none"], "network_mode")?,
            "pid" => allowed(v, &[], "pid")?,
            "ipc" => allowed(v, &["private", "shareable", "none"], "ipc")?,
            "cgroup" => allowed(v, &["private"], "cgroup")?,
            "security_opt" => {
                for o in list(v) {
                    if plain(o).as_str().is_none_or(|o| !o.starts_with("no-new-privileges") || o.contains('$')) {
                        return Err(privileged("security_opt"));
                    }
                }
            }
            "post_start" | "pre_stop" => {
                for hook in list(v) {
                    if plain(hook).get("privileged").is_some_and(|p| *plain(p) != Value::Bool(false)) {
                        return Err(privileged("a privileged hook"));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_build(v: &Value) -> Result<()> {
    if let Some(c) = v.as_str() {
        return context(c);
    }
    for (k, val) in v.as_mapping().into_iter().flatten() {
        let (k, val) = (key(k)?, plain(val));
        if k.starts_with("x-") {
            continue;
        }
        if !BUILD_KEYS.contains(&k) {
            return Err(privileged(format_args!("build.{k}")));
        }
        match k {
            "context" => context(val.as_str().unwrap_or("$"))?,
            "dockerfile" => rel(val.as_str().unwrap_or("$"))?,
            "additional_contexts" => {
                let sources: Vec<&str> = match val {
                    Value::Mapping(m) => m.values().map(|c| plain(c).as_str().unwrap_or("$")).collect(),
                    _ => list(val).into_iter().map(|c| plain(c).as_str().and_then(|c| c.split_once('=')).map_or("$", |(_, c)| c)).collect(),
                };
                for c in sources {
                    if !(c.starts_with("docker-image://") || c.starts_with("service:")) {
                        context(c)?;
                    }
                }
            }
            "cache_from" => {
                for c in list(val) {
                    if plain(c).as_str().is_none_or(|c| c.contains("type=local") || c.contains('$')) {
                        bail!("build.cache_from may not read caches from this server's disk");
                    }
                }
            }
            "network" => allowed(val, &["default", "none"], "build.network")?,
            _ => {}
        }
    }
    Ok(())
}

/// A volume entry: named volumes are fine, host paths only inside the stack's folder.
fn check_mount(v: &Value) -> Result<()> {
    let v = plain(v);
    if let Some(entry) = v.as_str() {
        if entry.contains('$') {
            bail!("{entry}: volumes may not use variables");
        }
        return match entry.split_once(':') {
            Some((source, _)) if source.starts_with(['.', '/', '~']) => rel(source),
            _ => Ok(()),
        };
    }
    let source = str_at(v, "source").unwrap_or_default();
    if source.contains('$') {
        bail!("{source}: volumes may not use variables");
    }
    match str_at(v, "type").unwrap_or("volume") {
        "bind" => rel(source),
        "volume" | "tmpfs" | "image" => Ok(()),
        t => Err(privileged(format_args!("a {t} mount"))),
    }
}

/// A build context: a remote repository or URL, or a folder inside the stack's.
fn context(c: &str) -> Result<()> {
    if !c.contains('$') && ["https://", "http://", "git://", "git@", "ssh://"].iter().any(|p| c.starts_with(p)) { Ok(()) } else { rel(c) }
}

/// A path relative to the stack's folder that stays inside it.
fn rel(p: &str) -> Result<()> {
    let escapes = p.contains('$') || p.starts_with(['/', '~']) || std::path::Path::new(p).components().any(|c| c == std::path::Component::ParentDir);
    if escapes {
        bail!("{p}: only paths inside the stack's folder are allowed without privileged mode");
    }
    Ok(())
}

/// `v` is a string from `exact`, or starts with `service:` (shares another service of the stack).
fn allowed(v: &Value, exact: &[&str], what: &str) -> Result<()> {
    match v.as_str() {
        Some(x) if !x.contains('$') && (exact.contains(&x) || x.starts_with("service:")) => Ok(()),
        _ => Err(privileged(format_args!("{what}: {}", serde_yaml::to_string(v).unwrap_or_default().trim()))),
    }
}

/// Every entry of a top-level section (`networks:`, `volumes:`...).
fn each(v: &Value, mut f: impl FnMut(&str, &Value) -> Result<()>) -> Result<()> {
    for (k, entry) in v.as_mapping().into_iter().flatten() {
        f(key(k)?, plain(entry))?;
    }
    Ok(())
}

/// Refuse keys of a mapping that are not in `keys` (null and other shapes are left to Compose).
fn only(v: &Value, keys: &[&str], what: &str) -> Result<()> {
    for k in v.as_mapping().into_iter().flatten().map(|(k, _)| k) {
        let k = key(k)?;
        if !k.starts_with("x-") && !keys.contains(&k) {
            return Err(privileged(format_args!("{k} in {what}")));
        }
    }
    Ok(())
}

fn key(k: &Value) -> Result<&str> {
    plain(k).as_str().ok_or_else(|| anyhow!("the compose file has a key that is not a string"))
}

fn str_at<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).map(plain).and_then(Value::as_str)
}

/// A list, or a single value standing for a one-item list.
fn list(v: &Value) -> Vec<&Value> {
    match v {
        Value::Sequence(items) => items.iter().collect(),
        Value::Null => vec![],
        other => vec![other],
    }
}

/// The value without Compose's `!reset`/`!override` tags.
fn plain(v: &Value) -> &Value {
    match v {
        Value::Tagged(t) => plain(&t.value),
        other => other,
    }
}

/// The mapping under `key`, converting the `["a=b"]` list form; None if it holds something else.
fn entry_map<'a>(svc: &'a mut Mapping, key: &str) -> Option<&'a mut Mapping> {
    let v = svc.entry(key.into()).or_insert_with(|| Value::Mapping(Mapping::new()));
    match v {
        Value::Null => *v = Value::Mapping(Mapping::new()),
        Value::Sequence(list) => {
            let mut m = Mapping::new();
            for item in list.drain(..) {
                if let Some((k, val)) = item.as_str().and_then(|s| s.split_once('=')) {
                    m.insert(k.into(), val.into());
                }
            }
            *v = Value::Mapping(m);
        }
        _ => {}
    }
    v.as_mapping_mut()
}

pub async fn down(s: &Service, volumes: bool) -> Result<()> {
    let mut c = Command::new("docker");
    c.args(["compose", "-p", &s.slug(), "down", "--remove-orphans"]);
    if volumes {
        c.arg("--volumes");
    }
    crate::proc::output(c).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServiceSpec;

    fn stack() -> Service {
        Service {
            id: "svc1".into(),
            project_id: "p1".into(),
            project: "shop".into(),
            name: "plausible".into(),
            kind: "compose".into(),
            spec: ServiceSpec::default(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn refuses_host_access_without_privileged_mode() {
        let mut s = stack();
        let ok = "services:\n  web:\n    image: nginx\n    volumes: [\"./conf:/etc/nginx/conf.d:ro\", \"data:/data\", \"/cache\"]\n    build: { context: ., dockerfile: Dockerfile }\n    env_file: [.env.web]\n    security_opt: [\"no-new-privileges:true\"]\n    privileged: false\n    network_mode: \"service:db\"\n    labels: { tugport.replica: \"9\" }\n  db:\n    image: postgres\nvolumes:\n  data: {}\nnetworks:\n  back: { driver: bridge, internal: true }\nx-extra: 1\n";
        let out: Value = serde_yaml::from_str(&rewrite(ok, &s, "d1", "tp-shop", &HashMap::new()).unwrap()).unwrap();
        assert!(out["services"]["web"]["labels"].get("tugport.replica").is_none(), "user labels cannot claim Tugport's");
        for bad in [
            "services:\n  web:\n    image: x\n    privileged: true\n",
            "services:\n  web:\n    image: x\n    privileged: !override true\n",
            "x-base: &b\n  privileged: true\nservices:\n  web:\n    <<: *b\n    image: x\n",
            "services:\n  web:\n    image: x\n    volumes: [\"/:/host\"]\n",
            "services:\n  web:\n    image: x\n    volumes: [\"../../etc:/x\"]\n",
            "services:\n  web:\n    image: x\n    volumes: [\"${DIR:-/}:/x\"]\n",
            "services:\n  web:\n    image: x\n    volumes: [{type: bind, source: /var/run/docker.sock, target: /s}]\n",
            "services:\n  web:\n    image: x\n    network_mode: host\n",
            "services:\n  web:\n    image: x\n    network_mode: \"container:abc\"\n",
            "services:\n  web:\n    image: x\n    pid: host\n",
            "services:\n  web:\n    image: x\n    cap_add: [SYS_ADMIN]\n",
            "services:\n  web:\n    image: x\n    devices: [\"/dev/sda:/dev/sda\"]\n",
            "services:\n  web:\n    image: x\n    use_api_socket: true\n",
            "services:\n  web:\n    provider: { type: sh }\n",
            "services:\n  web:\n    image: x\n    env_file: /etc/tugport/x\n",
            "services:\n  web:\n    image: x\n    volumes_from: [\"container:db\"]\n",
            "services:\n  web:\n    image: x\n    security_opt: [\"seccomp:unconfined\"]\n",
            "services:\n  web:\n    image: x\n    extends: { file: /etc/x.yml, service: a }\n",
            "services:\n  web:\n    build: { context: ., ssh: [default] }\n",
            "services:\n  web:\n    build: { context: ., network: host }\n",
            "services:\n  web:\n    build: { context: /etc }\n",
            "services:\n  web:\n    build: { context: ., cache_from: [\"type=local,src=/etc\"] }\n",
            "services:\n  web:\n    image: x\n    post_start: [{ command: id, privileged: true }]\n",
            "services:\n  web:\n    image: x\n    networks: [other]\nnetworks:\n  other: { external: true, name: tp-blog }\n",
            "services:\n  web:\n    image: x\n    volumes: [\"db:/d\"]\nvolumes:\n  db: { external: true, name: tp-blog-db-data }\n",
            "services:\n  web:\n    image: x\nvolumes:\n  db: { driver_opts: { type: none, o: bind, device: /etc } }\n",
            "services:\n  web:\n    image: x\nnetworks:\n  n: { ipam: { config: [{ subnet: 10.99.5.0/24 }] } }\n",
            "services:\n  web:\n    image: x\nsecrets:\n  k: { file: /etc/tugport/master.key }\n",
            "include: [/etc/x.yml]\nservices:\n  web:\n    image: x\n",
        ] {
            assert!(rewrite(bad, &s, "d1", "tp-shop", &HashMap::new()).is_err(), "{bad}");
        }
        s.spec.privileged = true;
        assert!(rewrite("services:\n  web:\n    image: x\n    network_mode: host\n", &s, "d1", "tp-shop", &HashMap::new()).is_ok());
    }

    #[test]
    fn a_restore_pins_the_kept_image_and_the_old_anonymous_volumes() {
        let mut doc = parse("x-tugport-directory: \"/srv/x\"\nservices:\n  db:\n    build: .\n    pull_policy: build\n    volumes: [\"/data/\", \"named:/keep\", {type: volume, target: /cache}]\n  web: {image: x}\nvolumes: {named: {}}\n").unwrap();
        let vols = [("a".repeat(64), "/data".to_string()), ("b".repeat(64), "/cache".to_string()), ("c".repeat(64), "/var/lib".to_string())];
        pin(&mut doc, "db", Some("tugport-keep-s:db"), &vols);
        pin(&mut doc, "web", None, &[]);
        pin(&mut doc, "gone", Some("i"), &vols[..1]);
        let want = format!(
            "x-tugport-directory: /srv/x\nservices:\n  db:\n    image: tugport-keep-s:db\n    volumes:\n    - named:/keep\n    - {a}:/data\n    - {b}:/cache\n    - {c}:/var/lib\n  web:\n    image: x\nvolumes:\n  named: {{}}\n  {a}:\n    external: true\n  {b}:\n    external: true\n  {c}:\n    external: true\n",
            a = "a".repeat(64),
            b = "b".repeat(64),
            c = "c".repeat(64)
        );
        assert_eq!(serde_yaml::to_string(&doc).unwrap(), want);
        // A stack's own key of that name never reaches the generated file.
        let s = stack();
        let out = rewrite("x-tugport-directory: /etc\nservices:\n  web: {image: x}\n", &s, "d1", "tp-shop", &HashMap::new()).unwrap();
        assert!(!out.contains("x-tugport-directory"));
    }

    #[test]
    fn a_cancel_restores_only_services_that_lost_a_running_container() {
        let rep = |id: &str, svc: &str, state: &str| runtime::Replica { id: id.into(), compose_service: Some(svc.into()), state: state.into(), ..Default::default() };
        let doc = |t: &str| parse(t).unwrap();
        // web, db, side and job ran; `up` replaced one of web's containers, db's survived, side's
        // was started again but would not run, job finished on its own, and api is not in the file.
        let ran = [rep("w1", "web", "running"), rep("w2", "web", "running"), rep("d1", "db", "running"), rep("s1", "side", "running"), rep("j1", "job", "running"), rep("a1", "api", "running")];
        let left = [rep("d1", "db", "running"), rep("w2", "web", "running"), rep("s1", "side", "exited"), rep("j1", "job", "exited")];
        let file = doc("services:\n  web: {}\n  db: {}\n  side: {}\n  job: {}\n  once: {}\n");
        assert_eq!(to_restore(&ran, &left, &["side".into()], Some(&file)), ["side", "web"]);
        // With no live file, what was lost is still named (to say it can't come back).
        assert_eq!(to_restore(&ran, &left, &[], None), ["api", "web"]);
        // app runs in vpn's network, which runs in x's: x came back, so both join it again; so does
        // side, in the namespace of db, which was started again.
        let ran = [rep("x1", "x", "running"), rep("v1", "vpn", "running"), rep("a1", "app", "running"), rep("o1", "other", "running"), rep("d1", "db", "running"), rep("s1", "side", "running")];
        let left = [rep("v1", "vpn", "running"), rep("a1", "app", "running"), rep("o1", "other", "running"), rep("d1", "db", "running"), rep("s1", "side", "running")];
        let file = doc("services:\n  x: {}\n  vpn: {network_mode: \"service:x\"}\n  app: {network_mode: \"service:vpn\"}\n  other: {pid: \"service:web\"}\n  db: {}\n  side: {ipc: \"service:db\"}\n");
        assert_eq!(to_restore(&ran, &left, &["db".into()], Some(&file)), ["app", "side", "vpn", "x"]);
        assert!(to_restore(&ran, &ran, &[], Some(&file)).is_empty(), "nothing lost, nothing restarted");
        // Compose stopped app and worker (`restart: true`) before it recreated db and app; job (no
        // `restart`) finished on its own. Whether or not db was reached yet. (`restore` stops a
        // service like web first, so it is never still up there.)
        let ran = [rep("d1", "db", "running"), rep("a1", "app", "running"), rep("w1", "worker", "running"), rep("j1", "job", "running"), rep("x1", "web", "running")];
        let left = [rep("d1", "db", "running"), rep("a1", "app", "exited"), rep("w1", "worker", "exited"), rep("j1", "job", "exited"), rep("x1", "web", "running")];
        let file = doc("services:\n  db: {}\n  app: {depends_on: {db: {condition: service_healthy, restart: true}}}\n  worker: {depends_on: {app: {restart: true}}}\n  job: {depends_on: {db: {condition: service_started}}}\n  web: {depends_on: {db: {restart: true}}}\n");
        assert_eq!(to_restore(&ran, &left, &["db".into()], Some(&file)), ["app", "worker"]);
        assert_eq!(to_restore(&ran, &left, &[], Some(&file)), ["app", "worker"]);
    }

    #[test]
    fn rewrites_compose() {
        let s = stack();
        let out = rewrite("services:\n  web:\n    image: nginx\n    labels: [\"x=y\"]\n  db:\n    image: postgres\n    networks: [internal]\nnetworks:\n  internal: {}\n", &s, "d1", "tp-shop", &HashMap::new()).unwrap();
        let v: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(v["services"]["web"]["labels"]["x"].as_str(), Some("y"));
        assert_eq!(v["services"]["web"]["labels"]["tugport.service"].as_str(), Some("svc1"));
        assert_eq!(v["services"]["web"]["networks"]["tp-shop"]["aliases"][0].as_str(), Some("plausible-web"));
        assert!(v["services"]["db"]["networks"].as_mapping().unwrap().contains_key("internal"));
        assert_eq!(v["networks"]["tp-shop"]["external"].as_bool(), Some(true));
        let out = rewrite("services:\n  ci:\n    image: docker:dind\n    x-tugport-project-network: false\n    networks: [sandbox]\nnetworks:\n  sandbox: {}\n", &s, "d1", "tp-shop", &HashMap::new()).unwrap();
        let v: Value = serde_yaml::from_str(&out).unwrap();
        let ci = v["services"]["ci"].as_mapping().unwrap();
        assert_eq!(ci["networks"].as_sequence().unwrap().len(), 1, "an isolated service keeps only its own networks");
        assert!(!ci.contains_key("x-tugport-project-network"));
        assert_eq!(ci["labels"]["tugport.service"].as_str(), Some(s.id.as_str()), "it is still labelled as the stack's");
    }

    #[test]
    fn stack_networks_get_a_subnet_from_the_pool_once() {
        let mut s = stack();
        s.spec.privileged = true; // for `ipam` and `driver: macvlan`
        let net = |name: &str, subnet: &str| (name.to_string(), vec![subnet.parse::<IpNet>().unwrap()]);
        let nets = |n: &[(String, Vec<IpNet>)]| n.iter().cloned().collect::<HashMap<_, _>>();
        let other = net("tp-other", "10.200.0.0/24");
        let subnet = |v: &Value, k: &str| v["networks"][k]["ipam"]["config"][0]["subnet"].as_str().map(str::to_string);
        let yaml = "services:\n  web:\n    image: nginx\n  db:\n    image: postgres\n    networks: [back]\n  side:\n    image: x\n    network_mode: \"service:web\"\nnetworks:\n  back:\n  own: { ipam: { config: [{ subnet: 172.31.250.0/24 }] } }\n  ext: { external: true, name: x }\n  mac: { driver: macvlan }\n";
        let run = |n: &[(String, Vec<IpNet>)]| serde_yaml::from_str::<Value>(&rewrite(yaml, &s, "d1", "tp-shop", &nets(n)).unwrap()).unwrap();

        // A new stack: the implicit default and `back` get free /24s; the rest stay as declared.
        let v = run(std::slice::from_ref(&other));
        assert_eq!(subnet(&v, "back").as_deref(), Some("10.200.1.0/24"));
        assert_eq!(subnet(&v, "default").as_deref(), Some("10.200.2.0/24"));
        assert_eq!(subnet(&v, "own").as_deref(), Some("172.31.250.0/24"));
        for k in ["ext", "mac", "tp-shop"] {
            assert!(v["networks"][k].get("ipam").is_none(), "{k}");
        }
        // Once they exist, every deploy writes the same subnets, whatever else is free.
        let v = run(&[net("tp-shop-plausible_back", "10.200.1.0/24"), net("tp-shop-plausible_default", "10.200.2.0/24")]);
        assert_eq!((subnet(&v, "back").as_deref(), subnet(&v, "default").as_deref()), (Some("10.200.1.0/24"), Some("10.200.2.0/24")));
        // Networks from before the pool keep no IPAM, so compose leaves them alone; a new one still gets a subnet.
        let v = run(&[net("tp-shop-plausible_default", "192.168.48.0/20"), other]);
        assert_eq!(subnet(&v, "default"), None);
        assert_eq!(subnet(&v, "back").as_deref(), Some("10.200.1.0/24"));

        // A network with a `name:` of its own is found by that name; an interpolated one is left to Docker.
        let named = "services:\n  web:\n    image: x\n    networks: [a, b]\nnetworks:\n  a: { name: shared }\n  b: { name: \"${B}\" }\n";
        let v = serde_yaml::from_str::<Value>(&rewrite(named, &s, "d1", "tp-shop", &nets(&[net("shared", "172.20.0.0/16")])).unwrap()).unwrap();
        assert_eq!((subnet(&v, "a"), subnet(&v, "b")), (None, None));

        // A subnet the stack pins itself is never picked for another of its networks.
        let pins = "services:\n  web:\n    image: x\n    networks: [back, own]\nnetworks:\n  back: {}\n  own: { ipam: { config: [{ subnet: 10.200.0.0/24 }] } }\n";
        let v = serde_yaml::from_str::<Value>(&rewrite(pins, &s, "d1", "tp-shop", &HashMap::new()).unwrap()).unwrap();
        assert_eq!(subnet(&v, "back").as_deref(), Some("10.200.1.0/24"));

        // No service on the default network: none is declared.
        let v = serde_yaml::from_str::<Value>(&rewrite("services:\n  web:\n    image: nginx\n    networks: [back]\nnetworks:\n  back: {}\n", &s, "d1", "tp-shop", &HashMap::new()).unwrap()).unwrap();
        assert!(v["networks"].get("default").is_none());
        // An isolated service with no networks of its own is on the default network.
        for ci in ["", "    networks: []\n"] {
            let v = serde_yaml::from_str::<Value>(&rewrite(&format!("services:\n  ci:\n    image: x\n    x-tugport-project-network: false\n{ci}"), &s, "d1", "tp-shop", &HashMap::new()).unwrap()).unwrap();
            assert_eq!(subnet(&v, "default").as_deref(), Some("10.200.0.0/24"), "{ci}");
        }
    }
}
