//! Parse every change against the original files before creating or replacing anything.
//! Workspace holds the write lock through planning, publication, and any rollback.
mod disk;
mod text;

use std::{
    collections::{BTreeSet, HashSet},
    path::PathBuf,
};

use anyhow::{Context, Result, bail, ensure};
use cap_std::fs::Permissions;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    patch::{self, Change},
    workspace::Workspace,
};
use disk::{Id, Intent, Target};

const LIMIT: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    input: String,
}

struct Step {
    target: Target,
    after: Option<String>,
    permissions: Option<Permissions>,
    // A move publishes its destination first. Its source deletion is the next step.
    move_destination: bool,
}

#[derive(Default)]
struct Plan {
    steps: Vec<Step>,
    files: HashSet<Id>,
    paths: BTreeSet<(Id, PathBuf)>,
    before_bytes: usize,
    after_bytes: usize,
}

impl Plan {
    fn inspect(&mut self, ws: &Workspace, path: String) -> Result<Target> {
        ws.check()?;
        let target = Target::inspect(ws, path.clone(), LIMIT - self.before_bytes)
            .with_context(|| format!("cannot inspect {path}"))?;
        if let Some((id, ..)) = target.original_stamp() {
            ensure!(self.files.insert(id), "duplicate file target: {path}");
        }
        let (dir, tail) = target.key();
        let key = if cfg!(target_os = "macos") {
            PathBuf::from(tail.to_string_lossy().to_lowercase())
        } else {
            tail
        };
        ensure!(self.paths.insert((dir, key)), "duplicate target: {path}");
        self.before_bytes += target.before.as_ref().map_or(0, String::len);
        Ok(target)
    }

    fn push(
        &mut self,
        target: Target,
        after: Option<String>,
        move_mode: Option<Permissions>,
    ) -> Result<()> {
        self.after_bytes += after.as_ref().map_or(0, String::len);
        ensure!(self.after_bytes <= LIMIT, "planned output exceeds 64 MiB");
        let move_destination = move_mode.is_some();
        let permissions = move_mode.or_else(|| target.permissions.clone());
        self.steps.push(Step {
            target,
            after,
            permissions,
            move_destination,
        });
        Ok(())
    }

    fn change(&mut self, ws: &Workspace, change: Change) -> Result<()> {
        match change {
            Change::Add { path, content } => {
                let target = self.inspect(ws, path)?;
                let result = text::overwrite(ws, target.before.as_deref(), content)?;
                self.push(target, Some(result), None)
            }
            Change::Delete { path } => {
                let target = self.inspect(ws, path)?;
                ensure!(
                    target.before.is_some(),
                    "cannot delete missing file: {}",
                    target.path
                );
                self.push(target, None, None)
            }
            Change::Update {
                path,
                move_to,
                hunks,
            } => {
                let source = self.inspect(ws, path)?;
                let original = source
                    .before
                    .as_deref()
                    .with_context(|| format!("missing file: {}", source.path))?;
                let result = patch::update(original, &hunks)
                    .with_context(|| format!("patch did not match {}", source.path))?;
                if let Some(destination) = move_to {
                    let dest = self.inspect(ws, destination)?;
                    self.push(dest, Some(result), source.permissions.clone())?;
                    self.push(source, None, None)
                } else {
                    self.push(source, Some(result), None)
                }
            }
        }
    }

    fn commit(mut self, ws: &Workspace, call: &crate::ledger::Call) -> Result<Value> {
        let mut previous: Option<&(Id, PathBuf)> = None;
        for key in &self.paths {
            ws.check()?;
            if let Some((dir, path)) = previous {
                ensure!(
                    *dir != key.0 || !key.1.starts_with(path),
                    "a file target is also a parent directory"
                );
            }
            previous = Some(key);
        }
        // Even preparing a missing parent directory is a filesystem mutation.
        let mut intents = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            ws.check()?;
            intents.push(
                step.target
                    .intent(step.after.as_deref(), step.permissions.as_ref()),
            );
        }
        call.plan(&serde_json::to_value(intents)?)?;
        let mut created = Vec::new();
        let mut done = Vec::new();
        let result = (|| -> Result<()> {
            for step in &mut self.steps {
                ws.check()?;
                step.target
                    .prepare(ws, &mut created)
                    .with_context(|| format!("cannot prepare {}", step.target.path))?;
            }
            for (index, step) in self.steps.iter().enumerate() {
                ws.check()?;
                let target = &step.target;
                if target.before == step.after && target.permissions == step.permissions {
                    target.check_original(ws)?;
                    continue;
                }
                if index > 0 && self.steps[index - 1].move_destination {
                    let dest = &self.steps[index - 1];
                    let installed = done
                        .last()
                        .filter(|(i, _)| *i == index - 1)
                        .map_or(dest.target.original_stamp(), |(_, id)| *id);
                    dest.target
                        .verify(ws, dest.after.as_deref(), installed, true)?;
                }
                let installed = target
                    .publish(ws, step.after.as_deref(), step.permissions.clone(), None)
                    .with_context(|| format!("could not commit {}", target.path))?;
                done.push((index, installed));
            }
            for &(index, installed) in &done {
                ws.check()?;
                let step = &self.steps[index];
                step.target
                    .verify(ws, step.after.as_deref(), installed, true)
                    .with_context(|| format!("could not verify {}", step.target.path))?;
            }
            ws.check()
        })();
        if let Err(error) = result {
            let mut conflicts = Vec::new();
            let mut restored = None;
            for (index, installed) in done.into_iter().rev() {
                let step = &self.steps[index];
                let target = &step.target;
                // Never remove the only surviving copy after an uncertain source deletion.
                if step.move_destination
                    && restored != Some(index + 1)
                    && self.steps[index + 1].target.check_original(ws).is_err()
                {
                    conflicts.push(format!("{} retained: move source uncertain", target.path));
                    continue;
                }
                let before = target.before.as_deref();
                let expected = Some((step.after.as_deref(), installed));
                match target
                    .publish(ws, before, target.permissions.clone(), expected)
                    .and_then(|id| target.verify(ws, before, id, false))
                {
                    Ok(()) => restored = Some(index),
                    Err(e) => conflicts.push(format!("{}: {e:#}", target.path)),
                }
            }
            for dir in created.into_iter().rev() {
                if let Err(e) = dir.undo() {
                    conflicts.push(format!("created directory: {e}"));
                }
            }
            if !conflicts.is_empty() {
                bail!("{error:#}; rollback conflicts: {}", conflicts.join("; "));
            }
            return Err(error.context("transaction not applied"));
        }
        let changed: Vec<_> = done
            .iter()
            .map(|(index, _)| &self.steps[*index].target.path)
            .collect();
        Ok(json!({"changed":changed}))
    }
}

pub(crate) fn recover(ws: &Workspace, plan: Value) -> Result<&'static str> {
    let intents: Vec<Intent> = serde_json::from_value(plan)?;
    ensure!(!intents.is_empty(), "empty file plan");
    let mut observed = Plan::default();
    let mut unchanged = true;
    let mut completed = true;
    for intent in intents {
        let target = observed.inspect(ws, intent.path.clone())?;
        let (before, after) = intent.compare(ws, &target)?;
        unchanged &= before;
        completed &= after;
        if !unchanged && !completed {
            return Ok("uncertain");
        }
    }
    ws.check()?;
    // A no-op already satisfies its intended result.
    Ok(if completed { "completed" } else { "failed" })
}

pub(crate) fn apply(
    ws: &Workspace,
    name: &str,
    args: Value,
    call: &crate::ledger::Call,
) -> Result<Value> {
    let mut plan = Plan::default();
    match name {
        "write" => {
            let Write { path, content } = serde_json::from_value(args)?;
            plan.change(ws, Change::Add { path, content })?;
        }
        "edit" => {
            let (path, edits) = serde_json::from_value::<text::Edit>(args)
                .context("expected path and either oldText/newText or edits")?
                .parts();
            let target = plan.inspect(ws, path)?;
            let original = target
                .before
                .as_deref()
                .with_context(|| format!("missing file: {}", target.path))?;
            let result = text::replace(ws, original, edits)?;
            plan.push(target, Some(result), None)?;
        }
        "apply_patch" => {
            let Patch { input } = serde_json::from_value(args)?;
            for change in patch::parse(&input)? {
                plan.change(ws, change)?;
            }
        }
        _ => bail!("unknown editing tool: {name}"),
    }
    plan.commit(ws, call)
}
