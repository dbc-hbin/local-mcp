use crate::workspace::Workspace;
use anyhow::{Context, Result, ensure};
use cap_std::fs::{Dir, File, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::{Regex, RegexBuilder};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{ErrorKind, Read},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_HITS: usize = 4096;
const MAX_FILE: u64 = 4 << 20;
const MAX_BYTES: u64 = 128 << 20;
const MAX_ENTRIES: usize = 50_000;
const MAX_IGNORE: u64 = 64 << 10;
const TTL: Duration = Duration::from_secs(15 * 60);

pub(crate) fn available() -> bool {
    #[cfg(target_os = "macos")]
    {
        static READY: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| lmcp_embedding::SentenceEmbedding::english().is_some());
        *READY
    }
    #[cfg(not(target_os = "macos"))]
    false
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    query: String,
    path: Option<String>,
    limit: Option<usize>,
}

#[derive(Default)]
pub(crate) struct Search {
    snapshots: Mutex<Vec<Arc<Snapshot>>>,
    patterns: Mutex<Vec<(String, Regex)>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: Option<String>,
    pattern: Option<String>,
    literal: Option<bool>,
    cursor: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Hit {
    Path(String),
    Line {
        path: String,
        line: usize,
        text: String,
        clipped: bool,
    },
}

#[derive(Default, Serialize)]
struct Stats {
    files: usize,
    bytes: u64,
    skipped: usize,
    omitted: usize,
    clipped: usize,
    partial: bool,
}

struct Snapshot {
    id: Uuid,
    created: Instant,
    revision: String,
    tool: String,
    scope: String,
    hits: Vec<Hit>,
    stats: Stats,
}

impl Search {
    pub(crate) fn find(&self, ws: &Workspace, args: Value) -> Result<Value> {
        ensure!(ws.semantic(), "semantic search is unavailable");
        let Find { query, path, limit } = serde_json::from_value(args)?;
        let limit = limit.unwrap_or(8);
        ensure!(
            !query.trim().is_empty() && query.len() <= 1024 && (1..=64).contains(&limit),
            "expected query up to 1024 bytes and limit 1..64"
        );
        let scope = path.unwrap_or_else(|| ".".into());
        let scan = Scan::run(ws, &scope, None, true)?;
        let texts: Vec<_> = scan
            .hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Line { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        let scores = rank(ws, &query, &texts)?;
        let mut ranked: Vec<_> = scan
            .hits
            .into_iter()
            .zip(scores)
            .filter_map(|(hit, score)| score.map(|s| (s, hit)))
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let total = ranked.len();
        let hits = ranked
            .into_iter()
            .take(limit)
            .map(|(score, hit)| {
                let mut hit = serde_json::to_value(hit)?;
                hit["score"] = score.into();
                Ok(hit)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(
            json!({"hits":hits,"scope":scope,"total":total,"scan":scan.stats,"truncated":scan.stats.partial || total>limit,"model":"macOS NLEmbedding en"}),
        )
    }

    fn pattern(&self, source: String) -> Result<Regex> {
        let cache = || {
            self.patterns
                .lock()
                .map_err(|_| anyhow::anyhow!("pattern cache unavailable"))
        };
        if let Some((_, re)) = cache()?.iter().find(|(key, _)| *key == source) {
            return Ok(re.clone());
        }
        // Compilation cannot stall other cache readers. Limit both DFA scratch and entry count.
        let re = RegexBuilder::new(&source)
            .size_limit(1 << 20)
            .dfa_size_limit(256 << 10)
            .build()?;
        let mut cache = cache()?;
        if cache.len() >= 8 {
            cache.remove(0);
        }
        cache.push((source, re.clone()));
        Ok(re)
    }
    pub(crate) fn run(&self, ws: &Workspace, name: &str, args: Value) -> Result<Value> {
        ws.check()?;
        ensure!(matches!(name, "grep" | "glob"), "unknown search tool");
        let Args {
            path,
            pattern,
            literal,
            cursor,
            limit,
        } = serde_json::from_value(args)?;
        let limit = limit.unwrap_or(50);
        ensure!((1..=500).contains(&limit), "limit must be 1..500");
        let (snapshot, start) = if let Some(cursor) = cursor {
            ensure!(
                path.is_none() && pattern.is_none() && literal.is_none(),
                "cursor only accepts limit"
            );
            let (id, offset) = cursor.split_once(':').context("invalid cursor")?;
            let id = Uuid::parse_str(id).context("invalid cursor")?;
            let start = offset.parse::<usize>().context("invalid cursor")?;
            let snapshot = self
                .snapshots
                .lock()
                .map_err(|_| anyhow::anyhow!("search cache unavailable"))?
                .iter()
                .find(|s| s.id == id && s.created.elapsed() < TTL)
                .cloned()
                .context("invalid or expired cursor; start a new search")?;
            ensure!(
                snapshot.tool == name && snapshot.revision == ws.revision(),
                "cursor belongs to another tool or workspace revision"
            );
            ensure!(start < snapshot.hits.len(), "invalid cursor offset");
            (snapshot, start)
        } else {
            let regex = if name == "grep" {
                let pattern = pattern.context("grep requires pattern")?;
                ensure!(pattern.len() <= 4096, "pattern too long");
                let pattern = if literal.unwrap_or(false) {
                    regex::escape(&pattern)
                } else {
                    pattern
                };
                Some(self.pattern(pattern)?)
            } else {
                ensure!(
                    pattern.is_none() && literal.is_none(),
                    "glob only accepts path and limit"
                );
                ensure!(path.is_some(), "glob requires path");
                None
            };
            let scope = path.unwrap_or_else(|| ".".into());
            let scan = Scan::run(ws, &scope, regex, false)?;
            ws.check()?;
            let snapshot = Arc::new(Snapshot {
                id: Uuid::new_v4(),
                created: Instant::now(),
                revision: ws.revision().to_owned(),
                tool: name.to_owned(),
                scope,
                hits: scan.hits,
                stats: scan.stats,
            });
            if snapshot.hits.len() > limit {
                let mut cache = self
                    .snapshots
                    .lock()
                    .map_err(|_| anyhow::anyhow!("search cache unavailable"))?;
                cache.retain(|s| s.created.elapsed() < TTL && s.revision == ws.revision());
                // New searches must not stop working while old cursors await expiry.
                if cache.len() == 8 {
                    cache.remove(0);
                }
                cache.push(snapshot.clone());
            }
            (snapshot, 0)
        };
        let end = (start + limit).min(snapshot.hits.len());
        let next = (end < snapshot.hits.len()).then(|| format!("{}:{end}", snapshot.id));
        Ok(json!({
            "hits": &snapshot.hits[start..end], "next_cursor": next,
            "truncated": next.is_some() || snapshot.stats.partial || snapshot.stats.clipped > 0,
            "scope": snapshot.scope, "total": snapshot.hits.len(), "scan": snapshot.stats,
        }))
    }
}

#[cfg(target_os = "macos")]
fn rank(ws: &Workspace, query: &str, texts: &[&String]) -> Result<Vec<Option<f64>>> {
    ws.check()?;
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let start = Instant::now();
    let model =
        lmcp_embedding::SentenceEmbedding::english().context("semantic search is unavailable")?;
    let check = || -> Result<()> {
        ws.check()?;
        ensure!(
            start.elapsed() < Duration::from_secs(3),
            "local embedding timed out"
        );
        Ok(())
    };
    let embed = |text: &str| -> Result<_> {
        check()?;
        let vector = model.vector(text);
        check()?;
        Ok(vector.and_then(|v| {
            let norm = v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
            (norm > 0.0).then_some((v, norm))
        }))
    };
    let (query, norm) = embed(query)?.context("local embedding failed; use English")?;
    texts
        .iter()
        .map(|text| {
            Ok(embed(text)?.map(|(vector, length)| {
                let dot: f64 = query
                    .iter()
                    .zip(vector)
                    .map(|(&q, x)| f64::from(q) * f64::from(x))
                    .sum();
                dot / (norm * length)
            }))
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn rank(_ws: &Workspace, _query: &str, _texts: &[&String]) -> Result<Vec<Option<f64>>> {
    anyhow::bail!("local embedding not installed")
}

// Open one component at a time. A rename must not redirect a checked entry,
// and a replacement FIFO must not stall the daemon before the identity check.
fn open(dir: &Dir, name: &str, expected: &Metadata) -> Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    let file = dir.open_with(name, &options)?;
    let actual = file.metadata()?;
    ensure!(
        (actual.dev(), actual.ino()) == (expected.dev(), expected.ino()),
        "search entry changed"
    );
    Ok(file)
}

struct Scan<'a> {
    ws: &'a Workspace,
    semantic: bool,
    regex: Option<Regex>,
    glob: Option<GlobSet>,
    recursive: bool,
    ignores: Vec<Gitignore>,
    ignore_bytes: usize,
    entries: usize,
    hit_bytes: usize,
    hits: Vec<Hit>,
    stats: Stats,
    stopped: bool,
}

impl<'a> Scan<'a> {
    fn run(ws: &'a Workspace, scope: &str, regex: Option<Regex>, semantic: bool) -> Result<Self> {
        ensure!(
            !scope.is_empty() && scope.len() <= 4096 && !scope.contains('\0'),
            "invalid search path"
        );
        ensure!(
            !Path::new(scope)
                .components()
                .any(|c| c == Component::ParentDir),
            "parent traversal is not allowed"
        );
        let (base, glob, recursive) = if let Some(index) = scope.find(['*', '?', '[', '{']) {
            let split = scope[..index].rfind('/').map_or(0, |i| i + 1);
            let pattern = &scope[split..];
            let glob = GlobBuilder::new(pattern).literal_separator(true).build()?;
            let set = GlobSetBuilder::new().add(glob).build()?;
            (
                &scope[..split],
                Some(set),
                pattern.contains('/') || pattern.contains("**"),
            )
        } else {
            (scope, None, true)
        };
        let (root, relative) = ws.resolve(base)?;
        let mut scan = Self {
            ws,
            semantic,
            regex,
            glob,
            recursive,
            ignores: vec![],
            ignore_bytes: 0,
            entries: 0,
            hit_bytes: 0,
            hits: vec![],
            stats: Stats::default(),
            stopped: false,
        };
        let mut dir = root.try_clone()?;
        let mut local = PathBuf::new();
        let mut display = PathBuf::from(base);
        if base == "." {
            display.clear();
        }
        // Seed rules above an explicit search subtree without scanning siblings.
        for component in relative.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            let name = name.to_str().context("invalid search path")?;
            ws.check()?;
            ensure!(!name.eq_ignore_ascii_case(".git"), "cannot search .git");
            scan.load_ignore(&dir, &local)?;
            local.push(name);
            let meta = dir.symlink_metadata(name)?;
            ensure!(meta.is_file() || meta.is_dir(), "unsupported search target");
            if scan.ignored(&local, meta.is_dir()) {
                return Ok(scan);
            }
            if meta.is_file() {
                ensure!(
                    scan.glob.is_none() && local == relative,
                    "expected a directory"
                );
                scan.file(&dir, name, &meta, scope)?;
                return Ok(scan);
            }
            dir = Dir::from_std_file(open(&dir, name, &meta)?.into_std());
        }
        scan.walk(&dir, &local, &display, Path::new(""), 0)?;
        Ok(scan)
    }

    fn load_ignore(&mut self, dir: &Dir, local: &Path) -> Result<()> {
        let meta = match dir.symlink_metadata(".gitignore") {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if !meta.is_file() {
            return Ok(());
        }
        let mut rules = String::new();
        open(dir, ".gitignore", &meta)?
            .take(MAX_IGNORE + 1)
            .read_to_string(&mut rules)?;
        ensure!(rules.len() as u64 <= MAX_IGNORE, ".gitignore too large");
        self.ignore_bytes += rules.len();
        ensure!(
            self.ignore_bytes <= 256 << 10,
            "search ignore rules exceed budget"
        );
        let mut builder = GitignoreBuilder::new(local);
        for rule in rules.lines() {
            self.ws.check()?;
            builder.add_line(None, rule)?;
        }
        self.ignores.push(builder.build()?);
        Ok(())
    }

    fn ignored(&self, local: &Path, directory: bool) -> bool {
        self.ignores
            .iter()
            .rev()
            .map(|rules| rules.matched(local, directory))
            .find(|m| !m.is_none())
            .is_some_and(|m| m.is_ignore())
    }

    fn walk(
        &mut self,
        dir: &Dir,
        local: &Path,
        display: &Path,
        relative: &Path,
        depth: usize,
    ) -> Result<()> {
        if depth >= 64 {
            self.stats.partial = true;
            return Ok(());
        }
        let inherited = self.ignores.len();
        self.load_ignore(dir, local)?;
        let mut names = Vec::new();
        for entry in dir.entries()? {
            self.ws.check()?;
            if self.entries == MAX_ENTRIES {
                self.stats.partial = true;
                self.ignores.truncate(inherited);
                return Ok(());
            }
            self.entries += 1;
            match entry?.file_name().into_string() {
                Ok(name) => names.push(name),
                Err(_) => self.stats.partial = true,
            }
        }
        names.sort_unstable();
        for name in names {
            self.ws.check()?;
            if self.stopped {
                break;
            }
            if name.eq_ignore_ascii_case(".git") {
                continue;
            }
            let meta = dir.symlink_metadata(&name)?;
            let path = local.join(&name);
            if self.ignored(&path, meta.is_dir()) {
                continue;
            }
            let shown = display.join(&name);
            let candidate = relative.join(&name);
            if meta.is_dir() && self.recursive {
                let child = Dir::from_std_file(open(dir, &name, &meta)?.into_std());
                self.walk(&child, &path, &shown, &candidate, depth + 1)?;
            } else if meta.is_file() && self.glob.as_ref().is_none_or(|g| g.is_match(&candidate)) {
                self.file(
                    dir,
                    &name,
                    &meta,
                    shown.to_str().context("invalid search path")?,
                )?;
            }
        }
        self.ignores.truncate(inherited);
        Ok(())
    }

    fn file(&mut self, dir: &Dir, name: &str, meta: &Metadata, path: &str) -> Result<()> {
        self.stats.files += 1;
        if self.regex.is_none() && !self.semantic {
            self.hit_bytes += path.len();
            self.hits.push(Hit::Path(path.to_owned()));
            self.stopped = self.full();
            self.stats.partial |= self.stopped;
            return Ok(());
        };
        if meta.len() > MAX_FILE {
            self.stats.skipped += 1;
            self.stats.partial = true;
            return Ok(());
        }
        let mut data = vec![];
        open(dir, name, meta)?
            .take(MAX_FILE + 1)
            .read_to_end(&mut data)?;
        self.stats.bytes += data.len() as u64;
        if self.stats.bytes > MAX_BYTES {
            self.stats.partial = true;
            self.stopped = true;
            return Ok(());
        }
        let text = match std::str::from_utf8(&data) {
            Ok(s) if !s.contains('\0') && data.len() as u64 <= MAX_FILE => s,
            _ => {
                self.stats.skipped += 1;
                self.stats.partial = true;
                return Ok(());
            }
        };
        let before = self.hits.len();
        for (i, line) in text.lines().enumerate() {
            if i % 128 == 0 || line.len() > 4096 {
                self.ws.check()?;
            }
            if !self.regex.as_ref().map_or_else(
                || {
                    line.chars()
                        .filter(|c| c.is_ascii_alphabetic())
                        .take(5)
                        .count()
                        == 5
                },
                |re| re.is_match(line),
            ) {
                continue;
            }
            if self.hits.len() - before >= if self.semantic { 24 } else { 256 } {
                self.stats.omitted += 1;
                self.stats.partial = true;
                continue;
            }
            let mut end = line.len().min(if self.semantic { 512 } else { 2048 });
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            let clipped = end < line.len();
            self.stats.clipped += usize::from(clipped);
            self.hit_bytes += path.len() + end;
            self.hits.push(Hit::Line {
                path: path.to_owned(),
                line: i + 1,
                text: line[..end].to_owned(),
                clipped,
            });
            if self.full() {
                self.stopped = true;
                self.stats.partial = true;
                break;
            }
        }
        Ok(())
    }

    fn full(&self) -> bool {
        self.hits.len() >= if self.semantic { 256 } else { MAX_HITS } || self.hit_bytes >= 4 << 20
    }
}
