//! macOS clipboard implementation through `NSPasteboard`.

use crate::content::{ClipboardEvent, Image};
use crate::error::ClipboardError;
use crate::sys::apple::file_url;
use crate::sys::file_path::unicode_paths;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use image::{DynamicImage, ImageFormat};
use objc2::AllocAnyThread as _;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSImage, NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypeHTML,
    NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardWriting,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
};
use objc2_foundation::{NSArray, NSData, NSString, NSURL};
use objc2_uniform_type_identifiers::{UTType, UTTypeImage};

/// `NSPasteboard` has no change notification API on macOS; Apple's own
/// guidance is to poll `changeCount`. 100 ms balances low wake-up cost
/// against responsive clipboard observation.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Run `f` inside an autorelease pool with exclusive access to the process-wide
/// `NSPasteboard.generalPasteboard` singleton.
///
/// `NSPasteboard`'s internal item and type caches are not thread-safe: calling
/// `availableTypeFromArray:`, `writeObjects:`, or `changeCount` concurrently
/// from multiple threads (for example, parallel watchers and readers/writers)
/// mutates internal `NSMutableArray`s without synchronization, causing
/// Objective-C exceptions or use-after-free crashes. Synchronizing on the
/// singleton object itself through `objc_sync_enter`/`objc_sync_exit`
/// serializes every handle in the process without Rust global state.
fn with_pasteboard<R>(f: impl FnOnce(&NSPasteboard) -> R) -> R {
    struct SyncGuard(*mut AnyObject);

    impl Drop for SyncGuard {
        fn drop(&mut self) {
            // SAFETY: pairs 1:1 with `objc_sync_enter` on the still-retained
            // `NSPasteboard` singleton.
            unsafe { objc2::ffi::objc_sync_exit(self.0) };
        }
    }

    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();
        let raw = (&raw const *pb).cast_mut().cast::<AnyObject>();
        // SAFETY: `pb` stays retained until after `_guard` drops.
        unsafe { objc2::ffi::objc_sync_enter(raw) };
        let _guard = SyncGuard(raw);
        f(&pb)
    })
}

/// macOS clipboard handle.
#[derive(Debug)]
pub struct ClipboardInner;

impl ClipboardInner {
    /// Create a new clipboard handle.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard constructor can fail on other backends"
    )]
    pub const fn new() -> Result<Self, ClipboardError> {
        Ok(Self)
    }

    // ========== Query (sync) ==========
    //
    // `NSPasteboard` presence queries (`availableTypeFromArray:`,
    // `canReadItemWithDataConformingToTypes:`) cannot fail. The queries keep
    // the cross-platform `Result` signature, which fails on other backends.

    /// Check if text is available.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard query is fallible and instance-based"
    )]
    pub fn has_text(&self) -> Result<bool, ClipboardError> {
        Ok(with_pasteboard(has_text_on))
    }

    /// Check if HTML is available.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard query is fallible and instance-based"
    )]
    pub fn has_html(&self) -> Result<bool, ClipboardError> {
        Ok(with_pasteboard(has_html_on))
    }

    /// Check if files are available.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard query is fallible and instance-based"
    )]
    pub fn has_files(&self) -> Result<bool, ClipboardError> {
        Ok(with_pasteboard(has_files_on))
    }

    /// Check if image is available.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard query is fallible and instance-based"
    )]
    pub fn has_image(&self) -> Result<bool, ClipboardError> {
        Ok(with_pasteboard(has_image_on))
    }

    // ========== Read (sync, called from blocking::unblock) ==========

    /// Get text content.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard backend API is fallible and instance-based"
    )]
    pub fn get_text(&self) -> Result<Option<String>, ClipboardError> {
        Ok(with_pasteboard(|pb| {
            // SAFETY: `NSPasteboardTypeString` is an immutable framework-exported static.
            pb.stringForType(unsafe { NSPasteboardTypeString })
                .map(|text| text.to_string())
        }))
    }

    /// Get HTML content.
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn get_html(&self) -> Result<Option<String>, ClipboardError> {
        with_pasteboard(|pb| {
            // SAFETY: `NSPasteboardTypeHTML` is an immutable framework-exported static.
            let html_type = unsafe { NSPasteboardTypeHTML };
            if let Some(html) = pb.stringForType(html_type) {
                return Ok(Some(html.to_string()));
            }
            let Some(data) = pb.dataForType(html_type) else {
                return Ok(None);
            };
            String::from_utf8(data.to_vec())
                .map(Some)
                .map_err(|error| ClipboardError::Decode(format!("the HTML is not UTF-8: {error}")))
        })
    }

    /// Get the paths of the file URLs on the pasteboard.
    ///
    /// Resolves macOS file-reference URLs (`file:///.file/id=...`) written by
    /// Finder through `NSURL.filePathURL`, while leaving direct file-path URLs
    /// untouched so non-existent paths still round-trip cleanly.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard backend API is fallible and instance-based"
    )]
    pub fn get_files(&self) -> Result<Vec<PathBuf>, ClipboardError> {
        Ok(with_pasteboard(|pb| {
            let Some(items) = pb.pasteboardItems() else {
                return Vec::new();
            };
            // SAFETY: `NSPasteboardTypeFileURL` is an immutable framework-exported static.
            let file_url_type = unsafe { NSPasteboardTypeFileURL };
            let mut paths = Vec::new();
            for item in items {
                let Some(url_string) = item.stringForType(file_url_type) else {
                    continue;
                };
                let Some(url) = NSURL::URLWithString(&url_string) else {
                    continue;
                };
                if !url.isFileURL() {
                    continue;
                }
                let resolved = if url.isFileReferenceURL() {
                    let Some(path_url) = url.filePathURL() else {
                        continue;
                    };
                    path_url
                } else {
                    url
                };
                if let Some(path) = resolved.path() {
                    paths.push(PathBuf::from(path.to_string()));
                }
            }
            paths
        }))
    }

    /// Get image as straight-alpha RGBA.
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn get_image(&self) -> Result<Option<Image>, ClipboardError> {
        enum RawPasteboardImage {
            Png(Vec<u8>),
            Tiff(Vec<u8>),
            Decoded(Image),
            None,
        }

        let raw = with_pasteboard(|pb| -> Result<RawPasteboardImage, ClipboardError> {
            // Prefer PNG directly so straight-alpha pixels round-trip without
            // premultiplication loss through CoreGraphics.
            // SAFETY: `NSPasteboardTypePNG` is an immutable framework-exported static.
            if let Some(data) = pb.dataForType(unsafe { NSPasteboardTypePNG }) {
                return Ok(RawPasteboardImage::Png(data.to_vec()));
            }

            // Try TIFF via `image` for lossless straight-alpha decoding when
            // possible; fall through to `NSImage` for Apple-specific TIFF
            // variants or other image UTTypes (HEIC, JPEG, etc.).
            // SAFETY: `NSPasteboardTypeTIFF` is an immutable framework-exported static.
            if let Some(data) = pb.dataForType(unsafe { NSPasteboardTypeTIFF }) {
                return Ok(RawPasteboardImage::Tiff(data.to_vec()));
            }

            if !has_image_on(pb) {
                return Ok(RawPasteboardImage::None);
            }

            decode_ns_image(pb)
                .map(|opt| opt.map_or(RawPasteboardImage::None, RawPasteboardImage::Decoded))
        })?;

        match raw {
            RawPasteboardImage::None => Ok(None),
            RawPasteboardImage::Decoded(image) => Ok(Some(image)),
            RawPasteboardImage::Png(bytes) => {
                let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Png)
                    .map_err(|error| {
                        ClipboardError::InvalidImage(format!(
                            "failed to decode PNG from pasteboard: {error}"
                        ))
                    })?;
                let rgba = decoded.to_rgba8();
                Ok(Some(Image::new(
                    rgba.width(),
                    rgba.height(),
                    rgba.into_raw(),
                )))
            }
            RawPasteboardImage::Tiff(bytes) => {
                if let Ok(decoded) = image::load_from_memory_with_format(&bytes, ImageFormat::Tiff)
                {
                    let rgba = decoded.to_rgba8();
                    return Ok(Some(Image::new(
                        rgba.width(),
                        rgba.height(),
                        rgba.into_raw(),
                    )));
                }
                with_pasteboard(decode_ns_image)
            }
        }
    }

    /// Get binary data by MIME type (or UTI).
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn get_binary(&self, mime: &str) -> Result<Option<Vec<u8>>, ClipboardError> {
        with_pasteboard(|pb| {
            let pb_type = pasteboard_type_for_mime(mime)?;
            Ok(pb.dataForType(&pb_type).map(|data| data.to_vec()))
        })
    }

    // ========== Write (sync) ==========

    /// Set text content.
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn set_text(&self, text: &str) -> Result<(), ClipboardError> {
        with_pasteboard(|pb| {
            let item = NSPasteboardItem::new();
            // SAFETY: `NSPasteboardTypeString` is an immutable framework-exported static.
            if !item.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString })
            {
                return Err(ClipboardError::Platform(
                    "failed to set text on pasteboard item".into(),
                ));
            }
            write_items(pb, &[item])
        })
    }

    /// Set HTML content, with `alt_text` as its plain-text form.
    ///
    /// Both representations live on the same `NSPasteboardItem` so a single
    /// write carries both without leaving stale data behind.
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn set_html(&self, html: &str, alt_text: Option<&str>) -> Result<(), ClipboardError> {
        with_pasteboard(|pb| {
            let item = NSPasteboardItem::new();
            // SAFETY: `NSPasteboardTypeHTML` is an immutable framework-exported static.
            if !item.setString_forType(&NSString::from_str(html), unsafe { NSPasteboardTypeHTML }) {
                return Err(ClipboardError::Platform(
                    "failed to set HTML on pasteboard item".into(),
                ));
            }
            if let Some(alt) = alt_text {
                // SAFETY: `NSPasteboardTypeString` is an immutable framework-exported static.
                if !item
                    .setString_forType(&NSString::from_str(alt), unsafe { NSPasteboardTypeString })
                {
                    return Err(ClipboardError::Platform(
                        "failed to set plain text fallback on pasteboard item".into(),
                    ));
                }
            }
            write_items(pb, &[item])
        })
    }

    /// Set file paths, one `NSPasteboardItem` per file.
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn set_files(&self, files: &[PathBuf]) -> Result<(), ClipboardError> {
        with_pasteboard(|pb| {
            if files.is_empty() {
                pb.clearContents();
                return Ok(());
            }
            let validated = unicode_paths(files)?;
            // SAFETY: `NSPasteboardTypeFileURL` is an immutable framework-exported static.
            let file_url_type = unsafe { NSPasteboardTypeFileURL };
            let mut items = Vec::with_capacity(validated.len());
            for path in validated {
                let url = file_url(&path)?;
                let Some(url_string) = url.absoluteString() else {
                    return Err(ClipboardError::Encode(format!(
                        "failed to build file URL for {path}"
                    )));
                };
                let item = NSPasteboardItem::new();
                if !item.setString_forType(&url_string, file_url_type) {
                    return Err(ClipboardError::Platform(format!(
                        "failed to set file URL on pasteboard item for {path}"
                    )));
                }
                items.push(item);
            }
            write_items(pb, &items)
        })
    }

    /// Set image from a file path.
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn set_image_from_path(&self, path: &Path) -> Result<(), ClipboardError> {
        let decoded = image::open(path).map_err(|error| {
            ClipboardError::InvalidImage(format!("failed to load {}: {error}", path.display()))
        })?;
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(decoded.to_rgba8())
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .map_err(|error| ClipboardError::Encode(format!("failed to encode PNG: {error}")))?;

        with_pasteboard(|pb| {
            let item = NSPasteboardItem::new();
            // SAFETY: `NSPasteboardTypePNG` is an immutable framework-exported static.
            if !item.setData_forType(&NSData::with_bytes(&png), unsafe { NSPasteboardTypePNG }) {
                return Err(ClipboardError::Platform(
                    "failed to set PNG data on pasteboard item".into(),
                ));
            }
            write_items(pb, &[item])
        })
    }

    /// Set binary data with MIME type (or UTI).
    #[expect(
        clippy::unused_self,
        reason = "the cross-platform clipboard backend API is instance-based"
    )]
    pub fn set_binary(&self, data: &[u8], mime: &str) -> Result<(), ClipboardError> {
        with_pasteboard(|pb| {
            let pb_type = pasteboard_type_for_mime(mime)?;
            let item = NSPasteboardItem::new();
            if !item.setData_forType(&NSData::with_bytes(data), &pb_type) {
                return Err(ClipboardError::Platform(format!(
                    "failed to set binary data for type {mime}"
                )));
            }
            write_items(pb, &[item])
        })
    }

    /// Set file promise.
    ///
    /// Runs the provider immediately and places the resulting file URL on the
    /// pasteboard.
    pub fn set_file_promise(
        &self,
        provider: Box<dyn FnOnce() -> Result<PathBuf, ClipboardError> + Send>,
    ) -> Result<(), ClipboardError> {
        let path = provider()?;
        self.set_files(&[path])
    }

    /// Clear clipboard.
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the cross-platform clipboard backend API is fallible and instance-based"
    )]
    pub fn clear(&self) -> Result<(), ClipboardError> {
        with_pasteboard(|pb| {
            pb.clearContents();
        });
        Ok(())
    }
}

fn decode_ns_image(pb: &NSPasteboard) -> Result<Option<Image>, ClipboardError> {
    let Some(ns_image) = NSImage::initWithPasteboard(NSImage::alloc(), pb) else {
        return Ok(None);
    };
    // SAFETY: null `proposed_dest_rect` asks AppKit for the image's
    // native pixel representation with no reference context or hints.
    let Some(cg_image) = (unsafe {
        ns_image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
    }) else {
        return Err(ClipboardError::InvalidImage(
            "the pasteboard image has no bitmap (CGImage) representation".into(),
        ));
    };

    decode_cg_image(&cg_image).map(Some)
}

/// Map a MIME type (e.g. `application/x-waterkit-test`) to its canonical
/// Uniform Type Identifier (or dynamic UTI) for `NSPasteboardItem`, which
/// rejects non-UTI strings containing `/`. Strings without `/` are treated as
/// UTIs directly.
fn pasteboard_type_for_mime(mime: &str) -> Result<Retained<NSString>, ClipboardError> {
    if mime.is_empty() {
        return Err(ClipboardError::Encode("MIME type must not be empty".into()));
    }
    let ns_mime = NSString::from_str(mime);
    if mime.contains('/') {
        let Some(ut_type) = UTType::typeWithMIMEType(&ns_mime) else {
            return Err(ClipboardError::UnsupportedType(format!(
                "UniformTypeIdentifiers could not map MIME type {mime:?} to a UTI"
            )));
        };
        Ok(ut_type.identifier())
    } else {
        Ok(ns_mime)
    }
}

fn has_text_on(pb: &NSPasteboard) -> bool {
    // SAFETY: `NSPasteboardTypeString` is an immutable framework-exported static.
    let types = NSArray::from_slice(&[unsafe { NSPasteboardTypeString }]);
    pb.availableTypeFromArray(&types).is_some()
}

fn has_html_on(pb: &NSPasteboard) -> bool {
    // SAFETY: `NSPasteboardTypeHTML` is an immutable framework-exported static.
    let types = NSArray::from_slice(&[unsafe { NSPasteboardTypeHTML }]);
    pb.availableTypeFromArray(&types).is_some()
}

fn has_files_on(pb: &NSPasteboard) -> bool {
    // SAFETY: `NSPasteboardTypeFileURL` is an immutable framework-exported static.
    let types = NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]);
    pb.availableTypeFromArray(&types).is_some()
}

fn has_image_on(pb: &NSPasteboard) -> bool {
    // SAFETY: `NSPasteboardTypePNG`, `NSPasteboardTypeTIFF`, and `UTTypeImage`
    // are immutable framework-exported statics.
    let direct = NSArray::from_slice(&[unsafe { NSPasteboardTypePNG }, unsafe {
        NSPasteboardTypeTIFF
    }]);
    if pb.availableTypeFromArray(&direct).is_some() {
        return true;
    }
    // SAFETY: `UTTypeImage` is an immutable framework-exported static.
    let uti = NSArray::from_retained_slice(&[unsafe { UTTypeImage }.identifier()]);
    pb.canReadItemWithDataConformingToTypes(&uti)
}

fn write_items(
    pb: &NSPasteboard,
    items: &[Retained<NSPasteboardItem>],
) -> Result<(), ClipboardError> {
    pb.clearContents();
    let writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = items
        .iter()
        .map(|item| ProtocolObject::from_retained(item.clone()))
        .collect();
    let array = NSArray::from_retained_slice(&writers);
    if !pb.writeObjects(&array) {
        return Err(ClipboardError::Platform(
            "NSPasteboard::writeObjects rejected the pasteboard items".into(),
        ));
    }
    Ok(())
}

/// Render a `CGImage` into straight-alpha RGBA8 pixels.
#[expect(
    clippy::cast_possible_truncation,
    reason = "pasteboard image dimensions fit in u32 and channel math stays in 0..=255"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "the bitmap rect uses f64 points; pasteboard images are far below 2^52 pixels"
)]
fn decode_cg_image(cg_image: &CGImage) -> Result<Image, ClipboardError> {
    let width = CGImage::width(Some(cg_image));
    let height = CGImage::height(Some(cg_image));
    if width == 0 || height == 0 {
        return Err(ClipboardError::InvalidImage(
            "the pasteboard image has zero dimensions".into(),
        ));
    }
    let bytes_per_row = width
        .checked_mul(4)
        .ok_or_else(|| ClipboardError::InvalidImage("image row size overflow".into()))?;
    let total_bytes = bytes_per_row
        .checked_mul(height)
        .ok_or_else(|| ClipboardError::InvalidImage("image buffer size overflow".into()))?;
    let mut data = vec![0u8; total_bytes];

    let color_space =
        CGColorSpace::new_device_rgb().expect("the device RGB color space always exists");
    // SAFETY: `data` holds `bytes_per_row * height` writable bytes matching
    // the premultiplied-RGBA layout declared by the bitmap info.
    let Some(context) = (unsafe {
        CGBitmapContextCreate(
            data.as_mut_ptr().cast(),
            width,
            height,
            8,
            bytes_per_row,
            Some(&color_space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }) else {
        return Err(ClipboardError::InvalidImage(format!(
            "failed to create a {width}x{height} RGBA bitmap context for the pasteboard image"
        )));
    };

    CGContext::draw_image(
        Some(&context),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        ),
        Some(cg_image),
    );

    // CoreGraphics bitmap contexts require premultiplied alpha; unpremultiply
    // back to straight RGBA so every backend returns the same pixel convention.
    for px in data.as_chunks_mut::<4>().0 {
        let a = u32::from(px[3]);
        if a > 0 && a < 255 {
            let half = a / 2;
            px[0] = ((u32::from(px[0]) * 255 + half) / a).min(255) as u8;
            px[1] = ((u32::from(px[1]) * 255 + half) / a).min(255) as u8;
            px[2] = ((u32::from(px[2]) * 255 + half) / a).min(255) as u8;
        }
    }

    Ok(Image::new(width as u32, height as u32, data))
}

/// Owns the polling thread watching `NSPasteboard.changeCount`.
///
/// Dropping the guard signals the thread to exit immediately and closes the
/// event channel so the watch stream terminates.
pub struct AppleWatchGuard {
    stop_tx: Option<mpsc::Sender<()>>,
    event_tx: async_channel::Sender<ClipboardEvent>,
    thread: Option<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for AppleWatchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppleWatchGuard").finish_non_exhaustive()
    }
}

impl Drop for AppleWatchGuard {
    fn drop(&mut self) {
        self.event_tx.close();
        drop(self.stop_tx.take());
        if let Some(handle) = self.thread.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

/// Start watching clipboard changes on macOS.
///
/// Captures the current `changeCount` synchronously before spawning the
/// polling thread so changes written immediately after `start_watch` returns
/// are guaranteed to be observed, while pre-existing content is not emitted.
///
/// # Errors
///
/// Returns [`ClipboardError::Platform`] if the watcher thread cannot be
/// spawned.
pub async fn start_watch()
-> Result<(async_channel::Receiver<ClipboardEvent>, AppleWatchGuard), ClipboardError> {
    let mut last_count = with_pasteboard(NSPasteboard::changeCount);
    let (event_tx, event_rx) = async_channel::unbounded();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();

    let thread_event_tx = event_tx.clone();
    let handle = thread::Builder::new()
        .name("waterkit-clipboard-watch".into())
        .spawn(move || {
            loop {
                match stop_rx.recv_timeout(WATCH_POLL_INTERVAL) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let event = with_pasteboard(|pb| {
                    let current = pb.changeCount();
                    if current == last_count {
                        return None;
                    }
                    last_count = current;
                    Some(ClipboardEvent::new(
                        has_text_on(pb),
                        has_html_on(pb),
                        has_files_on(pb),
                        has_image_on(pb),
                    ))
                });
                if let Some(event) = event
                    && thread_event_tx.try_send(event).is_err()
                {
                    break;
                }
            }
        })
        .map_err(|error| {
            ClipboardError::Platform(format!("failed to spawn clipboard watcher thread: {error}"))
        })?;

    Ok((
        event_rx,
        AppleWatchGuard {
            stop_tx: Some(stop_tx),
            event_tx,
            thread: Some(handle),
        },
    ))
}
