//! Service logs: every container's output is followed, masked, and appended to
//! per-service daily files that survive restarts and redeploys. Plus Tugport's own log.

use crate::app::{App, AppState};
use crate::runtime;
use crate::secrets::Masker;
use crate::util;
use anyhow::Result;
use bollard::query_parameters::{ListContainersOptions, LogsOptions};
use futures_util::StreamExt;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, Serialize)]
pub struct LogLine {
    #[serde(skip)]
    pub service_id: String,
    pub ts: i64,
    pub replica: String,
    pub stream: &'static str,
    pub line: String,
}

fn service_dir(app: &App, service_id: &str) -> PathBuf {
    app.paths.logs().join(service_id)
}

const DAY_MS: i64 = 86_400_000;

fn day_file(dir: &Path, ts_ms: i64) -> PathBuf {
    let day = chrono::DateTime::from_timestamp_millis(ts_ms).unwrap_or_default().format("%Y-%m-%d");
    dir.join(format!("{day}.log"))
}

/// Follow every managed container on every server (other servers' output comes over the
/// mesh, so logs are stored and searched in one place); new containers are picked up within seconds.
pub async fn collect(app: AppState) {
    let following: Arc<Mutex<HashSet<String>>> = Default::default();
    crate::nodes::for_each_node(app, move |app, node| collect_on(app, node.docker.clone(), following.clone())).await;
}

async fn collect_on(app: AppState, docker: bollard::Docker, following: Arc<Mutex<HashSet<String>>>) {
    loop {
        let filters = runtime::managed();
        let Ok(list) = docker.list_containers(Some(ListContainersOptions { filters: Some(filters), ..Default::default() })).await else { return };
        for c in list {
            let (Some(id), Some(labels)) = (c.id, c.labels) else { continue };
            let Some(service) = runtime::owner(&labels) else { continue };
            if util::lock(&following).contains(&id) {
                continue;
            }
            // Labels on other servers come from their Docker: the id names a folder here, so
            // follow only services that exist.
            if !crate::store::service(&app, &service).is_ok_and(|s| s.is_some_and(|s| s.id == service)) {
                continue;
            }
            if !util::lock(&following).insert(id.clone()) {
                continue;
            }
            let name = runtime::listed_name(c.names);
            let (app, docker, following) = (app.clone(), docker.clone(), following.clone());
            tokio::spawn(async move {
                follow(&app, &docker, &id, &name, &service).await;
                util::lock(&following).remove(&id);
            });
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn follow(app: &AppState, docker: &bollard::Docker, container: &str, name: &str, service_id: &str) {
    let pos_key = format!("logpos:{container}");
    let last_ms: i64 = app.db.state(&pos_key).unwrap_or(0);
    let since = if last_ms > 0 { (last_ms / 1000) as i32 } else { (util::now() - 5) as i32 };
    let mut stream = docker.logs(
        container,
        Some(LogsOptions { follow: true, stdout: true, stderr: true, timestamps: true, since, ..Default::default() }),
    );
    let dir = service_dir(app, service_id);
    let _ = std::fs::create_dir_all(&dir);
    let mut masker = masker_fn(app, service_id);
    let mut masker_at = std::time::Instant::now();
    let mut newest = last_ms;
    let mut saved_at = std::time::Instant::now();
    // The open day file, by day number, and its lines from this chunk: written at once, so
    // replicas appending to the same file never interleave within a line.
    let mut file: Option<(i64, std::fs::File)> = None;
    let mut pending = String::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let (stream_name, bytes) = match chunk {
            bollard::container::LogOutput::StdErr { message } => ("stderr", message),
            bollard::container::LogOutput::StdOut { message } | bollard::container::LogOutput::Console { message } => ("stdout", message),
            _ => continue,
        };
        if masker_at.elapsed() > Duration::from_secs(60) {
            masker = masker_fn(app, service_id);
            masker_at = std::time::Instant::now();
        }
        for raw in String::from_utf8_lossy(&bytes).lines() {
            let (ts, text) = split_timestamp(raw);
            if ts <= last_ms {
                continue;
            }
            let text = masker.mask(text);
            newest = newest.max(ts);
            let day = ts.div_euclid(DAY_MS);
            if file.as_ref().is_none_or(|(d, _)| *d != day) {
                write_pending(&mut file, &mut pending);
                file = std::fs::OpenOptions::new().create(true).append(true).open(day_file(&dir, ts)).ok().map(|f| (day, f));
            }
            let _ = if text.contains('\t') {
                writeln!(pending, "{ts}\t{name}\t{stream_name}\t{}", text.replace('\t', "    "))
            } else {
                writeln!(pending, "{ts}\t{name}\t{stream_name}\t{text}")
            };
            // Live viewers only; most of the time nobody is watching.
            if app.logs.receiver_count() > 0 {
                let _ = app.logs.send(LogLine { service_id: service_id.to_string(), ts, replica: name.to_string(), stream: stream_name, line: text.into_owned() });
            }
        }
        write_pending(&mut file, &mut pending);
        if saved_at.elapsed() > Duration::from_secs(5) {
            let _ = app.db.set_state(&pos_key, &newest.to_string());
            saved_at = std::time::Instant::now();
        }
    }
    let _ = app.db.set_state(&pos_key, &newest.to_string());
}

fn write_pending(file: &mut Option<(i64, std::fs::File)>, pending: &mut String) {
    if let Some((_, f)) = file {
        let _ = f.write_all(pending.as_bytes());
    }
    pending.clear();
}

fn masker_fn(app: &App, service_id: &str) -> Masker {
    match crate::store::service(app, service_id) {
        Ok(Some(s)) => Masker::for_service(app, &s),
        _ => Masker::new(std::iter::empty()),
    }
}

/// Docker prefixes lines with an RFC 3339 timestamp when asked to.
fn split_timestamp(raw: &str) -> (i64, &str) {
    match raw.split_once(' ') {
        Some((ts, rest)) => match chrono::DateTime::parse_from_rfc3339(ts) {
            Ok(t) => (t.timestamp_millis(), rest),
            Err(_) => (util::now_ms(), raw),
        },
        None => (util::now_ms(), raw),
    }
}

pub struct Query {
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub q: Option<String>,
    pub replica: Option<String>,
    pub limit: usize,
}

/// The newest `limit` matching lines, oldest first.
pub fn search(app: &App, service_id: &str, q: &Query) -> Result<Vec<LogLine>> {
    let dir = service_dir(app, service_id);
    // A day is its compressed file, its plain file, or both (lines that came in after it was compressed).
    let mut days: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for p in std::fs::read_dir(&dir).map(|r| r.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default() {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if let Some(day) = name.get(..10).filter(|_| name.ends_with(".log") || name.ends_with(".log.zst")) {
            days.entry(day.to_string()).or_default().push(p);
        }
    }
    // The compressed file first: it holds the day's earlier lines, so equal timestamps keep their order.
    days.values_mut().for_each(|f| f.sort_by(|a, b| b.cmp(a)));
    let needle = q.q.as_ref().map(|s| s.to_lowercase());
    let mut out: VecDeque<LogLine> = VecDeque::new();
    for (day, files) in days.iter().rev() {
        if q.until.is_some_and(|u| day_start(Path::new(day)) > u) {
            continue;
        }
        let mut matched: Vec<LogLine> = vec![];
        for l in files.iter().flat_map(|f| day_lines(f)) {
            let mut parts = l.splitn(4, '\t');
            let (Some(ts), Some(replica), Some(stream), Some(line)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
            let Ok(ts) = ts.parse::<i64>() else { continue };
            if q.since.is_some_and(|s| ts < s) || q.until.is_some_and(|u| ts > u) {
                continue;
            }
            if q.replica.as_ref().is_some_and(|r| r != replica) {
                continue;
            }
            if needle.as_ref().is_some_and(|n| !line.to_lowercase().contains(n)) {
                continue;
            }
            matched.push(LogLine {
                service_id: service_id.into(),
                ts,
                replica: replica.into(),
                stream: if stream == "stderr" { "stderr" } else { "stdout" },
                line: line.into(),
            });
        }
        matched.sort_by_key(|l| l.ts);
        for l in matched.into_iter().rev() {
            if out.len() >= q.limit {
                break;
            }
            out.push_front(l);
        }
        if out.len() >= q.limit || q.since.is_some_and(|s| day_start(Path::new(day)) <= s) {
            break;
        }
    }
    let mut v: Vec<LogLine> = out.into_iter().collect();
    v.sort_by_key(|l| l.ts);
    Ok(v)
}

/// A day file's lines, decompressed when it is a `.zst`; none when it can't be read.
fn day_lines(path: &Path) -> Box<dyn Iterator<Item = String>> {
    let Ok(file) = std::fs::File::open(path) else { return Box::new(std::iter::empty()) };
    let reader: Box<dyn std::io::Read> = if path.extension().is_some_and(|e| e == "zst") {
        match zstd::Decoder::new(file) {
            Ok(d) => Box::new(d),
            Err(_) => return Box::new(std::iter::empty()),
        }
    } else {
        Box::new(file)
    };
    // Lossy per line, so one bad byte doesn't hide the rest of the day.
    let mut r = std::io::BufReader::new(reader);
    Box::new(std::iter::from_fn(move || {
        let mut buf = vec![];
        match r.read_until(b'\n', &mut buf) {
            Ok(n) if n > 0 => {
                let line = String::from_utf8_lossy(&buf);
                Some(line.strip_suffix('\n').unwrap_or(&line).to_string())
            }
            _ => None,
        }
    }))
}

/// Midnight UTC of the day a file (`2026-12-14.log`, `2026-12-14.log.zst`) holds; 0 for other names.
fn day_start(path: &Path) -> i64 {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.get(..10))
        .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc().timestamp_millis())
        .unwrap_or(0)
}

pub fn usage(app: &App) -> (u64, Vec<(String, u64)>) {
    let mut total = 0;
    let mut per = vec![];
    for e in std::fs::read_dir(app.paths.logs()).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let size: u64 = std::fs::read_dir(e.path()).map(|r| r.flatten().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0);
        total += size;
        per.push((e.file_name().to_string_lossy().to_string(), size));
    }
    per.sort_by_key(|p| std::cmp::Reverse(p.1));
    (total, per)
}

/// Plain day files are compressed once their day has been over this long. A follower catching
/// up after a restart can still add lines to an older day: they go to a new plain file beside
/// the compressed one, and the next pass adds them to it.
const COMPRESS_AFTER_MS: i64 = 6 * 3_600_000;
/// How long a plain file must go unwritten before it is compressed.
const QUIET: Duration = Duration::from_secs(3600);

/// zstd-compress closed day files of every service and of Tugport's own log, one at a time
/// (logs shrink 20-70x). Lossless, so always on, unlike the cleanup below. Blocking.
pub fn compress(app: &App) {
    let closed_before = util::now_ms() - COMPRESS_AFTER_MS;
    for dir in std::fs::read_dir(app.paths.logs()).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        for f in std::fs::read_dir(dir.path()).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let p = f.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name.ends_with(".zst.tmp") {
                // Left by an interrupted pass; its plain file is still there.
                let _ = std::fs::remove_file(&p);
            } else if name.ends_with(".log")
                && day_start(&p) > 0
                && day_start(&p) + DAY_MS <= closed_before
                // A follower replaying an old day keeps its file open and written to: wait until it's quiet.
                && f.metadata().and_then(|m| m.modified()).is_ok_and(|m| m.elapsed().is_ok_and(|e| e > QUIET))
                && let Err(e) = compress_file(&p)
            {
                // A full disk, say: don't leave a half-written copy taking more of it.
                let _ = std::fs::remove_file(p.with_extension("log.zst.tmp"));
                tracing::warn!("compressing {}: {e:#}", p.display());
            }
        }
    }
}

fn compress_file(log: &Path) -> Result<()> {
    let zst = log.with_extension("log.zst");
    let tmp = log.with_extension("log.zst.tmp");
    let len = std::fs::metadata(log)?.len();
    // A day compressed before keeps its frames and gets this file as one more (zstd reads them as one stream).
    if zst.exists() {
        std::fs::copy(&zst, &tmp)?;
    } else {
        std::fs::File::create(&tmp)?;
    }
    let out = std::fs::OpenOptions::new().append(true).open(&tmp)?;
    let mut enc = zstd::Encoder::new(out, 3)?;
    enc.include_checksum(true)?;
    std::io::copy(&mut std::io::Read::take(std::fs::File::open(log)?, len), &mut enc)?;
    enc.finish()?.sync_all()?;
    // Lines added meanwhile: try again next pass.
    if std::fs::metadata(log)?.len() != len {
        std::fs::remove_file(&tmp)?;
        return Ok(());
    }
    std::fs::rename(&tmp, &zst)?;
    // One added in the instant since (or a crash right here) keeps the plain file: the next pass appends
    // it whole, so that day's lines show twice for good rather than lose any.
    if std::fs::metadata(log)?.len() == len {
        std::fs::remove_file(log)?;
    }
    Ok(())
}

/// Optional cleanup (off by default): delete the oldest day files beyond the size or age cap.
pub fn cleanup(app: &App) -> Result<usize> {
    let s = app.settings().log_cleanup;
    if !s.enabled {
        return Ok(0);
    }
    let mut files: Vec<(PathBuf, i64, u64)> = vec![];
    for dir in std::fs::read_dir(app.paths.logs())?.flatten() {
        for f in std::fs::read_dir(dir.path()).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let p = f.path();
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            files.push((p.clone(), day_start(&p), size));
        }
    }
    files.sort_by_key(|f| f.1);
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    let cap = (s.max_gb * 1024.0 * 1024.0 * 1024.0) as u64;
    let oldest_kept = s.max_days.map(|d| util::now_ms() - i64::from(d) * DAY_MS);
    let mut removed = 0;
    for (path, start, size) in files {
        let too_old = oldest_kept.is_some_and(|o| start + DAY_MS < o);
        if !too_old && total <= cap {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!("log cleanup removed {removed} old files");
    }
    Ok(removed)
}

/// Tugport's own log: JSON lines in data/logs/_tugport plus the last lines in memory.
pub struct SelfLog {
    pub recent: Mutex<VecDeque<String>>,
    file: Mutex<Option<(String, std::fs::File)>>,
    dir: PathBuf,
}

impl SelfLog {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&dir);
        Arc::new(SelfLog { recent: Mutex::new(VecDeque::with_capacity(2000)), file: Mutex::new(None), dir })
    }

    fn write_line(&self, line: &str) {
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        {
            let mut r = util::lock(&self.recent);
            if r.len() >= 2000 {
                r.pop_front();
            }
            r.push_back(line.to_string());
        }
        let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let mut f = util::lock(&self.file);
        if f.as_ref().is_none_or(|(d, _)| *d != day) {
            *f = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join(format!("{day}.log"))).ok().map(|file| (day, file));
        }
        if let Some((_, file)) = f.as_mut() {
            let _ = writeln!(file, "{line}");
        }
    }
}

impl Write for &SelfLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for line in String::from_utf8_lossy(buf).lines() {
            self.write_line(line);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SelfLogHandle {
    type Writer = &'a SelfLog;
    fn make_writer(&'a self) -> Self::Writer {
        &self.0
    }
}

#[derive(Clone)]
pub struct SelfLogHandle(pub Arc<SelfLog>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_docker_timestamps() {
        let (ts, text) = split_timestamp("2026-10-22T21:00:33.807623456Z hello world");
        assert_eq!(text, "hello world");
        assert_eq!(ts, chrono::DateTime::parse_from_rfc3339("2026-10-22T21:00:33.807Z").unwrap().timestamp_millis());
    }

    #[test]
    fn compresses_closed_days_and_still_finds_and_cleans_them() {
        let app = crate::app::App::test();
        let dir = service_dir(&app, "svc");
        std::fs::create_dir_all(&dir).unwrap();
        let (now, old) = (util::now_ms(), util::now_ms() - 3 * DAY_MS);
        let line = |ts: i64, text: &str| format!("{ts}\tr1\tstdout\t{text}\n");
        let found = |since: Option<i64>| {
            let q = Query { since, until: None, q: None, replica: None, limit: 100 };
            search(&app, "svc", &q).unwrap().into_iter().map(|l| l.line).collect::<Vec<_>>()
        };
        std::fs::write(day_file(&dir, old), line(old, "first")).unwrap();
        std::fs::write(day_file(&dir, now), line(now, "today")).unwrap();
        std::fs::write(dir.join("2026-01-01.log.zst.tmp"), "half written").unwrap();
        compress(&app);
        assert!(day_file(&dir, old).exists(), "a file written within the hour waits");
        let quiet = |p: PathBuf| std::fs::File::options().append(true).open(p).unwrap().set_modified(std::time::SystemTime::now() - QUIET * 2).unwrap();
        quiet(day_file(&dir, old));
        quiet(day_file(&dir, now));
        compress(&app);
        let zst = day_file(&dir, old).with_extension("log.zst");
        assert!(zst.exists() && !day_file(&dir, old).exists(), "a closed day is compressed");
        assert!(day_file(&dir, now).exists(), "today stays plain");
        assert!(!dir.join("2026-01-01.log.zst.tmp").exists());
        assert_eq!(found(None), ["first", "today"]);

        // A follower catching up after a restart adds to the compressed day: read beside it, then folded in.
        std::fs::write(day_file(&dir, old), line(old + 1, "late")).unwrap();
        assert_eq!(found(None), ["first", "late", "today"]);
        quiet(day_file(&dir, old));
        compress(&app);
        assert!(!day_file(&dir, old).exists());
        assert_eq!(found(None), ["first", "late", "today"]);
        // One bad byte doesn't hide the lines after it.
        let mut bad = format!("{}\tr1\tstdout\tbad ", now + 1).into_bytes();
        bad.extend(b"\xff\n");
        bad.extend(line(now + 2, "after").into_bytes());
        std::fs::OpenOptions::new().append(true).open(day_file(&dir, now)).unwrap().write_all(&bad).unwrap();
        assert_eq!(found(Some(now - 1000)), ["today", "bad \u{fffd}", "after"]);
        let q = Query { since: None, until: Some(old + 1), q: None, replica: None, limit: 100 };
        assert_eq!(search(&app, "svc", &q).unwrap().into_iter().map(|l| l.line).collect::<Vec<_>>(), ["first", "late"]);

        // Cleanup dates compressed days by their name: a recent one stays, one past max_days goes.
        let log_cleanup = crate::app::LogCleanup { enabled: true, max_gb: 1.0, max_days: Some(30) };
        app.db.set_setting("instance", &crate::app::Settings { log_cleanup, ..Default::default() }).unwrap();
        std::fs::copy(&zst, dir.join("2020-01-01.log.zst")).unwrap();
        assert_eq!(cleanup(&app).unwrap(), 1);
        assert!(zst.exists() && !dir.join("2020-01-01.log.zst").exists());
    }
}
