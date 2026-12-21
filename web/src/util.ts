// Formatting and small pure helpers shared by every page.

/** "wrong name or password" -> "Wrong name or password." */
/** Drops terminal color and cursor codes (ESC [ ... letter), which apps write into their logs. */
export const stripAnsi = (s: string) => s.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "");

export function sentence(msg: string): string {
  const s = msg.trim();
  if (!s) return s;
  const cap = s[0].toUpperCase() + s.slice(1);
  return /[.!?]$/.test(cap) ? cap : cap + ".";
}

const isObj = (x: unknown): x is Record<string, unknown> => x !== null && typeof x === "object" && !Array.isArray(x);
/** Key order differs between the API (sorted) and objects the forms build, so it must not count. */
const sorted = (x: unknown): unknown =>
  Array.isArray(x)
    ? x.map(sorted)
    : isObj(x)
      ? Object.fromEntries(
          Object.keys(x)
            .sort()
            .map((k) => [k, sorted(x[k])]),
        )
      : x;
const same = (a: unknown, b: unknown) => JSON.stringify(sorted(a)) === JSON.stringify(sorted(b));

/** RFC 7386 JSON merge patch that turns `a` into `b`. Arrays are replaced whole; removed keys become null. */
export function mergePatch(a: Record<string, unknown>, b: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const k of Object.keys(a)) if (b[k] === undefined) out[k] = null;
  for (const [k, v] of Object.entries(b)) {
    if (v === undefined) continue;
    const old = a[k];
    if (isObj(old) && isObj(v)) {
      const p = mergePatch(old, v);
      if (Object.keys(p).length) out[k] = p;
    } else if (!same(old, v)) out[k] = v;
  }
  return out;
}

/** KEY=value lines from a .env file; comments, blank lines and `export ` prefixes are ignored. */
export function parseEnv(text: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim().replace(/^export\s+/, "");
    const eq = line.indexOf("=");
    if (!line || line.startsWith("#") || eq < 1) continue;
    let v = line.slice(eq + 1).trim();
    const q = v[0];
    if ((q === '"' || q === "'") && v.length > 1 && v.endsWith(q)) {
      v = v.slice(1, -1);
      if (q === '"') v = v.replace(/\\n/g, "\n").replace(/\\"/g, '"');
    }
    out[line.slice(0, eq).trim()] = v;
  }
  return out;
}

export const validEnvKey = (k: string) => /^[A-Za-z_][A-Za-z0-9_]*$/.test(k);

/** Shell-like split for commands: quotes and backslashes group words. */
export function splitArgs(s: string): string[] {
  const out: string[] = [];
  let cur = "";
  let started = false;
  let quote = "";
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if (quote) {
      if (c === quote) quote = "";
      else if (c === "\\" && quote === '"' && i + 1 < s.length) cur += s[++i];
      else cur += c;
    } else if (c === '"' || c === "'") {
      quote = c;
      started = true;
    } else if (c === "\\" && i + 1 < s.length) {
      cur += s[++i];
      started = true;
    } else if (/\s/.test(c)) {
      if (started) out.push(cur);
      cur = "";
      started = false;
    } else {
      cur += c;
      started = true;
    }
  }
  if (started) out.push(cur);
  return out;
}

export const joinArgs = (a: string[]) => a.map((x) => (/^[\w@%+=:,./-]+$/.test(x) ? x : `'${x.replace(/'/g, `'\\''`)}'`)).join(" ");

/** One entry per line, trimmed, blanks dropped. */
export const lines = (s: string) =>
  s
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
/** Entries separated by commas, spaces or newlines. */
export const words = (s: string) => s.split(/[\s,]+/).filter(Boolean);
/** "disk=ssd, gpu=yes" (commas or new lines) -> {disk: "ssd", gpu: "yes"}; null when an entry lacks a key or a value. */
export function parseLabels(text: string): Record<string, string> | null {
  const out: Record<string, string> = {};
  for (const w of words(text)) {
    const eq = w.indexOf("=");
    if (eq < 1 || eq === w.length - 1) return null;
    out[w.slice(0, eq)] = w.slice(eq + 1);
  }
  return out;
}
export const LABELS_HINT = "Write each label as key=value, separated by commas or new lines.";
/** parseLabels for a form being submitted: badly written labels stop it with LABELS_HINT. */
export function requireLabels(text: string): Record<string, string> {
  const labels = parseLabels(text);
  if (!labels) throw new Error(LABELS_HINT);
  return labels;
}
export const labelsText = (l: Record<string, string> | null | undefined) =>
  Object.entries(l ?? {})
    .map(([k, v]) => `${k}=${v}`)
    .join("\n");

/** Why a service stays on one server, as phrases (empty when its replicas may spread). Mirrors nodes::is_pinned. */
export function pinReasons(
  kind: string,
  spec: { ports?: unknown[]; mounts?: { type: string }[]; host_network?: boolean; docker_socket?: boolean; [k: string]: unknown },
): string[] {
  const mounts = spec.mounts ?? [];
  return [
    kind === "database" && "it is a database",
    kind !== "database" && mounts.some((m) => m.type === "volume") && "it keeps data in a volume",
    mounts.some((m) => m.type === "bind") && "it mounts a folder from the server",
    !!spec.ports?.length && "it publishes ports on the server",
    !!spec.host_network && "it uses host networking",
    !!spec.docker_socket && "it uses the Docker socket",
  ].filter((r): r is string => !!r);
}

type Server = { id: string; name: string; local: boolean; status: string; region: string | null; labels: Record<string, string> };
/** The servers a placement allows right now. Mirrors nodes::eligible: online, then server, region and every label. */
export function matchServers<S extends Server>(servers: S[], p: { node?: string | null; region?: string | null; labels?: Record<string, string> }): S[] {
  return servers.filter(
    (s) =>
      (s.local || s.status === "online") &&
      (!p.node || p.node === s.id || p.node === s.name) &&
      (!p.region || s.region === p.region) &&
      Object.entries(p.labels ?? {}).every(([k, v]) => s.labels[k] === v),
  );
}

type Sample = { services: { id: string; cpu: number; memory: number; restarts: number; net_rx?: number; net_tx?: number }[] } | null;

export type Use = { cpu: number; memory: number; net_rx: number; net_tx: number };
export type ProjectUse = Use & { name: string; services: (Use & { name: string })[] };
/**
 * Services' current usage over several servers' samples, grouped by project. Services missing
 * from `known` (removed, or not visible) and crash-only entries (no CPU and no memory) are left out.
 */
export function byProject(samples: Sample[], known: { id: string; name: string; project: string }[]): ProjectUse[] {
  const names = new Map(known.map((s) => [s.id, s]));
  const projects = new Map<string, ProjectUse>();
  const services = new Map<string, Use & { name: string }>();
  const add = (a: Use, x: Partial<Use>) => {
    a.cpu += x.cpu ?? 0;
    a.memory += x.memory ?? 0;
    a.net_rx += x.net_rx ?? 0;
    a.net_tx += x.net_tx ?? 0;
  };
  for (const x of samples.flatMap((s) => s?.services ?? [])) {
    const s = names.get(x.id);
    if (!s || (!x.cpu && !x.memory)) continue;
    let p = projects.get(s.project);
    if (!p) projects.set(s.project, (p = { name: s.project, cpu: 0, memory: 0, net_rx: 0, net_tx: 0, services: [] }));
    let sv = services.get(x.id);
    if (!sv) p.services.push((sv = { name: s.name, cpu: 0, memory: 0, net_rx: 0, net_tx: 0 }));
    services.set(x.id, sv);
    add(p, x);
    add(sv, x);
  }
  return [...projects.values()];
}
/**
 * A service's usage added up over the latest samples of several servers; null when none of them
 * runs it. Crashes are counted once, in the panel's own sample, so adding them up stays right.
 */
export function sumUsage(samples: Sample[], id: string) {
  const mine = samples.flatMap((s) => s?.services.filter((x) => x.id === id) ?? []);
  if (!mine.length) return null;
  return mine.reduce((a, x) => ({ cpu: a.cpu + x.cpu, memory: a.memory + x.memory, restarts: a.restarts + x.restarts }), { cpu: 0, memory: 0, restarts: 0 });
}

/** A database's project variable, like varName("db-replica-1", "URL") = "DB_REPLICA_1_URL" (replicas::var_name). */
export const varName = (service: string, suffix: string) => `${service.toUpperCase().replace(/-/g, "_")}_${suffix}`;

export type MachineSize = { id: string; cpus: number; memory_gb: number; disk_gb?: number | null; arch?: string; prices?: { region: string; hourly: string | number }[] };
/** Sizes a region offers: Hetzner lists a price for each location that sells a size, AWS lists no prices. */
export const sizesIn = (sizes: MachineSize[], region: string) => sizes.filter((s) => !s.prices?.length || s.prices.some((p) => p.region === region));
/** "cx22: 2 CPUs, 4 GB memory, 40 GB disk, x86, €0.0080 an hour" (Hetzner prices are in euros). */
export function sizeLabel(s: MachineSize, region: string): string {
  const price = Number(s.prices?.find((p) => p.region === region)?.hourly ?? NaN);
  const parts = [`${s.cpus} ${s.cpus === 1 ? "CPU" : "CPUs"}`, `${s.memory_gb} GB memory`, s.disk_gb ? `${s.disk_gb} GB disk` : "", s.arch === "arm" ? "Arm" : (s.arch ?? "")];
  return `${s.id}: ${parts.filter(Boolean).join(", ")}${isNaN(price) ? "" : `, €${price.toFixed(4)} an hour`}`;
}

/** null and undefined -> "", anything else as text (form fields hold numbers as strings). */
export const str = (v: unknown) => (v == null ? "" : String(v));
/** A copy of `list` with row `i` changed, for forms that edit a list of rows. */
export const patchAt = <T>(list: T[], i: number, p: Partial<T>) => list.map((x, j) => (j === i ? { ...x, ...p } : x));
export const removeAt = <T>(list: T[], i: number) => list.filter((_, j) => j !== i);

/** The parameters when `path` fits a pattern like "/projects/:project/:tab?", otherwise null. */
export function matchPath(pattern: string, path: string): Record<string, string> | null {
  const want = pattern.split("/").filter(Boolean);
  const got = path.split("/").filter(Boolean);
  if (got.length > want.length) return null;
  const out: Record<string, string> = {};
  for (const [i, w] of want.entries()) {
    const v = got[i];
    if (w[0] !== ":") {
      if (w !== v) return null;
    } else if (v === undefined) {
      if (!w.endsWith("?")) return null;
    } else {
      try {
        out[w.slice(1).replace(/\?$/, "")] = decodeURIComponent(v);
      } catch {
        return null; // a malformed %-escape
      }
    }
  }
  return out;
}

/** "10.0.0.7" -> "10.0.0.7/32": the API takes CIDR ranges only. */
export const cidr = (s: string) => (s.includes("/") ? s : s.includes(":") ? `${s}/128` : `${s}/32`);
/** "" -> null, "12" -> 12 (number inputs map to optional numbers). */
export const num = (s: string | number | null | undefined) => (s === "" || s == null || isNaN(Number(s)) ? null : Number(s));

const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
const STEPS: [number, Intl.RelativeTimeFormatUnit][] = [
  [60, "second"],
  [3600, "minute"],
  [86400, "hour"],
  [86400 * 30, "day"],
  [86400 * 365, "month"],
  [Infinity, "year"],
];
const UNIT = { second: 1, minute: 60, hour: 3600, day: 86400, month: 86400 * 30, year: 86400 * 365 } as Record<string, number>;

/** Relative time for an epoch-seconds timestamp: "5 minutes ago". */
export function ago(sec: number | null | undefined): string {
  if (!sec) return "never";
  const d = sec - Date.now() / 1000;
  const [, unit] = STEPS.find(([limit]) => Math.abs(d) < limit) ?? STEPS[STEPS.length - 1];
  return rtf.format(Math.round(d / UNIT[unit]), unit);
}

export const when = (sec: number | null | undefined) => (sec ? new Date(sec * 1000).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" }) : "");

export const clock = (ms: number) => new Date(ms).toLocaleTimeString(undefined, { hour12: false });

/** Epoch seconds, epoch milliseconds or an RFC 3339 string -> epoch milliseconds. */
export const toMs = (t: number | string) => (typeof t === "string" ? Date.parse(t) : t > 1e12 ? t : t * 1000);

export function duration(sec: number): string {
  if (sec < 60) return `${Math.max(0, Math.round(sec))}s`;
  const m = Math.floor(sec / 60);
  return m < 60 ? `${m}m ${Math.round(sec % 60)}s` : `${Math.floor(m / 60)}h ${m % 60}m`;
}

export function bytes(n: number | null | undefined): string {
  if (n == null || isNaN(n)) return "–";
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  let i = 0;
  let v = Math.abs(n);
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${n < 0 ? "-" : ""}${v >= 100 || i === 0 ? Math.round(v) : v.toFixed(1)} ${units[i]}`;
}

/** "?a=1&b=x", skipping empty values. */
export function qs(params: Record<string, string | number | null | undefined>): string {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== "" && v != null) p.set(k, String(v));
  const s = p.toString();
  return s ? `?${s}` : "";
}

/** Clipboard write that also works on plain-HTTP panels, where navigator.clipboard is missing. */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // Fall through to the selection-based copy below.
  }
  const t = document.createElement("textarea");
  t.value = text;
  t.setAttribute("readonly", "");
  t.style.position = "fixed";
  t.style.opacity = "0";
  // An open modal makes the rest of the page inert, so the helper must live inside it.
  (document.querySelector("dialog[open]") ?? document.body).appendChild(t);
  t.select();
  let ok = false;
  try {
    ok = document.execCommand("copy");
  } catch {
    ok = false;
  }
  t.remove();
  return ok;
}

/** Where *Send feedback…* writes to. */
export const SUPPORT = "support@borodutch.com";

/**
 * The *Send feedback…* email, worded as `tugport feedback` writes it (src/feedback.rs; both tests pin the same text):
 * the app, the system and the language, never a server's address, a project, a service or anything else from the panel.
 */
export function feedbackMail(a: { platform: string; version?: string; build?: string; os?: string; device?: string; language?: string }) {
  const v = a.version ? ` ${a.version}` : "";
  const subject = `Tugport feedback (${a.platform}${v})`;
  const app = `Tugport ${a.platform}${v}${a.build ? ` (${a.build})` : ""}`;
  const details = [
    ["App", app],
    ["System", a.os],
    ["Device", a.device],
    ["Language", a.language],
  ]
    .filter(([, x]) => x)
    .map(([k, x]) => `${k}: ${x}\n`)
    .join("");
  const body = `\n\n--\n${details}`;
  // As Rust encodes: encodeURIComponent leaves !'()* alone.
  const enc = (s: string) => encodeURIComponent(s).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);
  return {
    subject,
    body,
    url: `mailto:${SUPPORT}?subject=${enc(subject)}&body=${enc(body.replace(/\n/g, "\r\n"))}`,
    /** For when no mail app opens: the address, the subject and the details, to paste into any email. */
    text: `To: ${SUPPORT}\nSubject: ${subject}\n\n${details}`,
  };
}

/** This browser and system as the feedback email names them, e.g. "Chrome 131 on macOS". */
export function browserName(ua: string) {
  const b = (
    [
      ["Edge", /Edg\/(\d+)/],
      ["Opera", /OPR\/(\d+)/],
      ["Firefox", /Firefox\/(\d+)/],
      ["Chrome", /Chrome\/(\d+)/],
      ["Safari", /Version\/(\d+)[.\d]* .*Safari/],
    ] as const
  )
    .map(([n, r]) => [n, ua.match(r)] as const)
    .find(([, m]) => m);
  const os = (
    [
      ["Android", /Android/],
      ["iOS", /iPhone|iPad/],
      ["ChromeOS", /CrOS/],
      ["macOS", /Mac OS X/],
      ["Windows", /Windows/],
      ["Linux", /Linux/],
    ] as const
  ).find(([, r]) => r.test(ua));
  return [b && `${b[0]} ${b[1]?.[1]}`, os?.[0]].filter(Boolean).join(" on ");
}
