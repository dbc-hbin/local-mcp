//! Window-addressed delivery adapted from can1357/oh-my-pi 745aa29ba5db65fc6d744c539f344581a7f47d78
//! crates/natives/src/desktop/macos/{input,route,skylight}.rs (MIT, see ../LICENSE).
//! No global event tap, pointer warp, foreground activation or takeover fallback.
use anyhow::{Context, Result, ensure};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventType as Kind, CGMouseButton,
};
use std::{ffi::c_void, ptr, sync::LazyLock, thread::sleep, time::Duration};

type EventRef = *mut c_void;
struct Routes {
    connection: unsafe extern "C" fn() -> u32,
    location: unsafe extern "C" fn(EventRef, CGPoint),
    set: unsafe extern "C" fn(EventRef, u32, i64),
    post: unsafe extern "C" fn(i32, EventRef),
}

static ROUTES: LazyLock<Option<Routes>> = LazyLock::new(|| {
    // SAFETY: the system framework stays open for process lifetime. Only use
    // the exact event signatures above; missing SPI disables this route.
    unsafe {
        let path = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
        let lib = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if lib.is_null() {
            return None;
        }
        let lookup = |name: &std::ffi::CStr| ptr::NonNull::new(libc::dlsym(lib, name.as_ptr()));
        Some(Routes {
            connection: std::mem::transmute::<ptr::NonNull<c_void>, unsafe extern "C" fn() -> u32>(
                lookup(c"CGSMainConnectionID")?,
            ),
            location: std::mem::transmute::<
                ptr::NonNull<c_void>,
                unsafe extern "C" fn(EventRef, CGPoint),
            >(lookup(c"CGEventSetWindowLocation")?),
            set: std::mem::transmute::<
                ptr::NonNull<c_void>,
                unsafe extern "C" fn(EventRef, u32, i64),
            >(lookup(c"SLEventSetIntegerValueField")?),
            post: std::mem::transmute::<ptr::NonNull<c_void>, unsafe extern "C" fn(i32, EventRef)>(
                lookup(c"SLEventPostToPid")?,
            ),
        })
    }
});

pub(super) struct Target {
    pid: i32,
    window: i64,
    context: i64,
    bounds: CGRect,
    source: CFRetained<CGEventSource>,
    routes: &'static Routes,
}

impl Target {
    pub(super) fn new(pid: i32, window: u32, bounds: CGRect) -> Result<Self> {
        let routes = ROUTES
            .as_ref()
            .context("BackgroundUnavailable: macOS window routing unavailable")?;
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .context("Cannot create event source")?;
        CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
        // SAFETY: resolved zero-argument WindowServer connection query.
        let context = i64::from(unsafe { (routes.connection)() });
        ensure!(
            context != 0,
            "BackgroundUnavailable: no WindowServer connection"
        );
        Ok(Self {
            pid,
            window: window.into(),
            context,
            bounds,
            source,
            routes,
        })
    }

    fn post(&self, event: &CGEvent, local: Option<CGPoint>, fields: &[(u32, i64)]) {
        let raw = ptr::from_ref(event).cast_mut().cast();
        // SAFETY: the owned event lives through all synchronous setters and post.
        unsafe {
            for &(field, value) in fields {
                (self.routes.set)(raw, field, value)
            }
            if let Some(point) = local {
                (self.routes.location)(raw, point)
            }
            let mut now = std::mem::zeroed();
            if libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) == 0 {
                CGEvent::set_timestamp(
                    Some(event),
                    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64,
                );
            }
            (self.routes.post)(self.pid, raw);
        }
    }

    // AppKit-defined activation goes to this process only. It does not select
    // it in WindowServer, so the user's keyboard stays with the front app.
    pub(super) fn prepare(&self) -> Result<()> {
        let event = CGEvent::new(Some(&self.source)).context("Cannot prepare background window")?;
        CGEvent::set_type(Some(&event), Kind(13));
        CGEvent::set_flags(Some(&event), CGEventFlags::from_bits_retain(0xc0000));
        self.post(
            &event,
            None,
            &[(51, self.window), (52, self.context), (83, 1)],
        );
        Ok(())
    }

    fn event(&self, kind: Kind, point: CGPoint) -> Result<CFRetained<CGEvent>> {
        let e = CGEvent::new_mouse_event(Some(&self.source), kind, point, CGMouseButton::Left)
            .context("Cannot create pointer event")?;
        CGEvent::set_flags(Some(&e), CGEventFlags::empty());
        Ok(e)
    }

    fn pointer(&self, event: &CGEvent, local: CGPoint, number: i64, clicks: i64, preparing: bool) {
        // SkyLight uses field 51 for the receiving window, 52 for the sender
        // connection, and 91/92 for the two window-under-pointer IDs.
        let (source, pressure) = if preparing {
            ((52, self.context), 255)
        } else {
            ((40, self.pid.into()), 0)
        };
        self.post(
            event,
            Some(local),
            &[
                (0, number),
                (1, clicks),
                (2, pressure),
                (3, 0),
                (7, 3),
                (51, self.window),
                (91, self.window),
                (92, self.window),
                source,
            ],
        );
    }

    // Construct both halves before pressing. Once down is posted, always release.
    fn pair(&self, point: CGPoint, local: CGPoint, prepare: bool) -> Result<()> {
        let down = self.event(Kind::LeftMouseDown, point)?;
        let up = self.event(Kind::LeftMouseUp, point)?;
        self.pointer(&down, local, if prepare { 1 } else { 3 }, 1, prepare);
        sleep(Duration::from_millis(1));
        self.pointer(&up, local, if prepare { 2 } else { 3 }, 1, prepare);
        Ok(())
    }

    pub(super) fn select_window(&self) -> Result<()> {
        let origin = self.bounds.origin;
        self.pair(
            CGPoint {
                x: origin.x - 1.,
                y: origin.y - 1.,
            },
            CGPoint { x: -1., y: -1. },
            true,
        )
    }

    pub(super) fn click(&self, point: CGPoint, check: impl Fn() -> Result<()>) -> Result<()> {
        let local = CGPoint {
            x: point.x - self.bounds.origin.x,
            y: point.y - self.bounds.origin.y,
        };
        let hover = self.event(Kind::MouseMoved, point)?;
        check()?;
        self.pointer(&hover, local, 2, 0, false);
        sleep(Duration::from_millis(15));
        check()?;
        self.select_window()?;
        sleep(Duration::from_millis(100));
        check()?;
        self.pair(point, local, false)
    }
}
