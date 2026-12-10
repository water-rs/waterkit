//! Android platform implementation using `MediaProjection` API.
//!
//! Screen capture on Android requires:
//!
//! 1. Call `init()` with the application context
//! 2. Request permission via Activity (call `ScreenHelper.getPermissionIntent()` from Kotlin)
//! 3. Pass the result to `onPermissionResult()`
//! 4. Call `startCapture()` to begin screen capture

use crate::Error;
#[cfg(feature = "screens")]
use crate::ScreenInfo;
#[cfg(feature = "gpu")]
use crate::frame::ScreenFrame;
#[cfg(feature = "screenshot")]
use crate::screenshot::{ImageFormat, Screenshot};
#[cfg(feature = "gpu")]
use crate::stream::StreamConfig;
#[cfg(any(feature = "screens", feature = "brightness"))]
use jni::JavaVM;
#[cfg(any(feature = "screenshot", feature = "gpu"))]
use jni::objects::JByteArray;
#[cfg(feature = "screens")]
use jni::objects::JIntArray;
use jni::objects::{JClass, JObject, JValue};
use jni::{Env, jni_sig, jni_str};
#[cfg(feature = "gpu")]
use std::num::NonZeroU64;
#[cfg(feature = "gpu")]
use std::sync::Arc;
#[cfg(feature = "gpu")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "gpu")]
use std::time::Duration;
use waterkit_build::{DexHelper, dex_helper};
#[cfg(feature = "gpu")]
use wgpu::{Device, Queue};

#[cfg(feature = "gpu")]
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// `waterkit.screen.ScreenHelper`, compiled into the app's DEX by the
/// packager and resolved through the application's `ClassLoader`.
static HELPER: DexHelper = dex_helper!("waterkit.screen.ScreenHelper");

#[cfg(any(feature = "screens", feature = "brightness"))]
fn get_vm() -> Result<JavaVM, Error> {
    let android_context = ndk_context::android_context();
    let raw_vm: *mut jni::sys::JavaVM = android_context.vm().cast();
    if raw_vm.is_null() {
        return Err(Error::Platform("ndk_context returned null JavaVM".into()));
    }
    Ok(unsafe { JavaVM::from_raw(raw_vm) })
}

#[cfg(any(feature = "screens", feature = "brightness"))]
fn with_attached_env<T>(
    operation: impl FnOnce(&mut Env<'_>) -> Result<T, Error>,
) -> Result<T, Error> {
    get_vm()?.attach_current_thread(operation)
}

#[cfg(any(feature = "screens", feature = "brightness"))]
fn ensure_helper_initialized() -> Result<(), Error> {
    let android_context = ndk_context::android_context();
    let raw_context: jni::sys::jobject = android_context.context().cast();
    if raw_context.is_null() {
        return Err(Error::Platform("ndk_context returned null Context".into()));
    }
    with_attached_env(|env| {
        let context = unsafe { env.as_cast_raw::<JObject>(&raw_context)? };
        init_with_context(env, &context)
    })
}

fn init_with_context(env: &mut Env<'_>, context: &JObject) -> Result<(), Error> {
    HELPER
        .class(env, context)
        .map_err(|error| Error::Platform(format!("load ScreenHelper: {error}")))?;
    let helper_class = get_helper_class(env)?;
    env.call_static_method(
        &helper_class,
        jni_str!("initWithContext"),
        jni_sig!("(Landroid/content/Context;)Z"),
        &[JValue::Object(context)],
    )
    .map_err(|e| Error::Platform(format!("initWithContext: {e}")))?;

    Ok(())
}

/// Get the `ScreenHelper` class.
fn get_helper_class<'local>(env: &mut Env<'local>) -> Result<JClass<'local>, Error> {
    let android_context = ndk_context::android_context();
    let raw_context: jni::sys::jobject = android_context.context().cast();
    if raw_context.is_null() {
        return Err(Error::Platform("ndk_context returned null Context".into()));
    }
    // SAFETY: `ndk_context` publishes the process-lifetime application
    // context, and this local reference does not outlive the attached `Env`.
    let context = unsafe { env.as_cast_raw::<JObject>(&raw_context)? };
    let helper = HELPER
        .class(env, &context)
        .map_err(|error| Error::Platform(format!("load ScreenHelper: {error}")))?;
    env.new_local_ref(helper.as_obj())
        .and_then(|class| env.cast_local::<JClass>(class))
        .map_err(Error::from)
}

/// Initialize the screen module with Android context.
pub fn init(env: &mut Env<'_>, context: &JObject) -> Result<(), Error> {
    init_with_context(env, context)
}

/// Enumerate screens (returns single main screen with actual dimensions).
#[cfg(feature = "screens")]
pub fn screens() -> Result<Vec<ScreenInfo>, Error> {
    ensure_helper_initialized()?;
    with_attached_env(|env| {
        let helper_class = get_helper_class(env)?;
        let dims = env
            .call_static_method(
                &helper_class,
                jni_str!("getFrameDimensions"),
                jni_sig!("()[I"),
                &[],
            )
            .map_err(|e| Error::Platform(format!("getFrameDimensions: {e}")))?
            .l()
            .map_err(|e| Error::Platform(format!("getFrameDimensions result: {e}")))?;

        let dims_array = env.cast_local::<JIntArray>(dims)?;
        let mut dims_buf = [0i32; 2];
        dims_array
            .get_region(env, 0, &mut dims_buf)
            .map_err(|e| Error::Platform(format!("read frame dimensions: {e}")))?;
        let width = u32::try_from(dims_buf[0]).map_err(|_| {
            Error::Platform(format!(
                "Android reported invalid screen width: {}",
                dims_buf[0]
            ))
        })?;
        let height = u32::try_from(dims_buf[1]).map_err(|_| {
            Error::Platform(format!(
                "Android reported invalid screen height: {}",
                dims_buf[1]
            ))
        })?;
        if width == 0 || height == 0 {
            return Err(Error::Platform(format!(
                "Android reported zero screen dimensions: {width}x{height}"
            )));
        }

        Ok(vec![ScreenInfo::new(
            0,
            "Main Screen".into(),
            width,
            height,
            1.0,
            true,
        )])
    })
}

/// Return the maximum refresh rate reported by Android display metadata.
#[cfg(feature = "screens")]
pub fn max_refresh_rate_hz() -> Result<f32, Error> {
    ensure_helper_initialized()?;
    let refresh_hz = with_attached_env(|env| {
        let helper_class = get_helper_class(env)?;
        env.call_static_method(
            &helper_class,
            jni_str!("getRefreshRateHz"),
            jni_sig!("()F"),
            &[],
        )
        .map_err(|e| Error::Platform(format!("getRefreshRateHz: {e}")))?
        .f()
        .map_err(|e| Error::Platform(format!("getRefreshRateHz result: {e}")))
    })?;

    if refresh_hz.is_finite() && refresh_hz > 0.0 {
        Ok(refresh_hz)
    } else {
        Err(Error::Platform(format!(
            "invalid Android refresh rate value: {refresh_hz}"
        )))
    }
}

/// Capture a screenshot on Android using `MediaProjection`.
#[cfg(feature = "screenshot")]
pub async fn screenshot(display: &ScreenInfo, format: ImageFormat) -> Result<Screenshot, Error> {
    if !matches!(format, ImageFormat::Png) {
        return Err(Error::Unsupported);
    }

    let (width, height) = (display.width(), display.height());
    let data = blocking::unblock(capture_screenshot_png).await?;

    Ok(Screenshot::new(data, width, height, format))
}

/// Runs the `MediaProjection` screenshot JNI calls off the executor thread.
#[cfg(feature = "screenshot")]
fn capture_screenshot_png() -> Result<Vec<u8>, Error> {
    ensure_helper_initialized()?;
    with_attached_env(|env| {
        let helper_class = get_helper_class(env)?;
        let has_permission = env
            .call_static_method(
                &helper_class,
                jni_str!("hasPermission"),
                jni_sig!("()Z"),
                &[],
            )
            .map_err(|e| Error::Platform(format!("hasPermission: {e}")))?
            .z()
            .map_err(|e| Error::Platform(format!("hasPermission result: {e}")))?;

        if !has_permission {
            return Err(Error::PermissionDenied);
        }

        let screenshot_obj = env
            .call_static_method(
                &helper_class,
                jni_str!("captureScreenshotPng"),
                jni_sig!("()[B"),
                &[],
            )
            .map_err(|e| Error::Platform(format!("captureScreenshotPng: {e}")))?
            .l()
            .map_err(|e| Error::Platform(format!("captureScreenshotPng result: {e}")))?;

        if screenshot_obj.is_null() {
            return Err(Error::Platform(
                "captureScreenshotPng returned null frame data".into(),
            ));
        }

        let bytes_array = env.cast_local::<JByteArray>(screenshot_obj)?;
        let data = env
            .convert_byte_array(&bytes_array)
            .map_err(|e| Error::Platform(format!("convert_byte_array: {e}")))?;
        if data.is_empty() {
            return Err(Error::Platform(
                "captureScreenshotPng returned empty data".into(),
            ));
        }
        Ok(data)
    })
}

/// Get screen brightness.
#[cfg(feature = "brightness")]
#[expect(
    clippy::unused_async,
    reason = "the public API is async on every platform; the JNI call is synchronous"
)]
pub async fn get_brightness() -> Result<f32, Error> {
    ensure_helper_initialized()?;
    with_attached_env(|env| {
        let helper_class = get_helper_class(env)?;
        env.call_static_method(
            &helper_class,
            jni_str!("getBrightness"),
            jni_sig!("()F"),
            &[],
        )
        .map_err(|e| Error::Platform(format!("getBrightness: {e}")))?
        .f()
        .map_err(|e| Error::Platform(format!("getBrightness result: {e}")))
    })
}

/// Set screen brightness.
#[cfg(feature = "brightness")]
#[expect(
    clippy::unused_async,
    reason = "the public API is async on every platform; the JNI call is synchronous"
)]
pub async fn set_brightness(val: f32) -> Result<(), Error> {
    ensure_helper_initialized()?;
    with_attached_env(|env| {
        let helper_class = get_helper_class(env)?;
        let result = env
            .call_static_method(
                &helper_class,
                jni_str!("setBrightness"),
                jni_sig!("(F)Z"),
                &[JValue::Float(val)],
            )
            .map_err(|e| Error::Platform(format!("setBrightness: {e}")))?
            .z()
            .map_err(|e| Error::Platform(format!("setBrightness result: {e}")))?;

        if result {
            Ok(())
        } else {
            Err(Error::Platform("Failed to set brightness".into()))
        }
    })
}

/// Raw frame data from Android `MediaProjection`.
#[cfg(feature = "gpu")]
struct RawFrame {
    data: Vec<u8>,
    width: u32,
    height: u32,
    timestamp_ns: u64,
}

#[cfg(feature = "gpu")]
fn take_frame_with_context(env: &mut Env<'_>) -> Result<Option<RawFrame>, Error> {
    let helper_class = get_helper_class(env)?;
    let frame_obj = env
        .call_static_method(&helper_class, jni_str!("getFrame"), jni_sig!("()[B"), &[])
        .map_err(|error| Error::Platform(format!("getFrame: {error}")))?
        .l()
        .map_err(|error| Error::Platform(format!("getFrame result: {error}")))?;
    if frame_obj.is_null() {
        return Ok(None);
    }

    let array = env.cast_local::<JByteArray>(frame_obj)?;
    let data = env
        .convert_byte_array(&array)
        .map_err(|error| Error::Platform(format!("convert frame byte array: {error}")))?;
    let dims_obj = env
        .call_static_method(
            &helper_class,
            jni_str!("getFrameDimensions"),
            jni_sig!("()[I"),
            &[],
        )
        .map_err(|error| Error::Platform(format!("getFrameDimensions: {error}")))?
        .l()
        .map_err(|error| Error::Platform(format!("getFrameDimensions result: {error}")))?;

    if dims_obj.is_null() {
        return Err(Error::Platform("getFrameDimensions returned null".into()));
    }
    let dims_array = env.cast_local::<JIntArray>(dims_obj)?;
    let mut dimensions = [0i32; 2];
    dims_array
        .get_region(env, 0, &mut dimensions)
        .map_err(|error| Error::Platform(format!("read frame dimensions: {error}")))?;
    let width = u32::try_from(dimensions[0]).map_err(|_| {
        Error::Platform(format!(
            "Android reported invalid frame width: {}",
            dimensions[0]
        ))
    })?;
    let height = u32::try_from(dimensions[1]).map_err(|_| {
        Error::Platform(format!(
            "Android reported invalid frame height: {}",
            dimensions[1]
        ))
    })?;
    if width == 0 || height == 0 {
        return Err(Error::Platform(format!(
            "Android reported zero frame dimensions: {width}x{height}"
        )));
    }
    let timestamp_ns = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| Error::Platform(format!("system clock before Unix epoch: {error}")))?
            .as_nanos(),
    )
    .map_err(|_| Error::Platform("frame timestamp exceeds u64 nanoseconds".into()))?;

    Ok(Some(RawFrame {
        data,
        width,
        height,
        timestamp_ns,
    }))
}

/// Screen stream using `MediaProjection`.
#[cfg(feature = "gpu")]
pub struct ScreenStreamInner {
    device: Arc<Device>,
    queue: Arc<Queue>,
    width: u32,
    height: u32,
    running: Arc<AtomicBool>,
    frame_receiver: async_channel::Receiver<RawFrame>,
}

#[cfg(feature = "gpu")]
impl ScreenStreamInner {
    #[expect(
        clippy::unused_async,
        reason = "the public API is async on every platform; the JNI setup is synchronous"
    )]
    pub async fn new(
        display: &ScreenInfo,
        device: Arc<Device>,
        queue: Arc<Queue>,
        config: &StreamConfig,
    ) -> Result<Self, Error> {
        ensure_helper_initialized()?;
        let frame_interval = frame_interval(config.target_fps)?;

        with_attached_env(|env| {
            let helper_class = get_helper_class(env)?;
            let has_permission = env
                .call_static_method(
                    &helper_class,
                    jni_str!("hasPermission"),
                    jni_sig!("()Z"),
                    &[],
                )
                .map_err(|e| Error::Platform(format!("hasPermission: {e}")))?
                .z()
                .map_err(|e| Error::Platform(format!("hasPermission result: {e}")))?;

            if !has_permission {
                return Err(Error::PermissionDenied);
            }

            let started = env
                .call_static_method(
                    &helper_class,
                    jni_str!("startCapture"),
                    jni_sig!("()Z"),
                    &[],
                )
                .map_err(|e| Error::Platform(format!("startCapture: {e}")))?
                .z()
                .map_err(|e| Error::Platform(format!("startCapture result: {e}")))?;

            if started {
                Ok(())
            } else {
                Err(Error::Platform("Failed to start screen capture".into()))
            }
        })?;

        let (sender, receiver) = async_channel::bounded(2);
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();
        let width = display.width();
        let height = display.height();
        let capture_vm = get_vm()?;

        // Spawn frame capture thread
        std::thread::spawn(move || {
            let result = capture_vm.attach_current_thread(|env| -> Result<(), Error> {
                while running_clone.load(Ordering::SeqCst) {
                    if let Some(frame) = take_frame_with_context(env)? {
                        match sender.try_send(frame) {
                            Ok(()) | Err(async_channel::TrySendError::Full(_)) => {}
                            Err(async_channel::TrySendError::Closed(_)) => break,
                        }
                    }
                    std::thread::sleep(frame_interval);
                }

                let helper = get_helper_class(env)?;
                env.call_static_method(&helper, jni_str!("stopCapture"), jni_sig!("()V"), &[])
                    .map_err(|error| Error::Platform(format!("stopCapture: {error}")))?;
                Ok(())
            });
            if let Err(error) = result {
                tracing::error!(%error, "Android screen capture thread failed");
            }
        });

        Ok(Self {
            device,
            queue,
            width,
            height,
            running,
            frame_receiver: receiver,
        })
    }

    pub async fn next_frame(&self) -> Option<ScreenFrame> {
        let raw = self.frame_receiver.recv().await.ok()?;
        Some(self.create_frame(&raw))
    }

    pub fn try_next_frame(&self) -> Option<ScreenFrame> {
        let raw = self.frame_receiver.try_recv().ok()?;
        Some(self.create_frame(&raw))
    }

    fn create_frame(&self, raw: &RawFrame) -> ScreenFrame {
        // Create GPU texture
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ScreenFrame"),
            size: wgpu::Extent3d {
                width: raw.width,
                height: raw.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });

        // Upload frame data to GPU
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &raw.data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(raw.width * 4),
                rows_per_image: Some(raw.height),
            },
            wgpu::Extent3d {
                width: raw.width,
                height: raw.height,
                depth_or_array_layers: 1,
            },
        );

        ScreenFrame::from_texture(
            Arc::new(texture),
            raw.width,
            raw.height,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            raw.timestamp_ns,
        )
    }

    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

#[cfg(feature = "gpu")]
fn frame_interval(target_fps: u32) -> Result<Duration, Error> {
    if target_fps == 0 {
        return Err(Error::Platform(
            "target_fps must be greater than zero".into(),
        ));
    }

    NonZeroU64::new(NANOS_PER_SECOND / u64::from(target_fps))
        .map(|nanos| Duration::from_nanos(nanos.get()))
        .ok_or_else(|| Error::Platform(format!("target_fps is too high: {target_fps}")))
}

#[cfg(feature = "gpu")]
impl Drop for ScreenStreamInner {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}
