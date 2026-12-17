use std::{
    ffi::OsString,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use cap_std::fs::{
    Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt, Permissions, PermissionsExt,
};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::LIMIT;
use crate::workspace::Workspace;

pub(super) type Id = (u64, u64);
const NEW_MODE: u32 = 0o600;

fn id(meta: &Metadata) -> Id {
    (meta.dev(), meta.ino())
}

// Rename/link changes ctime, but not these fields. Check them as well as the
// published bytes before touching a path during recovery.
pub(super) type Stamp = (Id, u32, i64, i64);
fn stamp(meta: &Metadata) -> Stamp {
    (id(meta), meta.mode(), meta.mtime(), meta.mtime_nsec())
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Version {
    stamp: Stamp,
    changed: (i64, i64),
    size: u64,
}

impl Version {
    fn of(meta: &Metadata) -> Self {
        Self {
            stamp: stamp(meta),
            changed: (meta.ctime(), meta.ctime_nsec()),
            size: meta.len(),
        }
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
enum Snapshot {
    Absent,
    File { hash: String, mode: u32 },
}

impl Snapshot {
    fn of(text: Option<&str>, permissions: Option<&Permissions>) -> Self {
        match text {
            None => Self::Absent,
            Some(text) => Self::File {
                hash: blake3::hash(text.as_bytes()).to_hex().to_string(),
                mode: permissions.map_or(NEW_MODE, |p| p.mode() & 0o7777),
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    pub path: String,
    anchor: PathBuf,
    directory: Id,
    temp_id: String,
    before: (Option<Version>, Snapshot),
    after: Snapshot,
}

impl Intent {
    pub fn compare(&self, ws: &Workspace, current: &Target) -> Result<(bool, bool)> {
        // Newly created parents may extend, but never replace, the original anchor.
        ensure!(
            current.anchor.starts_with(&self.anchor),
            "missing original directory"
        );
        if current.anchor == self.anchor {
            ensure!(
                current.anchor_id == self.directory,
                "target directory changed"
            );
        } else {
            let (root, _) = ws.resolve(&current.path)?;
            checked_dir(root, &self.anchor, self.directory)?;
        }
        let actual = Snapshot::of(current.before.as_deref(), current.permissions.as_ref());
        current.check_original(ws)?;
        // A crash while staging a replacement can leave the input intact.
        let temp = temp_name(Uuid::parse_str(&self.temp_id)?);
        let unchanged = current.anchor == self.anchor
            && current.version == self.before.0
            && actual == self.before.1
            && metadata(&current.parent(ws)?, Path::new(&temp))?.is_none();
        Ok((unchanged, actual == self.after))
    }
}

fn temp_name(id: Uuid) -> String {
    format!(".lmcp-{id}.tmp")
}

fn checked_dir(root: &Dir, anchor: &Path, expected: Id) -> Result<Dir> {
    let dir = if anchor.as_os_str().is_empty() {
        root.try_clone()?
    } else {
        root.open_dir(anchor)?
    };
    ensure!(
        id(&dir.dir_metadata()?) == expected,
        "target directory changed"
    );
    Ok(dir)
}

fn metadata(dir: &Dir, name: &Path) -> Result<Option<Metadata>> {
    match dir.symlink_metadata(name) {
        Ok(meta) => {
            ensure!(meta.is_file(), "target is not a regular file");
            Ok(Some(meta))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read(
    dir: &Dir,
    name: &Path,
    meta: &Metadata,
    budget: usize,
    deadline: Option<&Workspace>,
) -> Result<String> {
    ensure!(
        meta.len() <= budget as u64,
        "existing file data exceeds the 64 MiB transaction limit"
    );
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    let mut file = dir.open_with(name, &opts)?;
    let version = Version::of(meta);
    ensure!(
        Version::of(&file.metadata()?) == version,
        "file changed before reading"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let mut buffer = [0; 32768];
    loop {
        if let Some(ws) = deadline {
            ws.check()?;
        }
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        ensure!(
            bytes.len() + n <= meta.len() as usize,
            "file grew during read"
        );
        bytes.extend_from_slice(&buffer[..n]);
    }
    ensure!(
        bytes.len() as u64 == meta.len() && Version::of(&file.metadata()?) == version,
        "file changed during read"
    );
    String::from_utf8(bytes).context("expected UTF-8 text")
}

pub(super) struct Target {
    pub path: String,
    pub before: Option<String>,
    pub permissions: Option<Permissions>,
    version: Option<Version>,
    anchor: PathBuf,
    anchor_id: Id,
    tail: PathBuf,
    temp_id: Uuid,
}

pub(super) struct CreatedDir {
    parent: Dir,
    name: OsString,
    id: Id,
}

impl CreatedDir {
    pub fn undo(self) -> Result<()> {
        ensure!(
            id(&self.parent.symlink_metadata(&self.name)?) == self.id,
            "directory changed"
        );
        self.parent.remove_dir(self.name)?;
        Ok(())
    }
}

impl Target {
    pub fn inspect(ws: &Workspace, path: String, budget: usize) -> Result<Self> {
        let (root, relative) = ws.resolve(&path)?;
        ensure!(
            relative.file_name().is_some() && !path.ends_with('/') && !path.ends_with("/."),
            "expected a file path"
        );
        let mut anchor = relative.parent().context("missing parent")?.to_owned();
        let dir = loop {
            ws.check()?;
            if anchor.as_os_str().is_empty() {
                break root.try_clone()?;
            }
            match root.open_dir(&anchor) {
                Ok(d) => break d,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    anchor.pop();
                }
                Err(e) => return Err(e.into()),
            }
        };
        let tail = relative.strip_prefix(&anchor)?.to_owned();
        let meta = metadata(&dir, &tail)?;
        let before = meta
            .as_ref()
            .map(|m| read(&dir, &tail, m, budget, Some(ws)))
            .transpose()?;
        Ok(Self {
            path,
            before,
            permissions: meta.as_ref().map(Metadata::permissions),
            version: meta.as_ref().map(Version::of),
            anchor,
            anchor_id: id(&dir.dir_metadata()?),
            tail,
            temp_id: Uuid::new_v4(),
        })
    }

    pub fn intent(&self, after: Option<&str>, permissions: Option<&Permissions>) -> Intent {
        Intent {
            path: self.path.clone(),
            anchor: self.anchor.clone(),
            directory: self.anchor_id,
            temp_id: self.temp_id.to_string(),
            before: (
                self.version.clone(),
                Snapshot::of(self.before.as_deref(), self.permissions.as_ref()),
            ),
            after: Snapshot::of(after, permissions),
        }
    }

    pub fn original_stamp(&self) -> Option<Stamp> {
        self.version.as_ref().map(|v| v.stamp)
    }
    pub fn key(&self) -> (Id, PathBuf) {
        (self.anchor_id, self.tail.clone())
    }

    fn parent(&self, ws: &Workspace) -> Result<Dir> {
        let (root, relative) = ws.resolve(&self.path)?;
        ensure!(
            relative == self.anchor.join(&self.tail),
            "target path changed"
        );
        checked_dir(root, &self.anchor, self.anchor_id)
    }

    pub fn prepare(&mut self, ws: &Workspace, created: &mut Vec<CreatedDir>) -> Result<()> {
        let mut parent = self.parent(ws)?;
        for name in self.tail.parent().context("missing parent")?.iter() {
            ws.check()?;
            let made = match parent.create_dir(name) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                Err(e) => return Err(e.into()),
            };
            let meta = parent.symlink_metadata(name)?;
            ensure!(meta.is_dir(), "expected a directory");
            let next = parent.open_dir(name)?;
            ensure!(id(&next.dir_metadata()?) == id(&meta), "directory changed");
            if made {
                created.push(CreatedDir {
                    parent,
                    name: name.to_owned(),
                    id: id(&meta),
                });
            }
            self.anchor.push(name);
            self.anchor_id = id(&meta);
            parent = next;
        }
        self.tail = self.tail.file_name().context("missing filename")?.into();
        self.check_original(ws)
    }

    pub fn check_original(&self, ws: &Workspace) -> Result<()> {
        let current = metadata(&self.parent(ws)?, &self.tail)?;
        ensure!(
            current.as_ref().map(Version::of) == self.version,
            "file changed since preflight"
        );
        Ok(())
    }

    pub fn verify(
        &self,
        ws: &Workspace,
        expected: Option<&str>,
        installed: Option<Stamp>,
        deadline: bool,
    ) -> Result<()> {
        let dir = self.parent(ws)?;
        let meta = metadata(&dir, &self.tail)?;
        ensure!(
            meta.as_ref().map(stamp) == installed,
            "target identity or metadata changed"
        );
        if let (Some(meta), Some(text)) = (meta, expected) {
            ensure!(
                read(&dir, &self.tail, &meta, LIMIT, deadline.then_some(ws))? == text,
                "target contents changed"
            );
        }
        Ok(())
    }

    // Recheck after writing the temp file, immediately before publishing. Cleanup and
    // rollback still run if the tool's deadline expired while the change was in flight.
    pub fn publish(
        &self,
        ws: &Workspace,
        content: Option<&str>,
        permissions: Option<Permissions>,
        rollback: Option<(Option<&str>, Option<Stamp>)>,
    ) -> Result<Option<Stamp>> {
        let dir = self.parent(ws)?;
        let check = || match rollback {
            Some((expected, installed)) => self.verify(ws, expected, installed, false),
            None => {
                ws.check()?;
                self.check_original(ws)
            }
        };
        let Some(text) = content else {
            check()?;
            dir.remove_file(&self.tail)?;
            return Ok(None);
        };
        let temp = temp_name(if rollback.is_some() {
            Uuid::new_v4()
        } else {
            self.temp_id
        });
        let mut file = dir.open_with(
            &temp,
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(NEW_MODE),
        )?;
        let missing = rollback.map_or(self.before.is_none(), |(expected, _)| expected.is_none());
        let result = (|| -> Result<Option<Stamp>> {
            for chunk in text.as_bytes().chunks(65536) {
                if rollback.is_none() {
                    ws.check()?;
                }
                file.write_all(chunk)?;
            }
            if let Some(mode) = permissions {
                file.set_permissions(mode)?;
            }
            file.sync_all()?;
            let installed = stamp(&file.metadata()?);
            check()?;
            ensure!(
                stamp(&dir.symlink_metadata(&temp)?) == installed,
                "temporary file changed"
            );
            if missing {
                // A link publishes atomically without clobbering a concurrently created file.
                dir.hard_link(&temp, &dir, &self.tail)?;
            } else {
                dir.rename(&temp, &dir, &self.tail)?;
            }
            Ok(Some(installed))
        })();
        if (result.is_err() || missing)
            && let (Ok(current), Ok(ours)) = (dir.symlink_metadata(&temp), file.metadata())
            && id(&current) == id(&ours)
        {
            let _ = dir.remove_file(&temp);
        }
        result
    }
}
