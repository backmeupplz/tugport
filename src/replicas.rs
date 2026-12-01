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
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;
use std::path::Path;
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
    let init = mongo_shell(&mongo_initiate(name));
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
    /// Reads that place back for `start` (as `$at`): a host given alone drops it. Empty when the
    /// place is a GTID position, which the host keeps (MariaDB's `--gtid`). 8.0 with a FILE
    /// repository leaves the table empty: with GTIDs on, the replica follows by them; with them
    /// off, it would replay the primary's binlog, so it stops.
    at: &'static str,
    start: &'static str,
    /// Run after `start`, and again when a restart cut it off.
    read_only: &'static str,
    /// The end of `start`, harmless when it ran already.
    resume: &'static str,
    status: &'static str,
    /// Both threads: the IO thread keeps running when the applier stops on an error.
    following: &'static [&'static str],
    promote: &'static str,
    /// Run after promoting: the MariaDB replica's start script reads it to stay writable.
    after_promote: &'static str,
}

const MYSQL: Binlog = Binlog {
    client: "mysql",
    root_pw: "MYSQL_ROOT_PASSWORD",
    dump: "mysqldump",
    position: "--source-data=1",
    at: "select Master_log_name, Master_log_pos from mysql.slave_master_info where Channel_name='' limit 1",
    // Retries the primary for 60 days (60 s apart) instead of 8.0.27+'s 10 minutes, so a long
    // reboot or restore of the primary doesn't stop it for good. MariaDB retries ~70 days already.
    start: "CHANGE REPLICATION SOURCE TO SOURCE_HOST='$PRIMARY_HOST', SOURCE_PORT=3306, $at SOURCE_USER='root', SOURCE_PASSWORD='$pw', SOURCE_RETRY_COUNT=86400, GET_SOURCE_PUBLIC_KEY=1; START REPLICA;",
    read_only: "SET PERSIST read_only = ON; SET PERSIST super_read_only = ON;",
    resume: "START REPLICA;",
    status: "SHOW REPLICA STATUS",
    following: &["Replica_IO_Running: Yes", "Replica_SQL_Running: Yes"],
    promote: "STOP REPLICA; RESET REPLICA ALL; SET PERSIST super_read_only = OFF; SET PERSIST read_only = OFF;",
    after_promote: "",
};

const MARIADB: Binlog = Binlog {
    client: "mariadb",
    root_pw: "MARIADB_ROOT_PASSWORD",
    dump: "mariadb-dump",
    // The file and position would be dropped with the host. MariaDB's GTIDs are always on.
    position: "--master-data=1 --gtid",
    at: "",
    start: "CHANGE MASTER TO MASTER_HOST='$PRIMARY_HOST', MASTER_PORT=3306, MASTER_USER='root', MASTER_PASSWORD='$pw'; START SLAVE;",
    // Its start script passes --read-only.
    read_only: "",
    resume: "START SLAVE;",
    status: "SHOW SLAVE STATUS",
    following: &["Slave_IO_Running: Yes", "Slave_SQL_Running: Yes"],
    // RESET SLAVE leaves the position in mysql.gtid_slave_pos, and a restored backup of this
    // primary would hand it to its own replicas: they'd rewind to it on their next start.
    promote: "STOP SLAVE; RESET SLAVE ALL; SET GLOBAL gtid_slave_pos = ''; SET GLOBAL read_only = OFF;",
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

    /// Points a fresh copy at the primary, from where the dump said, and starts following.
    fn start_script(&self) -> String {
        let mut s = format!("{SQL_PW}\n");
        if !self.at.is_empty() {
            s += &format!(
                r#"at=$({}) || exit 1
set -- $at
at=
if [ -n "$2" ]; then at="SOURCE_LOG_FILE='$1', SOURCE_LOG_POS=$2,"
elif [ "$({})" = ON ]; then at="SOURCE_AUTO_POSITION=1,"
else echo 'the copy holds no binlog position to follow from' >&2; exit 1
fi
"#,
                self.sql(&format!("-N -e \"{}\"", self.at)),
                self.sql("-N -e 'select @@gtid_mode'")
            );
        }
        s + &self.sql(&format!("-e \"{START_MODE} {} {}\"", self.start, self.read_only))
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

/// Run a command until it prints all of `want` (replication catching up, a node electing itself),
/// twice in a row: a MySQL applier that fails on its first event reads as running for a moment.
/// A binlog replica's thread that stopped on an error fails it at once ([`stopped_on`]): the copy
/// is not followed, so only a new one helps.
async fn until(app: &App, r: &Replica, script: &str, want: &[&str], timeout: Duration) -> Result<()> {
    let started = std::time::Instant::now();
    let mut held = false;
    loop {
        let out = runtime::exec(app, r, script).await.ok().filter(|(code, _)| *code == 0).map(|(_, out)| out);
        if let Some((_, e)) = out.as_deref().and_then(stopped_on) {
            bail!("{} could not follow its primary ({e}); remove it and add it again", r.name);
        }
        let now = out.is_some_and(|out| want.iter().all(|w| out.contains(w)));
        if now && held {
            return Ok(());
        }
        held = now;
        if started.elapsed() > timeout {
            bail!("{} did not report {} within {}s", r.name, want.join(", "), timeout.as_secs());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Starts a one-member set of the primary `name`.
fn mongo_initiate(name: &str) -> String {
    format!("rs.initiate({{_id: \"rs0\", members: [{{_id: 0, host: \"{name}:27017\"}}]}}).ok")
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
            until(app, &c, &mongo_shell("db.hello().isWritablePrimary"), &["true"], Duration::from_secs(120)).await.context("starting the replica set (the primary's log says why)")?;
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
/// deploy the restart cut off ends failed, to be deleted and added again. One it caught copying
/// a restored primary again is copied again (it may still follow the old data). ponytail: after a
/// crash in a volume restore, a Mongo primary may run again before its replica is emptied here and
/// take back from it what the restore removed; a graceful restart waits for the restore instead.
/// Holding the primary down on startup until its replicas are emptied would close that.
pub fn resume(app: &AppState) -> Result<()> {
    for (p, r, d) in copying(app)? {
        tokio::spawn(follow(app.clone(), p, r, d));
    }
    for (primary, replica) in cut_off(app)? {
        let app = app.clone();
        tokio::spawn(async move {
            let result = copy_again(&app, &primary, &replica).await;
            settle(&app, &replica.id, result, None).await;
        });
    }
    Ok(())
}

/// Re-seeds and promotions a restart cut off: each re-seeding replica with its primary. A
/// promotion ends failed, to be run again (it may have run its SQL already), or, once it was
/// saved as a primary, gets its variables pointed at it.
fn cut_off(app: &App) -> Result<Vec<(Service, Service)>> {
    let mut out = vec![];
    let rows: Vec<(String, String)> = app.db.rows("SELECT substr(key, 9), value FROM state WHERE key LIKE 'replica:%' AND (value = 'reseeding' OR value LIKE 'promoting%')", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for (id, value) in rows {
        let key = state_key(&id);
        let Some(r) = store::service(app, &id)? else {
            app.db.del_state(&key)?;
            continue;
        };
        match (value.as_str(), r.spec.database.as_ref().and_then(|d| d.primary.clone())) {
            ("reseeding", Some(p)) => match store::service(app, &p)? {
                Some(p) => out.push((p, r)),
                None => app.db.set_state(&key, "failed: the primary was deleted")?,
            },
            (_, Some(_)) => app.db.set_state(&key, "failed: a restart cut its promotion off; promote it again")?,
            // Promoted: what's left is its variables (a bare `promoting` is from a version that
            // kept no old primary).
            (v, None) => match v.strip_prefix("promoting:") {
                // Left in place on failure, to be tried on the next start.
                Some(old) => {
                    if let Err(e) = repoint(app, &r, old) {
                        tracing::warn!("pointing {}'s variables at the promoted {}: {e:#}", old, r.name);
                    }
                }
                None => app.db.del_state(&key)?,
            },
        }
    }
    Ok(out)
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
    settle(&app, &replica_id, result, None).await;
}

/// Replicas a restore into their primary claimed to copy it again, and those it left, with why.
#[derive(Default)]
pub struct Stale {
    claimed: Vec<Service>,
    left: Vec<String>,
}

/// Claim the replicas a restore into `primary` leaves behind, and empty them, so they copy it
/// afresh ([`reseed`] then points them at it). A volume restore (`volume`: the volume or folder it
/// replaced) rewinds the data and its log under replicas that hold more: MySQL and MariaDB
/// replicas stop, a Postgres replica waits for the primary to write past where it is and then goes
/// on from there, and a Mongo primary takes back from its replicas what the restore removed, so a
/// volume restore runs this before the primary starts again. A MySQL dump keeps the load out of the
/// binary log (replayed on a replica, its `mysql` tables stop the applier); the other engines'
/// replicas apply a dump themselves, and Redis replicas copy a restored volume in full themselves.
/// Emptied rather than loaded over, or a table or database the restore removed would stay on them.
/// All are claimed before the first is emptied, so a restart before a replica's turn still copies
/// it ([`resume`]).
pub async fn empty_stale(app: &AppState, primary: &Service, volume: Option<&str>, log: &(dyn Fn(&str) + Sync)) -> Result<Stale> {
    let eng = database(primary)?.engine;
    let copies = match volume {
        None => eng == Engine::Mysql,
        Some(v) => eng != Engine::Redis && holds_data(primary, v),
    };
    let mut out = Stale::default();
    if !copies {
        return Ok(out);
    }
    // Those claimed, to fail if this does before the copies: they hold the data the restore
    // replaced.
    let (mut taken, mut skipped) = (vec![], vec![]);
    let claimed_all = (|| {
        for r in of(app, &primary.id)? {
            // A first copy runs meanwhile (a second load would run alongside it), or a promotion.
            if let Err(why) = claim(app, &r.id, "reseeding")? {
                skipped.push((r, why));
                continue;
            }
            taken.push(r.id.clone());
            // One promoted (or deleted) since the list was read is left alone: it holds its own
            // data now.
            match store::service(app, &r.id)?.filter(|r| r.spec.database.as_ref().and_then(|d| d.primary.as_deref()) == Some(primary.id.as_str())) {
                Some(r) => out.claimed.push(r),
                None => {
                    taken.pop();
                    app.db.del_state(&state_key(&r.id))?;
                }
            }
        }
        // Their URLs go until each follows again.
        if !out.claimed.is_empty() {
            publish_urls(app, primary)?;
        }
        anyhow::Ok(())
    })();
    if let Err(e) = claimed_all {
        let failed = format!("failed: copying the restored primary again: {e:#}; remove it and add it again");
        for id in &taken {
            let _ = app.db.set_state(&state_key(id), &failed);
        }
        // So do those it never reached, but one a copy or a promotion holds.
        for r in of(app, &primary.id).unwrap_or_default() {
            let _ = claim(app, &r.id, &failed);
        }
        let _ = publish_urls(app, primary);
        // Only a volume restore claims these (see `copies`): left running, they'd feed it or go on.
        if matches!(eng, Engine::Mongo | Engine::Postgres) {
            for r in of(app, &primary.id).unwrap_or_default() {
                hold_down(app, &r).await;
            }
        }
        return Err(e);
    }
    // A Mongo primary would take back from one left running what the restore removed, and a
    // Postgres one would go on from it once the primary writes past it; MySQL and MariaDB ones stop.
    let lost = match eng {
        Engine::Mongo => "the primary may take back from it",
        Engine::Postgres => "it may go on from",
        _ => "",
    };
    for (r, why) in skipped {
        // Not one promoted meanwhile: it is a primary of its own now.
        // Taken for one when unsure: stopping it by mistake is the safe side.
        let still = store::service(app, &r.id).map_or(true, |s| s.is_some_and(|s| s.spec.database.is_some_and(|d| d.primary.as_deref() == Some(primary.id.as_str()))));
        let note = match volume.is_some() && still && !lost.is_empty() {
            false => String::new(),
            true if hold_down(app, &r).await => format!("; stopped, since {lost} what the restore removed"),
            true => format!("; stopping it failed, so {lost} what the restore removed"),
        };
        out.left.push(format!("{} (it {why}{note})", r.name));
    }
    let mut emptied = vec![];
    for r in std::mem::take(&mut out.claimed) {
        log(&format!("Emptying {}, to copy the restored data to it…", r.name));
        // The primary stays down meanwhile: one busy for long (a deploy holds its turn through
        // its health checks) is stopped and fails instead.
        match empty(app, &r, log, volume.map(|_| TURN_WAIT)).await {
            Ok(()) => emptied.push(r),
            Err(e) => {
                // It holds what the restore removed.
                let e = anyhow!("{e:#}; {}", if hold_down(app, &r).await { "it stays stopped" } else { "stopping it failed too" });
                out.left.push(format!("{} ({e:#})", r.name));
                settle(app, &r.id, Err(e), None).await;
            }
        }
    }
    out.claimed = emptied;
    Ok(out)
}

/// Copy a restored primary to the replicas [`empty_stale`] emptied, and follow it. Run under the
/// restore's guard and the primary's turn, so a graceful restart waits for it; one that cuts it off
/// copies them again on startup. Returns what became of them, for the restore's result.
pub async fn reseed(app: &AppState, primary: &Service, stale: Stale, log: &(dyn Fn(&str) + Sync)) -> String {
    let (mut done, mut left) = (vec![], stale.left);
    // Down before the restore (stopped, say), it was not started again: nothing to copy from.
    let down = matches!(runtime::current(app, primary).await.map(|all| all.iter().any(crate::sleep::up)), Ok(false));
    for r in stale.claimed {
        let result = if down {
            // Emptied, it holds nothing to lose, but a Postgres one would keep trying to copy.
            let note = if hold_down(app, &r).await { "it stays stopped" } else { "stopping it failed too" };
            Err(anyhow!("{} is not running; {note}", primary.name))
        } else {
            log(&format!("Copying the restored data to {}…", r.name));
            follow_again(app, primary, &r).await
        };
        match &result {
            Ok(()) => done.push(r.name.clone()),
            Err(e) => left.push(format!("{} ({e:#})", r.name)),
        }
        settle(app, &r.id, result, None).await;
    }
    let mut out = String::new();
    if !done.is_empty() {
        out += &format!(" Its replicas ({}) copied it again and follow it.", done.join(", "));
    }
    if !left.is_empty() {
        out += &format!(" These replicas may not hold the restored data, so remove them and add them again: {}.", left.join("; "));
    }
    out
}

/// Whether a database's restored volume or folder `v` may hold its data: any but one it mounts
/// beside its data directory (logs, config).
fn holds_data(s: &Service, v: &str) -> bool {
    let Ok(db) = database(s) else { return false };
    let tag = match &s.spec.source {
        Source::Image { image } => image.rsplit_once(':').map(|(_, t)| t).unwrap_or_default(),
        _ => "",
    };
    // Component-wise, and either way round: Postgres 18 mounts the folder above its data.
    let dir = Path::new(databases::data_dir(db.engine, tag));
    s.spec.mounts.iter().all(|m| match m {
        Mount::Volume { name: n, target, .. } | Mount::Bind { source: n, target, .. } if n == v => dir.starts_with(target) || Path::new(target).starts_with(dir),
        _ => true,
    })
}

/// Copy the primary afresh into a replica claimed `reseeding`, and follow it from there. Safe to
/// repeat, for a re-seed a restart cut off.
async fn copy_again(app: &AppState, primary: &Service, r: &Service) -> Result<()> {
    if let Err(e) = empty(app, r, &|_| {}, None).await {
        // It holds what the restore removed, or half of it.
        bail!("{e:#}; {}", if hold_down(app, r).await { "it stays stopped" } else { "stopping it failed too" });
    }
    follow_again(app, primary, r).await
}

/// How long a volume restore, its primary down, waits for each replica's turn to empty it.
const TURN_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// Empty a replica's data volume while it is stopped. Started again, a Postgres replica copies the
/// primary itself and a Mongo one waits to be synced, and a MySQL or MariaDB one starts a new,
/// empty server for `attach` to load. With `wait`, it fails if it doesn't get its turn by then.
async fn empty(app: &AppState, r: &Service, log: &(dyn Fn(&str) + Sync), wait: Option<Duration>) -> Result<()> {
    // Only the volume `replica_spec` gave it: a mount added since may name the primary's volume
    // or, starting with `/`, a folder of the server.
    let name = format!("tp-{}-{}-data", r.project, r.name);
    if !r.spec.mounts.iter().any(|m| matches!(m, Mount::Volume { name: n, .. } if *n == name)) {
        bail!("it has no data volume");
    }
    // On its server already.
    let image = runtime::live_image(app, &r.id).ok_or_else(|| anyhow!("it has never been deployed"))?;
    let node = own_server(app, r).ok_or_else(|| anyhow!("its server is offline"))?;
    let turn = turn_within(app, r, wait, log).await?;
    crate::backup::while_stopped_in_turn(app, &r.id, turn, log, async {
        let mut c = crate::nodes::docker_cli(app, &node)?;
        c.args(["run", "--rm", "-u", "0", "--network", "none", "-v", &format!("{name}:/v"), "--entrypoint", "find", &image, "/v", "-mindepth", "1", "-delete"]);
        crate::proc::output(c).await.context("emptying its volume")
    })
    .await?;
    Ok(())
}

/// A replica's turn, within `wait` if given. One that doesn't come by then is held down by the
/// caller, and again once the operation holding it (a deploy that would go live on its old data,
/// say) is done.
async fn turn_within(app: &AppState, r: &Service, wait: Option<Duration>, log: &(dyn Fn(&str) + Sync)) -> Result<crate::sleep::Held> {
    let Some(d) = wait else { return Ok(crate::sleep::wait_for_turn(&r.id, log).await) };
    if let Ok(turn) = tokio::time::timeout(d, crate::sleep::wait_for_turn(&r.id, log)).await {
        return Ok(turn);
    }
    let (app, r) = (app.clone(), r.clone());
    tokio::spawn(async move {
        let _turn = crate::sleep::turn(&r.id).lock_owned().await;
        // Not one deleted, promoted or being promoted meanwhile.
        let promoting = app.db.get_state(&state_key(&r.id)).ok().flatten().is_some_and(|v| v.starts_with("promoting"));
        if !promoting && store::service(&app, &r.id).ok().flatten().is_some_and(|s| s.spec.database.is_some_and(|d| d.primary.is_some())) {
            hold_down(&app, &r).await;
        }
    });
    bail!("another operation on it (a deploy, say) kept it busy")
}

/// A replica's own server while it answers: an offline one lists no containers to stop.
fn own_server(app: &App, r: &Service) -> Option<String> {
    let node = app.db.state::<String>(&format!("pin:{}", r.id)).unwrap_or_else(|| "local".into());
    (app.node(&node).is_some() && crate::nodes::online(app, &node)).then_some(node)
}

/// Stop a replica and mark it stopped, as a stop from the API does, so neither a restart of
/// Tugport nor a reboot starts it again (starting or deploying it does). Whether it is down.
async fn hold_down(app: &App, r: &Service) -> bool {
    let stop = async {
        app.db.set_state(&format!("stopped:{}", r.id), "1")?;
        own_server(app, r).ok_or_else(|| anyhow!("its server is offline"))?;
        for c in runtime::replicas(app, &r.id).await?.into_iter().filter(crate::sleep::up) {
            runtime::stop(app, &c.node, &c.id, 30).await?;
        }
        anyhow::Ok(())
    };
    match stop.await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("stopping {}/{}: {e:#}", r.project, r.name);
            false
        }
    }
}

/// A running container of `s`. A volume restore, a restart of Tugport or a reboot may have only
/// just started it (or not yet); one still down after 5 minutes fails, and one down and stopped (or
/// asleep) at once: nothing starts it meanwhile. One still up is used though it is stopped: an API
/// stop marks it at once but waits for the turn a re-seed holds.
async fn running(app: &App, s: &Service) -> Result<Replica> {
    let started = std::time::Instant::now();
    loop {
        let all = runtime::current(app, s).await;
        if let Some(c) = all.as_ref().ok().and_then(|all| all.iter().find(|c| c.state == "running")) {
            return Ok(c.clone());
        }
        if crate::nodes::stopped(app, &s.id) {
            bail!("{} is stopped", s.name);
        }
        let all = all?;
        match all.iter().find(|c| c.state == "running") {
            Some(c) => return Ok(c.clone()),
            // None at all (never deployed, say): nothing to wait for.
            None if all.is_empty() || started.elapsed() > Duration::from_secs(300) => bail!("{} is not running", s.name),
            None => tokio::time::sleep(Duration::from_secs(5)).await,
        }
    }
}

/// Point an emptied replica at its restored primary once both are up.
async fn follow_again(app: &AppState, primary: &Service, r: &Service) -> Result<()> {
    let eng = database(primary)?.engine;
    let result = follow_emptied(app, primary, r, eng).await;
    // Its read-only setting went with its data (a MariaDB replica's start script sets it).
    if result.is_err()
        && eng == Engine::Mysql
        && let Ok(c) = runtime::running_replica(app, r).await
    {
        let _ = run(app, &c, &MYSQL.sql(&format!("-e '{}'", MYSQL.read_only))).await;
    }
    result
}

async fn follow_emptied(app: &AppState, primary: &Service, r: &Service, eng: Engine) -> Result<()> {
    let wait = Duration::from_secs(300);
    let src = running(app, primary).await?;
    // A snapshot from before the first replica may not let them in.
    match eng {
        Engine::Postgres => until(app, &src, &format!("{PG_ALLOW} >/dev/null && echo allowed"), &["allowed"], wait).await.context("allowing replication connections")?,
        // Nor hold a replica set, which its replicas, emptied, can't give back.
        Engine::Mongo => {
            let init = format!("db.getSiblingDB(\"local\").system.replset.countDocuments() > 0 || {} == 1", mongo_initiate(&primary.name));
            until(app, &src, &mongo_shell(&init), &["true"], wait).await.context("starting the restored primary's replica set")?;
            until(app, &src, &mongo_shell("db.hello().isWritablePrimary"), &["true"], wait).await?;
        }
        _ => {}
    }
    // A new MySQL or MariaDB server initialises first, a Postgres replica copies the primary.
    let dst = running(app, r).await?;
    until(app, &dst, &format!("({}) >/dev/null 2>&1 && echo healthy", databases::preset(eng).health), &["healthy"], Duration::from_secs(3600)).await?;
    attach(app, primary, r).await
}

/// Record whether a replica follows its primary now, tell when it doesn't, and publish its URL
/// only while it does. With `was`, only if its state still reads that: a claim since then wins.
async fn settle(app: &AppState, replica_id: &str, result: Result<()>, was: Option<&str>) {
    let Some(replica) = store::service(app, replica_id).ok().flatten() else {
        let _ = app.db.del_state(&state_key(replica_id));
        return;
    };
    let s = &replica;
    let to = match &result {
        Ok(()) => "following".to_string(),
        Err(e) => format!("failed: {e:#}"),
    };
    match was.map(|was| swap(app, replica_id, was, &to)) {
        Some(Ok(true)) => {}
        Some(Ok(false)) => return,
        Some(Err(e)) => {
            tracing::warn!("recording the replication state of {}/{}: {e:#}", s.project, s.name);
            return;
        }
        None => {
            let _ = app.db.set_state(&state_key(replica_id), &to);
        }
    }
    match result {
        Ok(()) => {
            tracing::info!("{}/{} follows its primary", s.project, s.name);
            app.emit("service.status", Some(&s.project_id), Some(&s.id), serde_json::json!({ "event": "replica", "replica": "following" }));
        }
        Err(e) => {
            tracing::warn!("{}/{} does not follow its primary: {e:#}", s.project, s.name);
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
        Engine::Postgres => until(app, &dst, r#"psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -tAc 'select pg_is_in_recovery()'"#, &["t"], wait).await,
        Engine::Redis => until(app, &dst, r#"redis-cli -a "$REDIS_PASSWORD" --no-auth-warning info replication"#, &["master_link_status:up"], wait).await,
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
            // Again while another reconfig (another replica's) runs.
            let add = format!("rs.conf().members.some(m => m.host == \"{0}:27017\") || rs.add({{host: \"{0}:27017\", priority: 0, votes: 0}}).ok == 1", replica.name);
            until(app, &src, &mongo_shell(&add), &["true"], wait).await.context("adding the replica to the set")?;
            // Deleted meanwhile: its cleanup may have run before the add, so take it out again.
            if store::service(app, &replica.id)?.is_none() {
                run(app, &src, &mongo_shell(&mongo_remove(&replica.name))).await?;
                bail!("the replica was deleted");
            }
            let state = format!("rs.status().members.filter(m => m.name == \"{}:27017\").map(m => m.stateStr).join()", replica.name);
            until(app, &src, &mongo_shell(&state), &["SECONDARY"], Duration::from_secs(3600)).await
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
    // Only those that follow: one on its first copy, copying a restore again or failed holds no
    // data, or not the primary's.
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
    let Some(primary_id) = db.primary.take() else {
        // Saved as a primary by a promotion that did not get to its variables: finish it.
        if let Some(old) = app.db.state::<String>(&state_key(&replica.id)).as_deref().and_then(|v| v.strip_prefix("promoting:")) {
            return repoint(app, replica, old);
        }
        bail!("{} is not a replica", replica.name);
    };
    // A copy would land on top of the promoted database and point it back at the old primary, so
    // none starts from here on, and none may run now.
    // It keeps the old primary, for a restart that cuts off the end to repoint its variables.
    let had = match claim(app, &replica.id, &format!("promoting:{primary_id}"))? {
        Ok(had) => had,
        Err(why) => return Err(Held(format!("{} {why}; promote it once that finishes", replica.name)).into()),
    };
    let mut s = replica.clone();
    s.spec.database = Some(db.clone());
    let mut ran = false;
    let result = async {
        let c = runtime::running_replica(app, replica).await?;
        let script = match eng {
            // Promoted already when a restart cut off the rest: pg_promote() would refuse.
            Engine::Postgres => r#"psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -tAc 'select case when pg_is_in_recovery() then pg_promote() else true end'"#.to_string(),
            Engine::Redis => r#"redis-cli -a "$REDIS_PASSWORD" --no-auth-warning replicaof no one && touch /data/.tugport-primary"#.into(),
            Engine::Mysql | Engine::Mariadb => {
                let b = Binlog::of(eng);
                format!("{}{}", b.sql(&format!("-e \"{}\"", b.promote)), b.after_promote)
            }
            Engine::Mongo => mongo_shell(&format!(
                "cfg = rs.conf(); cfg.members = cfg.members.filter(m => m.host == \"{}:27017\"); cfg.members[0].priority = 1; cfg.members[0].votes = 1; rs.reconfig(cfg, {{force: true}}).ok",
                replica.name
            )),
        };
        ran = true;
        if let Err(e) = run(app, &c, &script).await {
            // One Docker refused before the command started left it following.
            ran = e.downcast_ref::<runtime::NotStarted>().is_none();
            return Err(e.context("promoting"));
        }
        store::save_spec(app, &s.id, &s.spec)
    }
    .await;
    if let Err(e) = result {
        // Back to what it was, so it can be promoted or copied again; once the script ran, it may
        // follow no more, so only promoting again fits.
        let key = state_key(&s.id);
        let _ = match had {
            _ if ran => app.db.set_state(&key, &format!("failed: {e:#}; promote it again")),
            Some(had) => app.db.set_state(&key, &had),
            None => app.db.del_state(&key).map_err(Into::into),
        };
        // It may take writes now (its URL goes), or it follows again (its URL comes back).
        if let Ok(Some(p)) = store::service(app, &primary_id) {
            let _ = publish_urls(app, &p);
        }
        return Err(e);
    }
    repoint(app, &s, &primary_id)
}

/// The end of a promotion, once `s` is saved as a primary: the old primary's URL variable leads
/// to it, and it lets go of its promoting state last, so a restart before then runs this again.
/// Returns that variable.
fn repoint(app: &App, s: &Service, primary_id: &str) -> Result<String> {
    let db = database(s)?;
    let eng = db.engine;
    let old = store::service(app, primary_id)?;
    let var = var_name(old.as_ref().map(|p| p.name.as_str()).unwrap_or(&s.name), "URL");
    let pw = password(app, s, eng)?;
    store::set_project_var(app, &s.project_id, &var, Some(&databases::url(eng, &s.name, &db.user, &pw, &db.database)))?;
    if let Some(old) = &old {
        publish_urls(app, old)?;
        // No longer a replica, so nothing would remove its replica variable later.
        store::set_project_var(app, &s.project_id, &var_name(&s.name, "URL"), None)?;
    }
    app.db.del_state(&state_key(&s.id))?;
    Ok(var)
}

/// A copy or a promotion holds the replica (the API answers 409).
#[derive(Debug)]
pub struct Held(String);

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Held {}

/// Look at the MySQL and MariaDB replicas every few minutes: one whose applier stopped (a change it
/// could not apply) reads as following but serves old data, so it ends failed and its URLs stop
/// leading to it. An IO thread that gave up on its primary is started again on every check, and
/// fails the replica only if it gives up again after that. A failed replica follows again
/// once two checks in a row find both threads running. Once at start too, after an upgrade.
pub async fn watch(app: AppState) {
    let seen = std::sync::Mutex::new(BTreeSet::new());
    if let Err(e) = recheck(&app, &seen).await {
        tracing::warn!("checking the replicas: {e:#}");
    }
    util::every(300, "checking the replicas", || recheck(&app, &seen)).await
}

/// How [`watch`]'s failures start, so only those flip back: a failed first copy holds no data.
const STOPPED: &str = "replication stopped";

/// `seen`: the replicas (and the state they had) whose last check found a change that this one
/// must confirm. Anything a check doesn't find again is forgotten, a skipped check too.
async fn recheck(app: &AppState, seen: &std::sync::Mutex<BTreeSet<(String, String)>>) -> Result<()> {
    let last = std::mem::take(&mut *util::lock(seen));
    // An in-place restore re-seeds the replicas one by one, and those waiting their turn may stop
    // on the restored data: the re-seed settles them.
    let restoring = || crate::backup::RESTORES.under_way();
    if restoring() {
        return Ok(());
    }
    let replicas = store::services(app, None)?.into_iter().filter(|s| s.spec.database.as_ref().is_some_and(|d| d.primary.is_some() && matches!(d.engine, Engine::Mysql | Engine::Mariadb)));
    for r in replicas {
        let was = state(app, &r.id);
        if was != "following" && !was.starts_with(&format!("failed: {STOPPED}")) {
            continue;
        }
        let b = Binlog::of(database(&r)?.engine);
        // `timeout` ends a client stuck on a hung server, which dropping the exec leaves behind.
        let sql = |stmt: &str| {
            let script = format!("timeout 50 {}", b.sql(&format!("--connect-timeout=10 -E -e '{stmt}'")));
            let r = &r;
            async move {
                let c = runtime::running_replica(app, r).await?;
                run(app, &c, &script).await
            }
        };
        // Not running or not answering: nothing to tell yet.
        let status = match tokio::time::timeout(Duration::from_secs(60), sql(b.status)).await {
            Ok(Ok(status)) => replicating(&status),
            Ok(Err(e)) => {
                tracing::debug!("checking the replication of {}/{}: {e:#}", r.project, r.name);
                continue;
            }
            Err(_) => continue,
        };
        // A re-seed or a promote stops replication on purpose, and changes the state or the spec.
        let still = || Ok::<_, anyhow::Error>(state(app, &r.id) == was && !restoring() && store::service(app, &r.id)?.is_some_and(|s| s.spec.database.is_some_and(|d| d.primary.is_some())));
        let gave_up = matches!(status, Some(Err(Stopped::Primary(_))));
        let mut started = false;
        // ponytail: a claim between this look and the START can still race it; the re-seed or promote then ends failed and says what to do.
        if gave_up && still()? {
            started = true;
            match tokio::time::timeout(Duration::from_secs(60), sql(b.resume)).await {
                Ok(Ok(_)) => {
                    if was == "following" {
                        tracing::info!("{}/{} gave up on its primary; started it again", r.project, r.name);
                    }
                }
                Ok(Err(e)) => tracing::warn!("starting the replication of {}/{} again: {e:#}", r.project, r.name),
                Err(_) => tracing::warn!("starting the replication of {}/{} again: no answer within 60s", r.project, r.name),
            }
        }
        let key = (r.id.clone(), was.clone());
        let (result, confirm) = verdict(was == "following", status, last.contains(&key));
        // One a claim kept from being started gets no second look yet; a START that failed does.
        if confirm && (started || !gave_up) {
            util::lock(seen).insert(key);
        }
        // Running services keep the URL they started with.
        let result = match result {
            Some(Ok(())) => Ok(()),
            Some(Err(why)) => Err(anyhow!("{STOPPED}: {why}. Restart the services that read from it, so they stop reading old data")),
            None => continue,
        };
        if still()? {
            settle(app, &r.id, result, Some(&was)).await;
        }
    }
    Ok(())
}

/// What a check makes of a replica's status: the state it turns to (None: it stays), and whether
/// the next check must see the same before it changes. `again`: the last check asked for that.
fn verdict(following: bool, status: Option<Result<(), Stopped>>, again: bool) -> (Option<Result<(), Stopped>>, bool) {
    match (following, status) {
        // Started again (see `recheck`): it fails if it gives up again, however long it retries
        // in between (a MySQL replica from before 0.1.87 retries for 10 minutes).
        (true, Some(Err(Stopped::Primary(_)))) if !again => (None, true),
        (true, None) => (None, again),
        (true, Some(Err(why))) => (Some(Err(why)), false),
        // An applier restarted on a change it can't apply reads Yes for a moment.
        (false, Some(Ok(()))) if !again => (None, true),
        (false, Some(Ok(()))) => (Some(Ok(())), false),
        _ => (None, false),
    }
}

/// Why a replica's replication stopped.
#[derive(Debug, PartialEq)]
enum Stopped {
    /// The applier stopped on a change it could not apply: only a new copy fixes it.
    Applier(String),
    /// The IO thread gave up on the primary: starting it again may help.
    Primary(String),
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Stopped::Applier(e) => write!(f, "it could not apply a change ({e}); remove it and add it again"),
            Stopped::Primary(e) => write!(f, "it gave up on its primary ({e}); it is started again every 5 minutes"),
        }
    }
}

/// What `SHOW REPLICA STATUS` (or `SLAVE`, with `-E`) says: following when both threads run,
/// stopped and why when either stopped on an error, otherwise nothing yet (the IO thread reads
/// `Connecting` while the primary restarts; a `STOP REPLICA` leaves no error).
fn replicating(status: &str) -> Option<Result<(), Stopped>> {
    match stopped_on(status) {
        Some(("SQL", e)) => Some(Err(Stopped::Applier(e.into()))),
        Some((_, e)) => Some(Err(Stopped::Primary(e.into()))),
        None => (field(status, "IO_Running") == Some("Yes") && field(status, "SQL_Running") == Some("Yes")).then_some(Ok(())),
    }
}

/// The replica thread (`SQL`, then `IO`) that stopped on an error, and the error.
fn stopped_on(status: &str) -> Option<(&'static str, &str)> {
    ["SQL", "IO"].into_iter().find_map(|t| {
        let e = field(status, &format!("Last_{t}_Error")).filter(|e| !e.is_empty())?;
        (field(status, &format!("{t}_Running")) == Some("No")).then_some((t, e))
    })
}

/// A `SHOW REPLICA STATUS` (or `SLAVE`) field, without the `Replica_`/`Slave_` prefix.
fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim().trim_start_matches("Replica_").trim_start_matches("Slave_") == name).then(|| v.trim())
    })
}

fn state_key(replica_id: &str) -> String {
    format!("replica:{replica_id}")
}

/// Why a replica can't be promoted or copied again now (a copy or a promotion holds it, or waits
/// to resume after a restart), or None.
fn holds(state: &str) -> Option<&'static str> {
    match state {
        "copying" => Some("is still taking its first copy of the primary"),
        "reseeding" => Some("is copying the restored primary again"),
        s if s.starts_with("promoting") => Some("is being promoted"),
        _ => None,
    }
}

/// Take a replica for a re-seed or a promotion, under the database's lock so two can't both
/// find it free. The state it had (None: following), or why something else holds it.
fn claim(app: &App, replica_id: &str, to: &str) -> Result<Result<Option<String>, &'static str>> {
    let key = state_key(replica_id);
    let conn = app.db.conn();
    let had: Option<String> = conn.query_row("SELECT value FROM state WHERE key = ?1", [&key], |r| r.get(0)).optional()?;
    if let Some(why) = had.as_deref().and_then(holds) {
        return Ok(Err(why));
    }
    // Only a promotion takes one whose promotion may have run: it may hold writes a copy (or a
    // restore of its primary) would lose.
    if !to.starts_with("promoting") && had.as_deref().is_some_and(|h| h.ends_with("promote it again")) {
        return Ok(Err("may be promoted already; promote it again"));
    }
    conn.execute("INSERT INTO state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, to])?;
    Ok(Ok(had))
}

/// Set a replica's state to `to` only while it still reads `was` (no row reads as following),
/// under the database's lock like [`claim`], so a claim in between keeps its hold.
fn swap(app: &App, replica_id: &str, was: &str, to: &str) -> Result<bool> {
    let key = state_key(replica_id);
    let conn = app.db.conn();
    let had: Option<String> = conn.query_row("SELECT value FROM state WHERE key = ?1", [&key], |r| r.get(0)).optional()?;
    if had.as_deref().unwrap_or("following") != was {
        return Ok(false);
    }
    conn.execute("INSERT INTO state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, to])?;
    Ok(true)
}

/// Replication state for the panel: copying, reseeding, promoting, following, or failed with the
/// reason.
pub fn state(app: &App, replica_id: &str) -> String {
    match app.db.state::<String>(&state_key(replica_id)) {
        // `promoting:<the old primary>`
        Some(s) if s.starts_with("promoting") => "promoting".into(),
        s => s.unwrap_or_else(|| "following".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Excerpts of `-E` status output taken on mysql:9.7.4 and mariadb:11.8.10.
    #[test]
    fn a_stopped_thread_reads_as_stopped() {
        let my = |io: &str, sql: &str, io_err: &str, sql_err: &str| {
            format!(
                "mysql: [Warning] Using a password on the command line interface can be insecure.\n*************************** 1. row ***************************\n             Replica_IO_State: Waiting for source to send event\n           Replica_IO_Running: {io}\n          Replica_SQL_Running: {sql}\n                Last_IO_Error: {io_err}\n               Last_SQL_Error: {sql_err}\n    Replica_SQL_Running_State: \n      Last_IO_Error_Timestamp: \n"
            )
        };
        let applier = "Coordinator stopped because there were error(s) in the worker(s). The most recent failure being: Worker 1 failed executing transaction 'e17a40ca-ed54-11f1-a96a-0242ac150002:6' at source log binlog.000002, end_log_pos 374.";
        assert_eq!(replicating(&my("Yes", "Yes", "", "")), Some(Ok(())));
        assert_eq!(replicating(&my("Connecting", "Yes", "", "")), None, "a primary restarting is no failure");
        assert_eq!(replicating(&my("Yes", "No", "", applier)), Some(Err(Stopped::Applier(applier.into()))));
        let gone = "Error connecting to source 'root@db:3306'. This was attempt 10/10, with a delay of 60 seconds between attempts. Message: Unknown MySQL server host 'db' (-2)";
        assert_eq!(replicating(&my("No", "Yes", gone, "")), Some(Err(Stopped::Primary(gone.into()))));
        // Started again: it retries, and reads the last attempt's error meanwhile (mysql:8.4).
        assert_eq!(replicating(&my("Connecting", "Yes", gone, "")), None);
        assert_eq!(replicating(&my("No", "No", "", "")), None, "stopped on purpose");
        assert_eq!(replicating(&my("Yes", "Yes", "", "an error it got past")), Some(Ok(())));
        let maria = "*************************** 1. row ***************************\n              Slave_IO_Running: Yes\n             Slave_SQL_Running: No\n                 Last_IO_Error: \n                Last_SQL_Error: Could not execute Write_rows_v1 event on table x.t; Duplicate entry '1' for key 'PRIMARY', Error_code: 1062\n       Slave_SQL_Running_State: \n";
        let applier = "Could not execute Write_rows_v1 event on table x.t; Duplicate entry '1' for key 'PRIMARY', Error_code: 1062";
        assert_eq!(replicating(maria), Some(Err(Stopped::Applier(applier.into()))));
        assert_eq!(Stopped::Applier(applier.into()).to_string(), format!("it could not apply a change ({applier}); remove it and add it again"));
        assert_eq!(replicating(&maria.replace("Running: No", "Running: Yes")), Some(Ok(())));
        assert_eq!(replicating(""), None, "not pointed at a primary (a re-seed's reset)");
        // What `until` fails an attach on.
        assert_eq!(stopped_on(&my("No", "Yes", gone, "")), Some(("IO", gone)));
        assert_eq!(stopped_on(&my("Yes", "Yes", "", "an error it got past")), None);
    }

    #[test]
    fn a_change_waits_for_a_second_check() {
        let (gone, bad) = (|| Some(Err(Stopped::Primary("gone".into()))), || Some(Err(Stopped::Applier("dup".into()))));
        // Following: a stopped applier fails at once, an IO thread that gave up only if it still has
        // after being started again.
        assert_eq!(verdict(true, bad(), false), (bad(), false));
        assert_eq!(verdict(true, gone(), false), (None, true));
        assert_eq!(verdict(true, gone(), true), (gone(), false));
        assert_eq!(verdict(true, Some(Ok(())), true), (None, false));
        assert_eq!(verdict(true, None, true), (None, true), "retrying between the two");
        assert_eq!(verdict(true, None, false), (None, false));
        // Failed: following again after two good checks in a row.
        assert_eq!(verdict(false, Some(Ok(())), false), (None, true));
        assert_eq!(verdict(false, Some(Ok(())), true), (Some(Ok(())), false));
        assert_eq!(verdict(false, bad(), true), (None, false));
        assert_eq!(verdict(false, gone(), true), (None, false));
    }

    #[test]
    fn a_check_never_overwrites_a_claim() {
        let app = crate::app::App::test();
        assert!(swap(&app, "r", "following", "failed: x").unwrap(), "no state reads as following");
        assert_eq!(state(&app, "r"), "failed: x");
        assert!(!swap(&app, "r", "following", "failed: y").unwrap(), "read before it changed");
        claim(&app, "r", "promoting:db").unwrap().unwrap();
        assert!(!swap(&app, "r", "failed: x", "following").unwrap());
        assert_eq!(state(&app, "r"), "promoting");
    }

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
    async fn a_replica_being_copied_or_promoted_is_not_promoted() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let spec = r#"{"database": {"engine": "mysql", "primary": "db"}}"#;
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('r', 'p', 'db-replica-1', 'database', ?1, 0, 0)", [spec]).unwrap();
        let r = store::service(&app, "r").unwrap().unwrap();
        let holding = [("copying", "still taking its first copy"), ("reseeding", "copying the restored primary again"), ("promoting", "is being promoted"), ("promoting:db", "is being promoted")];
        for (holding, why) in holding {
            app.db.set_state(&state_key("r"), holding).unwrap();
            let e = promote(&app, &r).await.unwrap_err();
            assert!(e.to_string().contains(why) && e.is::<Held>(), "{e:#}");
            assert_eq!(app.db.get_state(&state_key("r")).unwrap().as_deref(), Some(holding));
            assert!(holds(&state(&app, "r")).is_some_and(|h| h.contains(why)));
        }
        assert_eq!(state(&app, "r"), "promoting", "the panel's name for it");
        let saved = store::service(&app, "r").unwrap().unwrap();
        assert_eq!(saved.spec.database.and_then(|d| d.primary).as_deref(), Some("db"), "it still follows its primary");
        // A promotion that fails (no container here) gives back the state it took.
        for had in [None, Some("failed: no")] {
            match had {
                Some(v) => app.db.set_state(&state_key("r"), v).unwrap(),
                None => app.db.del_state(&state_key("r")).unwrap(),
            }
            assert!(!promote(&app, &r).await.unwrap_err().is::<Held>());
            assert_eq!(app.db.get_state(&state_key("r")).unwrap().as_deref(), had);
            assert_eq!(claim(&app, "r", "reseeding").unwrap(), Ok(had.map(String::from)), "free again");
            assert_eq!(claim(&app, "r", "promoting").unwrap(), Err("is copying the restored primary again"));
        }
    }

    #[tokio::test]
    async fn a_restart_copies_again_what_it_cut_off() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let rows = [
            ("my", "my", r#"{"database": {"engine": "mysql"}}"#),
            ("a", "my-replica-1", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("b", "my-replica-2", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("o", "or-replica-1", r#"{"database": {"engine": "mysql", "primary": "gone"}}"#),
            ("x", "promoted", r#"{"database": {"engine": "mysql"}}"#),
            ("y", "my-replica-3", r#"{"database": {"engine": "mysql", "user": "root", "database": "shop"}}"#),
        ];
        for (id, name, spec) in rows {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        for (id, state) in [("a", "reseeding"), ("b", "promoting:my"), ("o", "reseeding"), ("x", "promoting"), ("y", "promoting:my"), ("deleted", "reseeding"), ("c", "copying")] {
            app.db.set_state(&state_key(id), state).unwrap();
        }
        store::set_project_var(&app, "p", "MY_REPLICA_3_URL", Some("old")).unwrap();
        let out: Vec<(String, String)> = cut_off(&app).unwrap().into_iter().map(|(p, r)| (p.id, r.id)).collect();
        assert_eq!(out, [("my".to_string(), "a".to_string())]);
        assert_eq!(state(&app, "a"), "reseeding", "copied again, so never following the old data meanwhile");
        assert_eq!(state(&app, "b"), "failed: a restart cut its promotion off; promote it again");
        assert_eq!(state(&app, "o"), "failed: the primary was deleted");
        for gone in ["x", "y", "deleted"] {
            assert_eq!(app.db.get_state(&state_key(gone)).unwrap(), None);
        }
        // Saved as a primary before the restart: the rest of its promotion runs now.
        let vars = store::project_vars(&app, "p").unwrap();
        assert_eq!(vars.keys().collect::<Vec<_>>(), ["MY_URL"], "{vars:?}");
        assert!(vars["MY_URL"].contains("@my-replica-3:3306/shop"), "{vars:?}");
        // So does promoting it again, when the end of a promotion failed without a restart.
        app.db.set_state(&state_key("y"), "promoting:my").unwrap();
        store::set_project_var(&app, "p", "MY_URL", Some("old")).unwrap();
        let y = store::service(&app, "y").unwrap().unwrap();
        assert_eq!(promote(&app, &y).await.unwrap(), "MY_URL");
        assert!(store::project_vars(&app, "p").unwrap()["MY_URL"].contains("@my-replica-3:3306/shop"));
        assert_eq!(app.db.get_state(&state_key("y")).unwrap(), None);
        assert!(promote(&app, &y).await.unwrap_err().to_string().contains("is not a replica"));
        assert_eq!(state(&app, "c"), "copying", "a first copy resumes through its deploy");
    }

    #[tokio::test]
    async fn a_reseed_that_fails_to_claim_fails_the_replicas_it_took() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let rows = [
            ("my", "my", r#"{"database": {"engine": "mysql"}}"#),
            ("a", "my-replica-1", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("b", "my-replica-2", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("c", "my-replica-3", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("d", "my-replica-4", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("e", "my-replica-5", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
            ("f", "my-replica-6", r#"{"database": {"engine": "mysql", "primary": "my"}}"#),
        ];
        for (id, name, spec) in rows {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        app.db.set_state(&state_key("b"), "failed: no").unwrap();
        app.db.set_state(&state_key("e"), "copying").unwrap();
        app.db.set_state(&state_key("f"), "failed: no; promote it again").unwrap();
        app.db.exec("CREATE TRIGGER full BEFORE INSERT ON state WHEN NEW.key = 'replica:c' BEGIN SELECT RAISE(ABORT, 'disk full'); END", []).unwrap();
        let my = store::service(&app, "my").unwrap().unwrap();
        let e = empty_stale(&app, &my, None, &|_| panic!("no copy starts")).await.err().unwrap();
        assert!(format!("{e:#}").contains("disk full"), "{e:#}");
        // They follow the data the restore replaced, and nothing will copy them again.
        for r in ["a", "b", "d"] {
            let s = state(&app, r);
            assert!(s.starts_with("failed: copying the restored primary again: disk full") && s.ends_with("; remove it and add it again"), "{s}");
        }
        assert_eq!(state(&app, "c"), "following", "its write is the one failing");
        assert_eq!(state(&app, "e"), "copying", "a first copy keeps it");
        assert_eq!(state(&app, "f"), "failed: no; promote it again", "it may hold newer writes");
    }

    #[tokio::test]
    async fn a_volume_restore_waits_briefly_for_a_replica_or_a_stopped_primary() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let rows = [("db", "db", r#"{"database": {"engine": "mongo"}}"#), ("r", "db-replica-1", r#"{"database": {"engine": "mongo", "primary": "db"}}"#)];
        for (id, name, spec) in rows {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        // A deploy holds the replica's turn through its health checks.
        let deploy = crate::sleep::turn("r").lock_owned().await;
        let r = store::service(&app, "r").unwrap().unwrap();
        let started = std::time::Instant::now();
        let e = turn_within(&app, &r, Some(TURN_WAIT), &|_| {}).await.unwrap_err();
        assert!(e.to_string().contains("kept it busy"), "{e:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        // That deploy goes live, which clears the stop: it is held down again once it is done.
        app.db.del_state("stopped:r").unwrap();
        tokio::task::yield_now().await;
        assert!(app.db.get_state("stopped:r").unwrap().is_none(), "not while the deploy runs");
        drop(deploy);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(app.db.get_state("stopped:r").unwrap().is_some());
        // A primary stopped before the restore stays down: nothing to wait 5 minutes for. (With
        // Docker, `reseed` sees no container up and holds the replica down; here it can't list.)
        let db = store::service(&app, "db").unwrap().unwrap();
        app.db.set_state("stopped:db", "1").unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), reseed(&app, &db, Stale { claimed: vec![r.clone()], left: vec![] }, &|_| {})).await.unwrap();
        assert!(out.contains("db-replica-1 (db is stopped)"), "{out}");
        assert!(state(&app, "r").starts_with("failed: db is stopped"), "{}", state(&app, "r"));
        let e = tokio::time::timeout(Duration::from_secs(5), running(&app, &db)).await.unwrap().unwrap_err();
        assert_eq!(e.to_string(), "db is stopped");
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
        assert_eq!(maria.root(maria.dump, maria.position), r#"mariadb-dump -h localhost -uroot ${MARIADB_ROOT_PASSWORD:+"--password=$MARIADB_ROOT_PASSWORD"} --master-data=1 --gtid"#);
        assert_eq!(
            my.start_script(),
            format!("{SQL_PW}\n") + r#"at=$(mysql -h localhost -uroot ${MYSQL_ROOT_PASSWORD:+"--password=$MYSQL_ROOT_PASSWORD"} -N -e "select Master_log_name, Master_log_pos from mysql.slave_master_info where Channel_name='' limit 1") || exit 1
set -- $at
at=
if [ -n "$2" ]; then at="SOURCE_LOG_FILE='$1', SOURCE_LOG_POS=$2,"
elif [ "$(mysql -h localhost -uroot ${MYSQL_ROOT_PASSWORD:+"--password=$MYSQL_ROOT_PASSWORD"} -N -e 'select @@gtid_mode')" = ON ]; then at="SOURCE_AUTO_POSITION=1,"
else echo 'the copy holds no binlog position to follow from' >&2; exit 1
fi
mysql -h localhost -uroot ${MYSQL_ROOT_PASSWORD:+"--password=$MYSQL_ROOT_PASSWORD"} -e "SET SESSION sql_mode=''; CHANGE REPLICATION SOURCE TO SOURCE_HOST='$PRIMARY_HOST', SOURCE_PORT=3306, $at SOURCE_USER='root', SOURCE_PASSWORD='$pw', SOURCE_RETRY_COUNT=86400, GET_SOURCE_PUBLIC_KEY=1; START REPLICA; SET PERSIST read_only = ON; SET PERSIST super_read_only = ON;""#
        );
        assert_eq!(
            maria.start_script(),
            format!("{SQL_PW}\n") + r#"mariadb -h localhost -uroot ${MARIADB_ROOT_PASSWORD:+"--password=$MARIADB_ROOT_PASSWORD"} -e "SET SESSION sql_mode=''; CHANGE MASTER TO MASTER_HOST='$PRIMARY_HOST', MASTER_PORT=3306, MASTER_USER='root', MASTER_PASSWORD='$pw'; START SLAVE; ""#
        );
        assert_eq!(
            maria.sql(&format!("-e \"{}\"", maria.promote)),
            r#"mariadb -h localhost -uroot ${MARIADB_ROOT_PASSWORD:+"--password=$MARIADB_ROOT_PASSWORD"} -e "STOP SLAVE; RESET SLAVE ALL; SET GLOBAL gtid_slave_pos = ''; SET GLOBAL read_only = OFF;""#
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
    async fn a_restore_empties_the_replicas_that_may_not_hold_it() {
        let app = crate::app::App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        let data = |eng: &str, dir: &str| format!(r#"{{"database": {{"engine": "{eng}"}}, "mounts": [{{"type": "volume", "name": "data", "target": "{dir}"}}, {{"type": "volume", "name": "logs", "target": "/var/log/db"}}]}}"#);
        let replica = |p: &str, eng: &str| format!(r#"{{"database": {{"engine": "{eng}", "primary": "{p}"}}}}"#);
        let rows = [
            ("my", "my".to_string(), r#"{"database": {"engine": "mysql"}}"#.to_string()),
            ("r", "my-replica-1".into(), replica("my", "mysql")),
            ("q", "my-replica-2".into(), replica("my", "mysql")),
            ("t", "my-replica-3".into(), replica("my", "mysql")),
            ("u", "my-replica-4".into(), replica("my", "mysql")),
            ("v", "my-replica-5".into(), replica("my", "mysql")),
            ("ma", "ma".into(), data("mariadb", "/var/lib/mysql")),
            ("m", "ma-replica-1".into(), replica("ma", "mariadb")),
            ("pg", "pg".into(), data("postgres", "/var/lib/postgresql")),
            ("g", "pg-replica-1".into(), replica("pg", "postgres")),
            ("mg", "mg".into(), data("mongo", "/data/db")),
            ("n", "mg-replica-1".into(), replica("mg", "mongo")),
            ("rd", "rd".into(), data("redis", "/data")),
            ("d", "rd-replica-1".into(), replica("rd", "redis")),
        ];
        for (id, name, spec) in rows {
            app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES (?1, 'p', ?2, 'database', ?3, 0, 0)", params![id, name, spec]).unwrap();
        }
        app.db.set_state(&state_key("q"), "copying").unwrap();
        app.db.set_state(&state_key("t"), "promoting").unwrap();
        app.db.set_state(&state_key("v"), "failed: promoting: no; promote it again").unwrap();
        let svc = |id: &str| store::service(&app, id).unwrap().unwrap();
        publish_urls(&app, &svc("my")).unwrap();
        let vars = |app: &App| store::project_vars(app, "p").unwrap().into_keys().collect::<Vec<_>>();
        assert_eq!(vars(&app), ["MY_READ_URL", "MY_REPLICA_1_URL", "MY_REPLICA_4_URL"], "one still copying is not published");
        // A dump: only MySQL's replicas miss it.
        for (p, r) in [("ma", "m"), ("pg", "g"), ("mg", "n")] {
            let stale = empty_stale(&app, &svc(p), None, &|_| {}).await.unwrap();
            assert_eq!(reseed(&app, &svc(p), stale, &|_| {}).await, "");
            assert_eq!(app.db.get_state(&state_key(r)).unwrap(), None, "{p}'s replica applies a dump itself");
        }
        // A volume: all but Redis, and only the one that holds the data.
        for p in ["ma", "pg", "mg", "rd"] {
            let stale = empty_stale(&app, &svc(p), Some("logs"), &|_| {}).await.unwrap();
            assert!(stale.claimed.is_empty() && stale.left.is_empty(), "{p}: not its data");
        }
        let stale = empty_stale(&app, &svc("rd"), Some("data"), &|_| {}).await.unwrap();
        assert!(stale.claimed.is_empty() && stale.left.is_empty(), "Redis replicas copy it themselves");
        assert_eq!(app.db.get_state(&state_key("d")).unwrap(), None);
        for (p, r) in [("ma", "m"), ("pg", "g"), ("mg", "n")] {
            // No volume here, so emptying it fails and says so.
            let stale = empty_stale(&app, &svc(p), Some("data"), &|_| {}).await.unwrap();
            // No server here either, so it says the stop failed; a restart won't start it.
            assert!(stale.claimed.is_empty() && stale.left == [format!("{} (it has no data volume; stopping it failed too)", svc(r).name)], "{:?}", stale.left);
            assert!(app.db.get_state(&format!("stopped:{r}")).unwrap().is_some());
            assert!(state(&app, r).starts_with("failed: it has no data volume"), "{}", state(&app, r));
        }
        // Only its own volume is emptied, never another one a mount added since names.
        let mut g = svc("g");
        g.spec.mounts = serde_json::from_str(r#"[{"type": "volume", "name": "/", "target": "/var/lib/postgresql"}, {"type": "volume", "name": "tp-shop-pg-data", "target": "/x"}]"#).unwrap();
        assert_eq!(format!("{:#}", empty(&app, &g, &|_| {}, None).await.unwrap_err()), "it has no data volume");
        g.spec.mounts = serde_json::from_str(r#"[{"type": "volume", "name": "tp-shop-pg-replica-1-data", "target": "/var/lib/postgresql"}]"#).unwrap();
        assert_eq!(format!("{:#}", empty(&app, &g, &|_| {}, None).await.unwrap_err()), "it has never been deployed");
        // One a first copy holds is left to it, but a Mongo or Postgres one is stopped: the
        // restored primary would take back from it, or it would go on from, what the restore removed.
        for (p, r, lost) in [("mg", "n", "the primary may take back from it"), ("pg", "g", "it may go on from")] {
            app.db.set_state(&state_key(r), "copying").unwrap();
            app.db.del_state(&format!("stopped:{r}")).unwrap();
            let stale = empty_stale(&app, &svc(p), Some("data"), &|_| {}).await.unwrap();
            assert_eq!(stale.left, [format!("{} (it is still taking its first copy of the primary; stopping it failed, so {lost} what the restore removed)", svc(r).name)]);
            assert!(app.db.get_state(&format!("stopped:{r}")).unwrap().is_some());
            assert_eq!(state(&app, r), "copying");
        }
        app.db.set_state(&state_key("m"), "failed: no; promote it again").unwrap();
        let stale = empty_stale(&app, &svc("ma"), Some("data"), &|_| {}).await.unwrap();
        assert!(stale.claimed.is_empty() && stale.left[0].contains("ma-replica-1 (it may be promoted already"), "{:?}", stale.left);
        assert_eq!(state(&app, "m"), "failed: no; promote it again", "it may hold newer writes");
        // Every replica is claimed, and its URL gone, before the first is emptied.
        let first = std::sync::Mutex::new(None);
        let stale = empty_stale(&app, &svc("my"), None, &|_| {
            first.lock().unwrap().get_or_insert_with(|| [state(&app, "r"), state(&app, "u"), vars(&app).join(",")]);
        })
        .await
        .unwrap();
        assert_eq!(first.into_inner().unwrap(), Some(["reseeding".to_string(), "reseeding".to_string(), String::new()]), "their URLs go before the first copy");
        let out = reseed(&app, &svc("my"), stale, &|_| {}).await;
        for r in ["r", "u"] {
            assert!(state(&app, r).starts_with("failed"), "{}", state(&app, r));
        }
        assert_eq!(state(&app, "q"), "copying", "a first copy under way is left alone");
        assert_eq!(state(&app, "t"), "promoting", "so is a promotion");
        assert_eq!(state(&app, "v"), "failed: promoting: no; promote it again", "and one whose promotion may have run, so it may hold newer writes");
        assert!(out.contains("may not hold the restored data") && out.contains("my-replica-1 (") && out.contains("my-replica-2 (it is still taking its first copy") && out.contains("my-replica-3 (it is being promoted)") && out.contains("my-replica-5 (it may be promoted already"), "{out}");
        assert_eq!(vars(&app), Vec::<String>::new(), "a failed replica's URL goes");

        settle(&app, "q", Ok(()), None).await;
        assert_eq!(vars(&app), ["MY_READ_URL", "MY_REPLICA_2_URL"], "published once it follows");
        app.db.set_state(&state_key("gone"), "copying").unwrap();
        settle(&app, "gone", Ok(()), None).await;
        assert_eq!(app.db.get_state(&state_key("gone")).unwrap(), None, "a deleted replica's state goes");
    }
}
