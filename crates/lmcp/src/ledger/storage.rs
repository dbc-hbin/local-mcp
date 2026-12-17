use crate::{edits, workspace::Workspace};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, Transaction, params};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const PATH: &str = "../state.db";
const MAX_BYTES: usize = 128 * 1024 * 1024;
const TTL: i64 = 7 * 86400;

fn connect() -> Result<Connection> {
    Ok(Connection::open_with_flags(
        PATH,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

pub(super) fn open() -> Result<Connection> {
    // Only the daemon creates the database, with mode 0600.
    crate::daemon::private_file(PATH)?;
    let mut db = connect()?;
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(version <= 2, "unsupported state.db schema {version}");
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
    if version == 0 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "
            CREATE TABLE operations(
                id TEXT PRIMARY KEY NOT NULL, keyed INTEGER NOT NULL, entry TEXT NOT NULL,
                connection TEXT NOT NULL, scope TEXT NOT NULL, fingerprint TEXT NOT NULL,
                started INTEGER NOT NULL DEFAULT (unixepoch()), finished INTEGER,
                status TEXT NOT NULL, yielded INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX anonymous_ops ON operations(keyed);
            CREATE TABLE calls(
                operation_id TEXT NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL, tool TEXT NOT NULL, fingerprint TEXT NOT NULL,
                status TEXT NOT NULL, input_version TEXT, plan TEXT, result_hash TEXT,
                started INTEGER NOT NULL DEFAULT (unixepoch()), finished INTEGER,
                PRIMARY KEY(operation_id,seq)
            );
            CREATE INDEX in_flight ON calls(status) WHERE status='running';
            CREATE TABLE receipts(
                operation_id TEXT NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
                remaining INTEGER NOT NULL, created INTEGER NOT NULL DEFAULT (unixepoch()),
                payload BLOB NOT NULL, UNIQUE(operation_id,remaining)
            );
            PRAGMA user_version=1;",
        )?;
        tx.commit()?;
    }
    if version < 2 {
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TABLE plans(project TEXT PRIMARY KEY NOT NULL,revision INTEGER NOT NULL,items TEXT NOT NULL); PRAGMA user_version=2;")?;
        tx.commit()?;
    }
    // tunnel list looks up the last success for each current poller, not
    // historical attempts. Leave stdio and HTTP operations out of the index.
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS openai_completed ON operations(connection,finished)
         WHERE status='completed' AND connection GLOB 'openai:*';
         CREATE INDEX IF NOT EXISTS receipts_created ON receipts(created);",
    )?;
    recover(&mut db)?;
    Ok(db)
}

fn recover(db: &mut Connection) -> Result<()> {
    // Startup owns daemon.lock. No earlier worker can still publish a receipt.
    let tx = db.transaction()?;
    // Finish the scan before changing the partial index it traverses.
    let intents = tx.prepare(
        "SELECT c.operation_id,c.seq,c.plan,o.scope FROM calls c JOIN operations o ON o.id=c.operation_id
         WHERE c.status='running' AND c.plan IS NOT NULL",
    )?.query_map([],|row| Ok((row.get::<_,String>(0)?, row.get::<_,u64>(1)?,
        row.get::<_,String>(2)?,row.get::<_,String>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, seq, plan, scope) in intents {
        let status = assess(&scope, &plan).unwrap_or("uncertain");
        tx.execute(
            "UPDATE calls SET status=?3,finished=unixepoch(),plan=NULL WHERE operation_id=?1 AND seq=?2",
            params![id,seq,status],
        )?;
    }
    tx.execute_batch(
        "UPDATE calls SET status='uncertain',finished=unixepoch() WHERE status='running';
        UPDATE operations SET status='uncertain',finished=unixepoch() WHERE status='running';",
    )?;
    tx.execute("DELETE FROM receipts WHERE created<=unixepoch()-?1", [TTL])?;
    // This connection owns all writes under daemon.lock. Recount after any
    // older v2 writer; TEMP changes roll back with the receipt transaction.
    // Read length from the table before deletion so SQLite needn't copy OLD.payload.
    tx.execute_batch(
        "CREATE TEMP TABLE receipt_usage AS
             SELECT coalesce(sum(length(payload)),0) AS bytes FROM receipts;
         CREATE TEMP TRIGGER receipt_added AFTER INSERT ON main.receipts BEGIN
             UPDATE receipt_usage SET bytes=bytes+length(NEW.payload);
         END;
         CREATE TEMP TRIGGER receipt_removed BEFORE DELETE ON main.receipts BEGIN
             UPDATE receipt_usage SET bytes=bytes-(SELECT length(payload) FROM receipts WHERE rowid=OLD.rowid);
         END;",
    )?;
    tx.commit()?;
    Ok(())
}

fn assess(scope: &str, plan: &str) -> Result<&'static str> {
    let ws = Workspace::open(false, Instant::now() + Duration::from_secs(3))?;
    ensure!(super::digest(ws.revision()) == scope, "workspace changed");
    edits::recover(&ws, serde_json::from_str(plan)?)
}

// Payload eviction never removes the keyed operation or its duplicate guard.
pub(super) fn save(tx: &Transaction<'_>, id: &str, remaining: bool, bytes: Vec<u8>) -> Result<()> {
    tx.prepare_cached("INSERT INTO receipts(operation_id,remaining,payload) VALUES(?1,?2,?3)")?
        .execute(params![id, remaining, bytes])?;
    let (excess, expired): (i64, i64) = tx
        .prepare_cached("SELECT bytes-?1,unixepoch()-?2 FROM receipt_usage")?
        .query_row(params![MAX_BYTES, TTL], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    // The byte limit selects the newest rowid suffix *before* TTL filtering.
    // An expired row can be newer than a live row if the clock went backwards.
    if excess > 0 {
        let last = eviction_boundary(tx, excess)?;
        tx.prepare_cached("DELETE FROM receipts WHERE rowid<=?1")?
            .execute([last])?;
    }
    tx.prepare_cached("DELETE FROM receipts WHERE created<=?1")?
        .execute([expired])?;
    Ok(())
}

// Stop at the shortest prefix that frees enough space, even for an oversized insert.
fn eviction_boundary(tx: &Transaction<'_>, mut excess: i64) -> Result<i64> {
    let mut oldest =
        tx.prepare_cached("SELECT rowid,length(payload) FROM receipts ORDER BY rowid")?;
    let mut rows = oldest.query([])?;
    loop {
        let row = rows.next()?.context("inconsistent receipt byte count")?;
        excess -= row.get::<_, i64>(1)?;
        if excess <= 0 {
            return Ok(row.get(0)?);
        }
    }
}

pub(super) fn payload(db: &Connection, id: &str, remaining: bool) -> Result<Vec<u8>> {
    db.query_row("SELECT payload FROM receipts WHERE operation_id=?1 AND remaining=?2 AND created>unixepoch()-?3",
        params![id,remaining,TTL],|r|r.get(0)).optional()?.context("operation receipt expired; not executed again")
}

fn summary(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "operation_id":row.get::<_,String>("id")?,"entry":row.get::<_,String>("entry")?,
        "connection":row.get::<_,String>("connection")?,"status":row.get::<_,String>("status")?,
        "yielded":row.get::<_,bool>("yielded")?,"started":row.get::<_,i64>("started")?,
        "finished":row.get::<_,Option<i64>>("finished")?,"keyed":row.get::<_,bool>("keyed")?
    }))
}

pub(super) fn show(db: &Connection, id: &str) -> Result<Value> {
    let mut receipt = db
        .query_row("SELECT * FROM operations WHERE id=?1", [id], summary)
        .optional()?
        .context("unknown operation_id")?;
    let mut children=db.prepare("SELECT seq,tool,status,started,finished,input_version,result_hash FROM calls WHERE operation_id=?1 ORDER BY seq")?;
    let rows=children.query_map([id],|r|Ok(json!({
        "seq":r.get::<_,u64>(0)?,"tool":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,
        "started":r.get::<_,i64>(3)?,"finished":r.get::<_,Option<i64>>(4)?,
        "input_version":r.get::<_,Option<String>>(5)?,"result_hash":r.get::<_,Option<String>>(6)?
    })))?;
    receipt["calls"] = Value::Array(rows.collect::<rusqlite::Result<_>>()?);
    Ok(receipt)
}

pub(crate) fn inspect(id: Option<&str>) -> Result<Value> {
    // macOS SQLite may need to recreate WAL sidecars after a clean checkpoint.
    // Allow that housekeeping, not SQL writes or creation of a missing database.
    let mut db = connect()?;
    db.pragma_update(None, "query_only", true)?;
    let tx = db.transaction()?;
    if let Some(id) = id {
        return show(&tx, id);
    }
    let mut query = tx.prepare("SELECT * FROM operations ORDER BY rowid DESC LIMIT 100")?;
    Ok(Value::Array(
        query
            .query_map([], summary)?
            .collect::<rusqlite::Result<_>>()?,
    ))
}
