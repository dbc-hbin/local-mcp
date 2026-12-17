use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use block2::RcBlock;
use objc2::AnyThread;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGImage, CGPreflightScreenCaptureAccess};
use objc2_foundation::{NSBundle, NSDictionary, NSError, ns_string};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
};
use serde_json::{Value, json};
use std::{sync::mpsc, time::Duration};

#[derive(Copy, Clone, PartialEq)]
pub struct Frame {
    pub bounds: CGRect,
    pub(super) window: u32,
    width: usize,
    height: usize,
    digest: blake3::Hash,
}
impl Frame {
    pub fn point(&self, x: u64, y: u64) -> Result<CGPoint> {
        ensure!(
            x < self.width as u64 && y < self.height as u64,
            "Click outside screenshot"
        );
        let r = self.bounds;
        Ok(CGPoint {
            x: r.origin.x + (x as f64 + 0.5) * r.size.width / self.width as f64,
            y: r.origin.y + (y as f64 + 0.5) * r.size.height / self.height as f64,
        })
    }
    fn crop(&self, args: &Value) -> Result<CGRect> {
        let number = |k: &str| args[k].as_u64().context("Invalid crop");
        let (x, y, w, h) = (
            number("x")?,
            number("y")?,
            number("width")?,
            number("height")?,
        );
        ensure!(
            w > 0
                && h > 0
                && x.saturating_add(w) <= self.width as u64
                && y.saturating_add(h) <= self.height as u64,
            "Invalid full screenshot rectangle"
        );
        let sx = self.bounds.size.width / self.width as f64;
        let sy = self.bounds.size.height / self.height as f64;
        Ok(CGRect {
            origin: CGPoint {
                x: x as f64 * sx,
                y: y as f64 * sy,
            },
            size: CGSize {
                width: w as f64 * sx,
                height: h as f64 * sy,
            },
        })
    }
}
pub struct Shot {
    pub frame: Frame,
    png: Vec<u8>,
}
impl Shot {
    pub fn json(self) -> Value {
        json!({"width":self.frame.width,"height":self.frame.height,"mimeType":"image/png","dataBase64":STANDARD.encode(self.png)})
    }
}
fn encode(image: &CGImage, window: u32, bounds: CGRect) -> Result<Shot> {
    let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
    // SAFETY: empty image properties request the standard lossless PNG encoding.
    let png = unsafe {
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .context("Cannot encode screenshot")?
    .to_vec();
    let frame = Frame {
        window,
        bounds,
        width: CGImage::width(Some(image)),
        height: CGImage::height(Some(image)),
        digest: blake3::hash(&png),
    };
    Ok(Shot { frame, png })
}

pub fn capture(
    pid: i32,
    bounds: CGRect,
    basis: Option<Frame>,
    crop: Option<&Value>,
) -> Result<Shot> {
    ensure!(
        objc2::available!(macos = 14.0) && CGPreflightScreenCaptureAccess(),
        "Screen Recording permission and macOS 14+ required"
    );
    ensure!(
        basis.is_none_or(|b| b.bounds == bounds),
        "StaleObservation: window moved"
    );
    let rect = crop
        .map(|args| basis.context("Take a full screenshot first")?.crop(args))
        .transpose()?;
    // objc2 resolves these classes by name; the linker sees no symbol references.
    static LOADED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        NSBundle::bundleWithPath(ns_string!(
            "/System/Library/Frameworks/ScreenCaptureKit.framework"
        ))
        // SAFETY: Load only the OS framework, before looking up any SC classes.
        .is_some_and(|bundle| unsafe { bundle.load() })
    });
    ensure!(*LOADED, "Cannot load ScreenCaptureKit");
    let (tx, rx) = mpsc::channel();
    // SAFETY: ScreenCaptureKit retains the completion blocks. Pointers are borrowed
    // only for the callback's duration. Only owned PNG bytes cross threads.
    unsafe {
        let ready = RcBlock::new(move |content: *mut SCShareableContent, _: *mut NSError| {
            let result = (|| -> Result<()> {
                let windows = content
                    .as_ref()
                    .context("Cannot list capturable windows")?
                    .windows();
                let mut matches = windows.iter().filter(|w| {
                    w.windowLayer() == 0
                        && w.frame() == bounds
                        && w.owningApplication().is_some_and(|a| a.processID() == pid)
                });
                let window = matches
                    .next()
                    .context("StaleRef: no corresponding window")?;
                let id = window.windowID();
                ensure!(
                    matches.next().is_none() && basis.is_none_or(|b| b.window == id),
                    "StaleRef: window replaced or ambiguous"
                );
                let filter = SCContentFilter::initWithDesktopIndependentWindow(
                    SCContentFilter::alloc(),
                    &window,
                );
                let config = SCStreamConfiguration::new();
                config.setIgnoreShadowsSingleWindow(true);
                config.setShowsCursor(false);
                if let Some(r) = rect {
                    config.setSourceRect(r)
                }
                let size = rect.unwrap_or(bounds).size;
                let scale = (filter.pointPixelScale() as f64)
                    .min((2_400_000.0 / (size.width * size.height)).sqrt());
                config.setWidth(((size.width * scale) as usize).max(1));
                config.setHeight(((size.height * scale) as usize).max(1));
                let back = tx.clone();
                let done = RcBlock::new(move |image: *mut CGImage, _: *mut NSError| {
                    let _ = back.send(
                        image
                            .as_ref()
                            .context("Window capture failed")
                            .and_then(|i| encode(i, id, bounds)),
                    );
                });
                SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                    &filter,
                    &config,
                    Some(&done),
                );
                Ok(())
            })();
            if let Err(e) = result {
                let _ = tx.send(Err(e));
            }
        });
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true,true,&ready);
    }
    rx.recv_timeout(Duration::from_secs(2))
        .context("Window capture timed out")?
}
