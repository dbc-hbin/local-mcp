use super::{Call, Workspace, valid_id};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    project: String,
    op: Option<String>,
    revision: Option<u64>,
    task: Option<Target>,
    phase: Option<String>,
    list: Option<Vec<Phase>>,
    items: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Target {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Phase {
    phase: String,
    items: Vec<String>,
}

const DEFAULT_PHASE: &str = "Tasks";

#[derive(Serialize, Deserialize)]
struct Item {
    task: String,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
}

impl Item {
    fn phase(&self) -> &str {
        self.phase.as_deref().unwrap_or(DEFAULT_PHASE)
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    InProgress,
    Done,
    Abandoned,
}

fn append(plan: &mut Vec<Item>, phase: Option<String>, items: Vec<String>) -> Result<()> {
    ensure!(
        !items.is_empty() && plan.len() + items.len() <= 256,
        "expected 1..256 items"
    );
    let name = phase.as_deref().unwrap_or(DEFAULT_PHASE);
    ensure!(name.len() <= 2048, "oversized phase");
    let at = plan
        .iter()
        .rposition(|i| i.phase() == name)
        .map_or(plan.len(), |last| last + 1);
    for (offset, task) in items.into_iter().enumerate() {
        ensure!(
            !task.trim().is_empty() && task.len() <= 2048 && !plan.iter().any(|i| i.task == task),
            "empty, duplicate or oversized item"
        );
        plan.insert(
            at + offset,
            Item {
                task,
                status: Status::Pending,
                phase: phase.clone(),
            },
        );
    }
    Ok(())
}

impl Call {
    pub(crate) fn todo(&self, args: Value, deadline: Instant) -> Result<Value> {
        let Change {
            project,
            op,
            revision,
            task,
            phase,
            list,
            items,
        } = serde_json::from_value(args)?;
        ensure!(valid_id(&project), "invalid project name");
        let op = op.as_deref().unwrap_or("view");
        let ws = Workspace::snapshot(false, deadline)?;
        ws.authorize("tool", op != "view")?;
        let mut db = self.run.ledger.lock()?;
        let tx = db.transaction()?;
        let (mut version, data): (u64, String) = tx
            .query_row(
                "SELECT revision,items FROM plans WHERE project=?1",
                [&project],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, "[]".into()));
        ensure!(
            revision.is_none_or(|n| n == version),
            "plan revision changed; view the plan first"
        );
        let mut plan: Vec<Item> = serde_json::from_str(&data)?;
        if let Some(groups) = &list {
            ensure!(
                op == "init" && !groups.is_empty(),
                "expected a nonempty list for init"
            );
            ensure!(
                items.is_none() && phase.is_none(),
                "use list or items, not both"
            );
        }
        if let Some(name) = &phase {
            ensure!(
                !name.trim().is_empty() && name.len() <= 2048,
                "invalid phase"
            );
        }
        match op {
            "view" => ensure!(
                items.is_none() && task.is_none() && phase.is_none(),
                "view takes no task, phase or items"
            ),
            "init" | "append" => {
                ensure!(task.is_none(), "expected items, not task");
                if op == "init" {
                    ensure!(
                        version == 0 || revision == Some(version),
                        "specify current revision to replace an existing plan"
                    );
                    plan.clear();
                }
                if let Some(list) = list {
                    for Phase { phase, items } in list {
                        ensure!(!phase.trim().is_empty(), "empty phase");
                        ensure!(!plan.iter().any(|i| i.phase() == phase), "duplicate phase");
                        append(&mut plan, Some(phase), items)?;
                    }
                } else {
                    let phase = phase.or_else(|| {
                        plan.iter()
                            .find(|i| i.status == Status::InProgress)
                            .or_else(|| plan.last())
                            .and_then(|i| i.phase.clone())
                    });
                    append(&mut plan, phase, items.context("expected items")?)?;
                }
            }
            "start" | "done" | "drop" | "rm" => {
                let targets = match (task, items, &phase) {
                    (Some(Target::One(name)), None, None) => vec![name],
                    (Some(Target::Many(names)), None, None) => names,
                    (None, Some(names), None) if op != "start" => names,
                    (None, None, Some(_)) if op != "start" => Vec::new(),
                    _ => bail!("specify one task for start, otherwise task, items or phase"),
                };
                if op == "start" {
                    ensure!(targets.len() == 1, "start requires one task");
                }
                if let Some(name) = &phase {
                    ensure!(plan.iter().any(|i| i.phase() == name), "unknown phase");
                } else {
                    ensure!(!targets.is_empty(), "empty task list");
                }
                ensure!(targets.len() <= 256, "too many tasks");
                for name in &targets {
                    ensure!(plan.iter().any(|i| i.task == *name), "unknown task");
                }
                let selected = |i: &Item| {
                    if targets.is_empty() {
                        phase.as_deref() == Some(i.phase())
                    } else {
                        targets.contains(&i.task)
                    }
                };
                if op == "rm" {
                    plan.retain(|i| !selected(i));
                } else {
                    for i in &mut plan {
                        if selected(i) {
                            i.status = match op {
                                "start" => {
                                    ensure!(i.status != Status::Done, "task already done");
                                    Status::InProgress
                                }
                                "drop" => Status::Abandoned,
                                _ => Status::Done,
                            };
                        } else if op == "start" && i.status == Status::InProgress {
                            i.status = Status::Pending;
                        }
                    }
                }
            }
            _ => bail!("unknown plan operation"),
        }
        if op != "view" {
            if !plan.iter().any(|i| i.status == Status::InProgress)
                && let Some(next) = plan.iter_mut().find(|i| i.status == Status::Pending)
            {
                next.status = Status::InProgress;
            }
            version += 1;
            tx.execute("INSERT INTO plans VALUES(?1,?2,?3) ON CONFLICT(project) DO UPDATE SET revision=excluded.revision,items=excluded.items",params![project,version,serde_json::to_string(&plan)?])?;
        }
        let value = json!({"project":project,"revision":version,"items":plan});
        self.record(&tx, Ok(&value))?;
        tx.commit()?;
        Ok(value)
    }
}
