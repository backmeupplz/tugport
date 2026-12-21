// Run with `npm test` (Node's built-in runner strips the types).
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  browserName,
  cidr,
  feedbackMail,
  joinArgs,
  labelsText,
  matchPath,
  matchServers,
  mergePatch,
  parseEnv,
  parseLabels,
  patchAt,
  pinReasons,
  removeAt,
  sentence,
  sizeLabel,
  sizesIn,
  splitArgs,
  stripAnsi,
  str,
  byProject,
  sumUsage,
  varName,
} from "./util.ts";

test("merge patch keeps only changes and nulls removed keys", () => {
  const a = { replicas: 1, source: { type: "git", repo: "o/r", branch: "main" }, ports: [{ container: 80 }], user: "app" };
  const b = { replicas: 2, source: { type: "image", image: "nginx" }, ports: [{ container: 80 }], user: undefined };
  assert.deepEqual(mergePatch(a, b), {
    replicas: 2,
    source: { type: "image", repo: null, branch: null, image: "nginx" },
    user: null,
  });
  assert.deepEqual(mergePatch(a, structuredClone(a)), {});
  assert.deepEqual(mergePatch({ resources: { cpus: 1 } }, { resources: { cpus: null } }), { resources: { cpus: null } });
  // Arrays of objects compare by content, whatever order their keys come in.
  const mounts = [{ name: "data", readonly: false, target: "/data", type: "volume" }];
  assert.deepEqual(mergePatch({ mounts }, { mounts: [{ type: "volume", name: "data", target: "/data", readonly: false }] }), {});
  assert.deepEqual(mergePatch({ mounts }, { mounts: [{ type: "volume", name: "data", target: "/data", readonly: true }] }), {
    mounts: [{ type: "volume", name: "data", target: "/data", readonly: true }],
  });
});

test(".env parsing", () => {
  const env = parseEnv('# c\nexport A=1\nB = "two words"\nC=\'x=y\'\nD="l1\\nl2"\n\nbad line\n=nokey');
  assert.deepEqual(env, { A: "1", B: "two words", C: "x=y", D: "l1\nl2" });
});

test("command splitting round-trips", () => {
  for (const args of [["sh", "-c", "echo 'hi' there"], ["node", "server.js"], [""], ["a b", "it's"]]) {
    assert.deepEqual(splitArgs(joinArgs(args)), args);
  }
  assert.deepEqual(splitArgs(' npm  run "start dev" '), ["npm", "run", "start dev"]);
});

test("small helpers", () => {
  assert.equal(cidr("10.0.0.7"), "10.0.0.7/32");
  assert.equal(cidr("2001:db8::1"), "2001:db8::1/128");
  assert.equal(cidr("10.0.0.0/8"), "10.0.0.0/8");
  assert.equal(sentence("wrong name or password"), "Wrong name or password.");
});

test("labels round-trip and reject entries without a key or value", () => {
  assert.deepEqual(parseLabels("disk=ssd, gpu=yes\nzone=a=b"), { disk: "ssd", gpu: "yes", zone: "a=b" });
  assert.deepEqual(parseLabels("  "), {});
  assert.equal(parseLabels("disk"), null);
  assert.equal(parseLabels("=ssd"), null);
  assert.equal(parseLabels("disk="), null);
  const l = { disk: "ssd", gpu: "yes" };
  assert.deepEqual(parseLabels(labelsText(l)), l);
  assert.equal(labelsText(undefined), "");
});

test("pin reasons follow the server's rules", () => {
  assert.deepEqual(pinReasons("app", { ports: [], mounts: [{ type: "file" }] }), []);
  assert.deepEqual(pinReasons("database", { mounts: [{ type: "volume" }] }), ["it is a database"]);
  assert.deepEqual(pinReasons("app", { ports: [{}], mounts: [{ type: "volume" }, { type: "bind" }], host_network: true, docker_socket: true }), [
    "it keeps data in a volume",
    "it mounts a folder from the server",
    "it publishes ports on the server",
    "it uses host networking",
    "it uses the Docker socket",
  ]);
});

test("placement matches online servers by id or name, region and every label", () => {
  const s = (id: string, status: string, region: string | null, labels: Record<string, string> = {}) => ({ id, name: `n-${id}`, local: id === "local", status, region, labels });
  const all = [s("local", "online", "eu", { disk: "ssd" }), s("b", "online", "us", { disk: "ssd", gpu: "yes" }), s("c", "offline", "eu"), s("d", "unreachable", "us")];
  const ids = (p: Parameters<typeof matchServers>[1]) => matchServers(all, p).map((x) => x.id);
  assert.deepEqual(ids({}), ["local", "b"]);
  assert.deepEqual(ids({ node: "n-b" }), ["b"]);
  assert.deepEqual(ids({ node: "b" }), ["b"]);
  assert.deepEqual(ids({ node: "c" }), []);
  assert.deepEqual(ids({ region: "eu" }), ["local"]);
  assert.deepEqual(ids({ labels: { disk: "ssd" } }), ["local", "b"]);
  assert.deepEqual(ids({ labels: { disk: "ssd", gpu: "yes" } }), ["b"]);
  assert.deepEqual(ids({ region: "us", labels: { gpu: "no" } }), []);
});

test("database variables and machine sizes", () => {
  assert.equal(varName("db-replica-1", "URL"), "DB_REPLICA_1_URL");
  assert.equal(varName("db", "READ_URL"), "DB_READ_URL");
  const cx = { id: "cx22", cpus: 2, memory_gb: 4, disk_gb: 40, arch: "x86", prices: [{ region: "fsn1", hourly: "0.0080000000000000" }] };
  const t4g = { id: "t4g.small", cpus: 1, memory_gb: 2, arch: "arm" };
  assert.equal(sizeLabel(cx, "fsn1"), "cx22: 2 CPUs, 4 GB memory, 40 GB disk, x86, €0.0080 an hour");
  assert.equal(sizeLabel(cx, "ash"), "cx22: 2 CPUs, 4 GB memory, 40 GB disk, x86");
  assert.equal(sizeLabel(t4g, "eu-west-1"), "t4g.small: 1 CPU, 2 GB memory, Arm");
  assert.deepEqual(sizesIn([cx, t4g], "fsn1"), [cx, t4g]);
  assert.deepEqual(sizesIn([cx, t4g], "ash"), [t4g]);
});

test("usage adds up over servers and skips servers without the service", () => {
  const s = (cpu: number, memory: number, restarts = 0) => ({
    services: [
      { id: "a", cpu, memory, restarts },
      { id: "b", cpu: 50, memory: 9, restarts: 9 },
    ],
  });
  assert.deepEqual(sumUsage([s(1.5, 100, 2), null, s(2, 50)], "a"), { cpu: 3.5, memory: 150, restarts: 2 });
  assert.equal(sumUsage([null, { services: [] }], "a"), null);
});

test("usage groups by project over servers, skipping unknown and crash-only services", () => {
  const s = (id: string, cpu: number, memory: number) => ({ id, cpu, memory, restarts: 0, net_rx: 1, net_tx: 2 });
  const known = [
    { id: "a", name: "api", project: "web" },
    { id: "b", name: "db", project: "web" },
    { id: "c", name: "bot", project: "bots" },
  ];
  const got = byProject([{ services: [s("a", 10, 100), s("c", 5, 50), s("gone", 99, 99)] }, null, { services: [s("a", 20, 200), s("b", 0, 0), s("b", 1, 10)] }], known);
  assert.deepEqual(got, [
    {
      name: "web",
      cpu: 31,
      memory: 310,
      net_rx: 3,
      net_tx: 6,
      services: [
        { name: "api", cpu: 30, memory: 300, net_rx: 2, net_tx: 4 },
        { name: "db", cpu: 1, memory: 10, net_rx: 1, net_tx: 2 },
      ],
    },
    { name: "bots", cpu: 5, memory: 50, net_rx: 1, net_tx: 2, services: [{ name: "bot", cpu: 5, memory: 50, net_rx: 1, net_tx: 2 }] },
  ]);
});

test("paths match patterns with parameters and optional ones, and nothing longer", () => {
  assert.deepEqual(matchPath("/", "/"), {});
  assert.deepEqual(matchPath("/projects/:project", "/projects/web"), { project: "web" });
  assert.equal(matchPath("/projects/:project", "/projects/web/api"), null);
  assert.equal(matchPath("/projects/:project", "/projects"), null);
  assert.deepEqual(matchPath("/settings/:tab?", "/settings"), {});
  assert.deepEqual(matchPath("/settings/:tab?", "/settings/git/"), { tab: "git" });
  assert.equal(matchPath("/servers/cloud", "/servers/b"), null);
  assert.deepEqual(matchPath("/access/users/:id", "/access/users/a%20b"), { id: "a b" });
  assert.equal(matchPath("/access/users/:id", "/access/users/%E0"), null);
});

test("row edits and form text", () => {
  const rows = [
    { a: 1, b: "x" },
    { a: 2, b: "y" },
  ];
  assert.deepEqual(patchAt(rows, 1, { b: "z" }), [
    { a: 1, b: "x" },
    { a: 2, b: "z" },
  ]);
  assert.deepEqual(removeAt(rows, 0), [{ a: 2, b: "y" }]);
  assert.equal(rows[1].b, "y");
  assert.equal(str(null), "");
  assert.equal(str(undefined), "");
  assert.equal(str(0), "0");
});

test("stripAnsi drops color codes and keeps the text", () => {
  assert.equal(stripAnsi("\x1b[35mWARN\x1b[39m Ghost \x1b[1m\x1b[37mstarted\x1b[39m\x1b[22m"), "WARN Ghost started");
  assert.equal(stripAnsi("plain [35m text"), "plain [35m text");
});

test("the feedback email is the one `tugport feedback` writes", () => {
  const f = feedbackMail({ platform: "CLI", version: "0.1.97", build: "abc1234", os: "Ubuntu 24.04.1 LTS", device: "x86_64", language: "en-US" });
  assert.equal(f.subject, "Tugport feedback (CLI 0.1.97)");
  assert.equal(f.body, "\n\n--\nApp: Tugport CLI 0.1.97 (abc1234)\nSystem: Ubuntu 24.04.1 LTS\nDevice: x86_64\nLanguage: en-US\n");
  assert.equal(
    f.url,
    "mailto:support@borodutch.com?subject=Tugport%20feedback%20%28CLI%200.1.97%29&body=%0D%0A%0D%0A--%0D%0AApp%3A%20Tugport%20CLI%200.1.97%20%28abc1234%29%0D%0ASystem%3A%20Ubuntu%2024.04.1%20LTS%0D%0ADevice%3A%20x86_64%0D%0ALanguage%3A%20en-US%0D%0A",
  );
  assert.equal(f.text, "To: support@borodutch.com\nSubject: Tugport feedback (CLI 0.1.97)\n\nApp: Tugport CLI 0.1.97 (abc1234)\nSystem: Ubuntu 24.04.1 LTS\nDevice: x86_64\nLanguage: en-US\n");
  // Signed out, the panel knows no version: the subject says only where it came from.
  const web = feedbackMail({ platform: "Web", os: "Firefox 133 on Linux", language: "fr" });
  assert.equal(web.subject, "Tugport feedback (Web)");
  assert.equal(web.url, "mailto:support@borodutch.com?subject=Tugport%20feedback%20%28Web%29&body=%0D%0A%0D%0A--%0D%0AApp%3A%20Tugport%20Web%0D%0ASystem%3A%20Firefox%20133%20on%20Linux%0D%0ALanguage%3A%20fr%0D%0A");
});

test("browsers by name", () => {
  assert.equal(browserName("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"), "Chrome 131 on macOS");
  assert.equal(browserName("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0"), "Edge 131 on Windows");
  assert.equal(browserName("Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0"), "Firefox 133 on Linux");
  assert.equal(browserName("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1"), "Safari 18 on iOS");
  assert.equal(browserName("Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36"), "Chrome 131 on Android");
});
