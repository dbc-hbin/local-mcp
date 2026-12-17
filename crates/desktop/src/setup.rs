//! The CLI owns validation and storage. These prompts only collect input.
use anyhow::{Context, Result, ensure};
use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertThirdButtonReturn,
    NSApplication, NSApplicationActivationPolicy, NSButton, NSColor, NSFont, NSImage,
    NSLineBreakMode, NSMenu, NSMenuItem, NSScrollView, NSSecureTextField, NSTextField, NSView,
};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize, NSString, ns_string};
use serde_json::Value;
use zeroize::Zeroizing;

pub fn prompt_runtime_key() -> Result<Zeroizing<Vec<u8>>> {
    use libc::{c_char, c_int};
    unsafe extern "C" {
        fn readpassphrase(
            prompt: *const c_char,
            buf: *mut c_char,
            len: usize,
            flags: c_int,
        ) -> *mut c_char;
    }
    // macOS readpassphrase disables echo before printing the prompt and
    // restores the terminal on interruption. Never fall back to a pipe.
    const RPP_REQUIRE_TTY: c_int = 0x02;
    // Keep an extra byte so an overlong key cannot be truncated to a valid key.
    let mut buf = Zeroizing::new(vec![0u8; 4096 + 2]);
    // SAFETY: the prompt is NUL-terminated and the full buffer remains writable
    // for the synchronous call. The function keeps neither pointer.
    let result = unsafe {
        readpassphrase(
            c"Runtime key (hidden): ".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            RPP_REQUIRE_TTY,
        )
    };
    if result.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let len = std::ffi::CStr::from_bytes_until_nul(&buf)?.to_bytes().len();
    buf.truncate(len);
    Ok(buf)
}

// A binary launched from the terminal has no Edit menu or keyboard equivalents.
fn edit_menu(app: &NSApplication, mtm: MainThreadMarker) {
    let bar = NSMenu::new(mtm);
    let menu = NSMenu::new(mtm);
    menu.setTitle(ns_string!("Edit"));
    for (title, action, key) in [
        ("Cut", sel!(cut:), "x"),
        ("Copy", sel!(copy:), "c"),
        ("Paste", sel!(paste:), "v"),
        ("Select All", sel!(selectAll:), "a"),
    ] {
        // SAFETY: these standard responder actions all accept one sender argument.
        unsafe {
            menu.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            );
        }
    }
    let item = NSMenuItem::new(mtm);
    bar.addItem(&item);
    item.setSubmenu(Some(&menu));
    app.setMainMenu(Some(&bar));
}
fn panel(mtm: MainThreadMarker) -> Retained<NSAlert> {
    let alert = NSAlert::new(mtm);
    if objc2::available!(macos = 11.0)
        && let Some(icon) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            ns_string!("network"),
            Some(ns_string!("Local MCP")),
        )
    {
        // SAFETY: setIcon requires a non-null NSImage.
        unsafe { alert.setIcon(Some(&icon)) };
    }
    alert.window().setTitle(ns_string!("Local MCP Setup"));
    alert
}

pub struct TunnelRow {
    pub name: String,
    pub id: String,
    pub state: String,
    pub revision: String,
}

// AppKit reserves the first three modal responses for the alert's own buttons.
const FIRST_ROW: isize = 2000;
define_class!(
    // SAFETY: NSObject has no additional subclass invariants or instance state.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    struct LmcpTunnelActions;

    impl LmcpTunnelActions {
        // SAFETY: only NSButtons created below target this one-sender action.
        #[unsafe(method(selectTunnel:))]
        fn select(&self, sender: &NSButton) {
            NSApplication::sharedApplication(self.mtm()).stopModalWithCode(sender.tag());
        }
    }
);

fn show_connections(mtm: MainThreadMarker, rows: &[TunnelRow], error: Option<&str>) -> isize {
    let alert = panel(mtm);
    alert.setMessageText(ns_string!("OpenAI connections"));
    let ready = rows.iter().filter(|row| row.state == "ready").count();
    let summary = format!(
        "{ready} of {} connected on this Mac. Names are local labels.",
        rows.len()
    );
    alert.setInformativeText(&NSString::from_str(error.unwrap_or(&summary)));
    // SAFETY: the target has no ivars and inherits NSObject's initializer.
    let target: Retained<LmcpTunnelActions> =
        unsafe { msg_send![LmcpTunnelActions::alloc(mtm), init] };
    let rect = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    let height = rows.len() as f64 * 58.;
    let visible = height.min(4. * 58.);
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0., 0., 470., visible));
    scroll.setDrawsBackground(false);
    scroll.setHasVerticalScroller(height > visible);
    let list = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 450., height));
    for (i, row) in rows.iter().enumerate() {
        let y = height - 58. * (i + 1) as f64;
        let name = NSTextField::labelWithString(&NSString::from_str(&row.name), mtm);
        name.setFrame(rect(0., y + 29., 190., 20.));
        name.setFont(Some(&NSFont::boldSystemFontOfSize(13.)));
        name.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        name.setToolTip(Some(&NSString::from_str(&row.name)));
        list.addSubview(&name);

        let (state, color) = match row.state.as_str() {
            "ready" => ("Connected", NSColor::systemGreenColor()),
            "pending" | "starting" => ("Connecting", NSColor::secondaryLabelColor()),
            "stopped" => ("Daemon stopped", NSColor::secondaryLabelColor()),
            "authorization_required" => ("Check access", NSColor::systemOrangeColor()),
            "credential_unavailable" => ("Key unavailable", NSColor::systemOrangeColor()),
            "offline" => ("Offline", NSColor::systemOrangeColor()),
            "poll_refused" | "invalid_poll" => ("Connection error", NSColor::systemOrangeColor()),
            other => (other, NSColor::secondaryLabelColor()),
        };
        let status = NSTextField::labelWithString(&NSString::from_str(state), mtm);
        status.setFrame(rect(198., y + 29., 130., 20.));
        status.setTextColor(Some(&color));
        list.addSubview(&status);
        let id = NSTextField::labelWithString(&NSString::from_str(&row.id), mtm);
        id.setFrame(rect(0., y + 8., 330., 18.));
        id.setFont(Some(&NSFont::systemFontOfSize(11.)));
        id.setTextColor(Some(&NSColor::secondaryLabelColor()));
        id.setSelectable(true);
        id.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        id.setToolTip(Some(&NSString::from_str(&row.id)));
        list.addSubview(&id);

        // SAFETY: the target is retained through runModal, and the selector
        // above takes exactly this button. Its tag indexes this snapshot only.
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                ns_string!("Disconnect…"),
                Some(&target),
                Some(sel!(selectTunnel:)),
                mtm,
            )
        };
        button.setTag(FIRST_ROW + i as isize);
        button.setFrame(rect(332., y + 14., 118., 30.));
        button.setToolTip(Some(&NSString::from_str(&format!(
            "Disconnect {}",
            row.name
        ))));
        list.addSubview(&button);
    }
    scroll.setDocumentView(Some(&list));
    list.scrollPoint(NSPoint::new(0., height - visible));
    alert.setAccessoryView(Some(&scroll));
    alert.addButtonWithTitle(ns_string!("Done"));
    alert.addButtonWithTitle(ns_string!("Add Tunnel…"));
    alert.addButtonWithTitle(ns_string!("Refresh"));
    alert.runModal()
}

fn confirmed(mtm: MainThreadMarker, row: &TunnelRow) -> bool {
    let alert = panel(mtm);
    alert.setMessageText(&NSString::from_str(&format!("Disconnect {}?", row.name)));
    alert.setInformativeText(&NSString::from_str(&format!(
        "{}\n\nThis removes the local registration and stops forwarding on this Mac. Your saved key and the tunnel at OpenAI are kept.",row.id)));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    alert
        .addButtonWithTitle(ns_string!("Disconnect"))
        .setHasDestructiveAction(true);
    alert.runModal() == NSAlertSecondButtonReturn
}

pub fn tunnel_form(
    load: impl Fn() -> Result<Vec<TunnelRow>>,
    save: impl Fn(&str, &str, &[u8]) -> Result<Value>,
    disconnect: impl Fn(&TunnelRow) -> Result<Value>,
) -> Result<Value> {
    let mtm = MainThreadMarker::new().context("Setup requires the main thread")?;
    autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        edit_menu(&app, mtm);
        app.finishLaunching();
        if objc2::available!(macos = 14.0) {
            app.activate();
        }
        let mut notice = None;
        loop {
            let rows = load()?;
            if !rows.is_empty() || notice.is_some() {
                let response = autoreleasepool(|_| show_connections(mtm, &rows, notice.as_deref()));
                notice = None;
                match response {
                    code if code == NSAlertSecondButtonReturn => (),
                    code if code == NSAlertThirdButtonReturn => continue,
                    code if code >= FIRST_ROW => {
                        let row = rows
                            .get((code - FIRST_ROW) as usize)
                            .context("Unknown connection")?;
                        if autoreleasepool(|_| confirmed(mtm, row)) {
                            match disconnect(row) {
                                Ok(result) => return Ok(result),
                                Err(error) => notice = Some(error.to_string()),
                            }
                        }
                        continue;
                    }
                    _ => return Ok(Value::Null),
                }
            }
            if let Some(result) = autoreleasepool(|_| add_tunnel(mtm, &save))? {
                return Ok(result);
            }
            ensure!(!rows.is_empty(), "setup cancelled");
        }
    })
}

fn add_tunnel(
    mtm: MainThreadMarker,
    save: impl Fn(&str, &str, &[u8]) -> Result<Value>,
) -> Result<Option<Value>> {
    let alert = panel(mtm);
    alert.setMessageText(ns_string!("Connect an OpenAI tunnel"));
    alert.setInformativeText(ns_string!("Local MCP saves the runtime key in Keychain. If the daemon is running, it will connect immediately."));
    let rect = |y, h| NSRect::new(NSPoint::new(0., y), NSSize::new(390., h));
    let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 181.));
    let name = NSTextField::new(mtm);
    let id = NSTextField::new(mtm);
    let secret = NSSecureTextField::new(mtm);
    for (field, title, hint, y) in [
        (&*name, "Local name", "main", 128.),
        (&*id, "Tunnel ID", "tunnel_…", 68.),
        (
            &*secret as &NSTextField,
            "Runtime API key",
            "Enter a runtime key, not an admin key",
            8.,
        ),
    ] {
        let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
        label.setFrame(rect(y + 26., 19.));
        view.addSubview(&label);
        field.setFrame(rect(y, 24.));
        field.setPlaceholderString(Some(&NSString::from_str(hint)));
        view.addSubview(field);
    }
    alert.setAccessoryView(Some(&view));
    alert.addButtonWithTitle(ns_string!("Save and Enable"));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    alert.window().setInitialFirstResponder(Some(&name));
    loop {
        let response = alert.runModal();
        if response != NSAlertFirstButtonReturn {
            return Ok(None);
        }
        let key = Zeroizing::new(secret.stringValue().to_string());
        secret.setStringValue(ns_string!(""));
        match save(
            name.stringValue().to_string().trim(),
            id.stringValue().to_string().trim(),
            key.as_bytes(),
        ) {
            Ok(value) => return Ok(Some(value)),
            Err(error) => {
                alert.setInformativeText(&NSString::from_str(&format!(
                    "Could not register tunnel: {error}. Check your entries and re-enter the key."
                )));
            }
        }
    }
}
