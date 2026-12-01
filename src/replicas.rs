//! Database read replicas. A replica is a database service of its own (`<db>-replica-N`)
//! that follows its primary over the project network, can run on any server or region,
//! and can be promoted when the primary is lost.
//!
//! - Postgres: streaming replication, seeded by pg_basebackup on first start.
//! - MySQL and MariaDB: binlog replication, seeded from a dump of the primary.
//! - MongoDB: the primary becomes a one-member replica set; replicas join it without votes,
//!   so the primary keeps working when they are away.
//! - Redis: `replicaof`.

use crate::app::{App, AppState};
use crate::model::{DatabaseSpec, Engine, Mount, Placement, ServiceSpec, Source};
use crate::runtime::{self, Replica};
use crate::store::{self, Service};
use crate::{databases, deploy, util};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::params;
use std::time::Duration;

const KEYFILE: &str = "/etc/tugport/mongo-keyfile";

/// Mongo with access control needs a shared key file, readable only by mongod.
const MONGO_REPLSET: &str = "cp /etc/tugport/mongo-keyfile /tmp/tugport-keyfile && chmod 400 /tmp/tugport-keyfile \
    && (chown mongodb:mongodb /tmp/tugport-keyfile 2>/dev/null || chown 999:999 /tmp/tugport-keyfile) \
    && exec docker-entrypoint.sh mongod --replSet rs0 --keyFile /tmp/tugport-keyfile --bind_ip_all";

/// Left on the primary's volume while it becomes a replica set; its start script clears it.
const MONGO_INITIATE: &str = "/data/db/.tugport-initiate";

/// A primary's start script: it starts the set itself while it isn't started yet, so a
/// restart that cuts Tugport's setup short can't leave the primary unwritable. Only on the
/// volume Tugport marked: a primary whose volume was lost waits to take the set back from its
/// replicas rather than start an empty one. Replicas keep the plain script; they must wait to
/// be added to the primary's set.
fn mongo_primary(name: &str) -> String {
    let init = mongo_shell(&format!("rs.initiate({{_id: \"rs0\", members: [{{_id: 0, host: \"{name}:27017\"}}]}}).ok"));
    format!(
        r#"if [ -e {MONGO_INITIATE} ]; then (while :; do
  s=$(mongosh --quiet --eval 'h = db.hello(); h.setName ? "set" : h.isreplicaset ? "new" : "wait"' 2>/dev/null)
  [ "$s" = set ] && rm -f {MONGO_INITIATE} && break
  [ "$s" = new ] && {init}
  sleep 2
done) & fi
{MONGO_REPLSET}"#
    )
}

const PG_REPLICA: &str = r#"set -e
if [ ! -s "$PGDATA/PG_VERSION" ]; then
  mkdir -p "$PGDATA" && chown -R postgres:postgres "$PGDATA" && chmod 700 "$PGDATA"
  as=gosu; command -v gosu >/dev/null 2>&1 || as=su-exec
  until $as postgres env PGPASSWORD="$POSTGRES_PASSWORD" pg_basebackup -h "$PRIMARY_HOST" -U "$POSTGRES_USER" -D "$PGDATA" -R -X stream -c fast; do
    echo "waiting for the primary at $PRIMARY_HOST"; rm -rf "${PGDATA:?}"/*; sleep 5
  done
fi
exec docker-entrypoint.sh postgres"#;

const PG_ALLOW: &str = r#"f="$PGDATA/pg_hba.conf"
grep -q '^host replication all all' "$f" || echo 'host replication all all scram-sha-256' >> "$f"
psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -tAc 'select pg_reload_conf()'"#;

const REDIS_REPLICA: &str = r#"if [ -f /data/.tugport-primary ]; then exec redis-server --requirepass "$REDIS_PASSWORD" --appendonly yes; fi
exec redis-server --requirepass "$REDIS_PASSWORD" --masterauth "$REDIS_PASSWORD" --replicaof "$PRIMARY_HOST" 6379 --appendonly yes"#;

/// Root's password, quoted for SQL (`\` and `'` doubled). Only right with backslash escapes
/// on, so the statement it goes into sets an empty session sql_mode first ([`START_MODE`]).
const SQL_PW: &str = r#"pw=$(printf %s "${MYSQL_ROOT_PASSWORD:-$MARIADB_ROOT_PASSWORD}" | sed -e 's/\\/\\\\/g' -e "s/'/''/g")"#;

/// Turns off a `NO_BACKSLASH_ESCAPES` (or `ANSI_QUOTES`) the server's sql_mode may have, which
/// would read [`SQL_PW`]'s doubled `\` as two.
const START_MODE: &str = "SET SESSION sql_mode='';";

/// What MySQL and MariaDB call the parts of binlog replication.
struct Binlog {
    client: &'static str,
    root_pw: &'static str,
    dump: &'static str,
    /// Dump flag that writes where the copy starts following.
    position: &'static str,
    start: &'static str,
    /// Run after `start`, and again when a restart cut it off.
    read_only: &'static str,
    /// The end of `start`, harmless when it ran already.
    resume: &'static str,
    status: &'static str,
    following: &'static str,
    promote: &'static str,
    /// Run after promoting: the MariaDB replica's start script reads it to stay writable.
    after_promote: &'static str,
}

const MYSQL: Binlog = Binlog {
    client: "mysql",
    root_pw: "MYSQL_ROOT_PASSWORD",
    dump: "mysqldump",
    position: "--source-data=1",
    start: "CHANGE REPLICATION SOURCE TO SOURCE_HOST='$PRIMARY_HOST', SOURCE_PORT=3306, SOURCE_USER='root', SOURCE_PASSWORD='$pw', GET_SOURCE_PUBLIC_KEY=1; START REPLICA;",
    read_only: "SET PERSIST read_only = ON; SET PERSIST super_read_only = ON;",
    resume: "START REPLICA;",
    status: "SHOW REPLICA STATUS",
    following: "Replica_IO_Running: Yes",
    promote: "STOP REPLICA; RESET REPLICA ALL; SET PERSIST super_read_only = OFF; SET PERSIST read_only = OFF;",
    after_promote: "",
};

const MARIADB: Binlog = Binlog {
    client: "mariadb",
    root_pw: "MARIADB_ROOT_PASSWORD",
    dump: "mariadb-dump",
    position: "--master-data=1",
    start: "CHANGE MASTER TO MASTER_HOST='$PRIMARY_HOST', MASTER_PORT=3306, MASTER_USER='root', MASTER_PASSWORD='$pw'; START SLAVE;",
    // Its start script passes --read-only.
    read_only: "",
    resume: "START SLAVE;",
    status: "SHOW SLAVE STATUS",
    following: "Slave_IO_Running: Yes",
    promote: "STOP SLAVE; RESET SLAVE ALL; SET GLOBAL read_only = OFF;",
    after_promote: " && touch /var/lib/mysql/.tugport-primary",
};

impl Binlog {
    fn of(eng: Engine) -> &'static Binlog {
        if eng == Engine::Mariadb { &MARIADB } else { &MYSQL }
    }

    /// `program` (the client or the dump tool) as root on this container's own server. Without a
    /// host, a mounted option file's `host=` would send it elsewhere: the seeding load could
    /// replay the dump into the live primary. Same limits as the backup presets' `-h localhost`.
    /// The password goes on the command line, the only place an option file's `password=` can't
    /// override (`MYSQL_PWD` loses to it). Without the variable, the option files may know it.
    fn root(&self, program: &str, args: &str) -> String {
        format!("{program} -h localhost -uroot ${{{0}:+\"--password=${0}\"}} {args}", self.root_pw)
    }

    fn sql(&self, args: &str) -> String {
        self.root(self.client, args)
    }

    /// Points the replica at its primary and starts following.
    fn start_script(&self) -> String {
        format!("{SQL_PW}\n{}", self.sql(&format!("-e \"{START_MODE} {} {}\"", self.start, self.read_only)))
    }
}

fn database(s: &Service) -> Result<&DatabaseSpec> {
    s.spec.database.as_ref().ok_or_else(|| anyhow!("{} is not a database", s.name))
}

async fn run(app: &App, r: &Replica, script: &str) -> Result<String> {
    let (code, out) = runtime::exec(app, r, script).await?;
    if code != 0 {
        bail!("{} (exit {code}): {}", r.name, out.trim());
    }
    Ok(out)
}

/// Run a command until it prints `want` (replication catching up, a node electing itself).
async fn until(app: &App, r: &Replica, script: &str, want: &str, timeout: Duration) -> Result<()> {
    let started = std::time::Instant::now();
    loop {
        if runtime::exec(app, r, script).await.is_ok_and(|(code, out)| code == 0 && out.contains(want)) {
            return Ok(());
        }
        if started.elapsed() > timeout {
            bail!("{} did not report {want} within {}s", r.name, timeout.as_secs());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// mongosh as root: a primary has the image's init variables, a replica its renamed copies.
fn mongo_shell(js: &str) -> String {
    format!("mongosh --quiet -u \"${{MONGO_INITDB_ROOT_USERNAME:-$MONGO_USER}}\" -p \"${{MONGO_INITDB_ROOT_PASSWORD:-$MONGO_PASSWORD}}\" --authenticationDatabase admin --eval '{js}'")
}

/// Replicas of a database.
pub fn of(app: &App, primary_id: &str) -> Result<Vec<Service>> {
    Ok(store::services(app, None)?.into_iter().filter(|s| s.spec.database.as_ref().and_then(|d| d.primary.as_deref()) == Some(primary_id)).collect())
}

/// Wait for a deploy to finish; an error unless it went live.
async fn live(app: &App, deploy_id: &str) -> Result<()> {
    loop {
        let d = deploy::get(app, deploy_id)?.ok_or_else(|| anyhow!("the deploy disappeared"))?;
        match d.status.as_str() {
            "live" => return Ok(()),
            s if deploy::FINAL.contains(&s) => bail!("the deploy ended {s}: {}", d.error.unwrap_or_default()),
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
}

async fn redeploy(app: &AppState, s: &Service, why: &str) -> Result<()> {
    let image = runtime::live_image(app, &s.id);
    let id = deploy::enqueue(app, s, deploy::Request { trigger: why.into(), image, ..Default::default() })?;
    live(app, &id).await
}

/// Get the primary ready to be followed (once per database).
async fn prepare_primary(app: &AppState, p: &Service, eng: Engine) -> Result<()> {
    let c = runtime::running_replica(app, p).await?;
    match eng {
        Engine::Postgres => {
            run(app, &c, PG_ALLOW).await.context("allowing replication connections")?;
        }
        Engine::Redis => {}
        Engine::Mysql | Engine::Mariadb => {
            let on = run(app, &c, &Binlog::of(eng).sql("-N -e 'select @@log_bin'")).await?;
            // MySQL's warning about a password on the command line shares the output.
            if on.lines().any(|l| l.trim() == "1") {
                return Ok(());
            }
            if eng == Engine::Mysql {
                bail!("binary logging is off on {}; replicas need it", p.name);
            }
            tracing::info!("turning on binary logging for {}/{} (a short restart)", p.project, p.name);
            let mut s = p.clone();
            s.spec.command = Some(["mariadbd", "--log-bin=mariadb-bin", "--server-id=1", "--binlog-format=ROW"].map(String::from).to_vec());
            store::save_spec(app, &s.id, &s.spec)?;
            redeploy(app, &s, "replication").await?;
        }
        Engine::Mongo => {
            let set = run(app, &c, &mongo_shell("db.hello().setName || \"none\"")).await?;
            if set.trim() == "rs0" {
                return Ok(());
            }
            // A saved set config means the set exists but isn't served (still starting, or run
            // without --replSet): never start another one, and never send anyone to promote.
            let saved = run(app, &c, &mongo_shell("db.getSiblingDB(\"local\").system.replset.countDocuments()")).await?;
            if saved.trim() != "0" {
                bail!("{} has a replica set it isn't serving yet (it may still be starting, or it runs without its replica-set start command); retry in a moment", p.name);
            }
            // Its replicas hold the set (it lost its volume): a new one would split them off.
            if !of(app, &p.id)?.is_empty() {
                bail!("{} has replicas but no replica set; start a replica that is in the set, or promote one (it may hold the only copy of the data)", p.name);
            }
            tracing::info!("making {}/{} a replica set (a short restart)", p.project, p.name);
            let key = crate::crypto::b64(&rand::random::<[u8; 512]>());
            store::set_file(app, &p.id, KEYFILE, Some(&key))?;
            run(app, &c, &format!("touch {MONGO_INITIATE}")).await.context("marking the primary's volume")?;
            let mut s = p.clone();
            s.spec.entrypoint = Some(vec!["sh".into(), "-c".into(), mongo_primary(&s.name)]);
            s.spec.command = None;
            store::save_spec(app, &s.id, &s.spec)?;
            redeploy(app, &s, "replication").await?;
            let c = runtime::running_replica(app, &s).await?;
            until(app, &c, &mongo_shell("db.hello().isWritablePrimary"), "true", Duration::from_secs(120)).await.context("starting the replica set (the primary's log says why)")?;
        }
    }
    Ok(())
}

/// Add a read replica, placed like any service. Returns it and its first deploy; it
/// starts following the primary once that deploy is live.
pub async fn add(app: &AppState, primary: &Service, placement: Placement) -> Result<(Service, String)> {
    let db = database(primary)?.clone();
    let eng = db.engine;
    if db.primary.is_some() {
        bail!("{} is itself a replica; add replicas to its primary", primary.name);
    }
    if primary.spec.host_network {
        // A replica finds its primary by name on the project network, which the host's is not.
        bail!("{} uses the server's network, so a replica could not reach it; turn that off first", primary.name);
    }
    let Source::Image { image } = &primary.spec.source else { bail!("databases run from an image") };
    let image = image.clone();
    prepare_primary(app, primary, eng).await?;
    let primary = store::service(app, &primary.id)?.ok_or_else(|| anyhow!("the primary was deleted"))?;
    let taken: Vec<String> = store::services(app, Some(&primary.project_id))?.into_iter().map(|s| s.name).collect();
    let name = (1..100).map(|i| format!("{}-replica-{i}", primary.name)).find(|n| !taken.contains(n)).ok_or_else(|| anyhow!("too many replicas"))?;
    if !util::valid_name(&name) {
        bail!("the replica's name {name} is too long; give the database a shorter name");
    }

    // Unless told otherwise, a replica goes to a different server than its primary.
    let placement = if placement == Placement::default() {
        let home = crate::nodes::home(app, &primary)?.id.clone();
        let other = crate::nodes::eligible(app, &Placement::default()).into_iter().find(|n| n.id != home);
        other.map(|n| Placement { node: Some(n.id.clone()), ..Default::default() }).unwrap_or(placement)
    } else {
        placement
    };
    let spec = replica_spec(&primary, db, &name, &image, placement);
    let id = util::id();
    let now = util::now();
    app.db.exec(
        "INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, ?2, ?3, 'database', ?4, ?5, ?5)",
        params![id, primary.project_id, name, serde_json::to_string(&spec)?, now],
    )?;
    // Same credentials as the primary, plus where to find it.
    for (k, v) in store::service_env(app, &primary.id)? {
        if let Some(k) = replica_env_name(eng, &k) {
            store::set_env(app, &id, k, Some(&v))?;
        }
    }
    if let Some(dir) = replica_pgdata(eng, &image) {
        store::set_env(app, &id, "PGDATA", Some(dir))?;
    }
    store::set_env(app, &id, "PRIMARY_HOST", Some(&primary.name))?;
    for (target, content) in store::files(app, &primary.id)? {
        store::set_file(app, &id, &target, Some(&content))?;
    }
    let replica = store::service(app, &id)?.ok_or_else(|| anyhow!("the replica was not saved"))?;
    // Before the deploy, so a restart in between still finds it copying.
    app.db.set_state(&state_key(&id), "copying")?;
    let deploy_id = deploy::enqueue(app, &replica, deploy::Request { trigger: "replica".into(), image: Some(image), ..Default::default() })?;
    let (app2, p, r, d) = (app.clone(), primary.id.clone(), id.clone(), deploy_id.clone());
    tokio::spawn(async move { follow(app2, p, r, d).await });
    Ok((replica, deploy_id))
}

/// Replicas a restart caught copying: each with its primary and first deploy.
fn copying(app: &App) -> Result<Vec<(String, String, String)>> {
    let mut out = vec![];
    let ids: Vec<String> = app.db.rows("SELECT substr(key, 9) FROM state WHERE key LIKE 'replica:%' AND value = 'copying'", [], |r| r.get(0))?;
    for id in ids {
        let primary = store::service(app, &id)?.and_then(|r| r.spec.database.and_then(|d| d.primary));
        let first = app.db.row("SELECT id FROM deploys WHERE service_id = ?1 AND trigger = 'replica' ORDER BY created_at DESC, rowid DESC LIMIT 1", [&id], |r| r.get(0))?;
        match (primary, first) {
            (Some(p), Some(d)) => out.push((p, id, d)),
            (Some(_), None) => app.db.set_state(&state_key(&id), "failed: its first deploy was never queued")?,
            (None, _) => app.db.del_state(&state_key(&id))?,
        }
    }
    Ok(out)
}

/// Follow again the replicas a restart (a reload's exec, say) caught copying. One whose first
/// deploy the restart cut off ends failed, to be deleted and added again.
pub fn resume(app: &AppState) -> Result<()> {
    for (p, r, d) in copying(app)? {
        tokio::spawn(follow(app.clone(), p, r, d));
    }
    Ok(())
}

/// What a replica calls the primary's env var, or `None` when it must not get it.
fn replica_env_name(eng: Engine, k: &str) -> Option<&str> {
    match (eng, k) {
        // Users come from the primary; a replica must not create its own.
        (Engine::Mongo, "MONGO_INITDB_ROOT_USERNAME") => Some("MONGO_USER"),
        (Engine::Mongo, "MONGO_INITDB_ROOT_PASSWORD") => Some("MONGO_PASSWORD"),
        // The primary's could be anywhere; the replica's goes inside its own volume.
        (Engine::Postgres, "PGDATA") => None,
        _ => Some(k),
    }
}

/// Where a replica's data volume is mounted.
fn replica_data_dir(eng: Engine, image: &str) -> &'static str {
    databases::data_dir(eng, image.rsplit_once(':').map(|(_, v)| v).unwrap_or_default())
}

/// The PGDATA a Postgres replica needs to keep its data in its volume. Postgres 18's default sits
/// inside its volume at /var/lib/postgresql, but an 18 image whose tag gives no version (a digest,
/// `latest`) gets the volume at /var/lib/postgresql/data, and its entrypoint refuses to start with
/// the default PGDATA beside that mount.
fn replica_pgdata(eng: Engine, image: &str) -> Option<&'static str> {
    Some(replica_data_dir(eng, image)).filter(|d| eng == Engine::Postgres && *d == "/var/lib/postgresql/data")
}

/// The primary's settings for a replica: its own volume and none of the primary's (any of them,
/// or a folder of the server, could hold the primary's data directory; config files stay), no
/// public ports or aliases, and a start command that follows the primary.
fn replica_spec(primary: &Service, db: DatabaseSpec, name: &str, image: &str, placement: Placement) -> ServiceSpec {
    let eng = db.engine;
    let mut spec = primary.spec.clone();
    spec.placement = placement;
    spec.aliases.clear();
    spec.ports.clear();
    spec.autoscale = None;
    spec.sleep = None;
    // It joins the project network to reach PRIMARY_HOST and nothing else: on the host's network
    // it could not take the engine's port, and the Docker socket would reach the primary's data.
    spec.networks.clear();
    spec.host_network = false;
    spec.privileged = false;
    spec.docker_socket = false;
    // The first copy of a large database takes a while.
    spec.rollout.health_timeout_s = 3600;
    spec.database = Some(DatabaseSpec { primary: Some(primary.id.clone()), ..db });
    let data = replica_data_dir(eng, image);
    spec.mounts.retain(|m| matches!(m, Mount::File { .. }));
    spec.mounts.push(Mount::Volume { name: format!("tp-{}-{name}-data", primary.project), target: data.into(), readonly: false });
    let server_id = rand::random::<u32>() % 2_000_000_000 + 2;
    let sh = |script: &str| Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()]);
    (spec.entrypoint, spec.command) = match eng {
        Engine::Postgres => (sh(PG_REPLICA), None),
        Engine::Redis => (None, sh(REDIS_REPLICA)),
        Engine::Mysql => (None, Some(vec!["mysqld".into(), format!("--server-id={server_id}"), "--relay-log=relay-bin".into()])),
        Engine::Mariadb => (
            sh(&format!(
                "ro=1; [ -f /var/lib/mysql/.tugport-primary ] && ro=0\nexec docker-entrypoint.sh mariadbd --server-id={server_id} --relay-log=relay-bin --log-bin=mariadb-bin --binlog-format=ROW --read-only=$ro"
            )),
            None,
        ),
        Engine::Mongo => (sh(MONGO_REPLSET), None),
    };
    spec
}

async fn follow(app: AppState, primary_id: String, replica_id: String, deploy_id: String) {
    let result = async {
        live(&app, &deploy_id).await?;
        let primary = store::service(&app, &primary_id)?.ok_or_else(|| anyhow!("the primary was deleted"))?;
        let replica = store::service(&app, &replica_id)?.ok_or_else(|| anyhow!("the replica was deleted"))?;
        attach(&app, &primary, &replica).await
    }
    .await;
    settle(&app, &replica_id, result).await;
}

/// Copy a MySQL primary to its replicas again once a dump was restored into it in place. The dump
/// keeps the load out of the binary log (replayed on a replica, its `mysql` tables stop the
/// applier), so they would go on from the old data. MariaDB's dump is binlogged, and its replicas
/// (following by position, as `attach` sets them up) apply it and keep following: checked on
/// 10.11 and 11.8. Run under the restore's guard, so a graceful restart waits for it (a crash
/// before a replica's reset leaves it following the old data). Returns what became of them, for
/// the restore's result.
pub async fn reseed(app: &AppState, primary: &Service, log: &(dyn Fn(&str) + Sync)) -> Result<String> {
    if database(primary)?.engine != Engine::Mysql {
        return Ok(String::new());
    }
    let (mut done, mut left) = (vec![], vec![]);
    for r in of(app, &primary.id)? {
        // Its first copy runs meanwhile; a second load would run alongside it.
        if copying_now(app, &r.id) {
            left.push(format!("{} (its first copy may predate the restore)", r.name));
            continue;
        }
        // Copying from here on, so `promote` refuses it. One promoted before (or deleted) is left
        // alone: the load would overwrite its own data.
        app.db.set_state(&state_key(&r.id), "copying")?;
        let Some(r) = store::service(app, &r.id)?.filter(|r| r.spec.database.as_ref().and_then(|d| d.primary.as_deref()) == Some(primary.id.as_str())) else {
            app.db.del_state(&state_key(&r.id))?;
            continue;
        };
        log(&format!("Copying the restored data to {}…", r.name));
        let result = async {
            let c = runtime::running_replica(app, &r).await?;
            // Without ALL, `attach` would find it pointed at the primary and only resume it; read-only
            // would refuse the load (`attach` turns it on again). GLOBAL, so a restart before then
            // brings it back read-only.
            run(app, &c, &MYSQL.sql(&format!("-e '{RESEED_RESET}'"))).await.context("stopping replication")?;
            attach(app, primary, &r).await
        }
        .await;
        match &result {
            Ok(()) => done.push(r.name.clone()),
            Err(e) => {
                left.push(format!("{} ({e:#})", r.name));
                // The reset left it writable, and a load cut short leaves it half written.
                if let Ok(c) = runtime::running_replica(app, &r).await {
                    let _ = run(app, &c, &MYSQL.sql(&format!("-e '{}'", MYSQL.read_only))).await;
                }
            }
        }
        settle(app, &r.id, result).await;
    }
    let mut out = String::new();
    if !done.is_empty() {
        out += &format!(" Its replicas ({}) copied it again and follow it.", done.join(", "));
    }
    if !left.is_empty() {
        out += &format!(" These replicas may not hold the restored data, so remove them and add them again: {}.", left.join("; "));
    }
    Ok(out)
}

const RESEED_RESET: &str = "STOP REPLICA; RESET REPLICA ALL; SET GLOBAL super_read_only = OFF; SET GLOBAL read_only = OFF;";

/// Record whether a replica follows its primary now, tell when it doesn't, and publish its URL
/// only while it does.
async fn settle(app: &AppState, replica_id: &str, result: Result<()>) {
    let Some(replica) = store::service(app, replica_id).ok().flatten() else {
        let _ = app.db.del_state(&state_key(replica_id));
        return;
    };
    let s = &replica;
    match result {
        Ok(()) => {
            let _ = app.db.set_state(&state_key(replica_id), "following");
            tracing::info!("{}/{} follows its primary", s.project, s.name);
            app.emit("service.status", Some(&s.project_id), Some(&s.id), serde_json::json!({ "event": "replica", "replica": "following" }));
        }
        Err(e) => {
            let _ = app.db.set_state(&state_key(replica_id), &format!("failed: {e:#}"));
            tracing::warn!("{}/{} could not start following its primary: {e:#}", s.project, s.name);
            crate::notify::event(app, "deploy.failed", &format!("{}/{} is not replicating", s.project, s.name), &format!("{e:#}"), Some(s)).await;
        }
    }
    let primary = replica.spec.database.as_ref().and_then(|d| d.primary.as_deref()).and_then(|p| store::service(app, p).ok().flatten());
    if let Some(p) = primary
        && let Err(e) = publish_urls(app, &p)
    {
        tracing::warn!("publishing the replica URLs of {}/{}: {e:#}", p.project, p.name);
    }
}

/// Start following, once the replica runs.
async fn attach(app: &AppState, primary: &Service, replica: &Service) -> Result<()> {
    let eng = database(primary)?.engine;
    let src = runtime::running_replica(app, primary).await?;
    let dst = runtime::running_replica(app, replica).await?;
    let wait = Duration::from_secs(300);
    match eng {
        Engine::Postgres => until(app, &dst, r#"psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -tAc 'select pg_is_in_recovery()'"#, "t", wait).await,
        Engine::Redis => until(app, &dst, r#"redis-cli -a "$REDIS_PASSWORD" --no-auth-warning info replication"#, "master_link_status:up", wait).await,
        Engine::Mysql | Engine::Mariadb => {
            let b = Binlog::of(eng);
            // Pointed at the primary already (a restart cut the start script or the wait short):
            // copying again would be refused, so only the rest of the script and the wait are left.
            let status = b.sql(&format!("-E -e '{}'", b.status));
            if run(app, &dst, &status).await.context("checking replication")?.contains(&format!("_Host: {}\n", primary.name)) {
                run(app, &dst, &b.sql(&format!("-e \"{} {}\"", b.resume, b.read_only))).await.context("starting replication")?;
                return until(app, &dst, &status, b.following, wait).await;
            }
            // A copy a restart cut off has loaded the primary's GTIDs already, and MySQL refuses
            // them a second time. The replica is new, so its own history can go (RESET MASTER
            // before 8.2).
            if eng == Engine::Mysql {
                let reset = |stmt: &str| b.sql(&format!("-e '{stmt}'"));
                run(app, &dst, &format!("{} || {}", reset("RESET BINARY LOGS AND GTIDS"), reset("RESET MASTER"))).await.context("clearing the replica's binary logs")?;
            }
            let dump = b.root(b.dump, &format!("--all-databases --single-transaction --routines --triggers --events {}", b.position));
            let producer = crate::backup::exec_cli(app, &src.node, &src.id, false, &dump)?;
            let consumer = crate::backup::exec_cli(app, &dst.node, &dst.id, true, &b.sql(""))?;
            crate::backup::pipe(producer, consumer, &|_, _| {}).await.context("copying the primary's data")?;
            run(app, &dst, &b.start_script()).await.context("starting replication")?;
            until(app, &dst, &status, b.following, wait).await
        }
        Engine::Mongo => {
            // Added already when a restart cut off the wait for it.
            let add = format!("rs.conf().members.some(m => m.host == \"{0}:27017\") || rs.add({{host: \"{0}:27017\", priority: 0, votes: 0}}).ok", replica.name);
            run(app, &src, &mongo_shell(&add)).await.context("adding the replica to the set")?;
            // Deleted meanwhile: its cleanup may have run before the add, so take it out again.
            if store::service(app, &replica.id)?.is_none() {
                run(app, &src, &mongo_shell(&mongo_remove(&replica.name))).await?;
                bail!("the replica was deleted");
            }
            let state = format!("rs.status().members.filter(m => m.name == \"{}:27017\").map(m => m.stateStr).join()", replica.name);
            until(app, &src, &mongo_shell(&state), "SECONDARY", Duration::from_secs(3600)).await
        }
    }
}

/// Takes a replica out of its primary's Mongo set; a no-op when it never joined.
fn mongo_remove(name: &str) -> String {
    format!("!rs.conf().members.some(m => m.host == \"{name}:27017\") || rs.remove(\"{name}:27017\").ok")
}

/// Clean up after a deleted replica: the project's URL variables stop leading to it, and a
/// Mongo primary drops it from its set. Best effort, so a lost primary never blocks the delete.
pub async fn forget(app: &App, replica: &Service) {
    if let Err(e) = forget_inner(app, replica).await {
        tracing::warn!("{}/{} was deleted, but cleaning up after it failed: {e:#}", replica.project, replica.name);
    }
}

async fn forget_inner(app: &App, replica: &Service) -> Result<()> {
    let Some(primary_id) = replica.spec.database.as_ref().and_then(|d| d.primary.as_deref()) else { return Ok(()) };
    store::set_project_var(app, &replica.project_id, &var_name(&replica.name, "URL"), None)?;
    let Some(primary) = store::service(app, primary_id)? else { return Ok(()) };
    publish_urls(app, &primary)?;
    if database(&primary)?.engine == Engine::Mongo {
        let remove = async {
            let c = runtime::running_replica(app, &primary).await?;
            run(app, &c, &mongo_shell(&mongo_remove(&replica.name))).await
        };
        tokio::time::timeout(Duration::from_secs(60), remove).await.map_err(|_| anyhow!("{} did not answer within 60s", primary.name))??;
    }
    Ok(())
}

/// The password from a service's env (a Mongo replica keeps it under its renamed variable).
fn password(app: &App, s: &Service, eng: Engine) -> Result<String> {
    let env = store::service_env(app, &s.id)?;
    let pw = env.get(databases::preset(eng).password_var).or_else(|| env.get("MONGO_PASSWORD").filter(|_| eng == Engine::Mongo));
    Ok(pw.map(|p| p.to_string()).unwrap_or_default())
}

fn var_name(service: &str, suffix: &str) -> String {
    format!("{}_{suffix}", service.to_uppercase().replace('-', "_"))
}

/// `<DB>_READ_URL` for the project (all replicas for Mongo, the first one otherwise) and
/// each replica's own `<REPLICA>_URL`.
fn publish_urls(app: &App, primary: &Service) -> Result<()> {
    let db = database(primary)?;
    let eng = db.engine;
    let pw = password(app, primary, eng)?;
    // Only those that follow: one on its first copy or failed holds no data, or not the primary's.
    // A re-seed keeps its URL until it settles; apps only read it when they deploy anyway.
    let (mut replicas, other): (Vec<Service>, Vec<Service>) = of(app, &primary.id)?.into_iter().partition(|r| state(app, &r.id) == "following");
    for r in &other {
        store::set_project_var(app, &primary.project_id, &var_name(&r.name, "URL"), None)?;
    }
    replicas.sort_by(|a, b| a.name.cmp(&b.name));
    for r in &replicas {
        store::set_project_var(app, &primary.project_id, &var_name(&r.name, "URL"), Some(&databases::url(eng, &r.name, &db.user, &pw, &db.database)))?;
    }
    let read = match (eng, replicas.first()) {
        (_, None) => None,
        (Engine::Mongo, Some(_)) => {
            let hosts: Vec<String> = std::iter::once(&primary.name).chain(replicas.iter().map(|r| &r.name)).map(|h| format!("{h}:27017")).collect();
            Some(format!("mongodb://{}:{}@{}/?replicaSet=rs0&readPreference=secondaryPreferred&authSource=admin", db.user, util::urlencode(&pw), hosts.join(",")))
        }
        (_, Some(first)) => Some(databases::url(eng, &first.name, &db.user, &pw, &db.database)),
    };
    store::set_project_var(app, &primary.project_id, &var_name(&primary.name, "READ_URL"), read.as_deref())?;
    Ok(())
}

/// Make a replica a primary of its own (the old primary is lost or being retired).
/// Returns the project variable that now points at it.
pub async fn promote(app: &AppState, replica: &Service) -> Result<String> {
    let mut db = database(replica)?.clone();
    let eng = db.engine;
    let primary_id = db.primary.take().ok_or_else(|| anyhow!("{} is not a replica", replica.name))?;
    // Its first copy would land on top of the promoted database and point it back at the old primary.
    if copying_now(app, &replica.id) {
        bail!("{} is still taking its first copy of the primary; promote it once that finishes", replica.name);
    }
    let c = runtime::running_replica(app, replica).await?;
    let script = match eng {
        Engine::Postgres => r#"psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -tAc 'select pg_promote()'"#.to_string(),
        Engine::Redis => r#"redis-cli -a "$REDIS_PASSWORD" --no-auth-warning replicaof no one && touch /data/.tugport-primary"#.into(),
        Engine::Mysql | Engine::Mariadb => {
            let b = Binlog::of(eng);
            format!("{}{}", b.sql(&format!("-e '{}'", b.promote)), b.after_promote)
        }
        Engine::Mongo => mongo_shell(&format!(
            "cfg = rs.conf(); cfg.members = cfg.members.filter(m => m.host == \"{}:27017\"); cfg.members[0].priority = 1; cfg.members[0].votes = 1; rs.reconfig(cfg, {{force: true}}).ok",
            replica.name
        )),
    };
    run(app, &c, &script).await.context("promoting")?;
    let mut s = replica.clone();
    s.spec.database = Some(db.clone());
    store::save_spec(app, &s.id, &s.spec)?;
    app.db.del_state(&state_key(&s.id))?;
    // The old primary's URL variable now leads here.
    let old = store::service(app, &primary_id)?;
    let var = var_name(old.as_ref().map(|p| p.name.as_str()).unwrap_or(&s.name), "URL");
    let pw = password(app, &s, eng)?;
    store::set_project_var(app, &s.project_id, &var, Some(&databases::url(eng, &s.name, &db.user, &pw, &db.database)))?;
    if let Some(old) = &old {
        publish_urls(app, old)?;
        // No longer a replica, so nothing would remove its replica variable later.
        store::set_project_var(app, &s.project_id, &var_name(&s.name, "URL"), None)?;
    }
    Ok(var)
}

fn state_key(replica_id: &str) -> String {
    format!("replica:{replica_id}")
}

/// A replica whose first copy is still running (or waits to resume after a restart).
pub fn copying_now(app: &App, replica_id: &str) -> bool {
    state(app, replica_id) == "copying"
}

/// Replication state for the panel: copying, following, or failed with the reason.
pub fn state(app: &App, replica_id: &str) -> String {
    app.db.state::<String>(&state_key(replica_id)).unwrap_or_else(|| "following".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_finds_the_replicas_it_caught_copying() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let spec = r#"{"database": {"engine": "postgres", "primary": "db"}}"#;
        for (id, name) in [("r", "db-replica-1"), ("f", "db-replica-2"), ("q", "db-replica-3")] {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        for (id, trigger, at) in [("first", "replica", 1), ("later", "push", 2)] {
            app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, created_at) VALUES (?1, 'r', 'queued', ?2, ?3)", params![id, trigger, at]).unwrap();
        }
        for (id, state) in [("r", "copying"), ("f", "failed: no"), ("q", "copying"), ("gone", "copying")] {
            app.db.set_state(&state_key(id), state).unwrap();
        }
        assert_eq!(copying(&app).unwrap(), [("db".to_string(), "r".to_string(), "first".to_string())]);
        assert!(state(&app, "q").starts_with("failed"), "one with no first deploy doesn't pass for following");
        assert!(app.db.get_state(&state_key("gone")).unwrap().is_none(), "a deleted replica's state goes");
    }

    #[tokio::test]
    async fn a_replica_still_copying_is_not_promoted() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let spec = r#"{"database": {"engine": "mysql", "primary": "db"}}"#;
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('r', 'p', 'db-replica-1', 'database', ?1, 0, 0)", [spec]).unwrap();
        app.db.set_state(&state_key("r"), "copying").unwrap();
        let r = store::service(&app, "r").unwrap().unwrap();
        let e = promote(&app, &r).await.unwrap_err();
        assert!(e.to_string().contains("still taking its first copy"), "{e:#}");
        assert_eq!(state(&app, "r"), "copying");
        let saved = store::service(&app, "r").unwrap().unwrap();
        assert_eq!(saved.spec.database.and_then(|d| d.primary).as_deref(), Some("db"), "it still follows its primary");
    }

    #[tokio::test]
    async fn a_deleted_replica_leaves_no_variables_behind() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let rows = [("db", "db", r#"{"database": {"engine": "postgres"}}"#), ("r1", "db-replica-1", r#"{"database": {"engine": "postgres", "primary": "db"}}"#), ("r2", "db-replica-2", r#"{"database": {"engine": "postgres", "primary": "db"}}"#)];
        for (id, name, spec) in rows {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        let primary = store::service(&app, "db").unwrap().unwrap();
        publish_urls(&app, &primary).unwrap();
        let vars = |app: &App| store::project_vars(app, "p").unwrap().into_iter().map(|(k, v)| (k, v.to_string())).collect::<std::collections::BTreeMap<_, _>>();
        assert!(vars(&app)["DB_READ_URL"].contains("@db-replica-1:"));

        let r1 = store::service(&app, "r1").unwrap().unwrap();
        app.db.exec("DELETE FROM services WHERE id = 'r1'", []).unwrap();
        forget(&app, &r1).await;
        let v = vars(&app);
        assert!(!v.contains_key("DB_REPLICA_1_URL"));
        assert!(v["DB_READ_URL"].contains("@db-replica-2:"), "{}", v["DB_READ_URL"]);

        let r2 = store::service(&app, "r2").unwrap().unwrap();
        app.db.exec("DELETE FROM services WHERE id = 'r2'", []).unwrap();
        forget(&app, &r2).await;
        assert_eq!(vars(&app).keys().collect::<Vec<_>>(), Vec::<&String>::new(), "no replicas, no read URL");
    }

    #[test]
    fn mongo_remove_script() {
        assert_eq!(
            mongo_shell(&mongo_remove("mg-replica-1")),
            r#"mongosh --quiet -u "${MONGO_INITDB_ROOT_USERNAME:-$MONGO_USER}" -p "${MONGO_INITDB_ROOT_PASSWORD:-$MONGO_PASSWORD}" --authenticationDatabase admin --eval '!rs.conf().members.some(m => m.host == "mg-replica-1:27017") || rs.remove("mg-replica-1:27017").ok'"#
        );
    }

    #[test]
    fn only_a_mongo_primary_starts_its_set() {
        let script = mongo_primary("mg");
        assert!(script.contains(r#"host: "mg:27017""#) && script.ends_with(MONGO_REPLSET), "{script}");
        // Only on the volume Tugport marked: a wiped primary must never start an empty set.
        assert!(script.starts_with(&format!("if [ -e {MONGO_INITIATE} ]; then")), "{script}");
        let parsed = std::process::Command::new("sh").args(["-n", "-c", &script]).status().map(|s| s.success());
        assert!(parsed.is_ok_and(|ok| ok), "the script must parse: {script}");
        let mut spec: ServiceSpec = serde_json::from_str(r#"{"database": {"engine": "mongo"}}"#).unwrap();
        spec.entrypoint = Some(vec!["sh".into(), "-c".into(), script]);
        let primary = Service { id: "p".into(), project_id: "p".into(), project: "shop".into(), name: "mg".into(), kind: "database".into(), spec, created_at: 0, updated_at: 0 };
        let db = database(&primary).unwrap().clone();
        let replica = replica_spec(&primary, db, "mg-replica-1", "mongo:8", Placement::default());
        let entry = replica.entrypoint.unwrap().join(" ");
        assert!(!entry.contains("rs.initiate"), "a replica waits to be added: {entry}");
    }

    #[test]
    fn a_replica_mounts_none_of_the_primarys_data() {
        let spec: ServiceSpec = serde_json::from_str(r#"{"database": {"engine": "postgres"}, "mounts": [
            {"type": "volume", "name": "pg", "target": "/pgdata"},
            {"type": "bind", "source": "/srv/pg", "target": "/srv/pg"},
            {"type": "volume", "name": "old", "target": "/var/lib/postgresql/data"},
            {"type": "file", "target": "/etc/postgresql/postgresql.conf"}]}"#)
        .unwrap();
        let primary = Service { id: "p".into(), project_id: "p".into(), project: "shop".into(), name: "db".into(), kind: "database".into(), spec, created_at: 0, updated_at: 0 };
        let db = database(&primary).unwrap().clone();
        let replica = replica_spec(&primary, db, "db-replica-1", "postgres:17", Placement::default());
        let mounts: Vec<_> = replica.mounts.iter().map(|m| serde_json::to_value(m).unwrap()).collect();
        assert_eq!(
            mounts,
            [
                serde_json::json!({"type": "file", "target": "/etc/postgresql/postgresql.conf"}),
                serde_json::json!({"type": "volume", "name": "tp-shop-db-replica-1-data", "target": "/var/lib/postgresql/data", "readonly": false}),
            ]
        );
        // Its data stays inside that volume, whatever the primary's PGDATA.
        assert_eq!(replica_env_name(Engine::Postgres, "PGDATA"), None);
        assert_eq!(replica_pgdata(Engine::Postgres, "postgres:17"), Some("/var/lib/postgresql/data"));
        assert_eq!(replica_pgdata(Engine::Postgres, "postgres:18@sha256:0123abcd"), Some("/var/lib/postgresql/data"));
        assert_eq!(replica_pgdata(Engine::Postgres, "postgres:18"), None, "18's default is inside /var/lib/postgresql");
        assert_eq!(replica_pgdata(Engine::Mysql, "mysql:8"), None);
        assert_eq!(replica_env_name(Engine::Postgres, "POSTGRES_PASSWORD"), Some("POSTGRES_PASSWORD"));
        assert_eq!(replica_env_name(Engine::Mongo, "MONGO_INITDB_ROOT_USERNAME"), Some("MONGO_USER"));
        assert_eq!(replica_env_name(Engine::Redis, "PGDATA"), Some("PGDATA"));
    }

    #[test]
    fn a_replica_gets_none_of_the_primarys_host_access() {
        let spec = r#"{"database": {"engine": "postgres"}, "host_network": true, "privileged": true, "docker_socket": true, "networks": ["edge"]}"#;
        let primary = Service { id: "p".into(), project_id: "p".into(), project: "shop".into(), name: "db".into(), kind: "database".into(), spec: serde_json::from_str(spec).unwrap(), created_at: 0, updated_at: 0 };
        assert!(primary.spec.host_network && primary.spec.privileged && primary.spec.docker_socket && !primary.spec.networks.is_empty());
        let db = database(&primary).unwrap().clone();
        let r = replica_spec(&primary, db, "db-replica-1", "postgres:17", Placement::default());
        assert!(!r.host_network && !r.privileged && !r.docker_socket && r.networks.is_empty());
    }

    #[test]
    fn variable_names() {
        assert_eq!(var_name("db-replica-1", "URL"), "DB_REPLICA_1_URL");
        assert_eq!(var_name("db", "READ_URL"), "DB_READ_URL");
    }

    #[test]
    fn binlog_scripts() {
        let (my, maria) = (Binlog::of(Engine::Mysql), Binlog::of(Engine::Mariadb));
        assert_eq!(my.sql("-N -e 'select @@log_bin'"), r#"mysql -h localhost -uroot ${MYSQL_ROOT_PASSWORD:+"--password=$MYSQL_ROOT_PASSWORD"} -N -e 'select @@log_bin'"#);
        assert_eq!(maria.sql(&format!("-E -e '{}'", maria.status)), r#"mariadb -h localhost -uroot ${MARIADB_ROOT_PASSWORD:+"--password=$MARIADB_ROOT_PASSWORD"} -E -e 'SHOW SLAVE STATUS'"#);
        assert_eq!(maria.root(maria.dump, maria.position), r#"mariadb-dump -h localhost -uroot ${MARIADB_ROOT_PASSWORD:+"--password=$MARIADB_ROOT_PASSWORD"} --master-data=1"#);
        // A re-seed's reset, as run live on mysql:9.7.4 before `attach` copied it again.
        assert_eq!(
            MYSQL.sql(&format!("-e '{RESEED_RESET}'")),
            r#"mysql -h localhost -uroot ${MYSQL_ROOT_PASSWORD:+"--password=$MYSQL_ROOT_PASSWORD"} -e 'STOP REPLICA; RESET REPLICA ALL; SET GLOBAL super_read_only = OFF; SET GLOBAL read_only = OFF;'"#
        );
    }

    #[test]
    fn root_password_is_quoted_for_sql() {
        // A `\` left alone is an SQL escape: `p\z` reached the replica as `pz` (mariadb:11).
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("{SQL_PW}\nprintf %s \"$pw\"")])
            .env("MARIADB_ROOT_PASSWORD", r#"p a'ss#"x$y\z\"#)
            .env_remove("MYSQL_ROOT_PASSWORD")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), r#"p a''ss#"x$y\\z\\"#);
        let script = MARIADB.start_script();
        assert!(script.contains(r#"-e "SET SESSION sql_mode=''; CHANGE MASTER TO"#), "{script}");
    }

    #[tokio::test]
    async fn only_mysql_replicas_are_copied_again_after_a_restore() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let rows = [
            ("my", "my", r#"{"database": {"engine": "mysql"}}"#),
            ("r", "my-replica-1", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("q", "my-replica-2", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("ma", "ma", r#"{"database": {"engine": "mariadb"}}"#),
            ("m", "ma-replica-1", r#"{"database": {"engine": "mariadb", "primary": "ma"}}"#),
        ];
        for (id, name, spec) in rows {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        app.db.set_state(&state_key("q"), "copying").unwrap();
        let my = store::service(&app, "my").unwrap().unwrap();
        publish_urls(&app, &my).unwrap();
        let vars = |app: &App| store::project_vars(app, "p").unwrap().into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(vars(&app), ["MY_READ_URL", "MY_REPLICA_1_URL"], "one still copying is not published");
        let ma = store::service(&app, "ma").unwrap().unwrap();
        assert_eq!(reseed(&app, &ma, &|_| {}).await.unwrap(), "");
        assert_eq!(app.db.get_state(&state_key("m")).unwrap(), None, "a MariaDB replica follows the restore itself");
        let out = reseed(&app, &my, &|_| {}).await.unwrap();
        // No container here, so the copy fails and says so.
        assert!(state(&app, "r").starts_with("failed"), "{}", state(&app, "r"));
        assert_eq!(state(&app, "q"), "copying", "a first copy under way is left alone");
        assert!(out.contains("may not hold the restored data") && out.contains("my-replica-1 (") && out.contains("my-replica-2 (its first copy"), "{out}");
        assert_eq!(vars(&app), Vec::<String>::new(), "a failed replica's URL goes");

        settle(&app, "q", Ok(())).await;
        assert_eq!(vars(&app), ["MY_READ_URL", "MY_REPLICA_2_URL"], "published once it follows");
        app.db.set_state(&state_key("gone"), "copying").unwrap();
        settle(&app, "gone", Ok(())).await;
        assert_eq!(app.db.get_state(&state_key("gone")).unwrap(), None, "a deleted replica's state goes");
    }
}
