//! Private, serialized Computer session. Keep AppKit on the main thread and
//! window/element handles in the process that acquired them.
#![cfg(target_os = "macos")]
mod ax;
mod capture;
mod input;
mod keys;
mod route;
mod setup;
use anyhow::{Context, Result, bail, ensure};
use ax::{Element, Tree, bounds, copy_element, elements};
use capture::Frame;
use input::{locked, uninterrupted};
use objc2::{
    MainThreadMarker,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace,
};
use objc2_core_foundation::CGRect;
use objc2_core_graphics::{CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess};
use serde_json::{Value, json};
pub use setup::{TunnelRow, prompt_runtime_key, tunnel_form};
use std::{
    io::{self, BufRead, Write},
    process::ExitCode,
    time::{Duration, Instant},
};
use uuid::Uuid;
const STALE: &str = "StaleRef: window closed, changed or ambiguous; inspect windows again";
const FRAME: &str = "StaleObservation: take a fresh full window screenshot";
struct Observation {
    since: Instant,
    front: Option<Element>,
    focus: Option<Element>,
}
struct Window {
    id: String,
    app: Retained<NSRunningApplication>,
    owner: Element,
    root: Element,
    tree: Tree,
    next: u64,
    frame: Option<Frame>,
    observation: Option<Observation>,
    dirty: bool,
}
impl Window {
    fn focused(&self) -> bool {
        copy_element(&ax::create_system_wide(), "AXFocusedApplication").as_ref()
            == Some(&self.owner)
            && copy_element(&self.owner, "AXFocusedWindow").as_ref() == Some(&self.root)
    }
    fn validate(&self) -> Result<CGRect> {
        ensure!(
            !self.app.isTerminated()
                && elements(&self.owner, "AXWindows").is_some_and(|list| list.contains(&self.root))
                && ax::copy_bool(&self.root, "AXMinimized") != Some(true),
            STALE
        );
        bounds(&self.root).context(STALE)
    }
    fn record(&self) -> Result<Value> {
        let r = self.validate()?;
        let rect =
            json!({"x":r.origin.x,"y":r.origin.y,"width":r.size.width,"height":r.size.height});
        let mut v = json!({"id":self.id,"app":self.app.localizedName().map(|s|s.to_string()).unwrap_or_default(),"pid":self.app.processIdentifier(),"title":ax::label(&self.root),"focused":self.focused(),"bounds":rect});
        for key in ["x", "y", "width", "height"] {
            v[key] = rect[key].clone()
        }
        Ok(v)
    }
    fn pixels(&self, basis: Option<Frame>, crop: Option<&Value>) -> Result<capture::Shot> {
        let rect = self.validate()?;
        let peers = elements(&self.owner, "AXWindows").context(STALE)?;
        ensure!(
            peers
                .iter()
                .filter(|item| bounds(item) == Some(rect))
                .count()
                == 1,
            STALE
        );
        let shot = capture::capture(self.app.processIdentifier(), rect, basis, crop)?;
        ensure!(self.validate()? == rect, FRAME);
        Ok(shot)
    }
    fn invalidate(&mut self) {
        self.observation = None;
        self.frame = None;
        self.dirty = true;
    }
    fn prepare_background(
        &self,
        target: &route::Target,
        click: bool,
        guard: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let inactive = ax::copy_bool(&self.owner, "AXFrontmost") == Some(false);
        guard()?;
        target.prepare()?;
        if inactive {
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline
                && ax::copy_bool(&self.owner, "AXFrontmost") != Some(true)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        guard()?;
        if click || !self.takes_keys() {
            target.select_window()?;
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while !self.takes_keys() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        guard()
    }

    fn takes_keys(&self) -> bool {
        let focus = copy_element(&self.owner, "AXFocusedUIElement");
        ax::receives_keys(&self.owner, &self.root, focus.as_ref())
    }

    fn act(&mut self, method: &str, args: &Value) -> Result<Value> {
        let obs = self
            .observation
            .take()
            .context("StaleObservation: inspect AX or screenshot first")?;
        let basis = self.frame.take();
        let pid = self.app.processIdentifier();
        self.dirty = true;
        let check = || -> Result<()> {
            self.validate()?;
            uninterrupted(obs.since)
        };
        check()?;
        if method == "axPress" {
            self.tree
                .press(args["ref"].as_str().context(STALE)?, &self.root, check)?;
        } else {
            let front = obs
                .front
                .context("BackgroundUnavailable: no frontmost application")?;
            let background = front != self.owner;
            let rect = self.validate()?;
            let guard = || -> Result<()> {
                ensure!(self.validate()? == rect, FRAME);
                ensure!(
                    copy_element(&ax::create_system_wide(), "AXFocusedApplication").as_ref()
                        == Some(&front),
                    "UserIntervened: front application changed"
                );
                uninterrupted(obs.since)
            };
            let focus = || copy_element(&self.owner, "AXFocusedUIElement");
            guard()?;
            ensure!(focus() == obs.focus, "UserIntervened: focus changed");
            ensure!(
                background || self.takes_keys(),
                "BackgroundUnavailable: a different window in the front app receives keys"
            );
            let point = if method == "click" {
                let f = basis.context(FRAME)?;
                let point = f.point(
                    args["x"].as_u64().context(FRAME)?,
                    args["y"].as_u64().context(FRAME)?,
                )?;
                ensure!(self.pixels(Some(f), None)?.frame == f, FRAME);
                if !background {
                    ax::hit(point, &self.root)?;
                }
                Some((point, f.window))
            } else {
                None
            };
            let text = args["text"].as_str().unwrap_or_default();
            let key = match method {
                "press" => Some(keys::chord(args["key"].as_str().context("Expected key")?)?),
                "type" => {
                    ensure!(
                        text.encode_utf16().count() <= 4096,
                        "Type at most 4096 UTF-16 units"
                    );
                    None
                }
                "click" => None,
                _ => bail!("Invalid input"),
            };
            // Prefer native insertion at the exact field's selection to PID-wide keys.
            let inserted = if method == "type" && text.is_empty() {
                true
            } else if method == "type"
                && background
                && self.takes_keys()
                && let Some(field) = &obs.focus
                && copy_element(field, "AXWindow").as_ref() == Some(&self.root)
            {
                ax::insert_text(field, text, || {
                    ensure!(
                        focus() == obs.focus && self.takes_keys(),
                        "UserIntervened: focus changed"
                    );
                    guard()
                })?
            } else {
                false
            };
            if !inserted {
                ensure!(
                    CGPreflightPostEventAccess(),
                    "Post event permission required"
                );
                let route = if background {
                    let wid = ax::window_id(&self.root)
                        .context("BackgroundUnavailable: unknown window ID")?;
                    if let Some((_, frame_id)) = point {
                        ensure!(wid == frame_id, FRAME);
                    }
                    let target = route::Target::new(pid, wid, rect)?;
                    let was_key = self.takes_keys();
                    self.prepare_background(&target, point.is_some(), guard)?;
                    if was_key && point.is_none() && obs.focus.is_some() {
                        ensure!(focus() == obs.focus, "UserIntervened: focus changed");
                    }
                    Some(target)
                } else {
                    None
                };
                let destination = focus();
                let before_press = || -> Result<()> {
                    ensure!(
                        self.takes_keys(),
                        "BackgroundUnavailable: cannot confirm target key window; inspect AX again"
                    );
                    if point.is_none() {
                        ensure!(focus() == destination, "UserIntervened: focus changed");
                    }
                    guard()
                };
                match (point, route) {
                    (Some((position, _)), Some(target)) => target.click(position, before_press)?,
                    (Some((position, _)), None) => input::click(pid, position, || {
                        ax::hit(position, &self.root)?;
                        before_press()
                    })?,
                    (None, _) => input::keyboard(pid, key, text, before_press)?,
                }
                guard()?;
            }
        }
        uninterrupted(obs.since)?;
        Ok(
            json!({"sent":true,"verified":false,"next":"Inspect fresh AX or pixels before another action"}),
        )
    }
    fn settle(&mut self, visual: bool) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let start = Instant::now();
        let mut prior = None;
        while start.elapsed() < Duration::from_millis(1600) {
            std::thread::sleep(Duration::from_millis(100));
            self.validate()?;
            let mut next = self.next;
            let tree = self.tree.read(&self.root, self.focused(), 20, &mut next)?;
            let frame = if visual {
                Some(self.pixels(None, None)?.frame)
            } else {
                None
            };
            let state = (tree.text(), frame);
            if prior.as_ref() == Some(&state) {
                self.dirty = false;
                return Ok(());
            }
            prior = Some(state);
        }
        bail!("AxUnconfirmed: UI did not stabilize; inspect before further action")
    }
    fn observe(&mut self, method: &str, args: &Value) -> Result<Value> {
        self.validate()?;
        if method == "zoom" {
            return Ok(self.pixels(self.frame, Some(args))?.json());
        }
        self.observation = None;
        let visual = matches!(method, "screenshot" | "observe");
        self.settle(visual)?;
        let since = Instant::now();
        let mut result = Value::Null;
        if matches!(method, "ax" | "axDelta" | "observe") {
            let tree = self.tree.read(
                &self.root,
                self.focused(),
                args["maxDepth"].as_u64().unwrap_or(20),
                &mut self.next,
            )?;
            result = if method == "ax" {
                Value::String(tree.text())
            } else {
                tree.report(&self.tree, args["previousGeneration"].as_str())?
            };
            self.tree = tree;
        } else {
            ensure!(visual, "Unknown Computer method")
        }
        if visual {
            self.frame = None;
            let shot = self.pixels(None, None)?;
            self.frame = Some(shot.frame);
            let mut image = shot.json();
            if let Value::Object(tree) = result {
                image.as_object_mut().unwrap().extend(tree)
            }
            result = image;
        }
        self.validate()?;
        self.observation = Some(Observation {
            since,
            front: copy_element(&ax::create_system_wide(), "AXFocusedApplication"),
            focus: copy_element(&self.owner, "AXFocusedUIElement"),
        });
        Ok(result)
    }
}
#[derive(Default)]
struct Session(Vec<Window>);
impl Session {
    fn discover(&mut self, args: &Value, one: bool) -> Result<Value> {
        let mut found = vec![];
        'apps: for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
            if app.isTerminated()
                || app.activationPolicy() == NSApplicationActivationPolicy::Prohibited
                || app.processIdentifier() <= 0
            {
                continue;
            }
            if let Some(want) = args["app"].as_str()
                && ![app.localizedName(), app.bundleIdentifier()]
                    .into_iter()
                    .flatten()
                    .any(|name| name.to_string().to_lowercase() == want.to_lowercase())
            {
                continue;
            }
            let owner = ax::create_application(app.processIdentifier())?;
            ax::timeout(&owner);
            for root in elements(&owner, "AXWindows")
                .unwrap_or_default()
                .into_iter()
                .take(512)
            {
                if bounds(&root).is_none() || ax::copy_bool(&root, "AXMinimized") == Some(true) {
                    continue;
                }
                if let Some(title) = args["title"].as_str()
                    && !ax::label(&root)
                        .to_lowercase()
                        .contains(&title.to_lowercase())
                {
                    continue;
                }
                ensure!(
                    !one || found.is_empty(),
                    "Ambiguous window; use windows and an exact id"
                );
                found.push(Window {
                    id: Uuid::new_v4().to_string(),
                    app: app.clone(),
                    owner: owner.clone(),
                    root,
                    tree: Tree::default(),
                    next: 0,
                    frame: None,
                    observation: None,
                    dirty: false,
                });
                if found.len() == 48 {
                    break 'apps;
                }
            }
        }
        let mut values = found
            .iter()
            .map(Window::record)
            .collect::<Result<Vec<_>>>()?;
        self.0.extend(found);
        self.0.drain(..self.0.len().saturating_sub(96));
        if one {
            values.pop().context("No matching accessible window")
        } else {
            Ok(Value::Array(values))
        }
    }
    fn run(&mut self, request: &Value) -> Result<Value> {
        let method = request["method"].as_str().context("Expected method")?;
        let args = &request["args"];
        match method {
            "capabilities" => {
                return Ok(
                    json!({"supported":true,"platform":"macos","accessibility":ax::is_trusted(),"screenCapture":objc2::available!(macos=14.0)&&CGPreflightScreenCaptureAccess(),"postEvents":CGPreflightPostEventAccess(),"clipboardRead":input::can_read(),"screenLocked":locked(),"takeover":false,"backgroundAXPress":true}),
                );
            }
            _ if locked() => bail!("Screen locked or no console session"),
            "clipboardRead" => return input::clipboard(None),
            "clipboardWrite" => {
                return input::clipboard(Some(args["text"].as_str().context("Expected text")?));
            }
            _ => (),
        }
        ensure!(
            ax::is_trusted(),
            "Accessibility permission required; no access requested"
        );
        if method == "windows" || method == "window" && args.get("id").is_none() {
            return self.discover(args, method == "window");
        }
        let id = args["id"].as_str().context(STALE)?;
        let i = self.0.iter().position(|win| win.id == id).context(STALE)?;
        let mut win = self.0.remove(i);
        let result = match method {
            "window" => {
                ensure!(args.as_object().is_some_and(|a| a.len() == 1), STALE);
                win.record()
            }
            "axPress" | "press" | "type" | "click" => {
                for other in &mut self.0 {
                    if other.root == win.root {
                        other.invalidate()
                    }
                }
                win.act(method, args)
            }
            _ => win.observe(method, args),
        };
        self.0.push(win);
        result
    }
}
fn serve_requests() -> Result<()> {
    let mtm = MainThreadMarker::new().context("Computer requires main thread")?;
    let _app = NSApplication::sharedApplication(mtm);
    _app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    let mut session = Session::default();
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        ensure!(line.len() <= 1024 * 1024, "Request too large");
        let request = serde_json::from_str(&line)?;
        let reply = autoreleasepool(|_| match session.run(&request) {
            Ok(v) => json!({"result":v}),
            Err(e) => json!({"error":e.to_string()}),
        });
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}
pub fn serve() -> ExitCode {
    match serve_requests() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Computer: {e}");
            ExitCode::FAILURE
        }
    }
}
