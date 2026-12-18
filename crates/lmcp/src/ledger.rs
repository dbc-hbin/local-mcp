//! A logical operation is claimed durably before entering JavaScript. The owner
//! may outlive the RPC, but a second worker can only ever inspect its receipt.
mod plan;
mod storage;

use crate::{
    runtime::{Emission, Output},
    workspace::Workspace,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
pub(crate) use storage::inspect;

#[derive(Clone)]
pub(crate) struct Ledger(Arc<Mutex<Connection>>);

pub(crate) enum Claim {
    Start(Operation),
    Replay { output: Output, yielded: bool },
}

#[derive(Clone)]
pub(crate) struct Operation(Arc<Run>);
struct Run {
    ledger: Ledger,
    scope: String,
    id: String,
    keyed: bool,
    semantic: bool,
    sequence: AtomicU64,
}

pub(crate) struct Call {
    run: Arc<Run>,
    seq: u64,
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    blake3::hash(bytes.as_ref()).to_hex().to_string()
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn directive(code: &str) -> Result<Option<(&str, &str)>> {
    let (line, body) = code.split_once('\n').unwrap_or((code, ""));
    let Some(comment) = line
        .trim_start_matches(['\u{feff}', ' ', '\t'])
        .strip_prefix("//")
    else {
        return Ok(None);
    };
    let Some(rest) = comment.trim_start().strip_prefix("operation_id") else {
        return Ok(None);
    };
    let id = rest
        .trim_start()
        .strip_prefix(':')
        .context("expected // operation_id: ID on line 1")?
        .trim();
    ensure!(
        valid_id(id),
        "invalid operation_id: use 1..128 ASCII letters, digits, dots, underscores or hyphens"
    );
    ensure!(
        !body.trim().is_empty(),
        "operation_id requires JavaScript after line 1"
    );
    Ok(Some((id, body)))
}

impl Ledger {
    pub(crate) fn open() -> Result<Self> {
        Ok(Self(Arc::new(Mutex::new(storage::open()?))))
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("execution ledger unavailable"))
    }

    pub(crate) fn claim(&self, read_only: bool, code: &str, connection: &str) -> Result<Claim> {
        let key = directive(code)?;
        let (id, body) = match key {
            Some((id, body)) => (id.to_owned(), body),
            None => (format!("@{}", uuid::Uuid::new_v4()), code),
        };
        let entry = if read_only { "exec_read" } else { "exec" };
        let ws = Workspace::snapshot(false, Instant::now() + Duration::from_secs(3))?;
        let scope = digest(ws.revision());
        let semantic = ws.semantic();
        let fingerprint = digest(body);
        let mut db = self.lock()?;
        let tx = db.transaction()?;
        let inserted = tx
            .prepare_cached(
                "INSERT INTO operations(id,keyed,entry,connection,scope,fingerprint,status)
            VALUES (?1,?2,?3,?4,?5,?6,'running') ON CONFLICT(id) DO NOTHING",
            )?
            .execute(params![
                id,
                key.is_some(),
                entry,
                connection,
                scope,
                fingerprint
            ])?;
        if inserted == 0 {
            let (matches,status,yielded):(bool,String,bool)=tx.query_row(
                "SELECT entry=?2 AND scope=?3 AND fingerprint=?4,status,yielded FROM operations WHERE id=?1",
                params![id,entry,scope,fingerprint],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
            ensure!(
                matches,
                "operation_id conflict: code, entry point or workspace permissions differ; not executed"
            );
            match status.as_str() {
                "uncertain" => bail!(
                    "operation {id} uncertain after interruption; inspect operation://{id}; not executed again"
                ),
                "running" if !yielded => {
                    bail!("operation {id} is running; inspect operation://{id}; not executed again")
                }
                _ => (),
            }
            let bytes = storage::payload(&tx, &id, false)?;
            tx.commit()?;
            drop(db);
            return Ok(Claim::Replay {
                output: serde_json::from_slice(&bytes)?,
                yielded,
            });
        }
        tx.commit()?;
        Ok(Claim::Start(Operation(Arc::new(Run {
            ledger: self.clone(),
            scope,
            id,
            keyed: key.is_some(),
            semantic,
            sequence: AtomicU64::new(0),
        }))))
    }
}

impl Operation {
    pub(crate) fn permits(&self, ws: &Workspace) -> bool {
        self.0.scope == digest(ws.revision())
    }

    pub(crate) fn semantic(&self) -> bool {
        self.0.semantic
    }
    pub(crate) fn begin(&self, name: &str, args: &Value) -> Result<Call> {
        // serde_json's ordered map canonicalizes object keys. The sequence is
        // assigned by the dispatcher before fan-out, not by racing read workers.
        let fingerprint = digest(serde_json::to_vec(args)?);
        let seq = self.0.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        self.0.ledger.lock()?.prepare_cached(
            "INSERT INTO calls(operation_id,seq,tool,fingerprint,status) VALUES(?1,?2,?3,?4,'running')",
        )?.execute(params![self.0.id,seq,name,fingerprint])?;
        Ok(Call {
            run: self.0.clone(),
            seq,
        })
    }

    pub(crate) fn yielded(&self, items: &[Emission]) -> Result<()> {
        let bytes = self
            .0
            .keyed
            .then(|| serde_json::to_vec(&Result::<_, String>::Ok(items)))
            .transpose()?;
        let mut db = self.0.ledger.lock()?;
        let tx = db.transaction()?;
        if let Some(bytes) = bytes {
            storage::save(&tx, &self.0.id, false, bytes)?;
        }
        tx.execute("UPDATE operations SET yielded=1 WHERE id=?1", [&self.0.id])?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn finish(&self, output: &Output) -> Result<()> {
        let bytes = self
            .0
            .keyed
            .then(|| serde_json::to_vec(output))
            .transpose()?;
        let mut db = self.0.ledger.lock()?;
        let tx = db.transaction()?;
        // Every child goes through begin before dispatch, and the VM has now exited.
        let interrupted = self.0.sequence.load(Ordering::Relaxed) != 0 && tx.prepare_cached(
            "UPDATE calls SET status='uncertain',finished=unixepoch() WHERE operation_id=?1 AND status='running'",
        )?.execute([&self.0.id])? != 0;
        let status = if interrupted {
            "uncertain"
        } else if output.is_ok() {
            "completed"
        } else {
            "failed"
        };
        let yielded = tx.prepare_cached(
            "UPDATE operations SET status=?2,finished=unixepoch() WHERE id=?1 RETURNING yielded",
        )?.query_row(params![self.0.id, status], |row| row.get(0))?;
        if let Some(bytes) = bytes
            && !interrupted
        {
            storage::save(&tx, &self.0.id, yielded, bytes)?;
        }
        if !self.0.keyed {
            tx.prepare_cached("DELETE FROM operations WHERE rowid IN
                (SELECT rowid FROM operations WHERE keyed=0 AND finished IS NOT NULL ORDER BY rowid DESC LIMIT -1 OFFSET 256)")?.execute([])?;
        }
        tx.commit()?;
        ensure!(
            !interrupted,
            "operation {} uncertain: missing child receipt",
            self.0.id
        );
        Ok(())
    }

    pub(crate) fn read(&self, path: &str, deadline: Instant) -> Result<Value> {
        let suffix = path
            .strip_prefix("operation://")
            .context("invalid operation path")?;
        let id = suffix.strip_suffix("/remaining").unwrap_or(suffix);
        ensure!(
            valid_id(id),
            "expected operation://ID or operation://ID/remaining"
        );
        let ws = Workspace::snapshot(false, deadline)?;
        let db = self.0.ledger.lock()?;
        let (scope, status, yielded): (String, String, bool) = db
            .query_row(
                "SELECT scope,status,yielded FROM operations WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .context("unknown operation_id")?;
        ensure!(
            scope == digest(ws.revision()),
            "workspace changed; receipt access denied"
        );
        if id == suffix {
            return storage::show(&db, id);
        }
        ensure!(
            yielded && matches!(status.as_str(), "completed" | "failed"),
            "no completed continuation for operation {id}: {status}"
        );
        let bytes = storage::payload(&db, id, true)?;
        drop(db);
        let output: Output = serde_json::from_slice(&bytes)?;
        Ok(Value::Array(
            output
                .map_err(anyhow::Error::msg)?
                .into_iter()
                .map(Emission::into_json)
                .collect(),
        ))
    }
}

impl Call {
    pub(crate) fn plan(&self, versions: &Value) -> Result<()> {
        let data = serde_json::to_string(versions)?;
        let n=self.run.ledger.lock()?.execute("UPDATE calls SET plan=?3,input_version=?4 WHERE operation_id=?1 AND seq=?2 AND status='running'",
            params![self.run.id,self.seq,data,digest(&data)])?;
        ensure!(n == 1, "could not save file intent before publication");
        Ok(())
    }

    pub(crate) fn end(&self, result: Result<&Value, &str>) -> Result<()> {
        self.record(&*self.run.ledger.lock()?, result)
    }

    fn record(&self, db: &Connection, result: Result<&Value, &str>) -> Result<()> {
        let (status, reference) = match result {
            Ok(v) => ("completed", digest(serde_json::to_vec(v)?)),
            Err(e) => ("failed", digest(e)),
        };
        let n = db
            .prepare_cached(
                "UPDATE calls SET status=?3,result_hash=?4,finished=unixepoch(),plan=NULL
            WHERE operation_id=?1 AND seq=?2 AND status='running'",
            )?
            .execute(params![self.run.id, self.seq, status, reference])?;
        ensure!(n == 1, "missing child execution receipt");
        Ok(())
    }
}
