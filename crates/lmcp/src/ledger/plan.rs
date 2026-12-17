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
    task: Option<String>,
    items: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct Item {
    task: String,
    status: Status,
}
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    InProgress,
    Done,
}

impl Call {
    pub(crate) fn todo(&self, args: Value, deadline: Instant) -> Result<Value> {
        let Change {
            project,
            op,
            revision,
            task,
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
        match op {
            "view" => ensure!(
                items.is_none() && task.is_none(),
                "view takes no task or items"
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
                let items = items.context("expected items")?;
                ensure!(
                    !items.is_empty() && plan.len() + items.len() <= 256,
                    "expected 1..256 items"
                );
                for task in items {
                    ensure!(
                        !task.trim().is_empty()
                            && task.len() <= 2048
                            && !plan.iter().any(|i| i.task == task),
                        "empty, duplicate or oversized item"
                    );
                    plan.push(Item {
                        task,
                        status: Status::Pending,
                    });
                }
            }
            "start" | "done" => {
                ensure!(items.is_none(), "expected task, not items");
                let task = task.context("expected task")?;
                let index = plan
                    .iter()
                    .position(|i| i.task == task)
                    .context("unknown task")?;
                if op == "start" {
                    ensure!(plan[index].status != Status::Done, "task already done");
                    for i in &mut plan {
                        if i.status == Status::InProgress {
                            i.status = Status::Pending;
                        }
                    }
                    plan[index].status = Status::InProgress;
                } else {
                    plan[index].status = Status::Done;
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
