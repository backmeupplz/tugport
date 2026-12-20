//! Building images: Dockerfile (BuildKit), Railpack, Nixpacks, buildpacks.
//!
//! Builds use the Docker daemon's BuildKit, so layer and cache-mount caches persist
//! between deploys. Env vars reach builds as BuildKit secrets; only names the
//! Dockerfile declares as ARG (or listed in `build_args`) are passed as build args.

use crate::app::AppState;
use crate::deploy::{Deploy, DeployLog};
use crate::model::{Build, Source};
use crate::store::{self, Service};
use crate::tools::{self, Tool};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use zeroize::Zeroizing;

type Env = BTreeMap<String, Zeroizing<String>>;

/// Build the deploy's image and return its name.
pub async fn build(app: &AppState, s: &Service, d: &Deploy, log: &DeployLog) -> Result<String> {
    let _permit = match app.build_slots.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            log.line("Waiting for a free build slot");
            app.build_slots.clone().acquire_owned().await?
        }
    };
    let (context, sha) = match &s.spec.source {
        Source::Git { .. } => {
            let (dir, sha) = crate::git::checkout(app, s, d, &|l| log.line(l)).await?;
            (dir, Some(sha))
        }
        Source::Dockerfile { content } => (write_inline(app, s, "Dockerfile", content)?.0, None),
        _ => bail!("nothing to build for this source"),
    };
    let sha = sha.as_deref();
    let image = format!("{}:{}", s.slug(), d.id);
    let env = store::resolved_env(app, s)?;
    let method = match &s.spec.build {
        Build::Auto if context.join("Dockerfile").exists() => Build::Dockerfile { path: "Dockerfile".into(), target: None },
        Build::Auto => Build::Railpack,
        other => other.clone(),
    };
    if d.no_cache {
        log.line("Building without the cache and with freshly pulled base images");
    }
    let since = chrono::Utc::now();
    let started = std::time::Instant::now();
    match &method {
        Build::Dockerfile { path, target } => {
            log.line(&format!("Building with {path}"));
            let file = crate::util::inside(&context, path).filter(|f| f.is_file()).ok_or_else(|| anyhow!("{path} not found in the build context"))?;
            let mut cmd = buildx(s, &image, &env, &file, d.no_cache);
            if let Some(t) = target {
                cmd.args(["--target", t]);
            }
            build_args(&mut cmd, &env, &file, &s.spec.build_args, log);
            run(cmd, &context, sha, log).await?
        }
        Build::Railpack => railpack(app, s, &context, &image, sha, &env, d.no_cache, log).await?,
        Build::Nixpacks => nixpacks(app, s, &context, &image, sha, &env, d.no_cache, log).await?,
        Build::Buildpacks { builder } => buildpacks(app, s, &context, &image, builder, &env, d.no_cache, log).await?,
        Build::Auto => bail!("no build method could be chosen"),
    }
    log.line(&format!("Built {image} in {:.1}s", started.elapsed().as_secs_f32()));
    // Buildpacks build outside the daemon's BuildKit.
    if d.no_cache && !matches!(method, Build::Buildpacks { .. }) {
        forget_older_cache(since, &|l| log.line(l)).await;
    }
    Ok(image)
}

/// After a build without the cache, forget the older cache records of the steps it rebuilt (the
/// same instruction on the same parent layer) and everything built on them. BuildKit keeps both,
/// and once a cleanup evicts the new record (used once) before the old one, the next cached build
/// goes back to the old layer, with the Debian packages the rebuild had upgraded. Records match on
/// the step's text and parent only, so other services with the same step on the same parent (a
/// `COPY package.json ./` with other files, too) and builds running meanwhile lose that cache as
/// well: their next build redoes those steps, which costs time, never a deploy. Images keep their
/// layers, so rollbacks still work.
pub async fn forget_older_cache(since: chrono::DateTime<chrono::Utc>, log: &(dyn Fn(&str) + Sync)) {
    let mut du = Command::new("docker");
    du.args(["buildx", "du", "--format", "json"]);
    let records: Vec<CacheRecord> = match docker_within(du).await {
        Ok(out) => out.lines().filter_map(|l| serde_json::from_str(l).ok()).collect(),
        Err(e) => return log(&format!("Warning: could not list the build cache to forget its older layers: {e:#}")),
    };
    // A listing this can't read (a new buildx format) would otherwise stop the cleanup silently.
    if !records.iter().any(|r| created(r).is_some()) {
        return log("Warning: could not read the build cache listing, so its older layers stay");
    }
    let stale = older_cache(&records, since);
    if stale.is_empty() {
        return;
    }
    let mut prune = Command::new("docker");
    // One call: BuildKit removes the children first, then the parents they kept.
    prune.args(["builder", "prune", "-af", "--filter", &format!("id=^({})$", stale.join("|"))]);
    match docker_within(prune).await {
        // It lists what it removed; records a running build holds stay, and could win again later.
        Ok(out) => match stale.iter().filter(|id| out.contains(id.as_str())).count() {
            n if n == stale.len() => log(&format!("Forgot {n} older build cache records of the rebuilt steps, so later cached builds keep the new layers")),
            n => log(&format!("Warning: forgot {n} of {} older build cache records of the rebuilt steps; the rest are in use or already gone", stale.len())),
        },
        Err(e) => log(&format!("Warning: could not forget the older build cache: {e:#}")),
    }
}

/// A cache listing or prune stuck behind BuildKit must not hold the deploy (and its build slot).
async fn docker_within(cmd: Command) -> Result<String> {
    tokio::time::timeout(std::time::Duration::from_secs(300), crate::proc::output(cmd)).await.map_err(|_| anyhow!("it took over 5 minutes"))?
}

/// A line of `docker buildx du --format json`. (The daemon's own `/system/df` names the parents
/// `" Parents"`, with a space, so they don't parse from there.)
#[derive(serde::Deserialize)]
struct CacheRecord {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Parents", default, deserialize_with = "nullable")]
    parents: Vec<String>,
    #[serde(rename = "Description", default)]
    description: String,
    #[serde(rename = "Type", default)]
    kind: String,
    /// Go's time format: `2026-12-20 08:00:46.028897447 +0000 UTC`.
    #[serde(rename = "CreatedAt", default)]
    created: String,
}

fn nullable<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(<Option<Vec<String>> as serde::Deserialize>::deserialize(d)?.unwrap_or_default())
}

fn created(r: &CacheRecord) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let stamp = r.created.split(' ').take(3).collect::<Vec<_>>().join(" ");
    chrono::DateTime::parse_from_str(&stamp, "%Y-%m-%d %H:%M:%S%.f %z").ok()
}

/// The records an older build made of the steps built since `since`, and every record on top of them.
/// Base images (`pulled from` a digest) never go stale; empty descriptions say nothing about the step.
fn older_cache(records: &[CacheRecord], since: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    use std::collections::HashSet;
    let step = |r: &CacheRecord| r.kind == "regular" && !r.description.is_empty() && !r.description.starts_with("pulled from ");
    let rebuilt: HashSet<(&str, &[String])> = records.iter().filter(|r| step(r) && created(r).is_some_and(|t| t >= since)).map(|r| (r.description.as_str(), r.parents.as_slice())).collect();
    let mut stale: HashSet<&str> = records
        .iter()
        .filter(|r| step(r) && created(r).is_some_and(|t| t < since) && rebuilt.contains(&(r.description.as_str(), r.parents.as_slice())))
        .map(|r| r.id.as_str())
        .collect();
    // ponytail: one pass per layer of depth over ~1000 records; fine at that size.
    loop {
        let more: Vec<&str> = records.iter().filter(|r| !stale.contains(r.id.as_str()) && r.parents.iter().any(|p| stale.contains(p.as_str()))).map(|r| r.id.as_str()).collect();
        if more.is_empty() {
            break;
        }
        stale.extend(more);
    }
    let mut ids: Vec<String> = stale.into_iter().map(String::from).collect();
    ids.sort();
    ids
}

/// `docker buildx build -f file`. Build-time env for docker: secrets are read from
/// the process environment, never argv, under neutral names, so a variable called PATH or
/// DOCKER_CONFIG cannot steer docker itself.
fn buildx(s: &Service, image: &str, env: &Env, file: &Path, no_cache: bool) -> Command {
    let mut cmd = Command::new("docker");
    cmd.args(["buildx", "build", "--progress=plain", "--load", "-t", image])
        .args(["--label", &format!("tugport.service={}", s.id)])
        .arg("-f")
        .arg(file)
        .env("DOCKER_BUILDKIT", "1");
    if no_cache {
        cmd.args(["--no-cache", "--pull"]);
    }
    for (i, (k, v)) in env.iter().enumerate() {
        let alias = format!("TUGPORT_BUILD_SECRET_{i}");
        cmd.arg("--secret").arg(format!("id={k},env={alias}"));
        cmd.env(alias, v.as_str());
    }
    if let Some(slice) = build_slice() {
        cmd.arg(format!("--cgroup-parent={slice}"));
    }
    cmd
}

/// A source pasted into the service (Dockerfile, Compose YAML) written to its own folder:
/// returns (folder, file).
pub fn write_inline(app: &AppState, s: &Service, name: &str, content: &str) -> Result<(PathBuf, PathBuf)> {
    let dir = app.paths.sources().join(&s.id).join("inline");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(name);
    std::fs::write(&file, content)?;
    Ok((dir, file))
}

/// Run a buildx command on `context`. GIT_SHA goes last, so it wins over a variable of that name.
async fn run(mut cmd: Command, context: &Path, sha: Option<&str>, log: &DeployLog) -> Result<()> {
    if let Some(sha) = sha {
        cmd.args(["--build-arg", &format!("GIT_SHA={sha}")]);
    }
    cmd.arg(context);
    crate::proc::run_streamed(cmd, &|l| log.line(l)).await.context("the build failed")
}

/// The systemd slice that caps CPU and memory for every build step, if the installer made it.
/// BuildKit takes the parent as a cgroupfs path: a bare `tugport-builds.slice` became a new
/// top-level cgroup with no limits. A slice only exists once started, so start it on first use;
/// until then builds shared the CPU equally with every container and starved on a busy host.
fn build_slice() -> Option<&'static str> {
    const CGROUP: &str = "/tugport.slice/tugport-builds.slice";
    if !Path::new("/etc/systemd/system/tugport-builds.slice").exists() {
        return None;
    }
    if !Path::new("/sys/fs/cgroup").join(&CGROUP[1..]).exists() {
        let started = std::process::Command::new("systemctl").args(["start", "tugport-builds.slice"]).status();
        if !started.is_ok_and(|s| s.success()) {
            tracing::warn!("could not start tugport-builds.slice; building without it");
            return None;
        }
    }
    Some(CGROUP)
}

/// Names declared with ARG, several per line too (`ARG CI NODE_ENV`, as Nixpacks writes them).
fn declared_args(dockerfile: &str) -> Vec<String> {
    dockerfile
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            l.get(..4).filter(|kw| kw.eq_ignore_ascii_case("ARG ")).and(l.get(4..))
        })
        .flat_map(str::split_whitespace)
        .filter_map(|word| {
            let name = word.split_once('=').map_or(word, |(n, _)| n);
            let valid = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            valid.then(|| name.to_string())
        })
        .collect()
}

/// Pass the variables `dockerfile` declares as ARG, and `extra`, as build args (`--build-arg NAME`
/// reads the value from the environment).
fn build_args(cmd: &mut Command, env: &Env, dockerfile: &Path, extra: &[String], log: &DeployLog) {
    for k in declared_args(&std::fs::read_to_string(dockerfile).unwrap_or_default()).iter().chain(extra) {
        let Some(v) = env.get(k) else { continue };
        if crate::proc::steers_tools(k) {
            log.line(&format!("{k} is not passed as a build argument, because it would change how docker itself runs"));
            continue;
        }
        cmd.env(k, v.as_str()).args(["--build-arg", k]);
    }
}

/// Run a planner (railpack, nixpacks) with the variables' names as `--env`: it reads their values
/// from its environment.
async fn plan(mut cmd: Command, env: &Env, tool: &str, log: &DeployLog) -> Result<()> {
    log.line(&format!("Planning the build with {tool}"));
    for (k, _) in crate::proc::tool_env(env) {
        cmd.arg("--env").arg(k);
    }
    cmd.envs(crate::proc::tool_env(env));
    crate::proc::run_streamed(cmd, &|l| log.line(l)).await.with_context(|| format!("{} could not plan this repository", tool.to_lowercase()))
}

#[allow(clippy::too_many_arguments)]
async fn railpack(app: &AppState, s: &Service, context: &Path, image: &str, sha: Option<&str>, env: &Env, no_cache: bool, log: &DeployLog) -> Result<()> {
    let bin = tools::ensure(app, Tool::Railpack, &|l| log.line(l)).await?;
    let out = app.paths.sources().join(&s.id).join("plan");
    std::fs::create_dir_all(&out)?;
    let plan_file = out.join("railpack-plan.json");
    let mut prepare = Command::new(&bin);
    prepare.arg("prepare").arg(context).arg("--plan-out").arg(&plan_file).arg("--info-out").arg(out.join("railpack-info.json"));
    // Railpack turns the variables into build secrets.
    plan(prepare, env, "Railpack", log).await?;
    if let Some(sha) = sha {
        std::fs::write(&plan_file, railpack_git_sha(&std::fs::read_to_string(&plan_file)?, sha)?)?;
    }
    let mut cmd = buildx(s, image, env, &plan_file, no_cache);
    cmd.args(["--build-arg", &format!("BUILDKIT_SYNTAX={}", tools::RAILPACK_FRONTEND)]);
    cmd.args(["--build-arg", &format!("secrets-hash={}", secrets_hash(env))]);
    run(cmd, context, sha, log).await
}

/// The Railpack frontend ignores build args, so GIT_SHA goes into the plan as a variable of the
/// build step: a new commit reruns the build, not the install before it.
fn railpack_git_sha(plan: &str, sha: &str) -> Result<String> {
    let mut plan: serde_json::Value = serde_json::from_str(plan).context("reading the Railpack plan")?;
    if let Some(steps) = plan["steps"].as_array_mut() {
        for step in steps.iter_mut().filter(|s| s["name"] == "build") {
            step["variables"]["GIT_SHA"] = sha.into();
        }
    }
    Ok(serde_json::to_string(&plan)?)
}

/// Changes when any variable changes, so cached layers that used it are rebuilt.
fn secrets_hash(env: &Env) -> String {
    let joined = Zeroizing::new(env.iter().map(|(k, v)| format!("{k}={}\n", v.as_str())).collect::<String>());
    crate::util::sha256_hex(joined.as_bytes())
}

#[allow(clippy::too_many_arguments)]
async fn nixpacks(app: &AppState, s: &Service, context: &Path, image: &str, sha: Option<&str>, env: &Env, no_cache: bool, log: &DeployLog) -> Result<()> {
    let bin = tools::ensure(app, Tool::Nixpacks, &|l| log.line(l)).await?;
    // `--out` writes .nixpacks/Dockerfile without building. Variables are passed by name
    // so values stay out of the generated files; buildx supplies them as build args.
    let mut prepare = Command::new(&bin);
    prepare.arg("build").arg(context).arg("--out").arg(context).arg("--name").arg(image);
    plan(prepare, env, "Nixpacks", log).await?;
    // build.sh spells out every value and would be copied into the image with the source.
    let _ = std::fs::remove_file(context.join(".nixpacks").join("build.sh"));
    let dockerfile = context.join(".nixpacks").join("Dockerfile");
    let Ok(text) = std::fs::read_to_string(&dockerfile) else { bail!("nixpacks did not produce a Dockerfile") };
    std::fs::write(&dockerfile, nixpacks_git_sha(&text))?;
    let mut cmd = buildx(s, image, env, &dockerfile, no_cache);
    build_args(&mut cmd, env, &dockerfile, &[], log);
    // Nixpacks' own defaults (NODE_ENV=production next to NPM_CONFIG_PRODUCTION=false, say), which
    // `nixpacks build` would pass itself; the service's variables win.
    let mut defaults = Command::new(&bin);
    defaults.arg("plan").arg(context);
    let plan: serde_json::Value = serde_json::from_str(&crate::proc::output(defaults).await?).context("reading the Nixpacks plan")?;
    for (k, v) in plan["variables"].as_object().into_iter().flatten() {
        if let (false, Some(v)) = (env.contains_key(k), v.as_str()) {
            cmd.args(["--build-arg", &format!("{k}={v}")]);
        }
    }
    run(cmd, context, sha, log).await
}

/// Declare GIT_SHA right before the build phase of a Nixpacks Dockerfile: a new commit then reruns
/// the build, not the dependency install above it.
fn nixpacks_git_sha(dockerfile: &str) -> String {
    let mut lines: Vec<&str> = dockerfile.lines().collect();
    if let Some(i) = ["# build phase", "# start"].iter().find_map(|m| lines.iter().position(|l| l.trim() == *m)) {
        lines.insert(i, "ARG GIT_SHA");
    }
    lines.join("\n") + "\n"
}

#[allow(clippy::too_many_arguments)]
async fn buildpacks(app: &AppState, s: &Service, context: &Path, image: &str, builder: &str, env: &Env, no_cache: bool, log: &DeployLog) -> Result<()> {
    let bin = tools::ensure(app, Tool::Pack, &|l| log.line(l)).await?;
    log.line(&format!("Building with buildpacks ({builder})"));
    // Values go through a memory-only env file instead of the command line.
    let env_file = app.paths.run.join(format!("build-{}.env", s.id));
    let lines = Zeroizing::new(env.iter().map(|(k, v)| format!("{k}={}\n", v.replace('\n', "\\n"))).collect::<String>());
    crate::util::write_private(&env_file, lines.as_bytes())?;
    let mut cmd = Command::new(&bin);
    cmd.args(["build", image, "--builder", builder, "--docker-host", "inherit", "--pull-policy", if no_cache { "always" } else { "if-not-present" }]);
    if no_cache {
        cmd.arg("--clear-cache");
    }
    // A trusted builder runs with access to the Docker daemon, so only well-known builders get it;
    // others run their buildpacks in separate containers without it (slower, same result).
    if trusted_builder(builder) {
        cmd.arg("--trust-builder");
    }
    cmd.arg("--path").arg(context).arg("--env-file").arg(&env_file);
    let res = crate::proc::run_streamed(cmd, &|l| log.line(l)).await.context("the buildpack build failed");
    let _ = std::fs::remove_file(&env_file);
    res
}

/// Builders published by the buildpacks projects themselves.
fn trusted_builder(builder: &str) -> bool {
    let b = builder.trim_start_matches("docker.io/").trim_start_matches("index.docker.io/");
    ["heroku/builder:", "paketobuildpacks/builder:", "paketobuildpacks/builder-jammy-", "paketobuildpacks/ubuntu-noble-builder", "gcr.io/buildpacks/builder"]
        .iter()
        .any(|p| b.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::{CacheRecord, declared_args, forget_older_cache, nixpacks_git_sha, older_cache, railpack_git_sha, trusted_builder};

    #[test]
    fn only_known_builders_are_trusted() {
        assert!(trusted_builder("heroku/builder:24"));
        assert!(trusted_builder("docker.io/paketobuildpacks/builder-jammy-base"));
        assert!(!trusted_builder("example/builder:24"));
        assert!(!trusted_builder("heroku/builder-evil:1"));
    }

    #[test]
    fn finds_declared_args() {
        let df = "FROM node:24\nARG NPM_TOKEN\n arg VITE_API_URL=default\nRUN echo $NPM_TOKEN\n# ARG COMMENTED\n";
        assert_eq!(declared_args(df), vec!["NPM_TOKEN", "VITE_API_URL"]);
    }

    #[test]
    fn finds_every_arg_of_a_line() {
        let df = "ARG CI FOO NIXPACKS_METADATA\nARG A=1 B=two 9X\n";
        assert_eq!(declared_args(df), vec!["CI", "FOO", "NIXPACKS_METADATA", "A", "B"]);
    }

    #[test]
    fn git_sha_comes_after_the_install() {
        let df = "FROM x\nARG CI\n# install phase\nRUN npm ci\n\n# build phase\nCOPY . /app/.\nRUN npm run build\n# start\nCMD [\"npm start\"]\n";
        let out = nixpacks_git_sha(df);
        assert!(out.contains("RUN npm ci\n\nARG GIT_SHA\n# build phase\n"), "{out}");
        assert_eq!(nixpacks_git_sha("FROM x\nRUN a\n# start\nCMD b\n"), "FROM x\nRUN a\nARG GIT_SHA\n# start\nCMD b\n");
        assert_eq!(nixpacks_git_sha("FROM x\n"), "FROM x\n");
    }

    #[test]
    fn railpack_gets_git_sha_in_the_build_step_only() {
        let plan = r#"{"steps":[{"name":"install","variables":{"CI":"true"}},{"name":"build","secrets":["*"]}],"deploy":{}}"#;
        let out: serde_json::Value = serde_json::from_str(&railpack_git_sha(plan, "abc").unwrap()).unwrap();
        assert_eq!(out["steps"][1]["variables"]["GIT_SHA"], "abc");
        assert_eq!(out["steps"][0]["variables"], serde_json::json!({ "CI": "true" }));
    }

    /// A no_cache rebuild (#1696): the older chain of the rebuilt steps goes, with what other
    /// services built on it; base images, unrelated steps, cache mounts and empty records stay.
    #[test]
    fn forgets_the_older_cache_of_rebuilt_steps() {
        let line = |id: &str, parents: &str, desc: &str, kind: &str, day: u8| {
            format!(r#"{{"CreatedAt":"2026-12-{day:02} 07:59:41.787520517 +0000 UTC","Description":"{desc}","ID":"{id}","Parents":{parents},"Type":"{kind}","UsageCount":1}}"#)
        };
        let apt = "mount / from exec /bin/sh -c apt-get update && apt-get upgrade -y";
        let base = "pulled from docker.io/oven/bun:1.4.5-slim@sha256:b780";
        let lines = [
            line("b0", "null", base, "regular", 1),
            line("b1", "null", base, "regular", 20),
            line("o1", "[\"b0\"]", apt, "regular", 8),
            line("o2", "[\"o1\"]", "[3/4] WORKDIR /app", "regular", 8),
            line("o3", "[\"o2\"]", "[4/4] COPY spam.ts ./", "regular", 17),
            line("x1", "[\"o1\"]", "[3/5] COPY other.ts ./", "regular", 10),
            line("u1", "[\"c0\"]", apt, "regular", 8),
            line("e1", "[\"b0\"]", "", "regular", 8),
            line("e2", "[\"b0\"]", "", "regular", 20),
            line("m1", "null", "cached mount /root/.cache", "exec.cachemount", 8),
            line("m2", "null", "cached mount /root/.cache", "exec.cachemount", 20),
            line("n1", "[\"b0\"]", apt, "regular", 20),
            line("n2", "[\"n1\"]", "[3/4] WORKDIR /app", "regular", 20),
        ];
        let records: Vec<CacheRecord> = lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        let since = "2026-12-20T00:00:00Z".parse().unwrap();
        assert_eq!(older_cache(&records, since), ["o1", "o2", "o3", "x1"]);
        assert!(older_cache(&records[..11], since).is_empty(), "nothing rebuilt, nothing forgotten");
    }

    /// The ticket's check against a real Docker (#1696): after a no_cache build, a cached build keeps
    /// the new layer even once a cleanup has evicted it, instead of going back to the older one.
    /// `cargo test -- --ignored no_cache_layer` (needs buildx with `du --format json`). It forgets
    /// older cache of any build that ran meanwhile too, like a no_cache deploy would.
    #[tokio::test]
    #[ignore = "needs Docker"]
    async fn no_cache_layer_survives_eviction() {
        let tag = format!("w1696-{}", std::process::id());
        let leftovers = Leftovers(tag.clone());
        let dir = std::env::temp_dir().join(&tag);
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!("FROM alpine:3.20\nRUN cat /proc/sys/kernel/random/uuid > /a # {tag}\nWORKDIR /{tag}\nRUN cat /a > c # {tag}\n");
        std::fs::write(dir.join("Dockerfile"), file).unwrap();
        let build = |n: &str, no_cache: bool| {
            let image = format!("{tag}:{n}");
            let flags: &[&str] = if no_cache { &["--no-cache", "--pull"] } else { &[] };
            docker(&[&["buildx", "build", "-q", "--load", "-t", &image][..], flags, &[dir.to_str().unwrap()]].concat());
            docker(&["run", "--rm", &image, "cat", "c"])
        };
        // The test's records made before or since `since` (Docker Desktop's clock is the VM's).
        let ours = |since, before: bool| leftovers.records().into_iter().filter(|r| super::created(r).is_some_and(|t| (t < since) == before)).map(|r| r.id).collect::<Vec<_>>();
        let old = build("old", false);
        build("again", false);
        let since = chrono::Utc::now();
        let new = build("new", true);
        assert_ne!(old, new);
        assert_eq!(ours(since, true).len(), 3, "the older chain is there, dated before the no_cache build");
        forget_older_cache(since, &|l| eprintln!("{l}")).await;
        assert!(ours(since, true).is_empty(), "the older chain is forgotten");
        assert_eq!(build("cached", false), new);
        // A cleanup evicts the new records (used least); the old ones are gone, so nothing brings `old` back.
        let fresh = ours(since, false);
        assert!(!fresh.is_empty());
        docker(&["builder", "prune", "-af", "--filter", &format!("id=^({})$", fresh.join("|"))]);
        assert_ne!(build("evicted", false), old, "a cached build went back to the layer from before the no_cache build");
    }

    fn docker(args: &[&str]) -> String {
        let out = std::process::Command::new("docker").args(args).output().unwrap();
        assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Removes the test's images, cache records and folder, also when it fails.
    struct Leftovers(String);

    impl Leftovers {
        fn records(&self) -> Vec<CacheRecord> {
            // Never panics: it also runs while a failed test unwinds.
            let out = std::process::Command::new("docker").args(["buildx", "du", "--format", "json"]).output().map(|o| o.stdout).unwrap_or_default();
            String::from_utf8_lossy(&out).lines().filter_map(|l| serde_json::from_str::<CacheRecord>(l).ok()).filter(|r| r.description.contains(&self.0)).collect()
        }
    }

    impl Drop for Leftovers {
        fn drop(&mut self) {
            let tag = &self.0;
            let images = ["old", "again", "new", "cached", "evicted"].map(|n| format!("{tag}:{n}"));
            let _ = std::process::Command::new("docker").args(["rmi", "-f"]).args(&images).output();
            let ids: Vec<String> = self.records().into_iter().map(|r| r.id).collect();
            if !ids.is_empty() {
                let _ = std::process::Command::new("docker").args(["builder", "prune", "-af", "--filter", &format!("id=^({})$", ids.join("|"))]).output();
            }
            let _ = std::fs::remove_dir_all(std::env::temp_dir().join(tag));
        }
    }
}
