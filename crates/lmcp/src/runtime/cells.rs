//! A handoff keeps one VM and one final result. A wait consumes the right to
//! wait, not the stored result or its read-only cell:// snapshot.
use super::{Emission, Output};
use crate::{
    delivery::{Batch, Destination, Event, Notice},
    ledger::Operation,
    workspace::Workspace,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const RETENTION: Duration = Duration::from_secs(5 * 60);
const KEEP: usize = 256;
// Preserve the previous worst-case payload budget (8 cells at 16 MiB each).
const MAX_BYTES: usize = 128 * super::MIB;
const REPLY_LIMIT: usize = 8;
const PREVIEW: usize = 8192;

#[derive(Default)]
pub(crate) struct Cells(Mutex<Registry>);

#[derive(Default)]
struct Registry {
    running: Vec<Arc<Cell>>,
    finished: VecDeque<Completed>,
    bytes: usize,
}

struct Completed {
    cell: Arc<Cell>,
    expires: Instant,
    bytes: usize,
}

impl Registry {
    // Completion order is also expiry order. A preview or wait never changes it.
    fn prune(&mut self, now: Instant) {
        while let Some(oldest) = self.finished.front() {
            if oldest.expires > now && self.finished.len() <= KEEP && self.bytes <= MAX_BYTES {
                break;
            }
            self.bytes -= oldest.bytes;
            self.finished.pop_front();
        }
    }
}

pub(super) struct Cell {
    pub id: String,
    owner: Destination,
    operation: Operation,
    started: Instant,
    state: Mutex<State>,
    ready: Condvar,
    notice: Notice,
}

#[derive(Default)]
struct State {
    result: Option<Arc<Output>>,
    waiting: bool,
    consumed: bool,
}

impl Cell {
    pub fn new(owner: Destination, operation: Operation) -> Self {
        Self {
            id: format!("cell_{}", uuid::Uuid::new_v4()),
            owner,
            operation,
            started: Instant::now(),
            state: Mutex::default(),
            ready: Condvar::new(),
            notice: Notice::default(),
        }
    }

    fn authorize(&self, deadline: Instant) -> Result<()> {
        let ws = Workspace::snapshot(false, deadline)?;
        ensure!(
            self.operation.permits(&ws),
            "workspace changed; cell access denied"
        );
        Ok(())
    }

    fn snapshot(&self, preview: bool) -> Value {
        let result = self.state.lock().unwrap().result.clone();
        let mut value = json!({"cell_id":self.id,"path":format!("cell://{}",self.id)});
        match result.as_deref() {
            None => value["status"] = "running".into(),
            Some(Err(error)) => {
                value["status"] = "failed".into();
                let end = if preview {
                    prefix(error, PREVIEW)
                } else {
                    error.len()
                };
                value["error"] = error[..end].into();
                if end < error.len() {
                    value["truncated"] = true.into();
                }
            }
            Some(Ok(items)) => {
                value["status"] = "completed".into();
                let mut budget = PREVIEW;
                let mut output = Vec::with_capacity(items.len());
                for item in items {
                    if !preview {
                        output.push(item.clone().into_json());
                        continue;
                    }
                    match item {
                        Emission::Text(text) => {
                            let end = prefix(text, budget);
                            output.push(text[..end].into());
                            budget -= end;
                            if end < text.len() {
                                value["truncated"] = true.into();
                            }
                        }
                        Emission::Image { mime, .. } | Emission::Audio { mime, .. } => {
                            output.push(json!({"mimeType":mime}));
                            value["truncated"] = true.into();
                        }
                    }
                }
                value["output"] = Value::Array(output);
            }
        }
        value
    }
}

fn prefix(text: &str, limit: usize) -> usize {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

impl Cells {
    pub(super) fn register(&self, cell: Arc<Cell>) {
        self.0.lock().unwrap().running.push(cell);
    }

    pub(super) fn finish(&self, cell: &Arc<Cell>, output: Output) {
        let bytes = match &output {
            Ok(items) => items.iter().map(Emission::size).sum(),
            Err(message) => message.len(),
        };
        let mut cells = self.0.lock().unwrap();
        let mut state = cell.state.lock().unwrap();
        state.result = Some(Arc::new(output));
        cell.notice.publish();
        cell.ready.notify_all();
        drop(state);
        cells.running.retain(|c| !Arc::ptr_eq(c, cell));
        let now = Instant::now();
        cells.finished.push_back(Completed {
            cell: cell.clone(),
            expires: now + RETENTION,
            bytes,
        });
        cells.bytes += bytes;
        cells.prune(now);
        cell.owner.notify(Event::Cell(cell.id.clone()));
    }

    fn get(&self, id: &str) -> Result<Arc<Cell>> {
        let mut cells = self.0.lock().unwrap();
        cells.prune(Instant::now());
        cells
            .running
            .iter()
            .chain(cells.finished.iter().map(|c| &c.cell))
            .find(|c| c.id == id)
            .cloned()
            .context("unknown or expired cell_id")
    }

    pub fn read(&self, id: &str, deadline: Instant) -> Result<Value> {
        let cell = self.get(id)?;
        cell.authorize(deadline)?;
        Ok(cell.snapshot(false))
    }

    pub fn push_result(&self, id: &str) -> Option<Value> {
        let cell = self.get(id).ok()?;
        cell.authorize(Instant::now() + Duration::from_secs(1))
            .ok()?;
        cell.notice.pending().then(|| cell.snapshot(true))
    }

    pub fn completions(
        &self,
        destination: &Destination,
        before: Instant,
        batch: &mut Batch,
    ) -> Vec<Value> {
        let candidates: Vec<_> = {
            let mut cells = self.0.lock().unwrap();
            cells.prune(Instant::now());
            cells
                .finished
                .iter()
                .map(|entry| &entry.cell)
                .filter(|c| {
                    c.started < before && destination.accepts(&c.owner) && c.notice.pending()
                })
                .cloned()
                .collect()
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        let Ok(ws) = Workspace::snapshot(false, Instant::now() + Duration::from_secs(1)) else {
            return Vec::new();
        };
        candidates
            .into_iter()
            .filter(|c| c.operation.permits(&ws) && batch.claim(&c.notice))
            .take(REPLY_LIMIT)
            .map(|c| c.snapshot(true))
            .collect()
    }

    pub fn wait(&self, id: &str, deadline: Instant, destination: &Destination) -> Output {
        let cell = self.get(id).map_err(|e| e.to_string())?;
        let mut state = cell.state.lock().unwrap();
        if state.waiting || state.consumed {
            return Err("cell already has a waiter or was consumed".into());
        }
        state.waiting = true;
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2));
        let (mut state, _) = cell
            .ready
            .wait_timeout_while(state, timeout, |s| s.result.is_none())
            .unwrap();
        let Some(output) = &state.result else {
            state.waiting = false;
            return Err("cell is still running; wait again".into());
        };
        let output = output.clone();
        drop(state);
        let access = cell.authorize(deadline);
        let mut state = cell.state.lock().unwrap();
        state.waiting = false;
        access.map_err(|e| e.to_string())?;
        state.consumed = true;
        if destination.accepts(&cell.owner) {
            cell.notice.clear();
        }
        drop(state);
        (*output).clone()
    }
}
