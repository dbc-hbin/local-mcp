use std::{
    collections::HashMap,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use crate::ledger::{Claim, Ledger, Operation};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rquickjs::{
    Context, Ctx, Error, Exception, Result as JsResult, Runtime, Value, function::Func,
};
use serde_json::Value as Json;
use tokio::sync::{Semaphore, oneshot};
use uuid::Uuid;

const MIB: usize = 1024 * 1024;
const WORKERS: u32 = 4;
const CELL_TIME: Duration = Duration::from_secs(3);
const RETENTION: Duration = Duration::from_secs(60);
const TIMEOUT: &str = "JavaScript execution time limit exceeded";
pub(crate) type Output = Result<Vec<Emission>, String>;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum Emission {
    Text(String),
    Image { mime: String, data: String },
    Audio { mime: String, data: String },
}
impl Emission {
    pub(crate) fn into_json(self) -> Json {
        match self {
            Self::Text(text) => text.into(),
            Self::Audio { mime, data } => {
                serde_json::json!({"audio_url": format!("data:{mime};base64,{data}")})
            }
            Self::Image { mime, data } => {
                serde_json::json!({"image_url": format!("data:{mime};base64,{data}")})
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Engine {
    ledger: Ledger,
    workers: Arc<Semaphore>,
    store: Arc<Mutex<Store>>,
    cells: Arc<Mutex<HashMap<String, Pending>>>,
    pub(crate) search: Arc<crate::search::Search>,
    pub(crate) adapters: crate::catalog::Adapters,
    pub(crate) jobs: crate::jobs::Jobs,
}

#[derive(Default)]
struct Store {
    values: HashMap<String, String>,
    bytes: usize,
}

impl Store {
    fn put(&mut self, key: String, json: String) -> Result<(), &'static str> {
        let old = self.values.get(&key);
        if old.is_none() && self.values.len() >= 256 {
            return Err("shared store key limit exceeded");
        }
        let replaced = old.map_or(0, |value| key.len() + value.len());
        let bytes = self.bytes - replaced + key.len() + json.len();
        if json.len() > MIB || bytes > 8 * MIB {
            return Err("shared store byte limit exceeded");
        }
        self.values.insert(key, json);
        self.bytes = bytes;
        Ok(())
    }
}

struct Pending {
    expires: Instant,
    // None while a waiter holds the sole claim. Never hold the registry lock while waiting.
    receiver: Option<mpsc::Receiver<Output>>,
}

enum Delivery {
    Finished,
    Initial(oneshot::Sender<Output>),
    Remaining(mpsc::SyncSender<Output>),
}

struct Emissions {
    delivery: Delivery,
    items: Vec<Emission>,
    bytes: usize,
    count: usize,
}

impl Emissions {
    fn push(&mut self, item: Emission) -> Result<(), &'static str> {
        let size = match &item {
            Emission::Text(text) => text.len(),
            Emission::Image { data, .. } | Emission::Audio { data, .. } => data.len(),
        };
        if self.count >= 32 || self.bytes + size > 16 * MIB {
            return Err("cell output limit exceeded");
        }
        self.count += 1;
        self.bytes += size;
        self.items.push(item);
        Ok(())
    }
}

impl Engine {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            ledger: Ledger::open()?,
            workers: Arc::new(Semaphore::new(WORKERS as usize)),
            store: Arc::default(),
            cells: Arc::default(),
            search: Arc::default(),
            adapters: crate::catalog::Adapters::default(),
            jobs: crate::jobs::Jobs::default(),
        })
    }

    pub(crate) async fn drain(&self) {
        if let Ok(_permits) = self.workers.acquire_many(WORKERS).await {
            self.workers.close();
        }
    }

    pub(crate) async fn run(&self, read_only: bool, code: String, connection: &str) -> Output {
        if code.len() > MIB || code.trim().is_empty() || code.contains('\0') {
            return Err("code must be nonempty JavaScript without NUL, at most 1 MiB".into());
        }
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| "all JavaScript workers are busy")?;
        let engine = self.clone();
        let connection = connection.to_owned();
        let (send, receive) = oneshot::channel();
        // The permit and VM stay on this worker even after the initial MCP request returns.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let operation = match engine.ledger.claim(read_only, &code, &connection) {
                Ok(Claim::Start(operation)) => operation,
                Ok(Claim::Replay(output)) => {
                    let _ = send.send(output);
                    return;
                }
                Err(error) => {
                    let _ = send.send(Err(error.to_string()));
                    return;
                }
            };
            let emissions = Arc::new(Mutex::new(Emissions {
                delivery: Delivery::Initial(send),
                items: Vec::new(),
                bytes: 0,
                count: 0,
            }));
            // Hand off a long observation, not the VM. Serialize delivery with
            // explicit yield_control and finalization, even on RPC disconnect.
            let observer = {
                let engine = engine.clone();
                let emissions = emissions.clone();
                let operation = operation.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(2250)).await;
                    tokio::task::spawn_blocking(move || {
                        if engine
                            .yield_cell(&mut emissions.lock().unwrap(), &operation)
                            .is_err()
                        {
                            eprintln!(
                                "lmcp: automatic handoff unavailable; awaiting final receipt"
                            );
                        }
                    });
                })
            };
            let result = engine.execute(read_only, code, emissions.clone(), &operation);
            observer.abort();
            let (delivery, items) = {
                let mut output = emissions.lock().unwrap();
                (
                    std::mem::replace(&mut output.delivery, Delivery::Finished),
                    std::mem::take(&mut output.items),
                )
            };
            let mut output = result.map(|()| items);
            if let Err(error) = operation.finish(&output) {
                // The original observer may have disconnected before the receipt failed.
                eprintln!("lmcp: could not finalize JavaScript operation receipt");
                output = Err(error.to_string());
            }
            match delivery {
                Delivery::Finished => unreachable!(),
                Delivery::Initial(tx) => {
                    let _ = tx.send(output);
                }
                Delivery::Remaining(tx) => {
                    let _ = tx.send(output);
                }
            }
        });
        tokio::time::timeout(CELL_TIME + Duration::from_secs(1), receive)
            .await
            .map_err(|_| TIMEOUT)?
            .map_err(|_| "JavaScript worker stopped")?
    }

    fn yield_cell(&self, emissions: &mut Emissions, operation: &Operation) -> Result<(), String> {
        // After handoff there is no initial observer left to flush to. Keep accumulating
        // all subsequent emissions in this same VM for a single consuming wait.
        if !matches!(emissions.delivery, Delivery::Initial(_)) {
            return Ok(());
        }
        let id = format!("cell_{}", Uuid::new_v4());
        let (send, receive) = mpsc::sync_channel(1);
        let mut cells = self.cells.lock().map_err(|_| "cell registry unavailable")?;
        let now = Instant::now();
        cells.retain(|_, cell| cell.expires > now);
        if cells.len() >= 8 {
            return Err("too many uncollected cells".into());
        }
        cells.insert(
            id.clone(),
            Pending {
                expires: now + RETENTION,
                receiver: Some(receive),
            },
        );
        drop(cells);
        emissions.items.push(Emission::Text(
            serde_json::json!({"cell_id": id}).to_string(),
        ));
        if let Err(error) = operation.yielded(&emissions.items) {
            emissions.items.pop();
            self.cells
                .lock()
                .map_err(|_| "cell registry unavailable")?
                .remove(&id);
            return Err(error.to_string());
        }
        let Delivery::Initial(initial) =
            std::mem::replace(&mut emissions.delivery, Delivery::Remaining(send))
        else {
            unreachable!()
        };
        // A retry may recover the handoff even if the first client is gone.
        let _ = initial.send(Ok(std::mem::take(&mut emissions.items)));
        Ok(())
    }

    fn wait(&self, id: &str, deadline: Instant) -> Output {
        if Instant::now() >= deadline {
            return Err(TIMEOUT.into());
        }
        let receiver = {
            let mut cells = self.cells.lock().map_err(|_| "cell registry unavailable")?;
            cells.retain(|_, cell| cell.expires > Instant::now());
            cells
                .get_mut(id)
                .ok_or("unknown, expired or already consumed cell_id")?
                .receiver
                .take()
                .ok_or("cell already has a waiter")?
        };
        let result = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut cells = self.cells.lock().map_err(|_| "cell registry unavailable")?;
        if matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) {
            if let Some(cell) = cells.get_mut(id) {
                cell.receiver = Some(receiver);
            }
            return Err("cell is still running; wait again".into());
        }
        cells.remove(id);
        result.map_err(|_| "JavaScript worker stopped")?
    }

    fn execute(
        &self,
        read_only: bool,
        code: String,
        emissions: Arc<Mutex<Emissions>>,
        operation: &Operation,
    ) -> Result<(), String> {
        let deadline = Instant::now() + CELL_TIME;
        let runtime = Runtime::new().map_err(|_| "could not initialize QuickJS")?;
        // Even an already evaluated bootstrap module is otherwise importable by
        // name. Resolve no guest imports, including entries in QuickJS's cache.
        runtime.set_loader(
            rquickjs::loader::BuiltinResolver::default(),
            rquickjs::loader::BuiltinLoader::default(),
        );
        runtime.set_memory_limit(64 * MIB);
        runtime.set_max_stack_size(512 * 1024);
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = exited.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            stop.load(std::sync::atomic::Ordering::Relaxed) || Instant::now() >= deadline
        })));
        let context =
            Context::full(&runtime).map_err(|_| "could not initialize QuickJS context")?;
        let result = context.with(|ctx| {
            let stop = exited.clone();
            ctx.globals()
                .set(
                    "exit",
                    Func::from(move |ctx: Ctx<'_>| -> JsResult<()> {
                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        Err(Exception::throw_message(&ctx, "cell exited"))
                    }),
                )
                .map_err(|e| e.to_string())?;
            self.install(&ctx, read_only, deadline, emissions, operation)
                .and_then(|()| {
                    crate::tools::run(&ctx, code, read_only, self, deadline, operation, &exited)
                })
                .map_err(|error| script_error(&ctx, error))
        });
        if exited.load(std::sync::atomic::Ordering::Relaxed) {
            Ok(())
        } else if Instant::now() >= deadline {
            Err(TIMEOUT.into())
        } else {
            result
        }
    }

    fn install<'js>(
        &self,
        ctx: &Ctx<'js>,
        read_only: bool,
        deadline: Instant,
        emissions: Arc<Mutex<Emissions>>,
        operation: &Operation,
    ) -> JsResult<()> {
        let globals = ctx.globals();
        // Blocking Atomics.wait cannot be interrupted by the JS execution deadline.
        globals.remove("Atomics")?;
        globals.remove("SharedArrayBuffer")?;
        let output = emissions.clone();
        globals.set(
            "text",
            Func::from(move |ctx: Ctx<'js>, value: Value<'js>| {
                // Stringification can invoke guest code, so borrow output only afterwards.
                let text = if let Some(s) = value.as_string() {
                    s.to_string()?
                } else if value.is_undefined() {
                    "undefined".to_owned()
                } else {
                    json(&ctx, value)?
                };
                let result = output.lock().unwrap().push(Emission::Text(text));
                result.map_err(|msg| Exception::throw_range(&ctx, msg))
            }),
        )?;
        let output = emissions.clone();
        globals.set(
            "image",
            Func::from(move |ctx: Ctx<'js>, value: rquickjs::Object<'js>| {
                let url: String = value.get("image_url")?;
                let invalid = || {
                    Exception::throw_type(&ctx, "image expects a valid image_url from tool.read")
                };
                let (kind, data) = url.split_once(";base64,").ok_or_else(invalid)?;
                if data.len() > 12 * MIB {
                    return Err(invalid());
                }
                let bytes = STANDARD.decode(data).map_err(|_| invalid())?;
                let mime = crate::reader::validate_image(&bytes).map_err(|_| invalid())?;
                if kind.strip_prefix("data:") != Some(mime) {
                    return Err(invalid());
                }
                let result = output.lock().unwrap().push(Emission::Image {
                    mime: mime.to_owned(),
                    data: data.to_owned(),
                });
                result.map_err(|msg| Exception::throw_range(&ctx, msg))
            }),
        )?;
        let output = emissions.clone();
        globals.set(
            "audio",
            Func::from(move |ctx: Ctx<'js>, value: rquickjs::Object<'js>| {
                let mime: String = value.get("mimeType")?;
                let data: String = value.get("data")?;
                if !matches!(
                    mime.as_str(),
                    "audio/mpeg" | "audio/wav" | "audio/ogg" | "audio/mp4" | "audio/webm"
                ) || data.is_empty()
                    || data.len() > 12 * MIB
                    || STANDARD.decode(&data).is_err()
                {
                    return Err(Exception::throw_type(
                        &ctx,
                        "audio expects base64 data and an audio mimeType",
                    ));
                }
                output
                    .lock()
                    .unwrap()
                    .push(Emission::Audio { mime, data })
                    .map_err(|e| Exception::throw_range(&ctx, e))
            }),
        )?;
        let store = self.store.clone();
        let writes = operation.clone();
        globals.set(
            "store",
            Func::from(
                move |ctx: Ctx<'js>,
                      key: String,
                      value: Value<'js>,
                      project: rquickjs::function::Opt<String>| {
                    if read_only {
                        return Err(Exception::throw_type(&ctx, "exec_read cannot store values"));
                    }
                    let key = store_key(&ctx, key, project.0)?;
                    let value = json(&ctx, value)?;
                    let args = serde_json::json!({"key": key, "json": value});
                    recorded(&ctx, &writes, "store", &args, || {
                        if Instant::now() >= deadline {
                            return Err(TIMEOUT.into());
                        }
                        let ws = crate::workspace::Workspace::snapshot(false, deadline)
                            .map_err(|e| e.to_string())?;
                        ws.authorize("tool", true).map_err(|e| e.to_string())?;
                        store
                            .lock()
                            .map_err(|_| "shared store unavailable")?
                            .put(key, value)?;
                        Ok(Json::Null)
                    })?;
                    Ok(())
                },
            ),
        )?;
        let store = self.store.clone();
        let reads = operation.clone();
        globals.set(
            "load",
            Func::from(
                move |ctx: Ctx<'js>, key: String, project: rquickjs::function::Opt<String>| {
                    let key = store_key(&ctx, key, project.0)?;
                    let args = serde_json::json!({"key": key});
                    let value = recorded(&ctx, &reads, "load", &args, || {
                        let store = store.lock().map_err(|_| "shared store unavailable")?;
                        // Digest the same JSON bytes QuickJS parses, including a stored "null".
                        Ok(store.values.get(&key).cloned().into())
                    })?;
                    if let Json::String(json) = value {
                        ctx.json_parse(json)
                    } else {
                        Ok(Value::new_undefined(ctx))
                    }
                },
            ),
        )?;
        let engine = self.clone();
        let handoff = operation.clone();
        globals.set(
            "yield_control",
            Func::from(move |ctx: Ctx<'js>| {
                let result = engine.yield_cell(&mut emissions.lock().unwrap(), &handoff);
                result.map_err(|msg| Exception::throw_message(&ctx, &msg))
            }),
        )?;
        let engine = self.clone();
        let waits = operation.clone();
        globals.set(
            "wait",
            Func::from(move |ctx: Ctx<'js>, id: String| {
                if read_only {
                    return Err(Exception::throw_type(
                        &ctx,
                        "exec_read cannot consume cell output with wait",
                    ));
                }
                crate::workspace::Workspace::snapshot(false, deadline)
                    .and_then(|ws| ws.authorize("tool", true))
                    .map_err(|e| Exception::throw_message(&ctx, &e.to_string()))?;
                let args = serde_json::json!({"cell_id": id});
                let values = recorded(&ctx, &waits, "cell.wait", &args, || {
                    let items = engine.wait(&id, deadline)?;
                    let values = items.into_iter().map(Emission::into_json).collect();
                    Ok(Json::Array(values))
                })?;
                ctx.json_parse(values.to_string())
            }),
        )
    }
}

fn recorded(
    ctx: &Ctx<'_>,
    operation: &Operation,
    name: &str,
    args: &Json,
    run: impl FnOnce() -> Result<Json, String>,
) -> JsResult<Json> {
    let ledger_error = |error: anyhow::Error| Exception::throw_message(ctx, &error.to_string());
    let call = operation.begin(name, args).map_err(ledger_error)?;
    let result = run();
    call.end(result.as_ref().map_err(String::as_str))
        .map_err(ledger_error)?;
    result.map_err(|msg| Exception::throw_message(ctx, &msg))
}

fn store_key(ctx: &Ctx<'_>, key: String, project: Option<String>) -> JsResult<String> {
    if key.is_empty() || key.encode_utf16().count() > 1024 {
        return Err(Exception::throw_type(
            ctx,
            "store key must contain 1 to 1024 UTF-16 units",
        ));
    }
    if project
        .as_ref()
        .is_some_and(|p| p.is_empty() || p.len() > 256)
    {
        return Err(Exception::throw_type(ctx, "project must have 1..256 bytes"));
    }
    Ok(serde_json::json!([project, key]).to_string())
}

fn json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> JsResult<String> {
    ctx.json_stringify(value)?
        .ok_or_else(|| Exception::throw_type(ctx, "expected a JSON-serializable value"))?
        .to_string()
}

fn script_error(ctx: &Ctx<'_>, error: Error) -> String {
    match error {
        Error::WouldBlock => "JavaScript promise cannot settle: no pending jobs".into(),
        Error::Exception => {
            let value = ctx.catch();
            let message = value
                .as_exception()
                .and_then(Exception::message)
                .or_else(|| value.as_string()?.to_string().ok())
                .unwrap_or_else(|| "uncaught exception".into());
            format!(
                "JavaScript error: {}",
                message.chars().take(1024).collect::<String>()
            )
        }
        _ => format!("JavaScript error: {error}"),
    }
}
