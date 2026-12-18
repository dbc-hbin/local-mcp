//! Promise callbacks stay in the owning VM. Only plain JSON crosses into native workers.
use crate::{
    catalog, edits,
    ledger::{self, Operation},
    reader, results,
    runtime::Engine,
    workspace::Workspace,
};
use anyhow::{Result, ensure};
use rquickjs::{
    Ctx, Error, Exception, Function, Module, Result as JsResult, Value,
    loader::{Loader, bundle::Bundle},
};
use serde_json::Value as Json;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::OnceLock,
    time::{Duration, Instant},
};

struct Request {
    name: String,
    args: Json,
    parallel: bool,
}

impl Request {
    fn execute(
        mut self,
        engine: &Engine,
        deadline: Instant,
        operation: &Operation,
        call: &ledger::Call,
    ) -> Result<Json> {
        let budget = self
            .args
            .as_object_mut()
            .unwrap()
            .remove("preview_bytes")
            .map(serde_json::from_value::<usize>)
            .transpose()?;
        let revision = if let Some(n) = budget {
            results::validate_budget(n)?;
            Some(Workspace::snapshot(false, deadline)?.revision().to_owned())
        } else {
            None
        };
        let path = self
            .args
            .get("path")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let name = self.name.as_str();
        let jobs = &engine.jobs;
        let value = match name {
            "bash" => jobs.bash(self.args, deadline),
            "wait" => jobs.wait(self.args, deadline),
            "read" if path.starts_with("proc://") => jobs.read(self.args, deadline),
            "read" if path.starts_with("cell://") => {
                ensure!(
                    self.args.as_object().unwrap().len() == 1,
                    "expected read({path})"
                );
                engine.cells.read(&path[7..], deadline)
            }
            "write" if path.starts_with("proc://") => jobs.write(self.args, deadline),
            "read"
                if path.starts_with("operation://")
                    || path.starts_with("local://")
                    || path.starts_with("git://") =>
            {
                ensure!(
                    self.args.as_object().unwrap().len() == 1,
                    "expected read({path})"
                );
                if path.starts_with("operation://") {
                    operation.read(path, deadline)
                } else {
                    results::read(path, deadline)
                }
            }
            "read" => reader::read(&Workspace::open(false, deadline)?, self.args),
            "find" => engine
                .search
                .find(&Workspace::open(false, deadline)?, self.args),
            "grep" | "glob" => {
                engine
                    .search
                    .run(&Workspace::open(false, deadline)?, name, self.args)
            }
            "write" | "edit" | "apply_patch" => {
                ensure!(!path.contains("://"), "expected an approved file path");
                edits::apply(&Workspace::open(true, deadline)?, name, self.args, call)
            }
            _ => engine.adapters.invoke(name, self.args, deadline),
        }?;
        match (budget, revision) {
            (Some(n), Some(scope)) => results::preview(value, n, deadline, &scope),
            _ => Ok(value),
        }
    }
}

struct Call<'js> {
    request: Request,
    resolve: Function<'js>,
    reject: Function<'js>,
}

type Timers<'js> = BTreeMap<(Instant, u32), Function<'js>>;

fn bootstrap<'js>(ctx: &Ctx<'js>) -> JsResult<Function<'js>> {
    // Only embedded code compiled by this QuickJS build enters the bundle.
    // Load it directly, independently of the VM's empty guest import list.
    const NAME: &str = "lmcp:globals";
    static CODE: OnceLock<Vec<u8>> = OnceLock::new();
    static TABLE: OnceLock<[(&str, &[u8]); 1]> = OnceLock::new();
    let module = if let Some(bytes) = CODE.get() {
        let table = TABLE.get_or_init(|| [(NAME, bytes.as_slice())]);
        Bundle(table.as_slice()).load(ctx, NAME, None)?
    } else {
        let module = Module::declare(ctx.clone(), NAME, include_str!("globals.js"))?;
        // Concurrent first cells may both compile; either identical copy works.
        let _ = CODE.set(module.write(Default::default())?);
        module
    };
    let (module, ready) = module.eval()?;
    ready.finish::<()>()?;
    module.get("default")
}

pub fn run<'js>(
    ctx: &Ctx<'js>,
    code: String,
    read_only: bool,
    engine: &Engine,
    budget: &crate::runtime::Budget,
    operation: &Operation,
    exited: &std::sync::atomic::AtomicBool,
) -> JsResult<()> {
    let deadline = budget.deadline;
    let queue = Rc::new(RefCell::new(VecDeque::new()));
    let calls = Rc::downgrade(&queue);
    let dispatch = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, name: String, args: Value<'js>| {
            let spec = catalog::descriptor(&name)
                .map_err(|_| Exception::throw_type(&ctx, "unknown tool"))?;
            let calls = calls
                .upgrade()
                .ok_or_else(|| Exception::throw_message(&ctx, "cell retired"))?;
            let raw = ctx
                .json_stringify(args)?
                .ok_or_else(|| Exception::throw_type(&ctx, "expected JSON arguments"))?
                .to_string()?;
            if raw.len() > 4 * 1024 * 1024 || calls.borrow().len() >= 16 {
                return Err(Exception::throw_range(
                    &ctx,
                    "tool request or queue too large",
                ));
            }
            let args: Json = serde_json::from_str(&raw)
                .map_err(|_| Exception::throw_type(&ctx, "invalid tool arguments"))?;
            if !args.is_object() {
                return Err(Exception::throw_type(
                    &ctx,
                    "tools require an argument object",
                ));
            }
            let view = name == "todo" && args.get("op").is_none_or(|v| v == "view");
            if read_only && spec["readOnly"] != true && !view {
                return Err(Exception::throw_type(
                    &ctx,
                    &format!("exec_read cannot call {name}"),
                ));
            }
            let parallel = matches!(name.as_str(), "read" | "grep" | "glob");
            let (promise, resolve, reject) = ctx.promise()?;
            calls.borrow_mut().push_back(Call {
                request: Request {
                    name,
                    args,
                    parallel,
                },
                resolve,
                reject,
            });
            Ok(promise)
        },
    )?;
    let timers = Rc::new(RefCell::new(Timers::new()));
    let pending = Rc::downgrade(&timers);
    let counter = Cell::new(0u32);
    let schedule = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, f: Function<'js>, ms: u32| {
            let timers = pending
                .upgrade()
                .ok_or_else(|| Exception::throw_message(&ctx, "cell retired"))?;
            if timers.borrow().len() >= 64 || ms > 2500 {
                return Err(Exception::throw_range(&ctx, "timer limit exceeded"));
            }
            let id = counter.get() + 1;
            counter.set(id);
            timers
                .borrow_mut()
                .insert((Instant::now() + Duration::from_millis(ms as u64), id), f);
            Ok(id)
        },
    )?;
    let pending = Rc::downgrade(&timers);
    let clear = Function::new(ctx.clone(), move |id: u32| {
        if let Some(timers) = pending.upgrade() {
            timers.borrow_mut().retain(|(_, n), _| *n != id);
        }
    })?;
    let setup = bootstrap(ctx)?;
    let registry = catalog::registry(operation.semantic());
    setup.call::<_, ()>((
        ctx.json_parse(registry.methods.as_str())?,
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
            ctx.json_parse(registry.descriptions.as_str())
        })?,
        dispatch,
        schedule,
        clear,
    ))?;
    let script = ctx.eval_promise(code)?;
    loop {
        let state = script.finish::<()>();
        if exited.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        if engine.adapters.stopped() || budget.expired() {
            return Err(Exception::throw_message(
                ctx,
                "cell stopped or deadline exceeded",
            ));
        }
        match state {
            Err(Error::WouldBlock) if !queue.borrow().is_empty() => (),
            Err(Error::WouldBlock) if !timers.borrow().is_empty() => {
                let ((when, _), callback) = timers.borrow_mut().pop_first().unwrap();
                if when >= deadline {
                    return Err(Exception::throw_message(ctx, "timer exceeds cell deadline"));
                }
                let start = Instant::now();
                std::thread::sleep(when.saturating_duration_since(start));
                budget.resume(start);
                if engine.adapters.stopped() {
                    return Err(Exception::throw_message(ctx, "daemon shutting down"));
                }
                callback.call::<_, ()>(())?;
                continue;
            }
            Ok(()) if !queue.borrow().is_empty() => {
                return Err(Exception::throw_message(
                    ctx,
                    "await all tool calls; pending calls were not dispatched",
                ));
            }
            other => return other,
        }
        let start = Instant::now();
        // Independent file reads can fan out. All mutations and stateful adapters are barriers.
        let batch: Vec<Call<'js>> = {
            let mut pending = queue.borrow_mut();
            let reads = pending
                .iter()
                .take(4)
                .take_while(|c| c.request.parallel)
                .count();
            pending.drain(..reads.max(1)).collect()
        };
        let (requests, callbacks): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|c| {
                let call = operation.begin(&c.request.name, &c.request.args);
                ((c.request, call), (c.resolve, c.reject))
            })
            .unzip();
        let execute = |(request, call): (Request, Result<ledger::Call>)| -> Result<Json> {
            let call = call?;
            let result = if request.name == "todo" {
                match call.todo(request.args, deadline) {
                    Ok(plan) => return Ok(plan),
                    Err(e) => Err(e),
                }
            } else {
                request.execute(engine, deadline, operation, &call)
            };
            match &result {
                Ok(value) => call.end(Ok(value))?,
                Err(error) => call.end(Err(&format!("{error:#}")))?,
            }
            result
        };
        let results = if requests.len() == 1 {
            requests.into_iter().map(execute).collect::<Vec<_>>()
        } else {
            std::thread::scope(|scope| {
                let threads: Vec<_> = requests
                    .into_iter()
                    .map(|r| scope.spawn(move || execute(r)))
                    .collect();
                threads
                    .into_iter()
                    .map(|t| {
                        t.join()
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("read worker stopped")))
                    })
                    .collect()
            })
        };
        budget.resume(start);
        for ((resolve, reject), result) in callbacks.into_iter().zip(results) {
            match result {
                Ok(value) => resolve.call::<_, ()>((ctx.json_parse(value.to_string())?,))?,
                Err(err) => reject
                    .call::<_, ()>((Exception::from_message(ctx.clone(), &format!("{err:#}"))?,))?,
            }
        }
    }
}
