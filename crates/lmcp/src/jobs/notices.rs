use serde_json::{Value, json};
use std::time::Instant;

use super::{Event, Job, Jobs, Notice, OBSERVE, Workspace};
use crate::delivery::Batch;

#[derive(Default)]
pub(super) struct Notifications {
    lines: Vec<Line>,
    completion_pushed: bool,
}

struct Line {
    notice: Notice,
    payload: Value,
    pushed: bool,
}

impl Job {
    pub(super) fn notify_line(&self, line: String) {
        let mut state = self.state.lock().unwrap();
        let lines = &mut state.notifications.lines;
        let notice = Notice::default();
        notice.publish();
        lines.push(Line {
            notice,
            payload: json!({
                "id": self.id, "path": format!("proc://{}", self.id),
                "sequence": lines.len() + 1, "line": line
            }),
            pushed: false,
        });
        self.owner.notify(Event::Job(self.id));
    }
}

impl Jobs {
    // Event::Job is a wakeup. A fast exit can queue several before the first
    // push, and a reply may claim any of them independently in the meantime.
    pub(crate) fn push_result(&self, id: u64) -> Option<(&'static str, Value)> {
        let job = self.get(id).ok()?;
        let ws = Workspace::shell(false, Instant::now() + OBSERVE).ok()?;
        let mut state = job.state.lock().unwrap();
        if !job.authorized(&ws) {
            return None;
        }
        for line in &mut state.notifications.lines {
            if !line.pushed && line.notice.pending() {
                line.pushed = true;
                return Some(("notifications/local-mcp/job_output", line.payload.clone()));
            }
        }
        if state.end.is_some() && !state.notifications.completion_pushed && state.notice.pending() {
            state.notifications.completion_pushed = true;
            return Some((
                "notifications/local-mcp/job_completed",
                job.completion(&state),
            ));
        }
        None
    }

    pub(crate) fn completions(&self, before: Instant) -> (Vec<Value>, Vec<Value>, Batch) {
        let jobs: Vec<_> = {
            let registry = self.registry.lock().unwrap();
            registry
                .finished
                .iter()
                .chain(&registry.live)
                .filter(|job| {
                    if job.started >= before || !self.destination.accepts(&job.owner) {
                        return false;
                    }
                    let state = job.state.lock().unwrap();
                    (state.end.is_some() && state.notice.pending())
                        || state.notifications.lines.iter().any(|l| l.notice.pending())
                })
                .cloned()
                .collect()
        };
        let mut batch = Batch::default();
        let mut items = Vec::new();
        let mut lines = Vec::new();
        if !jobs.is_empty()
            && let Ok(ws) = Workspace::shell(false, Instant::now() + OBSERVE)
        {
            for job in jobs {
                let state = job.state.lock().unwrap();
                if !job.authorized(&ws) {
                    continue;
                }
                if items.len() < 8 && state.end.is_some() && batch.claim(&state.notice) {
                    items.push(job.completion(&state));
                }
                for line in &state.notifications.lines {
                    if lines.len() == 8 {
                        break;
                    }
                    if batch.claim(&line.notice) {
                        lines.push(line.payload.clone());
                    }
                }
            }
        }
        (items, lines, batch)
    }
}
