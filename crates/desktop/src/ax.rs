//! Adapted from can1357/oh-my-pi 800b23dd6c35b194ff8529141a265759e7f06b79
//! crates/pi-natives/src/desktop (MIT, see ../LICENSE).
//! Window targeting and text insertion adapted from 745aa29ba5db65fc6d744c539f344581a7f47d78.
use anyhow::{Context, Result, ensure};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFRange, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use serde_json::{Value, json};
use std::{
    fmt::Write,
    ptr::{self, NonNull},
    time::{Duration, Instant},
};
use uuid::Uuid;
pub type Element = CFRetained<AXUIElement>;
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: libc::pid_t) -> *mut AXUIElement;
}

pub(super) fn is_trusted() -> bool {
    // SAFETY: This non-prompting TCC query takes no arguments and only reads
    // current trust state.
    unsafe { AXIsProcessTrusted() }
}

pub fn create_application(pid: libc::pid_t) -> Result<CFRetained<AXUIElement>> {
    // SAFETY: AXUIElementCreateApplication accepts any process id and returns a +1
    // retained CF object.
    let raw = unsafe { AXUIElementCreateApplication(pid) };
    let pointer = NonNull::new(raw).context("Cannot open AX application")?;
    // SAFETY: Create-rule ownership transfers the +1 AXUIElement reference into
    // CFRetained.
    Ok(unsafe { CFRetained::from_raw(pointer) })
}
pub fn create_system_wide() -> CFRetained<AXUIElement> {
    // SAFETY: The framework constructor returns a valid create-rule retained
    // system-wide element.
    unsafe { AXUIElement::new_system_wide() }
}

fn copy_attribute_result(
    element: &AXUIElement,
    attribute: &str,
) -> Result<Option<CFRetained<CFType>>, AXError> {
    let attribute = CFString::from_str(attribute);
    let mut output: *const CFType = ptr::null();
    let slot = NonNull::from(&mut output);
    // SAFETY: `slot` is writable and receives a create-rule retained CF object on
    // success.
    let error = unsafe { element.copy_attribute_value(&attribute, slot) };
    if error != AXError::Success {
        return Err(error);
    }
    let Some(pointer) = NonNull::new(output.cast_mut()) else {
        return Ok(None);
    };
    // SAFETY: AXUIElementCopyAttributeValue returns a +1 object on success.
    Ok(Some(unsafe { CFRetained::from_raw(pointer) }))
}

fn copy_attribute(element: &AXUIElement, attribute: &str) -> Option<CFRetained<CFType>> {
    copy_attribute_result(element, attribute).ok().flatten()
}

fn copy_string(element: &AXUIElement, attribute: &str) -> Option<String> {
    let value = copy_attribute(element, attribute)?;
    if let Ok(value) = value.downcast::<CFString>() {
        Some(value.to_string())
    } else {
        None
    }
}
pub fn copy_bool(element: &AXUIElement, attribute: &str) -> Option<bool> {
    copy_attribute(element, attribute)?
        .downcast::<CFBoolean>()
        .ok()
        .map(|value| value.as_bool())
}

pub fn copy_element(element: &AXUIElement, attribute: &str) -> Option<CFRetained<AXUIElement>> {
    copy_attribute(element, attribute)?
        .downcast::<AXUIElement>()
        .ok()
}

pub fn elements(element: &AXUIElement, attribute: &str) -> Option<Vec<CFRetained<AXUIElement>>> {
    let array = copy_attribute(element, attribute)?
        .downcast::<CFArray>()
        .ok()?;
    // SAFETY: AXWindows/AXChildren are documented CFArray<AXUIElement> values.
    let array = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(array) };
    Some(
        array
            .iter()
            .filter_map(|value| value.downcast::<AXUIElement>().ok())
            .collect(),
    )
}

pub fn bounds(element: &AXUIElement) -> Option<CGRect> {
    let position = copy_attribute(element, "AXPosition")?
        .downcast::<AXValue>()
        .ok()?;
    let size = copy_attribute(element, "AXSize")?
        .downcast::<AXValue>()
        .ok()?;
    let mut point = CGPoint { x: 0.0, y: 0.0 };
    let mut dimensions = CGSize {
        width: 0.0,
        height: 0.0,
    };
    // SAFETY: The output pointer targets a live CGPoint and the requested type
    // matches AXPosition.
    let got_point =
        unsafe { position.value(AXValueType::CGPoint, NonNull::from(&mut point).cast()) };
    // SAFETY: The output pointer targets a live CGSize and the requested type
    // matches AXSize.
    let got_size =
        unsafe { size.value(AXValueType::CGSize, NonNull::from(&mut dimensions).cast()) };
    if !got_point || !got_size {
        return None;
    }

    (point.x.is_finite()
        && point.y.is_finite()
        && (1.0..100000.0).contains(&dimensions.width)
        && (1.0..100000.0).contains(&dimensions.height))
    .then_some(CGRect {
        origin: point,
        size: dimensions,
    })
}

pub fn timeout(app: &AXUIElement) {
    // SAFETY: the borrowed application stays valid throughout this synchronous call.
    unsafe {
        app.set_messaging_timeout(0.15);
    }
}
pub fn label(item: &AXUIElement) -> String {
    copy_string(item, "AXTitle")
        .filter(|x| !x.is_empty())
        .or_else(|| copy_string(item, "AXDescription"))
        .unwrap_or_default()
}
// OMP 19.7.1 maps the AX object itself, not a window title or an approximate rectangle.
pub(super) fn window_id(window: &AXUIElement) -> Option<u32> {
    type GetWindow = unsafe extern "C" fn(&AXUIElement, *mut u32) -> AXError;
    static GET: std::sync::LazyLock<Option<GetWindow>> = std::sync::LazyLock::new(|| {
        // SAFETY: the private AX symbol has the AXUIElementRef, CGWindowID* ABI.
        unsafe {
            let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"_AXUIElementGetWindow".as_ptr());
            (!symbol.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, GetWindow>(symbol))
        }
    });
    let mut id = 0;
    // SAFETY: the retained window and writable ID live through the synchronous call.
    (unsafe { (*GET)?(window, &mut id) } == AXError::Success && id != 0).then_some(id)
}

pub(super) fn receives_keys(owner: &Element, root: &Element, focus: Option<&Element>) -> bool {
    let window = copy_element(owner, "AXFocusedWindow");
    let element_window = focus.and_then(|e| copy_element(e, "AXWindow"));
    match window {
        Some(w) => w == *root && element_window.as_ref().is_none_or(|w| w == root),
        None => element_window.as_ref() == Some(root),
    }
}

fn selection(item: &Element) -> Option<CFRange> {
    let value = copy_attribute(item, "AXSelectedTextRange")?
        .downcast::<AXValue>()
        .ok()?;
    let mut range = CFRange {
        location: 0,
        length: 0,
    };
    // SAFETY: the accessor checks the requested type before writing a CFRange.
    unsafe { value.value(AXValueType::CFRange, NonNull::from(&mut range).cast()) }.then_some(range)
}

// False means no write was attempted. Never replay an uncertain AX write as keys.
pub(super) fn insert_text(
    item: &Element,
    text: &str,
    check: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    if !matches!(
        copy_string(item, "AXRole").as_deref(),
        Some("AXTextField" | "AXTextArea" | "AXComboBox")
    ) || copy_string(item, "AXSubrole").as_deref() == Some("AXSecureTextField")
    {
        return Ok(false);
    }
    let attr = CFString::from_str("AXSelectedText");
    let mut settable = 0;
    // SAFETY: the Boolean out parameter and attribute live through this call.
    let result = unsafe { item.is_attribute_settable(&attr, NonNull::from(&mut settable)) };
    if result != AXError::Success || settable == 0 {
        return Ok(false);
    }
    let (Some(value), Some(range)) = (copy_string(item, "AXValue"), selection(item)) else {
        return Ok(false);
    };
    let start = usize::try_from(range.location)?;
    let end = start
        .checked_add(usize::try_from(range.length)?)
        .context("Invalid selection")?;
    let mut units: Vec<_> = value.encode_utf16().collect();
    ensure!(
        end <= units.len(),
        "StaleObservation: text selection changed"
    );
    units.splice(start..end, text.encode_utf16());
    let expected = String::from_utf16(&units)?;
    let insert = CFString::from_str(text);
    check()?;
    ensure!(
        selection(item) == Some(range) && copy_string(item, "AXValue") == Some(value),
        "StaleObservation: text selection changed"
    );
    // SAFETY: item, attribute and replacement remain retained through the setter.
    let result = unsafe { item.set_attribute_value(&attr, &insert) };
    ensure!(
        result == AXError::Success && copy_string(item, "AXValue") == Some(expected),
        "AxUnconfirmed: inspect the field before entering more text"
    );
    Ok(true)
}

pub fn hit(point: CGPoint, window: &Element) -> Result<()> {
    let system = create_system_wide();
    let mut out = ptr::null();
    // SAFETY: this writable local receives one owned AX object on success.
    let err = unsafe {
        system.copy_element_at_position(point.x as f32, point.y as f32, NonNull::from(&mut out))
    };
    ensure!(
        err == AXError::Success,
        "BackgroundUnavailable: hit test failed"
    );
    // SAFETY: successful AX copy transfers one retain to the caller.
    let item = unsafe { CFRetained::from_raw(NonNull::new(out.cast_mut()).context("No AX hit")?) };
    ensure!(
        item == *window || copy_element(&item, "AXWindow").as_ref() == Some(window),
        "BackgroundUnavailable: window covered"
    );
    Ok(())
}
struct Node {
    item: Element,
    role: String,
    title: String,
    id: String,
    line: String,
}
#[derive(Default)]
pub struct Tree {
    generation: String,
    nodes: Vec<Node>,
    truncated: bool,
}
impl Tree {
    pub fn read(&self, root: &Element, focused: bool, depth: u64, next: &mut u64) -> Result<Self> {
        let mut tree = Self {
            generation: Uuid::new_v4().to_string(),
            ..Self::default()
        };
        let mut pending = vec![(root.clone(), 0)];
        let start = Instant::now();
        while let Some((item, level)) = pending.pop() {
            if tree.nodes.len() >= 800 || start.elapsed() > Duration::from_millis(1200) {
                tree.truncated = true;
                break;
            }
            let Some(role) = copy_string(&item, "AXRole") else {
                tree.truncated = true;
                continue;
            };
            let title = label(&item);
            let id = self
                .nodes
                .iter()
                .find(|n| n.item == item && n.role == role && n.title == title)
                .map(|n| n.id.clone())
                .unwrap_or_else(|| {
                    *next += 1;
                    format!("e{next}")
                });
            let mut line = format!("{}- {role}", "  ".repeat(level));
            if !title.is_empty() {
                write!(line, " {:?}", title.chars().take(240).collect::<String>())?;
            }
            write!(line, " [ref={id}]")?;
            if copy_string(&item, "AXSubrole").as_deref() != Some("AXSecureTextField")
                && let Some(v) = copy_attribute(&item, "AXValue")
            {
                if let Some(s) = v.downcast_ref::<CFString>() {
                    let s = s.to_string();
                    if !s.is_empty() && s != title {
                        write!(line, ": {:?}", s.chars().take(200).collect::<String>())?;
                    }
                } else if let Some(n) = v
                    .downcast_ref::<objc2_core_foundation::CFNumber>()
                    .and_then(|number| number.as_f64())
                {
                    write!(line, ": {n}")?;
                }
            }
            for (name, flag, suffix) in [
                ("AXEnabled", false, " (disabled)"),
                ("AXFocused", true, " (focused)"),
                ("AXSelected", true, " (selected)"),
            ] {
                // AXFocused on a window is local to its app, not global input focus.
                let value = if name == "AXFocused" && level == 0 {
                    Some(focused)
                } else {
                    copy_bool(&item, name)
                };
                if value == Some(flag) {
                    line.push_str(suffix)
                }
            }
            let children = elements(&item, "AXChildren").unwrap_or_default();
            let room = if level as u64 >= depth {
                0
            } else {
                799 - tree.nodes.len()
            };
            tree.truncated |= children.len() > room;
            pending.extend(
                children
                    .into_iter()
                    .take(room)
                    .rev()
                    .map(|e| (e, level + 1)),
            );
            tree.nodes.push(Node {
                item,
                role,
                title,
                id,
                line,
            });
        }
        ensure!(
            !tree.nodes.is_empty(),
            "StaleRef: window no longer readable"
        );
        Ok(tree)
    }
    pub fn text(&self) -> String {
        let mut s = self
            .nodes
            .iter()
            .map(|n| n.line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if self.truncated {
            s.push_str("\n… truncated")
        }
        s
    }
    pub fn report(&self, old: &Self, base: Option<&str>) -> Result<Value> {
        let mut v = json!({"generation":self.generation,"nodeCount":self.nodes.len(),"truncated":self.truncated});
        if let Some(base) = base {
            ensure!(
                !base.is_empty() && base == old.generation,
                "StaleGeneration: request a new AX baseline"
            );
            let before: std::collections::HashMap<_, _> =
                old.nodes.iter().map(|n| (&n.id, &n.line)).collect();
            v["previousGeneration"] = json!(base);
            v["order"] = json!(self.nodes.iter().map(|n| &n.id).collect::<Vec<_>>());
            v["changed"] = json!(
                self.nodes
                    .iter()
                    .filter(|n| before.get(&n.id) != Some(&&n.line))
                    .map(|n| &n.line)
                    .collect::<Vec<_>>()
            );
            v["removed"] = json!(
                old.nodes
                    .iter()
                    .filter(|o| !self.nodes.iter().any(|n| n.id == o.id))
                    .map(|n| &n.id)
                    .collect::<Vec<_>>()
            );
        } else {
            v["ax"] = json!(self.text())
        }
        Ok(v)
    }
    pub fn press(
        &self,
        id: &str,
        window: &Element,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let node = self
            .nodes
            .iter()
            .find(|n| n.id == id)
            .context("StaleRef: inspect AX again")?;
        let item = &node.item;
        ensure!(
            copy_element(item, "AXWindow").as_ref() == Some(window)
                && copy_string(item, "AXRole").as_ref() == Some(&node.role)
                && label(item) == node.title
                && copy_bool(item, "AXEnabled") != Some(false),
            "StaleRef: inspect AX again"
        );
        check()?;
        // SAFETY: the element and action name stay retained until AX returns.
        ensure!(
            unsafe { item.perform_action(&CFString::from_str("AXPress")) } == AXError::Success,
            "AxUnconfirmed: inspect before retrying"
        );
        Ok(())
    }
}
