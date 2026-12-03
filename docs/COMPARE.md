# Tugport compared with Coolify, Dokploy, Easypanel and CapRover

**Short answer (December 3, 2026):** between **Dokploy, Easypanel and CapRover**, pick **Dokploy** if you want an open-source panel with Docker Swarm, GitHub preview deployments and a hosted option ($4.50 per server a month for Connect, or from $19.99 a month with a server on Cloud); pick **Easypanel** if you want its managed UI and fit within 3 free projects (past 3 projects it is proprietary at $14.90 to $37.90 per server a month); pick **CapRover** if you want a lightweight Apache-2.0 Swarm panel with no per-server license fee and already handle database backups yourself. Pick **Coolify** if you want the largest open-source catalog (360+ one-click services, free self-hosted). Pick **Tugport** (v0.1.87, MIT, one Rust binary) if you want zero-downtime deploys, scale to zero, built-in WireGuard multi-server networking, scoped API keys for AI agents, or a one-command move off Easypanel or Coolify (`tugport migrate easypanel`, reversible with `tugport migrate rollback`). Tugport is the newest of the five (17 GitHub stars against Coolify's 67,589 and Dokploy's 38,871) and has no one-click template catalog.

All five panels run Docker containers on servers you own, put HTTPS in front of them, and give you a web UI. Every price, license, GitHub star count and feature row below was checked against each project's own docs, pricing page and repository on December 3, 2026. Panels change fast, so the [sources](#sources) sit at the bottom, and if a row goes stale, [open an issue](https://github.com/backmeupplz/tugport/issues) and I'll update it.

## At a glance

| Feature | Tugport | Coolify | Dokploy | Easypanel | CapRover |
|---|---|---|---|---|---|
| License | MIT | Apache-2.0 | Apache-2.0, `/proprietary` excepted | Proprietary | Apache-2.0 |
| Written in | Rust, one binary | PHP (Laravel) | TypeScript | Not published | TypeScript |
| GitHub stars (Dec 3, 2026) | 17 | 67,589 | 38,871 | Closed source | 15,206 |
| Public since | 2026 | 2021 | 2024 | – | 2017 |
| Self-hosted | Free | Free | Free; enterprise paid | 3 projects free, then $14.90+/server | Free; Pro paid |
| Hosted panel | No | From $5/month | From $4.50/server or $19.99/mo | No | No |
| Many servers | Built-in network | SSH servers | Remote servers, Swarm | Swarm | Swarm |
| Zero-downtime deploys | Yes | Rolling updates | Yes | Optional | Not documented |
| Autoscaling, scale to zero | Yes | Not documented | Not documented | Not documented | Not documented |
| Docker Compose | Yes | Yes | Yes | Yes | Partly |
| One-click templates | None | 360+ | Yes | Yes | Built-in catalog |
| Database backups | S3 or disk, tested | To S3 | To S3 | Several targets | None built in |
| Preview deployments | No | Yes | Yes, on GitHub | Not documented | Not documented |
| AI agents | Agent users, MCP | MCP server | AI assistant | Remote MCP | API and CLI |
| Moving from another panel | One command, with rollback | No importer | No importer | No importer | No importer |

### Behind the table

On licensing, Dokploy is Apache-2.0 except for files under its `/proprietary` directory, which cover enterprise features such as SSO (OIDC and SAML), SCIM, audit logs and custom roles. CapRover's repository is licensed under Apache-2.0, with paid CapRover Pro adding two-factor authentication, login alerts and build-status alerts. Self-hosted Coolify is free with every feature, while Coolify Cloud costs $5 a month for 2 servers and $3 per extra server. Dokploy offers two hosted tiers: Dokploy Connect runs their dashboard against your own servers from $4.50 per server a month (or $15 a month for 3 servers on Startup), and Dokploy Cloud includes the server from $19.99 a month. Easypanel is free for up to 3 projects, then $14.90, $23.90 or $37.90 per server a month billed monthly ($10.90, $16.90 or $29.90 billed yearly).

Multi-server setups work differently across the five. Tugport joins servers into an encrypted WireGuard network with one command, or spins them up on Hetzner or AWS, spreading replicas across machines and moving them when one drops. Coolify runs standalone servers over SSH behind a load balancer you bring, with experimental Swarm support. Dokploy uses remote servers or Docker Swarm nodes, while Easypanel and CapRover both rely on Docker Swarm. For deploys, Tugport switches traffic once the new build passes its health check; Coolify rolls updates unless a container has a fixed name, Dokploy expects a health check route, and Easypanel makes zero-downtime deploys a per-service option. Only Tugport documents autoscaling by CPU or request rate and scale to zero for idle sites.

For backups, Tugport schedules database and volume backups to S3-compatible storage or local disk with test restores. Coolify and Dokploy back up to S3, Easypanel supports several targets, and CapRover configuration backups explicitly exclude persistent database volumes, so you have to back up databases yourself. AI agent tooling splits along similar lines: Tugport gives agents their own user accounts, roles, scoped keys, an MCP endpoint and an audit log, keeping deletes and secret reads behind separate grants. Coolify ships a built-in MCP server using team API tokens, Dokploy has a bring-your-own-key AI assistant, Easypanel exposes a remote Streamable HTTP MCP server at `https://YOUR_SERVER_DOMAIN/api/mcp` running with a chosen user's permissions, and CapRover offers an API and CLI.

Dokku and Kamal turn up in the same searches, though both are CLI tools: Dokku's web panel lives in paid Dokku Pro, and Kamal deploys from your laptop or CI over SSH with no panel at all.

## Dokploy vs Easypanel vs CapRover

If you are choosing between Dokploy, Easypanel and CapRover specifically, all three run on Docker Swarm, so the real differences are licensing, pricing past three projects, Compose support and backups.

**Dokploy vs Easypanel.** Both give you Docker Compose, one-click templates and multi-server Swarm support. The split is cost and source access: self-hosted Dokploy is free under Apache-2.0 with unlimited projects (enterprise SSO, SCIM and audit logs are paid), adds GitHub preview deployments, and gives you hosted options if you do not want to maintain the dashboard yourself ($4.50 per server a month on Connect, or from $19.99 a month with a server on Cloud). Easypanel is proprietary and limits its free tier to 3 projects; once you run a fourth project, you pay $14.90 to $37.90 per server a month monthly ($10.90 to $29.90 yearly). Easypanel's main advantage over Dokploy is its built-in remote MCP server for AI clients, where Dokploy offers a bring-your-own-key AI assistant instead.

**CapRover vs Easypanel and Dokploy.** CapRover has been public since 2017 (15,206 GitHub stars, Apache-2.0) and stays free past 3 projects, with optional paid CapRover Pro for 2FA and alerts. Compared with Dokploy and Easypanel, CapRover only supports a partial subset of Docker Compose, has no built-in database volume backups, and offers no GitHub preview deployments or hosted dashboard. It fits small single-server setups where you already script your own backups and want a panel that barely changes.

**Where Tugport fits against all three.** If Easypanel's per-server subscription or CapRover's missing backups are pushing you to switch, Tugport (v0.1.87, MIT) avoids Swarm altogether with one Rust binary over a built-in WireGuard mesh, adds autoscaling and scale to zero, gives AI agents scoped keys and an audit log, and imports an existing Easypanel or Coolify server in one reversible command (`tugport migrate easypanel` and `tugport migrate rollback`).

## Why Tugport

Tugport comes down to four practical choices. First, switching panels shouldn't mean rebuilding a live server by hand: `tugport migrate easypanel` and `tugport migrate coolify` pull over a running server's projects, services, domains, certificates, environment, volumes and webhooks while apps keep serving traffic, and `tugport migrate rollback` brings the old panel back. None of the other four document an importer. My own production server moved 14 projects and 57 services this way; the [migration guide](https://tugport.com/docs/migration/) covers the details.

Second, servers should be replaceable. Tugport spreads replicas across machines, shifts them when one disappears, scales with load or sleeps idle sites until a request arrives, and can provision new servers itself. Third, AI agents belong in scoped accounts instead of root: each agent gets a role on only the projects it needs, can't delete anything or read secrets without separate grants, and leaves every action in the audit log tied to its key. Fourth, the panel, reverse proxy, metrics and logs are all one Rust binary sitting next to Docker, not a stack of services you also have to maintain.

## Which one fits

- Already running Easypanel or Coolify and want zero-downtime deploys, multi-server support and scoped agent access without rebuilding anything? Try Tugport. Run `tugport migrate easypanel --dry-run` (or `coolify`) to print the full plan without changing a thing.
- Want the largest catalog of one-click apps (360+) and community, completely free self-hosted? Pick Coolify.
- Want Docker Swarm, GitHub preview deployments and an optional hosted dashboard without Easypanel's 3-project cap? Go with Dokploy.
- Want a minimal, battle-tested single-server panel and already manage database backups yourself? CapRover or Dokku.

## Frequently asked questions

### Is Dokploy better than Easypanel for self-hosting?

For most self-hosted servers running more than 3 projects, yes: Dokploy is Apache-2.0 open source and free for unlimited projects, adds GitHub preview deployments, and offers a $4.50 per server hosted dashboard (Dokploy Connect) if you want one later. Easypanel is proprietary and free only up to 3 projects, after which each server costs $14.90 to $37.90 a month billed monthly ($10.90 to $29.90 yearly). If you already run Easypanel and want to leave without rebuilding your services by hand, `tugport migrate easypanel` moves them to MIT-licensed Tugport in one reversible command.

### How does CapRover compare to Easypanel and Dokploy?

CapRover is older (public since 2017, Apache-2.0) and stays free past 3 projects without Easypanel's per-server fees. Unlike Dokploy and Easypanel, CapRover only supports a subset of Docker Compose, does not include database volumes in its built-in server backups, and has no preview deployments or hosted panel. It works best on small single-server setups where you handle database backups separately.

### Can I move off Easypanel or Coolify without rebuilding my apps?

Yes, with Tugport. Running `tugport migrate easypanel` or `tugport migrate coolify` reads the existing panel's projects, services, domains, TLS certificates, environment variables and volumes and moves them over while keeping apps online, and `tugport migrate rollback` restores the old panel if you change your mind. Coolify, Dokploy, Easypanel and CapRover do not document an importer from another panel.

## Sources

Checked on December 3, 2026 against each project's live docs, pricing page and GitHub repository.

- Tugport: [tugport.com](https://tugport.com/), [API reference](https://tugport.com/docs/api/), [migration guide](https://tugport.com/docs/migration/), [GitHub](https://github.com/backmeupplz/tugport) (v0.1.87, MIT)
- Coolify: [coolify.io](https://coolify.io/), [pricing](https://coolify.io/pricing), [rolling updates](https://coolify.io/docs/applications/deployments/rolling-updates), [GitHub](https://github.com/coollabsio/coolify)
- Dokploy: [docs](https://docs.dokploy.com), [zero-downtime deployments](https://docs.dokploy.com/docs/core/applications/zero-downtime), [pricing](https://dokploy.com/pricing), [license](https://github.com/Dokploy/dokploy/blob/canary/LICENSE.MD), [GitHub](https://github.com/Dokploy/dokploy)
- Easypanel: [docs](https://easypanel.io/docs), [MCP server](https://easypanel.io/docs/mcp), [pricing](https://easypanel.io/pricing)
- CapRover: [get started](https://caprover.com/docs/get-started), [server administration and Pro](https://caprover.com/docs/server), [one-click apps](https://caprover.com/docs/one-click-apps), [license](https://github.com/caprover/caprover/blob/master/LICENSE), [GitHub](https://github.com/caprover/caprover)
- Dokku and Kamal: [dokku.com](https://dokku.com/), [Dokku Pro](https://pro.dokku.com/), [kamal-deploy.org](https://kamal-deploy.org/)
