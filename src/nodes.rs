//! More servers: the panel's view of every node, joining, placement, and talking to node
//! agents over the WireGuard mesh. The panel's own server is the node "local".

use crate::app::{App, AppState};
use crate::mesh::{self, Peer};
use crate::model::{Mount, Source};
use crate::store::{self, Service};
use crate::{runtime, util};
use anyhow::{Context, Result, anyhow, bail};
use bollard::models::LocalNodeState;
use bollard::query_parameters::ListContainersOptions;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub const AGENT_PORT: u16 = 7948;
pub const DOCKER_PORT: u16 = 7947;
/// Every call to an agent, and every Docker connection to a server, carries the node key in it.
pub const AGENT_KEY: &str = "x-tugport-agent-key";
/// A server unreachable this long has its movable services started elsewhere.
const RESCHEDULE_AFTER_S: i64 = 120;

pub struct NodeHandle {
    pub id: String,
    pub name: String,
    pub mesh_ip: Option<String>,
    pub local: bool,
    /// May terminate public traffic, so it gets TLS keys, auth config and the full route table.
    /// The panel is always ingress.
    pub ingress: bool,
    pub docker: bollard::Docker,
    secret: Option<String>,
    pub region: Option<String>,
    pub labels: BTreeMap<String, String>,
}

impl NodeHandle {
    /// (mesh address, agent key) of another server.
    fn reach(&self) -> Result<(&str, &str)> {
        let ip = self.mesh_ip.as_deref().ok_or_else(|| anyhow!("{} is not on the mesh", self.name))?;
        let secret = self.secret.as_deref().ok_or_else(|| anyhow!("{} has no agent key", self.name))?;
        Ok((ip, secret))
    }
}

#[derive(Default)]
pub struct Nodes(RwLock<HashMap<String, Arc<NodeHandle>>>);

impl App {
    pub fn node(&self, id: &str) -> Option<Arc<NodeHandle>> {
        util::read(&self.nodes.0).get(id).cloned()
    }

    pub fn all_nodes(&self) -> Vec<Arc<NodeHandle>> {
        let mut v: Vec<_> = util::read(&self.nodes.0).values().cloned().collect();
        v.sort_by(|a, b| b.local.cmp(&a.local).then(a.name.cmp(&b.name)));
        v
    }

    /// Docker on the server a container runs on.
    pub fn docker_on(&self, node: &str) -> Result<bollard::Docker> {
        if node == "local" {
            return Ok(self.docker.clone());
        }
        self.node(node).map(|n| n.docker.clone()).ok_or_else(|| anyhow!("server {node} is not part of this panel"))
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct MeshState {
    private_key: String,
    public_key: String,
    endpoint: String,
    /// Overlay networks need IPsec when an existing swarm advertises a public address.
    encrypt_overlay: bool,
}

fn mesh_state(app: &App) -> Result<Option<MeshState>> {
    Ok(app.sealed_state("mesh", "mesh")?.map(|m| serde_json::from_str(&m)).transpose()?)
}

/// More than one server: services use overlay networks and may run anywhere.
pub fn mesh_enabled(app: &App) -> bool {
    app.db.state::<String>("mesh").is_some()
}

pub fn encrypt_overlay(app: &App) -> bool {
    mesh_state(app).ok().flatten().is_some_and(|m| m.encrypt_overlay)
}

/// Docker on another server through its agent; every connection proves itself with the node key.
fn remote_docker(ip: &str, secret: &str) -> Result<bollard::Docker> {
    let mut connector = hyper_util::client::legacy::connect::HttpConnector::new();
    // An unreachable server must not stall everything that lists containers.
    connector.set_connect_timeout(Some(Duration::from_secs(3)));
    let client = Arc::new(hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new()).build(connector));
    let key = hyper::header::HeaderValue::from_str(secret)?;
    Ok(bollard::Docker::connect_with_custom_transport(
        move |mut req: bollard::BollardRequest| {
            req.headers_mut().insert(AGENT_KEY, key.clone());
            let client = client.clone();
            async move { client.request(req).await.map_err(bollard::errors::Error::from) }
        },
        Some(format!("http://{ip}:{DOCKER_PORT}")),
        300,
        bollard::API_DEFAULT_VERSION,
    )?)
}

fn node_secret(app: &App, id: &str) -> Result<String> {
    let key = format!("nodekey:{id}");
    Ok(app.sealed_state(&key, &key)?.ok_or_else(|| anyhow!("no agent key stored"))?.to_string())
}

/// Load nodes from the database (the local node always exists).
#[allow(clippy::type_complexity)]
pub fn load(app: &App) -> Result<()> {
    app.db.exec(
        "INSERT OR IGNORE INTO nodes (id, name, is_local, status, created_at) VALUES ('local', ?1, 1, 'online', ?2)",
        params![hostname(), util::now()],
    )?;
    let rows: Vec<(String, String, bool, Option<String>, Option<String>, String, bool)> =
        app.db.rows("SELECT id, name, is_local, mesh_ip, region, labels, ingress FROM nodes", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?;
    let mut map = HashMap::new();
    for (id, name, local, mesh_ip, region, labels, ingress) in rows {
        let (docker, secret) = if local {
            (app.docker.clone(), None)
        } else {
            let connected = node_secret(app, &id).and_then(|secret| {
                let ip = mesh_ip.as_deref().ok_or_else(|| anyhow!("no mesh address"))?;
                Ok((remote_docker(ip, &secret)?, Some(secret)))
            });
            match connected {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("server {name}: {e:#}");
                    continue;
                }
            }
        };
        let labels = serde_json::from_str(&labels).unwrap_or_default();
        map.insert(id.clone(), Arc::new(NodeHandle { id, name, mesh_ip, local, ingress: local || ingress, docker, secret, region, labels }));
    }
    *util::write(&app.nodes.0) = map;
    Ok(())
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "main".into())
}

async fn sh(cmd: &str) -> Result<String> {
    let mut c = tokio::process::Command::new("sh");
    c.args(["-c", cmd]);
    crate::proc::output(c).await
}

/// Turn on the mesh on the panel's server: WireGuard, swarm over the mesh, image registry.
async fn ensure_mesh(app: &App) -> Result<()> {
    if !mesh::available() {
        bail!("WireGuard tools are missing; install wireguard-tools and try again");
    }
    let state = match mesh_state(app)? {
        Some(s) => s,
        None => {
            let (private_key, public_key) = mesh::keypair()?;
            let ip = tokio::task::spawn_blocking(crate::public_address).await?.ok_or_else(|| anyhow!("could not find this server's address"))?;
            let swarm = app.docker.info().await.ok().and_then(|i| i.swarm).unwrap_or_default();
            let encrypt_overlay = swarm.local_node_state == Some(LocalNodeState::ACTIVE) && swarm.node_addr.as_deref() != Some(mesh::PANEL_IP);
            MeshState { private_key, public_key, endpoint: format!("{ip}:{}", mesh::PORT), encrypt_overlay }
        }
    };
    let key_file = app.paths.etc.join("wg.key");
    util::write_private(&key_file, state.private_key.as_bytes())?;
    mesh::guard()?;
    mesh::up(&key_file, mesh::PANEL_IP)?;
    if !swarm_active(&app.docker).await? {
        sh(&format!("docker swarm init --advertise-addr {ip} --data-path-addr {ip} --listen-addr {ip}:2377", ip = mesh::PANEL_IP))
            .await
            .context("starting swarm mode for overlay networks")?;
    }
    // Earlier versions ran a shared image registry on the mesh; images now travel panel -> node
    // directly, so remove any leftover container and its cache.
    let _ = sh("docker rm -f tugport-registry; docker volume rm tugport-registry").await;
    let first = !mesh_enabled(app);
    app.set_sealed_state("mesh", "mesh", &serde_json::to_string(&state)?)?;
    app.db.exec("UPDATE nodes SET mesh_ip = ?1 WHERE id = 'local'", [mesh::PANEL_IP])?;
    set_peers(app)?;
    load(app)?;
    if first {
        // Running containers join their project's new overlay network, so services on other
        // servers reach them by name without a redeploy.
        runtime::move_to_overlays(app).await?;
    }
    Ok(())
}

/// Whether this server's Docker is in swarm mode.
pub async fn swarm_active(docker: &bollard::Docker) -> Result<bool> {
    Ok(docker.info().await?.swarm.and_then(|s| s.local_node_state) == Some(LocalNodeState::ACTIVE))
}

/// After a reboot: the mesh interface and its peers come back before anything uses them.
pub async fn restore_mesh(app: &App) -> Result<()> {
    if !mesh_enabled(app) {
        return Ok(());
    }
    mesh::guard()?;
    mesh::up(&app.paths.etc.join("wg.key"), mesh::PANEL_IP)?;
    set_peers(app)
}

/// `tugport mesh-up` on the panel's server (false when the mesh is off). Docker runs it before
/// Tugport starts, so it only reads the database and leaves migrations to the panel.
pub fn mesh_up(paths: &crate::paths::Paths) -> Result<bool> {
    let key_file = paths.etc.join("wg.key");
    if !paths.db().exists() || !key_file.exists() {
        return Ok(false);
    }
    let conn = rusqlite::Connection::open_with_flags(paths.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    if conn.query_row("SELECT 1 FROM state WHERE key = 'mesh'", [], |_| Ok(())).optional()?.is_none() {
        return Ok(false);
    }
    mesh::boot(&key_file, mesh::PANEL_IP, &peers_for(&conn, None)?)?;
    Ok(true)
}

fn peers_for(conn: &rusqlite::Connection, exclude: Option<&str>) -> Result<Vec<Peer>> {
    let mut stmt = conn.prepare("SELECT id, wg_public_key, address, mesh_ip FROM nodes WHERE is_local = 0 AND wg_public_key IS NOT NULL")?;
    let rows: Vec<(String, String, Option<String>, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .filter(|(id, ..)| Some(id.as_str()) != exclude)
        .map(|(_, public_key, endpoint, mesh_ip)| Peer { public_key, endpoint, mesh_ip })
        .collect())
}

fn set_peers(app: &App) -> Result<()> {
    let peers = peers_for(&app.db.conn(), None)?;
    mesh::set_peers(&peers)
}

/// The peer list each agent should have: the panel plus every other server.
fn peers_of_agent(app: &App, node_id: &str) -> Result<Vec<Peer>> {
    let st = mesh_state(app)?.ok_or_else(|| anyhow!("the mesh is not set up"))?;
    // The panel address this server joined through works for it; ours may be private (EC2).
    let endpoint = app.db.get_state(&format!("panelep:{node_id}"))?.unwrap_or(st.endpoint);
    let mut peers = vec![Peer { public_key: st.public_key, endpoint: Some(endpoint), mesh_ip: mesh::PANEL_IP.into() }];
    peers.extend(peers_for(&app.db.conn(), Some(node_id))?);
    Ok(peers)
}

#[derive(Serialize)]
pub struct JoinToken {
    pub token: String,
    pub command: String,
    pub expires_at: i64,
}

/// Keys a join derives from its one-time token. The token itself never crosses the
/// network: a new server sends `id`, proves it holds the token with `proof` (bound to its
/// WireGuard key), and the panel's answer is sealed with `response`. Plain HTTP is safe.
pub fn join_secret(token: &str, label: &str) -> [u8; 32] {
    util::hmac_sha256(token.trim(), label)
}

/// A one-hour join command; `cloud` ties it to a machine Tugport is creating.
pub async fn join_token_for(app: &App, panel_url: &str, cloud: Option<&str>) -> Result<JoinToken> {
    ensure_mesh(app).await?;
    let token = util::token(40);
    let expires_at = util::now() + 3600;
    let key = format!("jointoken:{}", hex::encode(join_secret(&token, "id")));
    let sealed = crate::crypto::b64(&app.keys.seal_str(&key, &token)?);
    app.db.set_state(&key, &json!({ "expires_at": expires_at, "cloud": cloud, "token": sealed }).to_string())?;
    Ok(JoinToken {
        command: format!("curl -fsSL https://tugport.com/install | sh -s -- --join {panel_url} --token {token}"),
        token,
        expires_at,
    })
}

#[derive(Serialize, Deserialize)]
pub struct JoinRequest {
    /// `join_secret(token, "id")`, hex: finds the token without revealing it.
    pub token_id: String,
    /// `join_secret(token, "proof:<wg_public_key>")`, hex.
    pub proof: String,
    pub name: String,
    pub wg_public_key: String,
    /// `ip:port` other servers can reach this one on (None behind NAT).
    pub endpoint: Option<String>,
    #[serde(default)]
    pub info: Value,
}

#[derive(Serialize, Deserialize)]
pub struct JoinResponse {
    pub node_id: String,
    pub mesh_ip: String,
    pub secret: String,
    pub peers: Vec<Peer>,
    pub swarm_token: String,
}

/// Addresses only reachable inside one network (private, shared, link-local, loopback).
pub fn local_only(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || (v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Where other servers reach a new one: what it says, unless that is a private address
/// and we saw it come from a public one (a cloud machine behind 1:1 NAT, like EC2).
fn reachable_endpoint(claimed: Option<&str>, seen: Option<std::net::IpAddr>) -> Option<String> {
    let claimed_ip = claimed.and_then(|c| c.parse::<SocketAddr>().ok()).map(|a| a.ip());
    match (claimed_ip, seen.map(|s| s.to_canonical())) {
        (Some(c), Some(s)) if local_only(c) && !local_only(s) => Some(SocketAddr::new(s, mesh::PORT).to_string()),
        (None, Some(s)) if !local_only(s) => Some(SocketAddr::new(s, mesh::PORT).to_string()),
        _ => claimed.map(String::from),
    }
}

/// The token a join request proves it holds, used up: (token, the cloud machine it was made for).
fn redeem(app: &App, req: &JoinRequest) -> Result<(zeroize::Zeroizing<String>, Option<String>)> {
    let invalid = || anyhow!("this join command is not valid; make a new one in the panel");
    if req.token_id.len() != 64 || !req.token_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let key = format!("jointoken:{}", req.token_id);
    let stored: Value = app.db.get_state(&key)?.and_then(|v| serde_json::from_str(&v).ok()).ok_or_else(invalid)?;
    let token = app.keys.open_str(&key, &crate::crypto::unb64(stored["token"].as_str().unwrap_or_default())?).map_err(|_| invalid())?;
    let proof = hex::encode(join_secret(&token, &format!("proof:{}", req.wg_public_key)));
    if !util::ct_eq(&proof, req.proof.trim()) {
        return Err(invalid());
    }
    app.db.del_state(&key)?;
    if stored["expires_at"].as_i64().unwrap_or(0) < util::now() {
        bail!("this join command expired; make a new one in the panel");
    }
    Ok((token, stored["cloud"].as_str().map(String::from)))
}

/// Record a joining server under the next free mesh address and a name no other server has.
/// One lock for picking the address and taking it, so simultaneous joins never share one.
fn add_node(app: &App, node_id: &str, req: &JoinRequest, seen: Option<std::net::IpAddr>) -> Result<(String, String)> {
    let conn = app.db.conn();
    let used: HashSet<String> = {
        let mut stmt = conn.prepare("SELECT mesh_ip FROM nodes WHERE mesh_ip IS NOT NULL")?;
        stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let index = (2..60000).find(|i| !used.contains(&mesh::mesh_ip(*i))).ok_or_else(|| anyhow!("the mesh is full"))?;
    let mesh_ip = mesh::mesh_ip(index);
    let mut name = server_name(&req.name).unwrap_or_else(|| format!("server-{index}"));
    let taken: bool = conn.query_row("SELECT COUNT(*) > 0 FROM nodes WHERE name = ?1", [&name], |r| r.get(0))?;
    if taken {
        name = format!("{name}-{index}");
    }
    conn.execute(
        "INSERT INTO nodes (id, name, is_local, address, mesh_ip, wg_public_key, status, info, created_at) VALUES (?1, ?2, 0, ?3, ?4, ?5, 'joining', ?6, ?7)",
        params![node_id, name, reachable_endpoint(req.endpoint.as_deref(), seen), mesh_ip, req.wg_public_key, req.info.to_string(), util::now()],
    )?;
    Ok((mesh_ip, name))
}

pub async fn join(app: &AppState, req: JoinRequest, panel_ip: Option<std::net::IpAddr>, seen: Option<std::net::IpAddr>) -> Result<JoinEnvelope> {
    let (token, cloud) = redeem(app, &req)?;
    if crate::crypto::unb64(&req.wg_public_key).map(|k| k.len()).unwrap_or(0) != 32 {
        bail!("invalid WireGuard key");
    }
    let node_id = util::id();
    let secret = util::token(40);
    let (mesh_ip, name) = add_node(app, &node_id, &req, seen)?;
    let key = format!("nodekey:{node_id}");
    app.set_sealed_state(&key, &key, &secret)?;
    if let Some(ip) = panel_ip.filter(|ip| !ip.is_loopback()) {
        app.db.set_state(&format!("panelep:{node_id}"), &SocketAddr::new(ip, mesh::PORT).to_string())?;
    }
    if let Some(machine) = &cloud {
        // A machine Tugport created: it gets its region and its pool's labels.
        app.db.exec(
            "UPDATE nodes SET region = (SELECT region FROM cloud_servers WHERE id = ?1),
               labels = COALESCE((SELECT p.labels FROM server_pools p JOIN cloud_servers c ON c.pool_id = p.id WHERE c.id = ?1), '{}')
             WHERE id = ?2",
            params![machine, node_id],
        )?;
        app.db.exec("UPDATE cloud_servers SET node_id = ?1, status = 'joined' WHERE id = ?2", params![node_id, machine])?;
    }
    set_peers(app)?;
    load(app)?;
    let swarm_token = sh("docker swarm join-token -q worker").await?.trim().to_string();
    let peers = peers_of_agent(app, &node_id)?;
    // Everyone else learns about the new server.
    push_peers(app);
    app.audit(None, "node.join", None, None, Some(&name), Some(&mesh_ip));
    app.emit("nodes", None, None, json!({ "joined": name }));
    let response = JoinResponse { node_id, mesh_ip, secret, peers, swarm_token };
    let sealed = crate::crypto::Keyring::new(&join_secret(&token, "response")).seal_str("join", &serde_json::to_string(&response)?)?;
    Ok(JoinEnvelope { sealed: crate::crypto::b64(&sealed) })
}

/// The join answer, readable only by whoever holds the token.
#[derive(Serialize, Deserialize)]
pub struct JoinEnvelope {
    pub sealed: String,
}

/// A hostname as a server name (lowercase letters, digits and dashes, starting with a letter).
fn server_name(host: &str) -> Option<String> {
    let mut out = String::new();
    for c in host.trim().to_ascii_lowercase().chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '-' };
        if !(c == '-' && (out.is_empty() || out.ends_with('-'))) {
            out.push(c);
        }
    }
    let out = out.trim_end_matches('-').chars().take(30).collect::<String>().trim_end_matches('-').to_string();
    match out.chars().next() {
        Some(c) if c.is_ascii_lowercase() => Some(out),
        Some(_) => Some(format!("server-{out}")),
        None => None,
    }
}

/// Call a node agent over the mesh.
pub async fn agent(node: &NodeHandle, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
    let (ip, secret) = node.reach()?;
    // One client for every call; no idle connections, so each call connects afresh as before.
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = match CLIENT.get() {
        Some(c) => c,
        None => {
            let c = util::http(30).pool_max_idle_per_host(0).build()?;
            CLIENT.get_or_init(|| c)
        }
    };
    let mut req = client.request(method, format!("http://{ip}:{AGENT_PORT}{path}")).header(AGENT_KEY, secret);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.with_context(|| format!("reaching {}", node.name))?;
    let status = resp.status();
    // Bounded, so a server that misbehaves cannot exhaust the panel's memory.
    let body = util::read_capped(resp, 8 << 20).await.with_context(|| format!("reading {}'s answer", node.name))?;
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !status.is_success() {
        bail!("{}: {}", node.name, v["error"].as_str().unwrap_or(status.as_str()));
    }
    Ok(v)
}

/// Services whose replicas were placed on `node` by their last rollout or scaling.
fn placed_on(app: &App, node: &str) -> HashSet<String> {
    let rows = app.db.rows("SELECT key, value FROM state WHERE key LIKE 'nodes:%'", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    rows.unwrap_or_default()
        .into_iter()
        .filter(|(_, nodes)| nodes.split(',').any(|n| n == node))
        .filter_map(|(k, _)| k.strip_prefix("nodes:").map(String::from))
        .collect()
}

/// Whether the last rollout or scaling of a service placed replicas on `node`.
fn placed_there(app: &App, service_id: &str, node: &str) -> Result<bool> {
    Ok(app.db.get_state(&format!("nodes:{service_id}"))?.is_some_and(|n| n.split(',').any(|id| id == node)))
}

/// Where each node's proxy listens on the mesh (for forwarding between servers).
pub fn proxy_addresses(app: &App) -> HashMap<String, SocketAddr> {
    app.all_nodes()
        .iter()
        .filter_map(|n| Some((n.id.clone(), SocketAddr::new(n.mesh_ip.as_ref()?.parse().ok()?, 80))))
        .collect()
}

fn remote(app: &App) -> Vec<Arc<NodeHandle>> {
    app.all_nodes().into_iter().filter(|n| !n.local).collect()
}

/// The table a server gets: the full one for ingress servers, a reduced one (its own routes,
/// without other projects' secrets or other servers' addresses) for the rest.
fn table_for(table: &crate::proxy::Table, n: &NodeHandle) -> Value {
    let reduced;
    let t = if n.ingress { table } else { reduced = crate::proxy::reduce_for_worker(table, &n.id); &reduced };
    serde_json::to_value(t).unwrap_or_default()
}

/// PUT `body` to `/agent/<what>` on a server; one that is away only gets a debug line.
async fn push(n: Arc<NodeHandle>, what: &'static str, body: Value) {
    if let Err(e) = agent(&n, reqwest::Method::PUT, &format!("/agent/{what}"), Some(body)).await {
        tracing::debug!("pushing {what} to {}: {e:#}", n.name);
    }
}

/// One push of the current routing table per server.
fn route_pushes(app: &App) -> Vec<impl Future<Output = ()> + use<>> {
    let table = app.proxy.table();
    remote(app)
        .into_iter()
        .map(|n| {
            let body = table_for(&table, &n);
            push(n, "routes", body)
        })
        .collect()
}

/// Send the routing table to every server and wait until they have it.
pub async fn push_routes_now(app: &App) {
    futures_util::future::join_all(route_pushes(app)).await;
}

pub fn push_routes(app: &App) {
    for p in route_pushes(app) {
        tokio::spawn(p);
    }
}

fn push_peers(app: &AppState) {
    for n in remote(app) {
        let Ok(peers) = peers_of_agent(app, &n.id) else { continue };
        tokio::spawn(push(n, "peers", serde_json::to_value(&peers).unwrap_or_default()));
    }
}

/// Certificates go to the servers that may terminate public traffic (ingress). A plain worker
/// only ever serves requests already forwarded from an ingress server, so it needs none.
pub async fn push_certs(app: &App) {
    let rows = match crate::acme::stored(app) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("reading certificates to push: {e}");
            return;
        }
    };
    // Other servers forward the panel's domain to the panel; they never need its key, and one
    // that is compromised could otherwise pass for the panel.
    let panel = app.settings().panel_domain;
    let certs: Vec<Value> = rows
        .into_iter()
        .filter(|(host, _, _)| panel.as_deref().is_none_or(|p| !p.eq_ignore_ascii_case(host) && crate::store::wildcard_for(p).as_deref() != Some(host)))
        .filter_map(|(host, cert, key)| {
            let key = app.keys.open_str(&crate::acme::key_context(&host), &key).ok()?;
            Some(json!({ "host": host, "cert": cert, "key": key.as_str() }))
        })
        .collect();
    for n in remote(app).into_iter().filter(|n| n.ingress) {
        push(n, "certs", Value::Array(certs.clone())).await;
    }
}

/// Write a container's secrets on the server it runs on. Returns the env file and the
/// (host path, target) of each secret file there.
pub async fn put_secrets(app: &App, node: &NodeHandle, container: &str, s: &Service) -> Result<(String, Vec<(String, String)>)> {
    let mut env = store::resolved_env(app, s)?;
    runtime::add_port(app, s, &mut env)?;
    let files = store::files(app, &s.id)?;
    if node.local {
        let path = crate::secrets::materialize(app, container, &env)?;
        let mounted = crate::secrets::materialize_files(app, container, &files)?;
        return Ok((path.to_string_lossy().into(), mounted.into_iter().map(|(h, t)| (h.to_string_lossy().into(), t)).collect()));
    }
    let env: BTreeMap<&str, &str> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(t, c)| (t.as_str(), c.as_str())).collect();
    let v = agent(node, reqwest::Method::PUT, &format!("/agent/secrets/{container}"), Some(json!({ "env": env, "files": files }))).await?;
    let path = v["env"].as_str().ok_or_else(|| anyhow!("{} did not store the secrets", node.name))?.to_string();
    Ok((path, serde_json::from_value(v["files"].clone()).unwrap_or_default()))
}

pub async fn forget_secrets(app: &App, node: &str, container: &str) {
    match app.node(node) {
        Some(n) if !n.local => {
            let _ = agent(&n, reqwest::Method::DELETE, &format!("/agent/secrets/{container}"), None).await;
        }
        _ => crate::secrets::forget(app, container),
    }
}

/// The `docker` CLI aimed at a server, for the parts that shell out (backups). Its config
/// lives in memory-only /run and adds the agent key to every request.
pub fn docker_cli(app: &App, node: &str) -> Result<tokio::process::Command> {
    let mut c = tokio::process::Command::new("docker");
    let Some(n) = app.node(node).filter(|n| !n.local) else { return Ok(c) };
    let (ip, secret) = n.reach()?;
    let dir = app.paths.run.join("docker").join(&n.id);
    let config = dir.join("config.json");
    if !config.exists() {
        std::fs::create_dir_all(&dir)?;
        crate::paths::restrict(&dir, 0o700)?;
        util::write_private(&config, json!({ "HttpHeaders": { AGENT_KEY: secret } }).to_string().as_bytes())?;
    }
    c.env("DOCKER_HOST", format!("tcp://{ip}:{DOCKER_PORT}")).env("DOCKER_CONFIG", &dir);
    Ok(c)
}

/// The server a service keeps its data on (this one unless placed elsewhere).
pub fn home(app: &App, s: &Service) -> Result<Arc<NodeHandle>> {
    let id = app.db.get_state(&format!("pin:{}", s.id))?.unwrap_or_else(|| "local".into());
    app.node(&id).or_else(|| app.node("local")).ok_or_else(|| anyhow!("no server for {}", s.name))
}

/// Keep `task` running for every server: started for new servers, restarted when it ends.
pub async fn for_each_node<F, Fut>(app: AppState, task: F)
where
    F: Fn(AppState, Arc<NodeHandle>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let running: Arc<Mutex<HashSet<String>>> = Default::default();
    loop {
        for n in app.all_nodes() {
            if !util::lock(&running).insert(n.id.clone()) {
                continue;
            }
            let (fut, running) = (task(app.clone(), n.clone()), running.clone());
            tokio::spawn(async move {
                fut.await;
                util::lock(&running).remove(&n.id);
            });
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// What is wrong with this server's swarm mode, if anything. When Docker started before the
/// mesh it could not bind its mesh address: a manager stays in an error state and a worker
/// stays pending, deploys fail with "not a swarm manager", and only a Docker restart with the
/// mesh up recovers. A worker gets two minutes in pending, the time a normal join takes.
fn swarm_issue(state: Option<LocalNodeState>, error: Option<&str>, pending_for: Duration) -> Option<String> {
    const FIX: &str = "If Docker started before the private network between servers (after a reboot), run `systemctl restart docker` on this server.";
    match state? {
        LocalNodeState::ERROR => Some(match error.map(str::trim).filter(|e| !e.is_empty()) {
            Some(e) => format!("Swarm mode failed on this server ({e}), so deploys that use it fail. {FIX}"),
            None => format!("Swarm mode failed on this server, so deploys that use it fail. {FIX}"),
        }),
        LocalNodeState::PENDING if pending_for >= Duration::from_secs(120) => Some(format!(
            "This server has been trying to rejoin the swarm for {} minutes, so services cannot run on it. Check that the panel's server is up and reachable over the private network. {FIX}",
            pending_for.as_secs() / 60
        )),
        _ => None,
    }
}

/// [`swarm_issue`] for Docker's current info, logged once when it starts and when it clears.
pub fn swarm_problem(info: Option<&bollard::models::SystemInfo>) -> Option<String> {
    // (pending since, last problem)
    static SEEN: Mutex<(Option<std::time::Instant>, bool)> = Mutex::new((None, false));
    let swarm = info?.swarm.as_ref();
    let state = swarm.and_then(|s| s.local_node_state);
    let mut seen = util::lock(&SEEN);
    if state == Some(LocalNodeState::PENDING) {
        seen.0.get_or_insert_with(std::time::Instant::now);
    } else {
        seen.0 = None;
    }
    let problem = swarm_issue(state, swarm.and_then(|s| s.error.as_deref()), seen.0.map(|t| t.elapsed()).unwrap_or_default());
    match (&problem, seen.1) {
        (Some(p), false) => tracing::warn!("{p}"),
        (None, true) => tracing::info!("swarm mode works again"),
        _ => {}
    }
    seen.1 = problem.is_some();
    problem
}

/// Put back the iptables rules that keep containers off the mesh (Docker restarts and firewall
/// reloads drop them). Returns Docker's info, read on the way.
pub async fn guard_mesh(docker: &bollard::Docker) -> Option<bollard::models::SystemInfo> {
    if let Err(e) = mesh::guard() {
        tracing::error!("{e:#}");
    }
    let info = docker.info().await.ok();
    if let Err(e) = mesh::guard_swarm(info.as_ref().and_then(|i| i.swarm.as_ref()?.node_addr.as_deref())) {
        tracing::error!("{e:#}");
    }
    info
}

/// What a server reports about itself (agents in their health, the panel for its own).
pub async fn host_info(app: &App) -> Value {
    let info = app.docker.info().await.ok();
    let snap = util::lock(&app.metrics.latest).clone();
    let swarm_problem = swarm_problem(info.as_ref());
    json!({
        "version": crate::VERSION,
        "docker": info.as_ref().and_then(|i| i.server_version.clone()),
        "boot_id": std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map(|b| b.trim().to_string()).unwrap_or_default(),
        "cpus": snap.cores.len(),
        "memory_total": snap.memory.total,
        "arch": std::env::consts::ARCH,
        "nvidia": info.as_ref().and_then(|i| i.runtimes.as_ref()).is_some_and(|r| r.contains_key("nvidia")),
        "dri": std::path::Path::new("/dev/dri").exists(),
        "swarm_node": info.and_then(|i| i.swarm).and_then(|s| s.node_id).filter(|id| !id.is_empty()),
        "swarm_problem": swarm_problem,
    })
}

/// The port the panel listens on. It is bound once (or inherited across a reload), so it can
/// differ from `panel_listen` until the next restart.
pub static PANEL_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

/// Keep containers on this server off the raw panel port, both the bound and the configured one.
pub async fn guard_panel(app: &App) -> Result<()> {
    let host = mesh::interfaces();
    let mut ports: Vec<u16> = PANEL_PORT.get().copied().into_iter().chain(app.settings().panel_port()).collect();
    ports.dedup();
    let bridges = runtime::bridge_interfaces(&app.docker).await.context("listing bridges to block containers from the panel");
    let guarded = mesh::guard_panel(&ports, &host, bridges.as_deref().ok());
    bridges.and(guarded)
}

/// Check every agent, collect its metrics, and keep routes, peers and certificates fresh.
pub async fn health_loop(app: AppState) {
    let mut ticks: u64 = 0;
    let mut panel_guard_error = String::new();
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        ticks += 1;
        let own = host_info(&app).await;
        let _ = app.db.exec("UPDATE nodes SET info = ?1, last_seen_at = ?2 WHERE id = 'local'", params![own.to_string(), util::now()]);
        // Docker restarts and firewall reloads drop iptables rules.
        if ticks.is_multiple_of(6) {
            // A server without a usable iptables would repeat the same error every minute.
            let error = guard_panel(&app).await.err().map(|e| format!("{e:#}")).unwrap_or_default();
            if !error.is_empty() && error != panel_guard_error {
                tracing::error!("{error}");
            }
            panel_guard_error = error;
            if mesh_enabled(&app) {
                guard_mesh(&app.docker).await;
            }
        }
        for n in remote(&app) {
            match agent(&n, reqwest::Method::GET, "/agent/health", None).await {
                Ok(h) => answered(&app, &n, h).await,
                Err(e) => silent(&app, &n, &e).await,
            }
        }
        if ticks.is_multiple_of(30) {
            push_routes(&app);
            push_peers(&app);
            push_certs(&app).await;
        }
    }
}

/// A server answered its health check with `h`.
async fn answered(app: &AppState, n: &Arc<NodeHandle>, mut h: Value) {
    let now = util::now();
    let (was, info): (String, String) = app.db.row("SELECT status, info FROM nodes WHERE id = ?1", [&n.id], |r| Ok((r.get(0)?, r.get(1)?))).ok().flatten().unwrap_or_default();
    let old_boot = serde_json::from_str::<Value>(&info).ok().and_then(|i| i["boot_id"].as_str().map(String::from));
    // A reboot empties the server's /run, and with it every container's secrets.
    let rebooted = old_boot.is_some_and(|b| Some(b.as_str()) != h["boot_id"].as_str());
    let traffic = h.as_object_mut().and_then(|o| o.remove("traffic")).unwrap_or_default();
    // Only ingress servers terminate public traffic, so only their counts are trusted; a
    // worker's reported traffic (it should report none) is ignored, so it cannot drive
    // autoscaling or keep a sleeping service awake.
    if n.ingress
        && let Ok(mut t) = serde_json::from_value::<HashMap<String, crate::proxy::Traffic>>(traffic)
    {
        let known: HashSet<String> = store::services(app, None).map(|l| l.into_iter().map(|s| s.id).collect()).unwrap_or_default();
        t.retain(|sid, _| known.contains(sid));
        t.values_mut().for_each(|x| x.last_at = x.last_at.min(now));
        util::lock(&app.proxy.remote_traffic).insert(n.id.clone(), t);
    } else {
        util::lock(&app.proxy.remote_traffic).remove(&n.id);
    }
    let _ = app.db.exec("UPDATE nodes SET status = 'online', last_seen_at = ?1, info = ?2 WHERE id = ?3", params![now, h.to_string(), n.id]);
    if was != "online" || rebooted {
        tracing::info!("server {} is online", n.name);
        app.emit("nodes", None, None, json!({ "online": n.name }));
        crate::proxy::reload(app);
        push_routes(app);
        push_certs(app).await;
        // A short blip changes nothing; a long absence or a reboot needs repair.
        if (was != "unreachable" || rebooted)
            && let Err(e) = restore(app, n).await
        {
            tracing::warn!("restoring {}: {e:#}", n.name);
        }
    }
    if let Ok(snap) = agent(n, reqwest::Method::GET, "/agent/metrics", None).await
        && let Ok(mut snap) = serde_json::from_value::<crate::metrics::Snapshot>(snap)
    {
        // About itself only: services placed there, on the panel's clock (a future time would
        // never expire), within sane sizes.
        let here = placed_on(app, &n.id);
        snap.services.retain(|s| here.contains(&s.id));
        snap.at = now;
        snap.cores.truncate(1024);
        snap.disks.truncate(64);
        snap.gpus.truncate(16);
        if let Err(e) = crate::metrics::store_for(app, &n.id, &snap) {
            tracing::debug!("storing metrics of {}: {e:#}", n.name);
        }
        crate::alerts::evaluate(app, Some(n), &snap).await;
        util::lock(&app.metrics.nodes).insert(n.id.clone(), snap);
    }
}

/// A server did not answer its health check: unreachable at once, offline after 30 seconds,
/// and its movable services started elsewhere after `RESCHEDULE_AFTER_S`.
async fn silent(app: &AppState, n: &NodeHandle, e: &anyhow::Error) {
    let now = util::now();
    // Traffic and new replicas avoid it from the first failed check.
    let dropped = app.db.exec("UPDATE nodes SET status = 'unreachable' WHERE id = ?1 AND status = 'online'", [&n.id]).unwrap_or(0);
    if dropped > 0 {
        tracing::info!("server {} stopped answering: {e:#}", n.name);
        app.emit("nodes", None, None, json!({ "unreachable": n.name }));
        crate::proxy::reload(app);
    }
    // A server that just joined counts from when it joined.
    let last: Option<i64> = app.db.row("SELECT COALESCE(last_seen_at, created_at) FROM nodes WHERE id = ?1", [&n.id], |r| r.get(0)).ok().flatten();
    let gone = now - last.unwrap_or(now);
    if gone > 30 {
        let changed = app.db.exec("UPDATE nodes SET status = 'offline' WHERE id = ?1 AND status != 'offline'", [&n.id]).unwrap_or(0);
        if changed > 0 {
            tracing::warn!("server {} is offline: {e:#}", n.name);
            app.emit("nodes", None, None, json!({ "offline": n.name }));
            crate::notify::event(app, "node.offline", &format!("Server {} is offline", n.name), &format!("{e:#}"), None).await;
        }
    }
    let key = format!("rescheduled:{}", n.id);
    if gone > RESCHEDULE_AFTER_S && app.db.state::<String>(&key).is_none() {
        let _ = app.db.set_state(&key, &now.to_string());
        reschedule(app, n).await;
    }
}

/// Services that ran on a server that went away start again on the others. Services
/// keeping data there wait for it to come back.
async fn reschedule(app: &AppState, node: &NodeHandle) {
    let Ok(services) = store::services(app, None) else { return };
    for s in services {
        if s.kind == "compose" || !placed_there(app, &s.id, &node.id).unwrap_or(false) || stopped(app, &s.id) {
            continue;
        }
        if is_pinned(&s) {
            let msg = format!("{} keeps its data on {} and waits for that server to come back.", s.name, node.name);
            crate::notify::event(app, "node.offline", &format!("{}/{} is down", s.project, s.name), &msg, Some(&s)).await;
            continue;
        }
        match redeploy(app, &s, "reschedule") {
            Ok(false) => {}
            Ok(true) => tracing::info!("moving {}/{} off {}", s.project, s.name, node.name),
            Err(e) => tracing::error!("moving {}/{} off {}: {e:#}", s.project, s.name, node.name),
        }
    }
}

/// Deploy a service's live image again, so placement picks its servers anew (false when
/// nothing is live).
fn redeploy(app: &AppState, s: &Service, trigger: &str) -> Result<bool> {
    let Some(image) = runtime::live_image(app, &s.id) else { return Ok(false) };
    crate::deploy::enqueue(app, s, crate::deploy::Request { trigger: trigger.into(), image: Some(image), ..Default::default() })?;
    Ok(true)
}

/// Stopped by someone or asleep: nothing should start it on its own.
pub fn stopped(app: &App, service_id: &str) -> bool {
    app.db.state::<String>(&format!("stopped:{service_id}")).is_some() || crate::sleep::is_asleep(app, service_id)
}

/// Start `ids` again where they are still down containers of the live version (any before the
/// first deploy) and nobody stopped the service or put it to sleep; how many started. Under the
/// service's turn, decided only once it has it: a stop-first rollout holds the turn while its
/// old version is down, and starting that would take the new version's ports.
pub(crate) async fn start_again(app: &App, service_id: &str, ids: &[String]) -> usize {
    if ids.is_empty() {
        return 0;
    }
    let gate = crate::sleep::turn(service_id);
    let _turn = gate.lock().await;
    start_again_in_turn(app, service_id, ids).await
}

/// `start_again` for a caller holding the service's turn.
pub(crate) async fn start_again_in_turn(app: &App, service_id: &str, ids: &[String]) -> usize {
    if ids.is_empty() {
        return 0;
    }
    let (live, stopped) = (runtime::live_deploy(app, service_id), stopped(app, service_id));
    let reps = match runtime::replicas(app, service_id).await {
        Ok(reps) => reps,
        Err(e) => {
            tracing::warn!("starting containers of {service_id} again: {e:#}");
            return 0;
        }
    };
    let mut started = 0;
    for r in reps.iter().filter(|r| ids.contains(&r.id) && crate::secrets::should_start(&r.state, &r.deploy, live.as_deref(), stopped)) {
        match runtime::start(app, &r.node, &r.id).await {
            Ok(()) => started += 1,
            Err(e) => tracing::warn!("starting {} again: {e:#}", r.name),
        }
    }
    started
}

/// A server came back, perhaps rebooted, which empties the secrets in its /run: send them
/// again, start what should run, and remove containers that were replaced meanwhile.
async fn restore(app: &AppState, node: &NodeHandle) -> Result<()> {
    let _ = app.db.del_state(&format!("rescheduled:{}", node.id));
    let services: HashMap<String, Service> = store::services(app, None)?.into_iter().map(|s| (s.id.clone(), s)).collect();
    let filters = runtime::managed();
    let list = node.docker.list_containers(Some(ListContainersOptions { all: true, filters: Some(filters), ..Default::default() })).await?;
    let mut down: HashMap<String, Vec<String>> = HashMap::new();
    for c in list {
        let labels = c.labels.unwrap_or_default();
        let (Some(id), Some(sid)) = (c.id, labels.get(runtime::L_SERVICE)) else { continue };
        let name = runtime::listed_name(c.names);
        let Some(s) = services.get(sid) else {
            // A test restore's copy: left alone while a test may still be loading into it, and
            // removed with the anonymous volume that holds its restored data.
            let copy = labels.get(runtime::L_DEPLOY).is_some_and(|d| d == runtime::RESTORE_TEST);
            if copy && crate::backup::test_restore_under_way(app) {
                continue;
            }
            if let Err(e) = runtime::remove_with_volumes(app, &node.id, &id, &name, copy).await {
                tracing::warn!("restoring {}: {e:#}", node.name);
            }
            continue;
        };
        if s.kind == "compose" {
            continue;
        }
        let current = app.deployer.busy(&s.id) || runtime::live_deploy(app, &s.id).as_deref() == labels.get(runtime::L_DEPLOY).map(String::as_str);
        if !current {
            if let Err(e) = runtime::remove(app, &node.id, &id, &name).await {
                tracing::warn!("restoring {}: {e:#}", node.name);
            }
            continue;
        }
        // The node lists its own containers: secrets go only to servers the service was placed on
        // (a deploy in progress delivers them to new servers itself).
        if !placed_there(app, &s.id, &node.id)? {
            continue;
        }
        // Without them it would fail on the missing mounts. Stop here (a server that stopped
        // answering would make every container wait out the timeout, and the health checks of
        // every server with them), but start what already has its secrets.
        if let Err(e) = put_secrets(app, node, &name, s).await {
            tracing::warn!("restoring {} on {}: {e:#}", name, node.name);
            break;
        }
        if c.state != Some(bollard::models::ContainerSummaryStateEnum::RUNNING) {
            down.entry(s.id.clone()).or_default().push(id);
        }
    }
    // In the background: a rollout can hold the service's turn for minutes, and the health
    // checks of every server wait for this.
    for (sid, ids) in down {
        let (app, name) = (app.clone(), node.name.clone());
        tokio::spawn(async move {
            let started = start_again(&app, &sid, &ids).await;
            if started > 0 {
                tracing::info!("started {started} containers again on {name}");
                crate::proxy::reload(&app);
            }
        });
    }
    Ok(())
}

pub fn online(app: &App, node_id: &str) -> bool {
    if node_id == "local" {
        return true;
    }
    app.db.row("SELECT status = 'online' FROM nodes WHERE id = ?1", [node_id], |r| r.get(0)).ok().flatten().unwrap_or(false)
}

/// Remove a server from the mesh and the swarm.
pub async fn remove(app: &AppState, node_id: &str) -> Result<()> {
    let node = app.node(node_id).ok_or_else(|| anyhow!("no such server"))?;
    if node.local {
        bail!("the panel's own server cannot be removed");
    }
    let info: String = app.db.row("SELECT info FROM nodes WHERE id = ?1", [node_id], |r| r.get(0)).ok().flatten().unwrap_or_default();
    let swarm_node = serde_json::from_str::<Value>(&info).ok().and_then(|i| i["swarm_node"].as_str().map(String::from));
    let _ = agent(&node, reqwest::Method::POST, "/agent/leave", None).await;
    app.db.exec("DELETE FROM nodes WHERE id = ?1", [node_id])?;
    app.db.exec(
        "DELETE FROM state WHERE key IN (?1, ?2, ?3)",
        params![format!("nodekey:{node_id}"), format!("rescheduled:{node_id}"), format!("panelep:{node_id}")],
    )?;
    let _ = std::fs::remove_dir_all(app.paths.run.join("docker").join(node_id));
    set_peers(app)?;
    load(app)?;
    push_peers(app);
    if let Some(id) = swarm_node {
        let _ = app.docker.delete_node(&id, Some(bollard::query_parameters::DeleteNodeOptions { force: true })).await;
    }
    tracing::info!("removed server {}", node.name);
    crate::proxy::reload(app);
    Ok(())
}

/// Whether services keep data on this server (it cannot be emptied by moving them).
pub fn keeps_data(app: &App, node_id: &str) -> Result<bool> {
    Ok(app.db.row("SELECT COUNT(*) > 0 FROM state WHERE key LIKE 'pin:%' AND value = ?1", [node_id], |r| r.get(0))?.unwrap_or(false))
}

/// Servers being retired by this process, so a second request doesn't race the first.
static RETIRING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Being removed: takes no new work.
pub fn draining(app: &App, node_id: &str) -> bool {
    app.db.state::<String>(&format!("draining:{node_id}")).is_some()
}

/// The right to retire a server, held by one task at a time.
pub struct Retiring(String);

impl Retiring {
    /// None while another task retires it.
    pub fn claim(node_id: &str) -> Option<Self> {
        let mut retiring = util::lock(&RETIRING);
        if retiring.iter().any(|id| id == node_id) {
            return None;
        }
        retiring.push(node_id.to_string());
        Some(Retiring(node_id.to_string()))
    }
}

impl Drop for Retiring {
    fn drop(&mut self) {
        util::lock(&RETIRING).retain(|id| *id != self.0);
    }
}

/// Remove a server for good: move its services off, take it out of the mesh, then delete
/// (or, with `keep_machine`, just forget) the cloud machine Tugport created for it. The
/// `draining:` key holds the plan until it is done, so a restart (a reload's exec, say)
/// resumes it; a failure clears it and the server takes work again.
pub async fn retire(app: &AppState, claim: Retiring, keep_machine: bool) -> Result<()> {
    let node_id = claim.0.as_str();
    let key = format!("draining:{node_id}");
    let result = async {
        app.db.set_state(&key, if keep_machine { "keep" } else { "delete" })?;
        // Whatever its status: the moves go to other servers, and the containers of one that
        // doesn't answer are left behind (its services restarted elsewhere on their own).
        drain(app, node_id).await?;
        let machine = crate::cloud::machine_of(app, node_id);
        let exists = || app.db.row("SELECT 1 FROM nodes WHERE id = ?1", [node_id], |r| r.get::<_, i64>(0)).map(|r| r.is_some());
        // Its row, not its handle: one whose handle failed to load must not lose its machine
        // and keep its row (`remove` fails for it instead).
        let removed = if exists()? { remove(app, node_id).await } else { Ok(()) };
        // Once its row is gone no server claims the machine, even when `remove` failed after.
        if exists()? {
            return removed;
        }
        match machine {
            Some(m) if keep_machine => drop(app.db.exec("DELETE FROM cloud_servers WHERE id = ?1", [&m])?),
            Some(m) => {
                if let Err(e) = crate::cloud::destroy(app, &m).await {
                    // The server is gone already; the machine stays listed for deleting by hand.
                    crate::cloud::mark_failed(app, &m, &e)?;
                    return Err(e);
                }
            }
            None => {}
        }
        removed
    }
    .await;
    let _ = app.db.del_state(&key);
    result
}

/// Removals a restart cut off: each server and whether its machine is kept. A key left by a
/// version before 0.1.47 (a timestamp, from a removal that failed or was cut off) doesn't say
/// whether to keep the machine: it is cleared, and that server takes work again.
fn pending_retirements(app: &App) -> Result<Vec<(String, bool)>> {
    let keys: Vec<(String, String)> = app.db.rows("SELECT substr(key, 10), value FROM state WHERE key LIKE 'draining:%'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut out = vec![];
    for (id, plan) in keys {
        match plan.as_str() {
            "keep" | "delete" => out.push((id, plan == "keep")),
            _ => {
                tracing::warn!("server {id} was left draining by an earlier removal; it takes work again (remove it again if needed)");
                app.db.del_state(&format!("draining:{id}"))?;
            }
        }
    }
    Ok(out)
}

/// Finish the removals a restart cut off (after `deploy::resume_queued`, so the moves it
/// resumed count as under way).
pub fn resume_retirements(app: &AppState) -> Result<()> {
    for (id, keep_machine) in pending_retirements(app)? {
        let Some(claim) = Retiring::claim(&id) else { continue };
        tracing::info!("resuming the removal of server {id}");
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = retire(&app, claim, keep_machine).await {
                tracing::error!("removing server {id}: {e:#}");
            }
        });
    }
    Ok(())
}

/// Services placed on this server that can move, stopped and asleep ones too.
fn movable_there(app: &App, node_id: &str) -> Result<Vec<Service>> {
    let mut out = vec![];
    for s in store::services(app, None)? {
        if s.kind != "compose" && !is_pinned(&s) && placed_there(app, &s.id, node_id)? {
            out.push(s);
        }
    }
    Ok(out)
}

/// Empty a server before removing it (it is already marked draining, so nothing new goes
/// there): the replicas it runs move. Fails, keeping the server, when one can't move.
async fn drain(app: &AppState, node_id: &str) -> Result<()> {
    let started = std::time::Instant::now();
    // Deploys running before the drain may have picked this server without saying so yet (ones
    // that start later can't pick it).
    let before = app.deployer.running();
    let mut moved = std::collections::HashSet::new();
    let mut settled = None;
    loop {
        // Before the scan, so a deploy that finishes in between has written where it placed.
        let earlier = app.deployer.running().iter().any(|d| before.contains(d));
        let mut left = vec![];
        for s in movable_there(app, node_id)? {
            // A deploy under way (a move a restart resumed, a push) is awaited, not replaced:
            // another would cancel or supersede it.
            if app.deployer.busy(&s.id) {
                left.push(s.name);
            } else if moved.contains(&s.id) {
                bail!("{} could not move off the server; see its deploys", s.name);
            } else if stopped(app, &s.id) {
                // A deploy would start it: its containers are made again elsewhere, not started.
                if !move_stopped(app, &s, node_id).await.with_context(|| format!("{} could not move off the server", s.name))? {
                    left.push(s.name);
                }
            } else if redeploy(app, &s, "drain")? {
                moved.insert(s.id);
                left.push(s.name);
            }
        }
        if left.is_empty() && !earlier {
            // The moves are live, but each one's old version goes in the background, after the
            // rollout's drain; leaving now would leave it running on the server.
            let waited = settled.get_or_insert_with(std::time::Instant::now).elapsed();
            match left_behind(app, node_id, waited).await {
                Ok(names) if names.is_empty() => return Ok(()),
                Ok(names) => left = names,
                // A server whose Docker doesn't answer can still be removed; what runs there stays.
                Err(e) if waited > Duration::from_secs(120) => {
                    tracing::warn!("listing the containers of server {node_id}: {e:#}; removing it anyway");
                    return Ok(());
                }
                Err(e) => left.push(format!("its containers ({e:#})")),
            }
        } else {
            // A move still under way gets its old version's full drain once it is live.
            settled = None;
        }
        if started.elapsed() > Duration::from_secs(3600) {
            let what = if left.is_empty() { "deploys that started before the removal".to_string() } else { left.join(", ") };
            bail!("moving services off the server took too long (waiting for {what})");
        }
        // Old versions take seconds to go; the server's Docker needn't be asked 5 times a second.
        tokio::time::sleep(Duration::from_millis(if settled.is_some() { 2000 } else { 200 })).await;
    }
}

/// Move a stopped or asleep service off a server without starting it: the live version's
/// containers are created again, stopped, on other servers (as many as it should run), where a
/// start or a wake-up finds them, and the ones on this server go. False when it was started,
/// deployed or moved meanwhile (the drain looks at it again).
async fn move_stopped(app: &AppState, s: &Service, node_id: &str) -> Result<bool> {
    let live = runtime::live_deploy(app, &s.id).ok_or_else(|| anyhow!("it has no live version"))?;
    let image = runtime::live_image(app, &s.id).ok_or_else(|| anyhow!("its live version has no image"))?;
    let reps: Vec<runtime::Replica> = runtime::replicas(app, &s.id).await?.into_iter().filter(|r| r.deploy == live).collect();
    let (here, others): (Vec<_>, Vec<_>) = reps.iter().partition(|r| r.node == node_id);
    let existing: Vec<String> = others.iter().map(|r| r.node.clone()).collect();
    let missing = crate::autoscale::replicas(app, s).saturating_sub(existing.len() as u32);
    let targets = if missing > 0 { place(app, s, missing, &existing).await? } else { vec![] };
    let network = runtime::ensure_network(app, &s.project).await?;
    let img = runtime::image_info(app, &image).await?;
    // Before its turn: this can take minutes, and a wake-up waits for the turn.
    for node in &targets {
        ship_image(app, node, s, &image, &|_| {}).await?;
    }
    // A restore may hold the turn for hours: the drain looks at it again, and gives up after an hour.
    let Some(mut deadline) = crate::sleep::brief_turn(&s.id).await else { return Ok(false) };
    // Only stop-first rollouts take the turn: this checks again before writing where it runs, and that
    // the servers it goes to aren't being removed meanwhile (a removal waits only for deploys).
    let unchanged = || -> Result<bool> {
        Ok(stopped(app, &s.id)
            && !app.deployer.busy(&s.id)
            && runtime::live_deploy(app, &s.id).as_deref() == Some(live.as_str())
            && placed_there(app, &s.id, node_id)?
            && targets.iter().all(|n| online(app, &n.id) && !draining(app, &n.id)))
    };
    let ids = |reps: &[runtime::Replica]| reps.iter().filter(|r| r.deploy == live).map(|r| r.id.clone()).collect::<HashSet<_>>();
    // Started and scaled, or moved by another removal, while the image travelled.
    if !unchanged()? || ids(&runtime::replicas(app, &s.id).await?) != ids(&reps) {
        return Ok(false);
    }
    let mut next = reps.iter().map(|r| r.replica).max().unwrap_or(0);
    let mut created: Vec<(String, String, String)> = vec![];
    for node in &targets {
        next += 1;
        match runtime::create_replica(app, node, s, &live, next, &image, &img, &network, false).await {
            Ok(id) => created.push((node.id.clone(), id, runtime::container_name(s, &live, next))),
            Err(e) => {
                for (node, id, name) in &created {
                    let _ = runtime::remove(app, node, id, name).await;
                }
                return Err(e);
            }
        }
    }
    let key = format!("nodes:{}", s.id);
    if !unchanged()? {
        for (node, id, name) in &created {
            let _ = runtime::remove(app, node, id, name).await;
        }
        return Ok(false);
    }
    // Servers it was placed on that didn't answer the listing keep their replicas.
    let placed = app.db.get_state(&key)?.unwrap_or_default();
    let nodes: std::collections::BTreeSet<&str> =
        placed.split(',').filter(|n| !n.is_empty() && *n != node_id).chain(existing.iter().map(String::as_str)).chain(targets.iter().map(|n| n.id.as_str())).collect();
    app.db.set_state(&key, &nodes.into_iter().collect::<Vec<_>>().join(","))?;
    // A wake-up cut short leaves its deadline, which would skip starting the new containers.
    *deadline = None;
    tracing::info!("moved {}/{} off server {node_id} without starting it", s.project, s.name);
    // A failure leaves them to `left_behind`, as the old version of a move.
    for r in here {
        if let Err(e) = runtime::stop_and_remove(app, r, 30).await {
            tracing::warn!("removing {} from server {node_id}: {e:#}", r.name);
        }
    }
    Ok(true)
}

/// Containers still on a server being emptied of services that moved off it (a move removes
/// its old version in the background, and a restart loses that task). Once `waited` passes
/// the rollout's drain (at most 10 minutes) and the old version's stop, they are removed here.
/// Empty when the server doesn't answer: its containers stay behind.
async fn left_behind(app: &AppState, node_id: &str, waited: Duration) -> Result<Vec<String>> {
    let Some(node) = app.node(node_id).filter(|n| online(app, &n.id)) else { return Ok(vec![]) };
    let opts = ListContainersOptions { all: true, filters: Some(runtime::managed()), ..Default::default() };
    let list = node.docker.list_containers(Some(opts)).await?;
    let services: HashMap<String, Service> = store::services(app, None)?.into_iter().map(|s| (s.id.clone(), s)).collect();
    let mut left = vec![];
    for c in list {
        let Some(s) = c.labels.as_ref().and_then(|l| services.get(l.get(runtime::L_SERVICE)?)) else { continue };
        if !moved_off(&c, s, placed_there(app, &s.id, node_id)?) {
            continue;
        }
        let name = runtime::listed_name(c.names);
        // A deploy under way may still start it again (a stop-first rollout that failed).
        if let Some(id) = &c.id
            && waited > Duration::from_secs(u64::from(s.spec.rollout.drain_s.min(600)) + 60)
            && !app.deployer.busy(&s.id)
        {
            tracing::info!("removing {name}, left on {} by a move", node.name);
            match runtime::stop(app, node_id, id, 30).await {
                // Stopped, it no longer gets in the way even if Docker won't delete it.
                Ok(()) => {
                    if let Err(e) = runtime::remove(app, node_id, id, &name).await {
                        tracing::warn!("{name} is stopped on {} but stays: {e:#}", node.name);
                    }
                    continue;
                }
                Err(e) => tracing::warn!("stopping {name} on {}: {e:#}", node.name),
            }
        }
        left.push(name);
    }
    Ok(left)
}

/// A container of a service that moved off this server: the version the move replaced, running
/// or not (a stop-first rollout stopped it already; one that crashes may restart).
fn moved_off(c: &bollard::models::ContainerSummary, s: &Service, placed_there: bool) -> bool {
    let compose = c.labels.as_ref().is_some_and(|l| l.contains_key("com.docker.compose.project"));
    !compose && s.kind != "compose" && !is_pinned(s) && !placed_there
}

/// Nodes a service may run on, honoring its placement rules.
pub fn eligible(app: &App, placement: &crate::model::Placement) -> Vec<Arc<NodeHandle>> {
    app.all_nodes()
        .into_iter()
        .filter(|n| online(app, &n.id))
        .filter(|n| !draining(app, &n.id))
        .filter(|n| placement.node.as_ref().is_none_or(|want| *want == n.id || *want == n.name))
        .filter(|n| placement.region.as_ref().is_none_or(|r| n.region.as_ref() == Some(r)))
        .filter(|n| placement.labels.iter().all(|(k, v)| n.labels.get(k) == Some(v)))
        .collect()
}

/// Services whose data or host ports live on one server stay there.
fn is_pinned(s: &Service) -> bool {
    s.kind == "database"
        || s.spec.host_network
        || s.spec.docker_socket
        || !s.spec.ports.is_empty()
        || s.spec.mounts.iter().any(|m| !matches!(m, Mount::File { .. }))
}

/// Servers for `n` more replicas (next to ones running on `existing` servers): pinned
/// services stay where their data is, the others spread out, then go to the least busy.
pub async fn place(app: &App, s: &Service, n: u32, existing: &[String]) -> Result<Vec<Arc<NodeHandle>>> {
    let candidates = eligible(app, &s.spec.placement);
    if candidates.is_empty() {
        bail!("no online server matches this service's placement");
    }
    if is_pinned(s) {
        let key = format!("pin:{}", s.id);
        let pinned = app.db.get_state(&key)?.and_then(|id| app.node(&id));
        let node = match pinned {
            Some(p) if candidates.iter().any(|c| c.id == p.id) => p,
            Some(p) if s.spec.placement == Default::default() => bail!("{} keeps its data on {}, which is offline", s.name, p.name),
            _ => candidates.iter().find(|c| c.local).or(candidates.first()).cloned().ok_or_else(|| anyhow!("no server"))?,
        };
        app.db.set_state(&key, &node.id)?;
        return Ok(vec![node; n as usize]);
    }
    // Spread replicas over as many servers as possible, then prefer the least busy.
    let filters = runtime::managed();
    let mut slots = vec![];
    for c in candidates {
        let busy = c.docker.list_containers(Some(ListContainersOptions { filters: Some(filters.clone()), ..Default::default() })).await.map(|l| l.len()).unwrap_or(usize::MAX / 2);
        let mine = existing.iter().filter(|id| **id == c.id).count();
        slots.push((c, mine, busy));
    }
    let mut out = vec![];
    for _ in 0..n {
        let Some(best) = slots.iter_mut().min_by_key(|(_, mine, busy)| (*mine, *busy)) else { break };
        best.1 += 1;
        best.2 += 1;
        out.push(best.0.clone());
    }
    Ok(out)
}

/// Make `image` available on a server: pulled there when it comes from a registry,
/// otherwise streamed from the panel's Docker.
pub async fn ship_image(app: &App, node: &NodeHandle, s: &Service, image: &str, log: &(dyn Fn(&str) + Sync)) -> Result<()> {
    if node.local || node.docker.inspect_image(image).await.is_ok() {
        return Ok(());
    }
    if matches!(s.spec.source, Source::Image { .. }) {
        log(&format!("Pulling {image} on {}", node.name));
        return runtime::pull_on(app, &node.docker, image, log).await;
    }
    log(&format!("Sending the image to {}", node.name));
    // Built images travel panel -> node as a streamed save/load over the mesh Docker channel,
    // which the panel's IP and the agent key already gate. There is no shared registry for a
    // compromised server to enumerate or pull other projects' images from. The tar carries the
    // repo:tag, so the node ends up with the same image name, ready to run.
    use futures_util::StreamExt;
    let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(16);
    let (panel, image_name) = (crate::runtime::slow(app.docker.clone()), image.to_string());
    let feeder = tokio::spawn(async move {
        let mut export = panel.export_image(&image_name);
        while let Some(chunk) = export.next().await {
            // An error (or a dropped receiver) stops the feed; the half-written tar then makes
            // `load` on the node fail, rather than loading a truncated image.
            if tx.send(chunk?).await.is_err() {
                break;
            }
        }
        anyhow::Ok(())
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) });
    let mut load = crate::runtime::slow(node.docker.clone()).import_image_stream(bollard::query_parameters::ImportImageOptions::default(), body, None);
    let mut load_err = None;
    while let Some(item) = load.next().await {
        if let Err(e) = item {
            load_err = Some(anyhow::Error::from(e));
        }
    }
    feeder.await.context("the image transfer task failed")?.with_context(|| format!("reading {image} to send to {}", node.name))?;
    if let Some(e) = load_err {
        return Err(e.context(format!("loading {image} on {}", node.name)));
    }
    if node.docker.inspect_image(image).await.is_err() {
        bail!("{} did not load {image}", node.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{join_secret, runtime, util};
    use serde_json::{Value, json};
    use crate::app::App;
    use crate::model::Placement;

    #[test]
    fn a_restart_finds_the_removals_it_cut_off() {
        let app = App::test();
        for (node, plan) in [("a", "keep"), ("b", "delete"), ("c", "1764000000")] {
            app.db.set_state(&format!("draining:{node}"), plan).unwrap();
        }
        let mut pending = super::pending_retirements(&app).unwrap();
        pending.sort();
        assert_eq!(pending, [("a".to_string(), true), ("b".to_string(), false)]);
        assert!(super::draining(&app, "a") && !super::draining(&app, "c"), "an old version's key never deletes a machine");
        let claim = super::Retiring::claim("a").unwrap();
        assert!(super::Retiring::claim("a").is_none(), "one retirement at a time");
        drop(claim);
        assert!(super::Retiring::claim("a").is_some());
    }

    /// A server whose handle never loaded: the removal fails without deleting its machine, and
    /// leaves the server as it was, ready to try again.
    #[tokio::test]
    async fn a_failed_removal_keeps_the_machine_and_takes_work_again() {
        let app = App::test();
        app.db.exec("INSERT INTO nodes (id, name, status, created_at) VALUES ('n1', 'w1', 'offline', 0)", []).unwrap();
        app.db.exec("INSERT INTO cloud_servers (id, account_id, name, region, size, node_id, status, created_at) VALUES ('m', 'a', 'w1', 'r', 's', 'n1', 'joined', 0)", []).unwrap();
        let claim = super::Retiring::claim("n1").unwrap();
        assert!(super::retire(&app, claim, false).await.is_err());
        assert!(!super::draining(&app, "n1"), "it takes work again");
        assert!(super::Retiring::claim("n1").is_some(), "it can be removed again");
        assert_eq!(crate::cloud::machine_of(&app, "n1").as_deref(), Some("m"), "its machine stays");
    }

    /// A server that missed a health check is still emptied, and a move that fails stops the
    /// removal before its machine goes.
    #[tokio::test]
    async fn a_failed_move_keeps_the_machine() {
        let app = App::test();
        app.db.exec("INSERT INTO nodes (id, name, status, created_at) VALUES ('n3', 'w1', 'unreachable', 0)", []).unwrap();
        app.db.exec("INSERT INTO cloud_servers (id, account_id, name, region, size, node_id, status, created_at) VALUES ('m', 'a', 'w1', 'r', 's', 'n3', 'joined', 0)", []).unwrap();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'web', 'app', '{}', 0, 0)", []).unwrap();
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES ('d', 's', 'live', 'push', 'web:1', 0)", []).unwrap();
        app.db.set_state("live:s", "d").unwrap();
        app.db.set_state("nodes:s", "n3").unwrap();
        // The move ends without moving it, whether its deploy fails (no Docker answers here)
        // or waits for a reload another test started.
        let ended = {
            let app = app.clone();
            tokio::spawn(async move {
                loop {
                    if app.db.row("SELECT 1 FROM deploys WHERE trigger = 'drain'", [], |r| r.get::<_, i64>(0)).unwrap().is_some() {
                        app.deployer.set_busy("s", false);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
        };
        let claim = super::Retiring::claim("n3").unwrap();
        let e = tokio::time::timeout(std::time::Duration::from_secs(60), super::retire(&app, claim, false)).await.unwrap().unwrap_err();
        ended.abort();
        assert!(format!("{e:#}").contains("could not move"), "{e:#}");
        let moves: i64 = app.db.row("SELECT COUNT(*) FROM deploys WHERE trigger = 'drain'", [], |r| r.get(0)).unwrap().unwrap();
        assert_eq!(moves, 1, "the unreachable server was drained, once");
        assert!(!super::draining(&app, "n3"), "it takes work again");
        assert_eq!(crate::cloud::machine_of(&app, "n3").as_deref(), Some("m"), "its machine stays");
    }

    /// A move a restart resumed is awaited, not replaced by another deploy (which would cancel
    /// or supersede it).
    #[tokio::test]
    async fn drain_waits_for_a_deploy_under_way() {
        let app = App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'web', 'app', '{}', 0, 0)", []).unwrap();
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES ('d', 's', 'live', 'push', 'web:1', 0)", []).unwrap();
        app.db.set_state("live:s", "d").unwrap();
        app.db.set_state("nodes:s", "n1").unwrap();
        app.deployer.set_busy("s", true);
        let moved = {
            let app = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                app.db.set_state("nodes:s", "n2").unwrap();
                app.deployer.set_busy("s", false);
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), super::drain(&app, "n1")).await.unwrap().unwrap();
        assert!(moved.is_finished(), "the drain waited for the move");
        let deploys: i64 = app.db.row("SELECT COUNT(*) FROM deploys", [], |r| r.get(0)).unwrap().unwrap();
        assert_eq!(deploys, 1, "no second deploy");
    }

    /// A stopped service on the server is moved, not left there, and not by a deploy (which
    /// would start it): one that can't move (here, its server's Docker doesn't answer) keeps
    /// the server.
    #[tokio::test]
    async fn a_stopped_service_is_moved_without_a_deploy() {
        let app = App::test();
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'web', 'app', '{}', 0, 0)", []).unwrap();
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES ('d', 's', 'live', 'push', 'web:1', 0)", []).unwrap();
        app.db.set_state("live:s", "d").unwrap();
        app.db.set_state("nodes:s", "n1").unwrap();
        app.db.set_state("stopped:s", "1").unwrap();
        let e = tokio::time::timeout(std::time::Duration::from_secs(5), super::drain(&app, "n1")).await.unwrap().unwrap_err();
        assert!(format!("{e:#}").contains("web could not move off"), "{e:#}");
        let deploys: i64 = app.db.row("SELECT COUNT(*) FROM deploys", [], |r| r.get(0)).unwrap().unwrap();
        assert_eq!(deploys, 1, "no deploy");
        assert_eq!(app.db.get_state("nodes:s").unwrap().as_deref(), Some("n1"), "still placed there");
    }

    /// A test restore's copy is on no network, even with servers in a mesh or the service on the host's network;
    /// a deploy's replica is on its own.
    #[tokio::test]
    async fn a_restore_copy_has_no_network() {
        use std::sync::{Arc, Mutex};
        let bodies = Arc::new(Mutex::new(vec![]));
        let seen = bodies.clone();
        let api = axum::Router::new().fallback(move |uri: axum::http::Uri, body: String| {
            let seen = seen.clone();
            async move {
                if uri.path().ends_with("/containers/create") {
                    crate::util::lock(&seen).push(serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default());
                }
                axum::Json(serde_json::json!({ "Id": "c1", "Warnings": [] }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, api).await });
        let docker = bollard::Docker::connect_with_http(&format!("http://{addr}"), 5, bollard::API_DEFAULT_VERSION).unwrap();
        let app = App::test();
        std::fs::create_dir_all(app.paths.run.join("secrets")).unwrap();
        app.db.set_state("mesh", "{}").unwrap();
        let node = super::NodeHandle { id: "local".into(), name: "local".into(), mesh_ip: None, local: true, ingress: true, docker, secret: None, region: None, labels: Default::default() };
        let s = crate::store::Service { kind: "database".into(), spec: serde_json::from_str(r#"{"source":{"type":"image","image":"postgres:17"},"host_network":true,"health":{"kind":"command","command":"pg_isready"}}"#).unwrap(), id: "s".into(), project_id: "p".into(), project: "shop".into(), name: "db".into(), created_at: 0, updated_at: 0 };
        let img = runtime::ImageInfo { entrypoint: vec![], cmd: vec!["postgres".into()], has_healthcheck: false, exposed: vec![] };
        let mut bridged = s.clone();
        bridged.spec.host_network = false;
        runtime::create_replica(&app, &node, &s, runtime::RESTORE_TEST, 1, "postgres:17", &img, "none", false).await.unwrap();
        runtime::create_replica(&app, &node, &bridged, runtime::RESTORE_TEST, 1, "postgres:17", &img, "none", false).await.unwrap();
        runtime::create_replica(&app, &node, &bridged, "d1", 1, "postgres:17", &img, "tpm-shop", false).await.unwrap();
        let bodies = crate::util::lock(&bodies).clone();
        for copy in &bodies[..2] {
            assert_eq!(copy["HostConfig"]["NetworkMode"], "none");
            assert!(copy["NetworkingConfig"].is_null() && copy["HostConfig"]["ExtraHosts"].is_null(), "{copy}");
            // Checked by Docker running its command, not by a probe that would need an address.
            assert_eq!(copy["Healthcheck"]["Test"][0], "CMD", "{copy}");
        }
        let live = &bodies[2];
        assert_eq!(live["HostConfig"]["NetworkMode"], "tp-ingress");
        assert!(live["NetworkingConfig"]["EndpointsConfig"]["tpm-shop"].is_object(), "{live}");
    }

    /// A fake Docker holding `containers`, which it lists (GET /containers/json), creates
    /// (as "created") and removes. It records "create"/"start"/"stop"/"remove" with the container.
    async fn fake_docker(containers: Vec<serde_json::Value>, actions: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> bollard::Docker {
        use axum::http::{Method, Uri};
        let held = std::sync::Arc::new(std::sync::Mutex::new(containers));
        let api = axum::Router::new().fallback(move |method: Method, uri: Uri, body: String| {
            let (held, actions) = (held.clone(), actions.clone());
            async move {
                let path = uri.path().to_string();
                let last = path.rsplit('/').next().unwrap_or_default().to_string();
                let mut held = util::lock(&held);
                let reply = match (method, last.as_str()) {
                    (Method::GET, "json") if path.ends_with("/containers/json") => json!(*held),
                    (Method::GET, _) if path.contains("/images/") => json!({ "Id": "sha256:1", "Config": { "Cmd": ["serve"] } }),
                    (Method::GET, _) => json!({ "Id": "x", "Name": "x", "State": { "Running": false } }),
                    (Method::POST, "create") => {
                        let body: Value = serde_json::from_str(&body).unwrap_or_default();
                        let id = format!("new{}", held.len());
                        util::lock(&actions).push(format!("create {id}"));
                        held.push(json!({ "Id": id, "Names": ["/new"], "State": "created", "Created": 1, "Labels": body["Labels"] }));
                        json!({ "Id": id, "Warnings": [] })
                    }
                    (Method::POST, action) => {
                        let c = path.rsplit('/').nth(1).unwrap_or_default();
                        util::lock(&actions).push(format!("{action} {c}"));
                        Value::Null
                    }
                    (Method::DELETE, c) => {
                        // Leftovers are removed by name before a create: only listed ones count.
                        if held.iter().any(|h| h["Id"] == c) {
                            util::lock(&actions).push(format!("remove {c}"));
                            held.retain(|h| h["Id"] != c);
                        }
                        Value::Null
                    }
                    _ => Value::Null,
                };
                axum::Json(reply)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, api).await });
        bollard::Docker::connect_with_http(&format!("http://{addr}"), 5, bollard::API_DEFAULT_VERSION).unwrap()
    }

    /// An asleep service on a server being removed gets its container made again on the other
    /// server, not started, and the old one goes; a wake-up then finds it there.
    #[tokio::test]
    async fn an_asleep_service_moves_without_starting() {
        let (here, there) = (std::sync::Arc::new(std::sync::Mutex::new(vec![])), std::sync::Arc::new(std::sync::Mutex::new(vec![])));
        let panel_docker = fake_docker(vec![], here.clone()).await;
        let app = {
            let test = App::test();
            let (paths, dir) = (test.paths.clone(), test.paths.data.parent().unwrap().to_path_buf());
            std::fs::create_dir_all(paths.run.join("secrets")).unwrap();
            App::new(paths.clone(), crate::db::Db::open(&paths.db()).unwrap(), crate::crypto::Keyring::new(&[7; 32]), panel_docker.clone(), crate::logs::SelfLog::new(dir.join("self")), 1).unwrap()
        };
        app.db.exec("INSERT INTO projects (id, name, created_at) VALUES ('p', 'shop', 0)", []).unwrap();
        app.db.exec("INSERT INTO services (id, project_id, name, kind, spec, created_at, updated_at) VALUES ('s', 'p', 'web', 'app', '{}', 0, 0)", []).unwrap();
        app.db.exec("INSERT INTO deploys (id, service_id, status, trigger, image, created_at) VALUES ('d', 's', 'live', 'push', 'web:1', 0)", []).unwrap();
        app.db.exec("INSERT INTO nodes (id, name, status, created_at) VALUES ('n1', 'w1', 'online', 0)", []).unwrap();
        app.db.set_state("live:s", "d").unwrap();
        app.db.set_state("nodes:s", "n1").unwrap();
        app.db.set_state("asleep:s", "0").unwrap();
        app.db.set_state("draining:n1", "delete").unwrap();
        let old = json!({ "Id": "old", "Names": ["/web-1"], "State": "exited", "Created": 0, "Labels": { "tugport.managed": "true", "tugport.service": "s", "tugport.deploy": "d", "tugport.replica": "1" } });
        let handle = |id: &str, local: bool, docker| {
            std::sync::Arc::new(super::NodeHandle { id: id.into(), name: id.into(), mesh_ip: None, local, ingress: local, docker, secret: None, region: None, labels: Default::default() })
        };
        let (panel, server) = (handle("local", true, panel_docker), handle("n1", false, fake_docker(vec![old], there.clone()).await));
        util::write(&app.nodes.0).extend([("local".to_string(), panel), ("n1".to_string(), server)]);
        tokio::time::timeout(std::time::Duration::from_secs(10), super::drain(&app, "n1")).await.unwrap().unwrap();
        assert_eq!(util::lock(&here).clone(), ["create new0"], "made again on the panel, not started");
        assert_eq!(util::lock(&there).clone(), ["stop old", "remove old"]);
        assert_eq!(app.db.get_state("nodes:s").unwrap().as_deref(), Some("local"));
        assert!(super::stopped(&app, "s"), "still asleep");
        let deploys: i64 = app.db.row("SELECT COUNT(*) FROM deploys", [], |r| r.get(0)).unwrap().unwrap();
        assert_eq!(deploys, 1, "no deploy");
        let s = crate::store::service(&app, "s").unwrap().unwrap();
        assert_eq!(runtime::current(&app, &s).await.unwrap().iter().map(|r| r.node.as_str()).collect::<Vec<_>>(), ["local"], "a wake-up finds it");
    }

    /// The containers a removal waits for: a moved service's old version, not what stays on the
    /// server.
    #[test]
    fn a_moves_old_version_is_left_behind() {
        use bollard::models::{ContainerSummary, ContainerSummaryStateEnum::*};
        let service = |kind: &str, spec: &str| crate::store::Service { kind: kind.into(), spec: serde_json::from_str(spec).unwrap(), id: "s".into(), project_id: "p".into(), project: "shop".into(), name: "web".into(), created_at: 0, updated_at: 0 };
        let container = |state, compose: bool| ContainerSummary {
            state: Some(state),
            labels: Some(if compose { [("com.docker.compose.project".to_string(), "x".to_string())].into() } else { Default::default() }),
            ..Default::default()
        };
        let app = service("app", "{}");
        assert!(super::moved_off(&container(RUNNING, false), &app, false), "the old version of a move");
        assert!(!super::moved_off(&container(RUNNING, false), &app, true), "still placed there");
        assert!(super::moved_off(&container(EXITED, false), &app, false), "stopped by a stop-first rollout");
        assert!(!super::moved_off(&container(RUNNING, true), &app, false), "a compose container");
        assert!(!super::moved_off(&container(RUNNING, false), &service("database", "{}"), false), "keeps its data there");
        assert!(!super::moved_off(&container(RUNNING, false), &service("app", r#"{"ports":[{"host":8080,"container":80}]}"#), false), "holds a host port");
    }

    #[test]
    fn broken_swarm_is_reported() {
        use super::swarm_issue;
        use bollard::models::LocalNodeState::*;
        use std::time::Duration;
        let fresh = Duration::ZERO;
        // The panel after a reboot: the manager could not bind its mesh address.
        let e = swarm_issue(Some(ERROR), Some("listen tcp 10.99.0.1:2377: bind: cannot assign requested address"), fresh).unwrap();
        assert!(e.contains("10.99.0.1:2377") && e.contains("systemctl restart docker"));
        assert!(swarm_issue(Some(ERROR), Some(" "), fresh).unwrap().starts_with("Swarm mode failed on this server, so"));
        // A worker joining for the first time is pending for a moment; stuck is reported.
        assert_eq!(swarm_issue(Some(PENDING), None, Duration::from_secs(119)), None);
        let p = swarm_issue(Some(PENDING), None, Duration::from_secs(300)).unwrap();
        assert!(p.contains("for 5 minutes") && p.contains("panel's server is up") && p.contains("systemctl restart docker"));
        for ok in [ACTIVE, INACTIVE, LOCKED, EMPTY] {
            assert_eq!(swarm_issue(Some(ok), None, Duration::from_secs(300)), None);
        }
        assert_eq!(swarm_issue(None, None, fresh), None);
    }

    #[test]
    fn mesh_up_without_a_mesh_does_nothing() {
        let dir = crate::testdir::dir().join(format!("tugport-meshup-{}", std::process::id()));
        let paths = crate::paths::Paths { etc: dir.join("etc"), data: dir.join("data"), run: dir.join("run") };
        std::fs::create_dir_all(&paths.etc).unwrap();
        std::fs::create_dir_all(&paths.data).unwrap();
        // Nothing saved: a fresh or single-server install.
        assert!(!super::mesh_up(&paths).unwrap());
        assert!(!crate::agent::mesh_up(&paths).unwrap());
        // A panel database with the mesh on but no key (it never came up here), then without the mesh.
        let db = crate::db::Db::open(&paths.db()).unwrap();
        db.set_state("mesh", "sealed").unwrap();
        assert!(!super::mesh_up(&paths).unwrap());
        db.conn().execute("DELETE FROM state WHERE key = 'mesh'", []).unwrap();
        drop(db);
        std::fs::write(paths.etc.join("wg.key"), "key").unwrap();
        assert!(!super::mesh_up(&paths).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn endpoints_prefer_what_can_be_reached() {
        use super::reachable_endpoint;
        let ip = |s: &str| Some(s.parse().unwrap());
        // EC2: the machine only knows its private address; we saw its public one.
        assert_eq!(reachable_endpoint(Some("172.31.5.9:51820"), ip("3.120.1.2")).as_deref(), Some("3.120.1.2:51820"));
        // A server with a public address keeps it.
        assert_eq!(reachable_endpoint(Some("95.216.1.2:51820"), ip("95.216.1.2")).as_deref(), Some("95.216.1.2:51820"));
        // Both private (one LAN or one VPC): keep what it said.
        assert_eq!(reachable_endpoint(Some("172.17.0.8:51820"), ip("172.17.0.8")).as_deref(), Some("172.17.0.8:51820"));
        assert_eq!(reachable_endpoint(None, ip("10.0.0.2")), None);
        assert_eq!(reachable_endpoint(None, ip("::ffff:3.120.1.2")).as_deref(), Some("3.120.1.2:51820"));
    }

    #[test]
    fn hostnames_become_server_names() {
        use super::server_name;
        assert_eq!(server_name("Web-01.Example.com").as_deref(), Some("web-01-example-com"));
        assert_eq!(server_name("1box").as_deref(), Some("server-1box"));
        assert_eq!(server_name("--").as_deref(), None);
        assert!(server_name("Web-01.Example.com").is_some_and(|n| crate::util::valid_name(&n)));
    }

    #[test]
    fn joins_never_reveal_the_token() {
        let token = "secret-token";
        let id = hex::encode(join_secret(token, "id"));
        assert!(!id.contains(token) && id.len() == 64);
        // A proof only fits the WireGuard key it was made for.
        let proof = join_secret(token, "proof:KEY-A");
        assert_ne!(proof, join_secret(token, "proof:KEY-B"));
        assert_ne!(proof, join_secret("other-token", "proof:KEY-A"));
        // Only the token holder opens the panel's answer.
        let sealed = crate::crypto::Keyring::new(&join_secret(token, "response")).seal_str("join", "{}").unwrap();
        assert!(crate::crypto::Keyring::new(&join_secret(token, "response")).open_str("join", &sealed).is_ok());
        assert!(crate::crypto::Keyring::new(&join_secret("other-token", "response")).open_str("join", &sealed).is_err());
    }

    #[test]
    fn placement_rules_match() {
        let p = Placement { node: None, region: Some("eu".into()), labels: [("gpu".to_string(), "yes".to_string())].into() };
        let labels: std::collections::BTreeMap<String, String> = [("gpu".to_string(), "yes".to_string())].into();
        assert!(p.labels.iter().all(|(k, v)| labels.get(k) == Some(v)));
        assert_eq!(p.region.as_deref(), Some("eu"));
    }
}
