//! Read a repository at the selected root, never discover one above it. Native
//! operations have no pager, shell, external diff, hooks or remote transport.
use std::{
    fmt::Write,
    io::{ErrorKind, Read},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
use git2::{DiffFormat, DiffOptions, Repository, RepositoryOpenFlags, Status, StatusOptions};
use rustix::fs::OFlags;
use serde_json::Value;

use super::{MIB, Workspace};

const LIMIT: usize = 16 * MIB;
const TOO_LARGE: &str = "Git output exceeds 16 MiB";

pub(super) fn read(ws: &Workspace, method: &str) -> Result<Value> {
    let render = match method {
        "status" => status,
        "diff" => diff,
        "log" => log,
        _ => anyhow::bail!("expected git://status, git://diff or git://log"),
    };
    let root = ws.workdir(".")?.canonicalize()?;
    // libgit2 walks the worktree independently of Workspace::resolve.
    ensure!(
        !std::fs::canonicalize("..")?.starts_with(&root),
        "Git worktree contains daemon data; approve a separate repository"
    );
    let (dir, path) = ws.resolve(".git")?;
    let metadata = dir
        .open_dir(path)
        .context("approved root must contain a .git directory")?;
    check_metadata(ws, &metadata)?;
    if method != "log" {
        inspect_tree(ws, dir, false, 0, &mut 100_000)?;
    }
    let gitdir = root.join(".git");
    let repo = Repository::open_ext(
        &gitdir,
        RepositoryOpenFlags::NO_SEARCH | RepositoryOpenFlags::NO_DOTGIT,
        std::iter::empty::<&Path>(),
    )?;
    ensure!(
        repo.path() == gitdir && repo.workdir() == Some(root.as_path()),
        "Git directory or worktree outside approved root"
    );
    ws.check()?;
    let text = render(ws, &repo)?;
    ws.check()?;
    Ok(Value::String(text))
}

// Reject indirection before opening the repository: libgit2 can otherwise
// follow a commondir, config include, ref symlink or alternate object store.
fn check_metadata(ws: &Workspace, dir: &Dir) -> Result<()> {
    for name in [
        "commondir",
        "gitdir",
        "config.worktree",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        match dir.symlink_metadata(name) {
            Ok(_) => anyhow::bail!("Git metadata indirection is not supported: {name}"),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    inspect_tree(ws, dir, true, 0, &mut 100_000)?;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32);
    let mut config = String::new();
    match dir.open_with("config", &options) {
        Ok(file) => {
            file.take(MIB as u64 + 1).read_to_string(&mut config)?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    ensure!(
        config.len() <= MIB && !config.contains('\0'),
        "invalid Git config"
    );
    let config = config.trim_start_matches('\u{feff}').to_ascii_lowercase();
    for line in config.lines().map(str::trim_start) {
        ensure!(
            !line
                .strip_prefix('[')
                .is_some_and(|s| s.trim_start().starts_with("include"))
                && !line.starts_with("worktree")
                && !line.starts_with("attributesfile")
                && !line.starts_with("excludesfile"),
            "Git config path overrides and includes are not supported"
        );
    }
    Ok(())
}

// libgit2 opens ignore/attribute files with ordinary stat/open, not O_NOFOLLOW.
// Walk with directory capabilities and bound both depth and the number of entries.
fn inspect_tree(
    ws: &Workspace,
    dir: &Dir,
    metadata: bool,
    depth: usize,
    remaining: &mut usize,
) -> Result<()> {
    ensure!(depth <= 64, "Git inspection depth exceeded");
    for entry in dir.entries()? {
        ws.check()?;
        ensure!(*remaining > 0, "Git inspection exceeds 100000 entries");
        *remaining -= 1;
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if !metadata && name.as_encoded_bytes().eq_ignore_ascii_case(b".git") {
            ensure!(
                depth == 0 && kind.is_dir(),
                "nested Git repositories are not supported"
            );
            continue;
        }
        if kind.is_dir() {
            inspect_tree(ws, &dir.open_dir(name)?, metadata, depth + 1, remaining)?;
        } else if kind.is_symlink() {
            ensure!(
                !metadata
                    && ![".gitignore", ".gitattributes", ".gitmodules"]
                        .iter()
                        .any(|s| name.as_encoded_bytes().eq_ignore_ascii_case(s.as_bytes())),
                "Git metadata must not contain symbolic links"
            );
        } else {
            ensure!(kind.is_file(), "Git inspection refuses special files");
        }
    }
    Ok(())
}

fn status(ws: &Workspace, repo: &Repository) -> Result<String> {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .exclude_submodules(true)
        .update_index(false)
        .renames_head_to_index(false)
        .renames_index_to_workdir(false);
    let entries = repo.statuses(Some(&mut options))?;
    let mut out = String::new();
    for entry in entries.iter() {
        ws.check()?;
        let state = entry.status();
        let code = |pairs: &[(Status, char)]| {
            pairs
                .iter()
                .find(|(flag, _)| state.contains(*flag))
                .map_or(' ', |&(_, c)| c)
        };
        let (index, work) = if state.is_conflicted() {
            ('U', 'U')
        } else if state.is_wt_new() {
            ('?', '?')
        } else {
            (
                code(&[
                    (Status::INDEX_NEW, 'A'),
                    (Status::INDEX_DELETED, 'D'),
                    (Status::INDEX_MODIFIED, 'M'),
                    (Status::INDEX_TYPECHANGE, 'T'),
                ]),
                code(&[
                    (Status::WT_DELETED, 'D'),
                    (Status::WT_MODIFIED, 'M'),
                    (Status::WT_TYPECHANGE, 'T'),
                    (Status::WT_UNREADABLE, '!'),
                ]),
            )
        };
        let path = entry.path().context("non-UTF-8 Git path")?;
        if path.contains(['\n', '\r', '\t', '"', '\\']) {
            writeln!(out, "{index}{work} {path:?}")?;
        } else {
            writeln!(out, "{index}{work} {path}")?;
        }
        ensure!(out.len() <= LIMIT, TOO_LARGE);
    }
    Ok(out)
}

fn diff(ws: &Workspace, repo: &Repository) -> Result<String> {
    let mut options = DiffOptions::new();
    options
        .ignore_submodules(true)
        .update_index(false)
        .max_size(LIMIT as i64);
    let patch = repo.diff_index_to_workdir(None, Some(&mut options))?;
    let mut out = Vec::new();
    let mut overflow = false;
    let result = patch.print(DiffFormat::Patch, |_, _, line| {
        let origin = line.origin();
        let prefix = matches!(origin, '+' | '-' | ' ');
        overflow = out.len() + usize::from(prefix) + line.content().len() > LIMIT;
        if overflow || ws.check().is_err() {
            return false;
        }
        if prefix {
            out.push(origin as u8);
        }
        out.extend_from_slice(line.content());
        true
    });
    ws.check()?;
    ensure!(!overflow, TOO_LARGE);
    result?;
    String::from_utf8(out).context("non-UTF-8 Git diff")
}

fn log(ws: &Workspace, repo: &Repository) -> Result<String> {
    let mut commits = repo.revwalk()?;
    commits.push_head()?;
    let mut out = String::new();
    for id in commits.take(50) {
        ws.check()?;
        let id = id?;
        let commit = repo.find_commit(id)?;
        let subject = std::str::from_utf8(commit.summary_bytes().unwrap_or_default())?;
        ensure!(out.len() + subject.len() + 42 <= LIMIT, TOO_LARGE);
        writeln!(out, "{id} {subject}")?;
    }
    Ok(out)
}
