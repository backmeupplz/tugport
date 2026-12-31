mod acme;
mod agent;
mod alerts;
mod autoscale;
mod api;
mod app;
mod auth;
mod autoupdate;
mod backup;
mod builder;
mod cleanup;
mod cli;
mod cloud;
mod compose;
mod crypto;
mod databases;
mod db;
mod deploy;
mod feedback;
mod git;
mod handoff;
mod install;
mod logs;
mod mcp;
mod mesh;
mod metrics;
mod migrate;
mod model;
mod nodes;
mod notify;
mod paths;
mod proc;
mod proxy;
mod registry;
mod replicas;
mod requests;
mod runtime;
mod secrets;
mod shim;
mod sleep;
mod store;
#[cfg(test)]
mod testdir;
mod tools;
mod tunnel;
mod updates;
mod util;
mod web;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const COMMIT: &str = match option_env!("TUGPORT_COMMIT") {
    Some(c) => c,
    None => "dev",
};

#[derive(Parser)]
#[command(name = "tugport", version, about = "Deploy your apps and watch your server from one binary")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Print raw JSON (for scripts and agents).
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the panel, proxy and deploy engine.
    Server,
    /// Run on a server added to a panel (started by its systemd unit).
    Node,
    /// Print a one-time link for creating the owner account.
    SetupLink,
    /// Give a person a new random password and print it, for an owner who is locked out.
    ResetPassword {
        /// The name or email they sign in with.
        name: String,
    },
    /// Restore the master key from its recovery key after a reinstall. Without KEY it is read
    /// from standard input, which keeps it out of the shell history.
    Recover { key: Option<String> },
    /// Print the version.
    Version,
    /// Email feedback to Tugport's developers: opens your mail app with the version and system filled in.
    Feedback,
    /// Bring the private network between servers up from its saved key and address
    /// (Docker runs this before it starts; it does nothing without one).
    MeshUp,
    /// Set this server up (run by the one-line installer).
    Install(install::InstallArgs),
    /// Move an Easypanel or Coolify server into Tugport.
    Migrate {
        #[command(subcommand)]
        cmd: migrate::Command,
    },
    #[command(flatten)]
    Client(cli::Client),
}

fn main() -> Result<()> {
    // Containers start through this binary mounted as /run/tugport/init.
    if shim::invoked_as_init() {
        shim::run(std::env::args().skip(1).collect());
    }
    // One TLS provider for every command that talks HTTPS (panel, node, client, joins).
    // Required: rustls has both ring and aws-lc-rs (the proxy's post-quantum TLS), so without it builder() calls in
    // hyper-rustls/instant-acme panic.
    #[allow(deprecated, reason = "ring has no post-quantum groups; only the proxy's hosted-site TLS needs them, and it uses aws-lc-rs")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Version => {
            println!("tugport {VERSION} ({COMMIT})");
            Ok(())
        }
        Cmd::Feedback => {
            feedback::run();
            Ok(())
        }
        Cmd::Install(args) => install::install(args),
        Cmd::MeshUp => {
            let paths = paths::Paths::from_env();
            if agent::mesh_up(&paths)? || nodes::mesh_up(&paths)? {
                println!("{} is up.", mesh::IFACE);
            } else {
                println!("This server has no mesh.");
            }
            Ok(())
        }
        Cmd::Recover { key } => {
            let paths = paths::Paths::from_env();
            let key = match key {
                Some(k) => zeroize::Zeroizing::new(k),
                None => {
                    eprint!("Recovery key: ");
                    let mut line = zeroize::Zeroizing::new(String::new());
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            crypto::restore_master(&paths.etc, &key)?;
            println!("Master key restored to {}", paths.etc.display());
            Ok(())
        }
        Cmd::SetupLink => {
            let paths = paths::Paths::from_env();
            let db = db::Db::open(&paths.db())?;
            match setup_link(&db)? {
                Some(link) => println!("Open {link} to create the owner account."),
                None => println!("Setup is already done."),
            }
            Ok(())
        }
        Cmd::ResetPassword { name } => {
            let db = db::Db::open(&paths::Paths::from_env().db())?;
            let r = api::access::reset_password(&db, &name)?;
            println!("The new password for {} is {}", r.name, r.password);
            println!("Every earlier session is signed out. Sign in, then pick your own password in the account menu.");
            if r.totp {
                println!("Two-factor sign-in is still on, so signing in also asks for a code.");
            }
            Ok(())
        }
        Cmd::Server => tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve()),
        Cmd::Node => tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(agent::run()),
        Cmd::Migrate { cmd } => migrate::main(cmd),
        Cmd::Client(c) => {
            let code = block_on(cli::run(c, cli.json))??;
            std::process::exit(code);
        }
    }
}

/// Run a future to completion on a single-threaded runtime (one-shot commands).
pub fn block_on<F: std::future::Future>(f: F) -> Result<F::Output> {
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(f))
}

/// Fresh one-time setup link, or None once an owner exists.
pub fn setup_link(db: &db::Db) -> Result<Option<String>> {
    if db.row("SELECT 1 FROM users LIMIT 1", [], |_| Ok(()))?.is_some() {
        return Ok(None);
    }
    let token = util::token(32);
    db.set_state("setup_token", &util::sha256_hex(&token))?;
    let host = public_address().unwrap_or_else(|| "localhost".into());
    Ok(Some(format!("http://{host}:8484/setup#{token}")))
}

/// The address this server sends from (on clouds with 1:1 NAT, like EC2, a private one).
pub fn public_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:80").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

/// The address the internet reaches this server at: its own when that is public,
/// otherwise what Cloudflare's trace endpoint sees (asked once, for links and joins).
pub fn public_address() -> Option<String> {
    static FOUND: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let own = public_ip()?;
            let private = own.parse().is_ok_and(nodes::local_only);
            if !private {
                return Some(own);
            }
            let trace = proc::run_sync(std::process::Command::new("curl").args(["-s", "--max-time", "3", "https://1.1.1.1/cdn-cgi/trace"])).unwrap_or_default();
            let seen = trace.lines().find_map(|l| l.strip_prefix("ip=")).map(str::trim).filter(|ip| ip.parse::<std::net::IpAddr>().is_ok());
            Some(seen.map_or(own, String::from))
        })
        .clone()
}

/// Containers mount a static copy of this binary as their init. `TUGPORT_INIT` overrides
/// the source (development builds link glibc and cannot run in every image).
pub fn install_init_binary(app: &app::App) -> Result<()> {
    let src = match std::env::var_os("TUGPORT_INIT") {
        Some(p) => std::path::PathBuf::from(p),
        None => std::env::current_exe()?,
    };
    let dest = app.paths.init_binary();
    let same = std::fs::read(&dest).ok().is_some_and(|d| std::fs::read(&src).ok().is_some_and(|s| s == d));
    if !same {
        let tmp = dest.with_extension("new");
        std::fs::copy(&src, &tmp).with_context(|| format!("copying {} to {}", src.display(), tmp.display()))?;
        paths::restrict(&tmp, 0o755)?;
        std::fs::rename(&tmp, &dest)?;
    }
    Ok(())
}

async fn serve() -> Result<()> {
    use tracing_subscriber::prelude::*;
    let paths = paths::Paths::from_env();
    paths.ensure().with_context(|| format!("creating {} and {}", paths.data.display(), paths.etc.display()))?;
    let selflog = logs::SelfLog::new(paths.logs().join("_tugport"));
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "tugport=info".into()))
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_subscriber::fmt::layer().json().with_ansi(false).with_writer(logs::SelfLogHandle(selflog.clone())))
        .init();
    let master = if crypto::has_master(&paths.etc) {
        crypto::load_master(&paths.etc)?
    } else {
        let (k, store) = crypto::create_master(&paths.etc)?;
        eprintln!("Created a new master key ({store:?}). Save this recovery key somewhere safe; it is shown only once:\n\n  {}\n", crypto::recovery_key(&k));
        k
    };
    let db = db::Db::open(&paths.db())?;
    let docker = bollard::Docker::connect_with_local_defaults().context("connecting to Docker")?;
    if let Some(link) = setup_link(&db)? {
        tracing::info!("open {link} to create the owner account");
    }

    let slots = db.get_setting::<app::Settings>("instance")?.unwrap_or_default().builds.max_parallel.max(1) as usize;
    let app = app::App::new(paths, db, crypto::Keyring::new(&master), docker, selflog, slots)?;
    drop(master);
    nodes::load(&app)?;
    if let Err(e) = mesh::install_boot_hook() {
        tracing::warn!("making Docker wait for the mesh at boot: {e:#}");
    }
    if let Err(e) = nodes::restore_mesh(&app).await {
        tracing::error!("bringing up the server mesh: {e:#}");
    }
    if let Err(e) = nodes::guard_panel(&app).await {
        tracing::error!("{e:#}");
    }
    install_init_binary(&app)?;
    deploy::recover_interrupted(&app)?;
    backup::recover_interrupted(&app)?;
    match secrets::rematerialize(&app).await {
        Ok(n) if n > 0 => tracing::info!("restored secrets for {n} containers"),
        Ok(_) => {}
        Err(e) => tracing::error!("restoring container secrets: {e:#}"),
    }
    runtime::detect_gpu(&app).await;

    let port = |var: &str, default: u16| std::env::var(var).ok().and_then(|p| p.parse().ok()).unwrap_or(default);
    // Certificates and routes are ready before the first connection (matters after a reload).
    acme::load_stored(&app);
    proxy::initial_routes(&app).await;
    deploy::resume_queued(&app)?;
    nodes::resume_retirements(&app)?;
    replicas::resume(&app)?;
    tokio::spawn(replicas::watch(app.clone()));
    tokio::spawn(proxy::watch(app.clone()));
    tokio::spawn(acme::run(app.clone()));
    tokio::spawn(logs::collect(app.clone()));
    tokio::spawn(metrics::sample_loop(app.clone(), true));
    tokio::spawn(nodes::health_loop(app.clone()));
    tokio::spawn(sleep::run(app.clone()));
    tokio::spawn(autoscale::run(app.clone()));
    tokio::spawn(cloud::run(app.clone()));
    tokio::spawn(alerts::watch_events(app.clone()));
    tokio::spawn(alerts::watch_health(app.clone()));
    tokio::spawn(cleanup::run(app.clone()));
    tokio::spawn(api::warm_docker_usage(app.clone()));
    tokio::spawn(requests::run(app.clone()));
    tokio::spawn(autoupdate::run(app.clone()));
    tokio::spawn(api::hooks::catch_up(app.clone()));
    tokio::spawn(backup::scheduler(app.clone()));
    tokio::spawn(tunnel::run(app.clone()));
    tokio::spawn(updates::auto(app.clone()));
    // SIGHUP (`systemctl reload tugport`): re-exec the binary on disk without dropping traffic.
    tokio::spawn(async {
        let Ok(mut hup) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) else { return };
        while hup.recv().await.is_some() {
            if let Err(e) = async { handoff::reexec(&handoff::binary_path()?, std::time::Duration::from_secs(30)).await }.await {
                tracing::error!("reload failed: {e:#}");
            }
        }
    });
    proxy::spawn(app.clone(), port("TUGPORT_HTTP_PORT", 80), port("TUGPORT_HTTPS_PORT", 443))?;

    let listen = app.settings().panel_listen;
    let router = api::router(app.clone());
    mcp::install(router.clone());
    // Old panel webhook URLs (Easypanel's :3000). Bound once the setting appears and the port
    // is free, so a migration can turn it on after stopping the old panel.
    {
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                if let Some(legacy) = app.settings().legacy_listen
                    && let Ok(l) = handoff::listener("legacy", async { Ok(tokio::net::TcpListener::bind(&legacy).await?) }).await
                {
                    tracing::info!("also serving deploy webhooks on {legacy}");
                    // Serves until the exec, like the panel: late proxied requests may still come in.
                    let _ = axum::serve(l, api::hooks_router(app.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
    }
    let listener = handoff::listener("panel", async { Ok(tokio::net::TcpListener::bind(&listen).await?) }).await.with_context(|| format!("listening on {listen}"))?;
    tracing::info!("tugport {VERSION} panel on http://{listen}");
    if let Ok(addr) = listener.local_addr() {
        let _ = nodes::PANEL_PORT.set(addr.port());
        if let Err(e) = nodes::guard_panel(&app).await {
            tracing::error!("{e:#}");
        }
    }
    // A handoff doesn't stop the panel: the proxy's late connections may still forward to it
    // until the exec, which closes it.
    axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; }).await?;
    Ok(())
}
