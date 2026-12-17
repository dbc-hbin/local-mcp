use anyhow::{Context, Result, ensure};
use objc2_app_kit::{NSPasteboard, NSPasteboardAccessBehavior, NSPasteboardTypeString};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags as Flags, CGEventSource as Source, CGEventSourceStateID,
    CGEventType as Kind, CGMouseButton as Button, CGSessionCopyCurrentDictionary,
};
use objc2_foundation::NSString;
use serde_json::{Value, json};
use std::time::Instant;

pub fn locked() -> bool {
    let Some(session) = CGSessionCopyCurrentDictionary() else {
        return true;
    };
    // SAFETY: CGSession returns a retained property-list dictionary with string keys.
    let session = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(session) };
    let flag = |key: &str| {
        session
            .get(&CFString::from_str(key))
            .and_then(|value| value.downcast::<CFBoolean>().ok())
            .map(|b| b.as_bool())
    };
    flag("CGSSessionScreenIsLocked") == Some(true) || flag("kCGSessionOnConsoleKey") == Some(false)
}
pub fn uninterrupted(since: Instant) -> Result<()> {
    let state = CGEventSourceStateID::HIDSystemState;
    let elapsed = since.elapsed().as_secs_f64().max(0.35);
    let active = Source::flags_state(state).intersects(
        Flags::MaskCommand | Flags::MaskControl | Flags::MaskAlternate | Flags::MaskShift,
    ) || [Button::Left, Button::Right, Button::Center]
        .iter()
        .any(|&b| Source::button_state(state, b))
        || [
            Kind::KeyDown,
            Kind::KeyUp,
            Kind::FlagsChanged,
            Kind::LeftMouseDown,
            Kind::RightMouseDown,
            Kind::OtherMouseDown,
            Kind::ScrollWheel,
            Kind::MouseMoved,
            Kind::LeftMouseDragged,
            Kind::RightMouseDragged,
        ]
        .iter()
        .any(|&k| Source::seconds_since_last_event_type(state, k) < elapsed);
    ensure!(
        !active && !locked(),
        "UserIntervened: input may have landed; inspect again"
    );
    Ok(())
}
pub fn can_read() -> bool {
    !objc2::available!(macos = 15.4)
        || NSPasteboard::generalPasteboard().accessBehavior()
            == NSPasteboardAccessBehavior::AlwaysAllow
}
pub fn clipboard(text: Option<&str>) -> Result<Value> {
    let board = NSPasteboard::generalPasteboard();
    // SAFETY: AppKit owns this immutable pasteboard type constant.
    let ty = unsafe { NSPasteboardTypeString };
    if let Some(s) = text {
        uninterrupted(Instant::now())?;
        let rev = board.clearContents();
        ensure!(
            rev == board.changeCount() && board.setString_forType(&NSString::from_str(s), ty),
            "Clipboard write unconfirmed"
        );
        Ok(json!({"written":true}))
    } else {
        ensure!(
            can_read(),
            "Clipboard read would require permission; no request made"
        );
        Ok(json!(board.stringForType(ty).map(|s| s.to_string())))
    }
}
pub fn click(pid: i32, point: CGPoint, check: impl Fn() -> Result<()>) -> Result<()> {
    let event = |kind| {
        CGEvent::new_mouse_event(None, kind, point, Button::Left)
            .context("Cannot construct mouse event")
    };
    let pair = [event(Kind::LeftMouseDown)?, event(Kind::LeftMouseUp)?];
    check()?;
    for e in pair {
        CGEvent::set_flags(Some(&e), Flags::empty());
        CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventClickState, 1);
        CGEvent::post_to_pid(pid, Some(&e))
    }
    Ok(())
}
pub fn keyboard(
    pid: i32,
    key: Option<(u16, Flags)>,
    text: &str,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    let (code, flags) = key.unwrap_or((0, Flags::empty()));
    let source = Source::new(CGEventSourceStateID::HIDSystemState)
        .context("Cannot create keyboard source")?;
    Source::set_local_events_suppression_interval(Some(&source), 0.0);
    let send = |chunk: &[u16]| -> Result<()> {
        let event = |down| {
            CGEvent::new_keyboard_event(Some(&source), code, down)
                .context("Cannot construct key event")
        };
        let pair = [event(true)?, event(false)?];
        check()?;
        for e in pair {
            CGEvent::set_flags(Some(&e), flags);
            if !chunk.is_empty() {
                // SAFETY: the event copies this live, bounded UTF-16 slice synchronously.
                unsafe {
                    CGEvent::keyboard_set_unicode_string(Some(&e), chunk.len() as _, chunk.as_ptr())
                };
            }
            CGEvent::post_to_pid(pid, Some(&e));
            if key.is_some() {
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
        }
        Ok(())
    };
    let mut chunk = Vec::with_capacity(20);
    for ch in text.chars() {
        if chunk.len() + ch.len_utf16() > 20 {
            send(&chunk)?;
            chunk.clear()
        };
        chunk.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
    }
    send(&chunk)
}
