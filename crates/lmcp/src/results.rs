//! Only explicit previews spill. The URI names a result, not a filesystem path.
mod git;

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::OFlags;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    reader::{Lines, parse_lines},
    workspace::Workspace,
};

const DIR: &str = "../artifacts";
const MIB: usize = 1024 * 1024;
const MAX_FILE: usize = 64 * MIB;
const MAX_TOTAL: u64 = 256 * MIB as u64;
const MAX_FILES: usize = 1024;
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const EXPIRED: &str = "result missing, expired or inaccessible under current workspace permissions";
// The daemon is the only writer. Serialize quota decisions and publication, not reads.
static PUBLICATION: Mutex<()> = Mutex::new(());

fn directory() -> Result<&'static Path> {
    let path = Path::new(DIR);
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0,
        "artifacts must be a private directory"
    );
    Ok(path)
}

fn hex(id: &str, length: usize) -> bool {
    id.len() == length
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn filename(id: &str, revision: &str) -> Result<PathBuf> {
    ensure!(hex(id, 32), "invalid result ID");
    let scope = blake3::hash(revision.as_bytes());
    Ok(directory()?.join(format!("{id}.{scope}.log")))
}

fn fresh(time: SystemTime) -> bool {
    time.elapsed().is_ok_and(|age| age < TTL)
}

pub(crate) fn prune() -> Result<()> {
    // Called at startup, before there can be a live temporary file.
    reserve(0)
}

fn reserve(incoming: u64) -> Result<()> {
    let mut retained = Vec::new();
    for item in fs::read_dir(directory()?)? {
        let item = item?;
        let name = item.file_name();
        let Some((id, suffix)) = name.to_str().and_then(|s| s.split_once('.')) else {
            continue;
        };
        if !hex(id, 32) {
            continue;
        }
        if suffix == "tmp" && incoming == 0 {
            fs::remove_file(item.path())?;
        } else if suffix
            .strip_suffix(".log")
            .is_some_and(|scope| hex(scope, 64))
        {
            let meta = item.metadata()?;
            ensure!(meta.is_file(), "invalid result file");
            retained.push((meta.modified()?, item.path(), meta.len()));
        }
    }
    retained.sort_unstable();
    let mut count = usize::from(incoming != 0);
    let mut bytes = incoming;
    for (time, path, len) in retained.into_iter().rev() {
        if !fresh(time) || count == MAX_FILES || len > MAX_TOTAL - bytes {
            fs::remove_file(path)?;
        } else {
            count += 1;
            bytes += len;
        }
    }
    Ok(())
}

pub(crate) fn validate_budget(budget: usize) -> Result<()> {
    ensure!(
        (1..=16 * MIB).contains(&budget),
        "preview_bytes must be between 1 and 16777216 bytes"
    );
    Ok(())
}

pub(crate) fn preview(
    value: Value,
    budget: usize,
    deadline: Instant,
    revision: &str,
) -> Result<Value> {
    validate_budget(budget)?;
    let serialized;
    let text = match &value {
        Value::String(s) => s.as_str(),
        other => {
            serialized = serde_json::to_string(other)?;
            &serialized
        }
    };
    if text.len() <= budget {
        return Ok(value);
    }
    ensure!(
        text.len() <= MAX_FILE,
        "result exceeds 64 MiB spill limit; not saved"
    );
    let ws = Workspace::snapshot(false, deadline)?;
    ensure!(
        revision == ws.revision(),
        "workspace permissions changed before preview"
    );
    let id = Uuid::new_v4().simple().to_string();
    let path = filename(&id, revision)?;
    let temporary = directory()?.join(format!("{id}.tmp"));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let mut publish = || -> Result<()> {
        for chunk in text.as_bytes().chunks(MIB) {
            ws.check()?;
            file.write_all(chunk)?;
        }
        file.sync_all()?;
        let _guard = PUBLICATION
            .lock()
            .map_err(|_| anyhow::anyhow!("result storage unavailable"))?;
        ws.check()?;
        reserve(text.len() as u64)?;
        fs::rename(&temporary, &path)?;
        Ok(())
    };
    if let Err(error) = publish() {
        fs::remove_file(&temporary)?;
        return Err(error);
    }
    let mut cut = budget;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    Ok(json!({
        "preview": &text[..cut], "truncated": true, "recoverable": true,
        "uri": format!("local://{id}.log"), "format": if value.is_string() { "text" } else { "json" },
        "totalBytes": text.len(), "omittedBytes": text.len()-cut,
        "omittedRange": {"start": cut, "endExclusive": text.len()}
    }))
}

pub(crate) fn read(path: &str, deadline: Instant) -> Result<Value> {
    ensure!(path.len() <= 4096, "result URI too long");
    if let Some(method) = path.strip_prefix("git://") {
        return git::read(&Workspace::open(false, deadline)?, method);
    }
    let body = path
        .strip_prefix("local://")
        .context("invalid result URI")?;
    let (name, selector) = body
        .split_once(':')
        .map_or((body, None), |(name, suffix)| (name, Some(suffix)));
    let id = name
        .strip_suffix(".log")
        .context("expected local://ID.log")?;
    let ws = Workspace::snapshot(false, deadline)?;
    let mut file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(filename(id, ws.revision())?)
        .context(EXPIRED)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.len() <= MAX_FILE as u64
            && fresh(meta.modified()?),
        EXPIRED
    );
    let text = if let Some(range) = selector.and_then(|s| s.strip_prefix("bytes=")) {
        byte_range(&mut file, range)?
    } else {
        let lines = match selector {
            None | Some("raw") => Lines::All,
            Some(suffix) => parse_lines(suffix)?,
        };
        select(&ws, BufReader::new(file), lines)?
    };
    ws.check()?;
    Ok(Value::String(text))
}

// For single-line JSON too large for a cell: byte offsets are zero-based. Round
// the end down only, so the next offset is exactly start + returned byte count.
fn byte_range(file: &mut File, range: &str) -> Result<String> {
    let (start, count) = range
        .split_once('+')
        .context("expected :bytes=START+COUNT")?;
    let start = start.parse::<u64>()?;
    let count = count.parse::<u64>()?;
    ensure!((1..=16 * MIB as u64).contains(&count), "invalid byte count");
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(count).read_to_end(&mut bytes)?;
    if let Err(error) = std::str::from_utf8(&bytes) {
        ensure!(
            error.error_len().is_none() && error.valid_up_to() != 0,
            "select complete UTF-8 characters"
        );
        bytes.truncate(error.valid_up_to());
    }
    Ok(String::from_utf8(bytes)?)
}

fn select(ws: &Workspace, mut reader: BufReader<File>, mut lines: Lines) -> Result<String> {
    if let Lines::Tail(count) = lines {
        let mut total = 0usize;
        while reader.skip_until(b'\n')? != 0 {
            total += 1;
            if total.is_multiple_of(8192) {
                ws.check()?;
            }
        }
        reader.rewind()?;
        lines = Lines::Ranges([(total.saturating_sub(count) + 1, total)].into());
    }
    let mut output = Vec::new();
    let mut number = 1;
    loop {
        ws.check()?;
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        for part in buf.split_inclusive(|&b| b == b'\n') {
            let include = match &mut lines {
                Lines::All => true,
                Lines::Ranges(ranges) => {
                    while ranges.front().is_some_and(|&(_, end)| end < number) {
                        ranges.pop_front();
                    }
                    let Some(&(start, _)) = ranges.front() else {
                        return Ok(String::from_utf8(output)?);
                    };
                    start <= number
                }
                Lines::Tail(_) => unreachable!(),
            };
            if include {
                if output.len() + part.len() > 16 * MIB {
                    bail!("result exceeds 16 MiB; select fewer lines or :bytes=START+COUNT");
                }
                output.extend_from_slice(part);
            }
            number += usize::from(part.ends_with(b"\n"));
        }
        let consumed = buf.len();
        reader.consume(consumed);
    }
    Ok(String::from_utf8(output)?)
}
