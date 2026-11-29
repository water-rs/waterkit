//! Platform-specific camera implementations.

#[cfg(any(target_os = "ios", target_os = "macos"))]
pub mod apple;

#[cfg(target_os = "android")]
pub mod android;

// The session runs its reader on a `std::thread`, so its host tests need a
// target with threads.
#[cfg(any(target_os = "android", all(test, not(target_family = "wasm"))))]
mod android_session;

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub mod desktop;

// Apple platforms
#[cfg(any(target_os = "ios", target_os = "macos"))]
pub use apple::CameraInner;

// Android
#[cfg(target_os = "android")]
pub use android::CameraInner;

// Desktop (Windows, Linux) - V4L2 on Linux, Media Foundation on Windows
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use desktop::CameraInner;

// Fallback for unsupported platforms
#[cfg(not(any(
    target_os = "ios",
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    target_os = "linux"
)))]
mod fallback {
    use crate::{
        AnalysisFrame, CameraCapabilities, CameraConfig, CameraControls, CameraError, CameraInfo,
        Frame, Photo, RawPhoto, Resolution,
    };
    use std::num::NonZeroU8;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    pub struct CameraInner;

    #[expect(
        clippy::unused_self,
        clippy::unused_async,
        clippy::needless_pass_by_ref_mut,
        clippy::missing_const_for_fn,
        reason = "this shim answers `Unsupported` through the signatures every platform's `CameraInner` shares with `Camera`"
    )]
    impl CameraInner {
        pub fn list() -> Result<Vec<CameraInfo>, CameraError> {
            Err(CameraError::Unsupported)
        }

        #[expect(
            clippy::future_not_send,
            reason = "on wasm32 `wgpu::Device` and `wgpu::Queue` are not `Send`, so neither is a future holding them"
        )]
        pub async fn open(
            _camera_id: &str,
            _config: CameraConfig,
            _device: Arc<wgpu::Device>,
            _queue: Arc<wgpu::Queue>,
        ) -> Result<Self, CameraError> {
            Err(CameraError::Unsupported)
        }

        pub const fn capabilities(&self) -> &CameraCapabilities {
            static EMPTY: CameraCapabilities = CameraCapabilities {
                resolutions: Vec::new(),
                frame_rates: Vec::new(),
                iso_range: None,
                exposure_duration_range: None,
                supports_exposure_compensation: false,
                supports_manual_focus: false,
                supports_manual_white_balance: false,
                zoom_range: None,
                dynamic_ranges: Vec::new(),
                supports_dolby_vision: false,
                stabilization_modes: Vec::new(),
                has_flash: false,
                has_torch: false,
                supports_concurrent_multi_camera: false,
                max_concurrent_cameras: NonZeroU8::MIN,
                uses_system_photo_pipeline: false,
                uses_system_video_pipeline: false,
                supports_raw_photo: false,
                raw_photo_formats: Vec::new(),
                supports_raw_video: false,
                raw_video_formats: Vec::new(),
            };
            &EMPTY
        }

        #[expect(
            clippy::unused_async,
            reason = "the fallback camera never does session work"
        )]
        pub async fn apply_controls(
            &mut self,
            _controls: &CameraControls,
        ) -> Result<(), CameraError> {
            Err(CameraError::Unsupported)
        }

        pub const fn controls(&self) -> &CameraControls {
            static EMPTY: CameraControls = CameraControls {
                exposure: None,
                focus: None,
                white_balance: None,
                zoom: None,
                flash: None,
                dynamic_range: None,
                stabilization: None,
            };
            &EMPTY
        }

        pub const fn resolution(&self) -> Resolution {
            Resolution::HD
        }

        pub fn frames(&self) -> impl futures::Stream<Item = Result<Frame, CameraError>> + '_ {
            futures::stream::empty()
        }

        pub fn analysis_frames(
            &self,
        ) -> impl futures::Stream<Item = Result<AnalysisFrame, CameraError>> + '_ {
            crate::analysis::stream::<(), _>(None, |()| {
                unreachable!("the fallback camera never opens, so its stream never maps")
            })
        }

        pub async fn capture_photo(&self) -> Result<Photo, CameraError> {
            Err(CameraError::Unsupported)
        }

        pub async fn capture_raw_photo(&self) -> Result<RawPhoto, CameraError> {
            Err(CameraError::Unsupported)
        }

        #[expect(
            clippy::unused_async,
            reason = "the fallback camera never does session work"
        )]
        pub async fn start_recording(&mut self, _path: &Path) -> Result<(), CameraError> {
            Err(CameraError::Unsupported)
        }

        #[expect(
            clippy::unused_async,
            reason = "the fallback camera never does session work"
        )]
        pub async fn stop_recording(&mut self) -> Result<(), CameraError> {
            Err(CameraError::Unsupported)
        }

        pub fn abandon_recording(&mut self) {}

        pub fn recording_duration(&self) -> Duration {
            Duration::ZERO
        }

        #[expect(
            clippy::unused_async,
            reason = "the fallback camera never does session work"
        )]
        pub async fn start_raw_recording(&mut self, _path: &Path) -> Result<(), CameraError> {
            Err(CameraError::Unsupported)
        }

        #[expect(
            clippy::unused_async,
            reason = "the fallback camera never does session work"
        )]
        pub async fn stop_raw_recording(&mut self) -> Result<(), CameraError> {
            Err(CameraError::Unsupported)
        }

        pub fn abandon_raw_recording(&mut self) {}

        pub fn raw_recording_duration(&self) -> Duration {
            Duration::ZERO
        }
    }
}

#[cfg(not(any(
    target_os = "ios",
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    target_os = "linux"
)))]
pub use fallback::CameraInner;
