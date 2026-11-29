//! macOS and Windows clipboard integration tests.
//!
//! Every format is checked sequentially inside one test because all formats
//! share the single system clipboard and the test runner runs separate tests
//! in parallel.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::executor::block_on;
use image::{ImageFormat, RgbaImage};
use waterkit_clipboard::{Clipboard, ClipboardData, ClipboardError, ClipboardEvent, Image};

const TEXT: &str = "waterkit clipboard 中文 / 日本語 / 한국어 \u{2713}";
const HTML: &str = "<b>waterkit</b> 中文 / 日本語 / 한국어";
const ALT_TEXT: &str = "waterkit alt 中文 / 日本語 / 한국어";
const CUSTOM_MIME: &str = "application/x-waterkit-test";
const CUSTOM_BYTES: &[u8] = &[0, 1, 2, 254, 255];
const LARGE_SIZE: usize = 2 * 1024 * 1024 + 7;
const WATCH_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
struct SampleRecord {
    id: u32,
    label: String,
}

impl ClipboardData for SampleRecord {
    const MIME_TYPE: &'static str = "application/x-waterkit-record";

    fn encode(&self) -> Result<Vec<u8>, ClipboardError> {
        let mut out = self.id.to_le_bytes().to_vec();
        out.extend_from_slice(self.label.as_bytes());
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self, ClipboardError> {
        if bytes.len() < 4 {
            return Err(ClipboardError::Decode("record shorter than 4 bytes".into()));
        }
        let id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let label = String::from_utf8(bytes[4..].to_vec())
            .map_err(|error| ClipboardError::Decode(error.to_string()))?;
        Ok(Self { id, label })
    }
}

struct PngFile(PathBuf);

impl PngFile {
    fn new(image: &RgbaImage) -> Self {
        let path = std::env::temp_dir().join(format!(
            "waterkit-clipboard-desktop-test-{}.png",
            std::process::id()
        ));
        let mut png = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .expect("failed to encode test PNG");
        std::fs::write(&path, png).expect("failed to write test PNG");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PngFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Preserve plain-text clipboard content across the test run when running on a
/// developer machine.
struct RestoreTextGuard {
    previous: Option<String>,
}

impl RestoreTextGuard {
    fn capture(clipboard: &Clipboard) -> Self {
        let previous = block_on(clipboard.text()).ok().flatten();
        Self { previous }
    }
}

impl Drop for RestoreTextGuard {
    fn drop(&mut self) {
        if let Ok(mut clipboard) = Clipboard::new() {
            if let Some(ref text) = self.previous {
                let _ = clipboard.set_text(text);
            } else {
                let _ = clipboard.clear();
            }
        }
    }
}

type Step = fn(&mut Clipboard) -> Result<(), ClipboardError>;

#[test]
fn desktop_clipboard_round_trip() -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|error| format!("Clipboard::new: {error:?}"))?;
    let _restore = RestoreTextGuard::capture(&clipboard);

    let steps: [(&str, Step); 8] = [
        ("text", test_text),
        ("html", test_html),
        ("files", test_files),
        ("image", test_image),
        ("custom", test_custom),
        ("file_promise", test_file_promise),
        ("watch", test_watch),
        ("clear", test_clear),
    ];

    for (name, step) in steps {
        step(&mut clipboard).map_err(|error| format!("{name} step: {error:?}"))?;
    }
    Ok(())
}

fn test_text(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    clipboard.set_text(TEXT)?;
    assert!(clipboard.has_text()?);
    assert!(!clipboard.has_html()?);
    assert!(!clipboard.has_files()?);
    assert!(!clipboard.has_image()?);
    assert_eq!(block_on(clipboard.text())?.as_deref(), Some(TEXT));

    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("pbpaste")
            .output()
            .expect("pbpaste is available on macOS");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), TEXT);
    }

    clipboard.set_text("")?;
    assert!(clipboard.has_text()?);
    assert_eq!(block_on(clipboard.text())?.as_deref(), Some(""));
    Ok(())
}

fn test_html(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    clipboard.set_html(HTML, Some(ALT_TEXT))?;
    assert!(clipboard.has_html()?);
    assert!(clipboard.has_text()?);
    assert_eq!(block_on(clipboard.html())?.as_deref(), Some(HTML));
    assert_eq!(block_on(clipboard.text())?.as_deref(), Some(ALT_TEXT));

    clipboard.set_html(HTML, None)?;
    assert!(clipboard.has_html()?);
    assert!(
        !clipboard.has_text()?,
        "HTML without alt text must not advertise plain text"
    );
    assert_eq!(block_on(clipboard.html())?.as_deref(), Some(HTML));
    assert_eq!(block_on(clipboard.text())?, None);
    Ok(())
}

fn test_files(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    let base = std::env::temp_dir();
    let expected = vec![
        base.join("waterkit clipboard file.txt"),
        base.join("waterkit-中文-日本語-한국어-#1?.txt"),
    ];
    clipboard.set_files(&expected)?;
    assert!(clipboard.has_files()?);
    assert_eq!(block_on(clipboard.files())?, expected);

    #[cfg(target_os = "macos")]
    {
        assert!(matches!(
            clipboard.set_files(&[PathBuf::from("relative/path.txt")]),
            Err(ClipboardError::Encode(_))
        ));
    }

    Ok(())
}

fn pixels(image: &Image) -> (u32, u32, Vec<u8>) {
    (image.width(), image.height(), image.bytes().to_vec())
}

fn test_image(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    let owned = RgbaImage::from_raw(
        2,
        2,
        vec![
            255, 0, 0, 255, // opaque red
            0, 0, 255, 128, // semi-transparent blue
            0, 255, 0, 0, // transparent green
            12, 34, 56, 200,
        ],
    )
    .expect("valid RGBA test pixels");
    let file = PngFile::new(&owned);

    clipboard.set_image(file.path())?;
    assert!(clipboard.has_image()?);
    let read = block_on(clipboard.image())?.expect("image just written");
    assert_eq!(pixels(&read), (2, 2, owned.into_raw()));
    Ok(())
}

fn test_custom(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    clipboard.set_binary(CUSTOM_BYTES, CUSTOM_MIME)?;
    assert_eq!(
        block_on(clipboard.binary(CUSTOM_MIME))?.as_deref(),
        Some(CUSTOM_BYTES)
    );
    assert_eq!(block_on(clipboard.binary("application/x-absent"))?, None);

    let record = SampleRecord {
        id: 42,
        label: "中文/日本語/한국어".into(),
    };
    clipboard.set_data(&record)?;
    let read: Option<SampleRecord> = block_on(clipboard.data())?;
    assert_eq!(read, Some(record));

    // Large binary payload with non-divisible period to detect truncation or padding.
    let large: Vec<u8> = (0u8..251).cycle().take(LARGE_SIZE).collect();
    clipboard.set_binary(&large, CUSTOM_MIME)?;
    assert_eq!(
        block_on(clipboard.binary(CUSTOM_MIME))?.as_deref(),
        Some(large.as_slice())
    );
    Ok(())
}

fn test_file_promise(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    let promised = std::env::temp_dir().join("waterkit-promised-file.txt");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let promised_clone = promised.clone();

    clipboard.set_file_promise(move || {
        calls_clone.fetch_add(1, Ordering::SeqCst);
        Ok(promised_clone)
    })?;
    assert!(clipboard.has_files()?);

    #[cfg(target_os = "windows")]
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "Windows delayed rendering must not invoke provider before paste"
    );

    assert_eq!(block_on(clipboard.files())?, vec![promised]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Replacing the clipboard before reading an unrendered promise on Windows
    // must discard the provider without running it.
    #[cfg(target_os = "windows")]
    {
        let unused_calls = Arc::new(AtomicUsize::new(0));
        let unused_clone = Arc::clone(&unused_calls);
        let unused_path = std::env::temp_dir().join("waterkit-cancelled-promise.txt");
        clipboard.set_file_promise(move || {
            unused_clone.fetch_add(1, Ordering::SeqCst);
            Ok(unused_path)
        })?;
        clipboard.set_text("overwrite before render")?;
        assert_eq!(unused_calls.load(Ordering::SeqCst), 0);
    }

    Ok(())
}

fn next_event_with_timeout(
    mut stream: waterkit_clipboard::ClipboardStream,
) -> (Option<ClipboardEvent>, waterkit_clipboard::ClipboardStream) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let item = block_on(stream.next());
        let _ = tx.send((item, stream));
    });
    rx.recv_timeout(WATCH_DEADLINE)
        .unwrap_or_else(|_| panic!("clipboard watch reported no event within {WATCH_DEADLINE:?}"))
}

fn test_watch(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    clipboard.set_text("before watch")?;

    let stream_a = block_on(clipboard.watch())?;
    let stream_b = block_on(clipboard.watch())?;

    // Trigger a change after both watchers are armed.
    clipboard.set_html(HTML, None)?;

    let (event_a, stream_a) = next_event_with_timeout(stream_a);
    let (event_b, stream_b) = next_event_with_timeout(stream_b);
    let event_a = event_a.expect("stream_a ended unexpectedly");
    let event_b = event_b.expect("stream_b ended unexpectedly");
    assert!(
        event_a.has_html() && !event_a.has_text(),
        "unexpected event_a: {event_a:?}"
    );
    assert!(
        event_b.has_html() && !event_b.has_text(),
        "unexpected event_b: {event_b:?}"
    );

    // Stopping a stream terminates it cleanly.
    stream_a.stop();
    let (ended, _stream_a) = next_event_with_timeout(stream_a);
    assert!(ended.is_none(), "stopped stream should yield None");

    // Dropping stream_b leaves no dangling watcher.
    drop(stream_b);
    Ok(())
}

fn test_clear(clipboard: &mut Clipboard) -> Result<(), ClipboardError> {
    clipboard.set_text("to be cleared")?;
    clipboard.clear()?;
    assert!(!clipboard.has_text()?);
    assert!(!clipboard.has_html()?);
    assert!(!clipboard.has_files()?);
    assert!(!clipboard.has_image()?);
    assert_eq!(block_on(clipboard.text())?, None);
    assert_eq!(block_on(clipboard.html())?, None);
    assert_eq!(block_on(clipboard.files())?, Vec::<PathBuf>::new());
    assert!(block_on(clipboard.image())?.is_none());
    Ok(())
}
