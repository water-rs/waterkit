# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0](https://github.com/water-rs/waterkit/compare/waterkit-screen-v0.3.1...waterkit-screen-v0.4.0) - 2026-12-10

### Added

- [**breaking**] upgrade wgpu to 31.0.1

## [0.3.1](https://github.com/water-rs/waterkit/compare/waterkit-screen-v0.3.0...waterkit-screen-v0.3.1) - 2026-12-09

### Added

- *(screen)* add P010 pixel formats, HDR capture, cursor toggle, and update_config to DisplayStream

### Fixed

- *(screen)* remove obsolete non-macOS dead_code expectation on DisplayStreamConfig
- *(screen)* preflight Screen Recording TCC and surface grant diagnostics

### Other

- declare exact R8 keep rules for all Kotlin helpers

## [0.3.0](https://github.com/water-rs/waterkit/compare/waterkit-screen-v0.2.0...waterkit-screen-v0.3.0) - 2026-11-16

### Added

- *(screen)* stream a display by id as pixel buffers

### Fixed

- *(test)* give each test display a serial from its process id
- *(screen)* wait for the virtual display and satisfy clippy off macOS

### Other

- *(screen)* read display state from the display lists
- *(screen)* declare the display-stream harness for every target
- *(screen)* create the virtual display on the main thread and probe its topology
- *(screen)* keep the fallback pixel buffer accessors runtime like macOS
- *(screen)* state that only the macOS backend reads the stream config
- *(screen)* gate the wgpu stream, desktop screenshots and display streams behind features

## [0.2.0](https://github.com/water-rs/waterkit/compare/waterkit-screen-v0.1.4...waterkit-screen-v0.2.0) - 2026-10-16

### Fixed

- *(screen)* expect future_not_send on wasm, where the WebGPU device is not Send
- clear the clippy lints of every wasm32 build
- *(android)* compile Kotlin helpers on the application classpath ([#108](https://github.com/water-rs/waterkit/pull/108))

### Other

- *(screen)* drop availability checks at or below the deployment floor
- *(screen)* [**breaking**] turn unused_async allows into cfg-gated expects
- *(screen)* [**breaking**] make ScreenStreamInner::new async on all platforms
- *(screen)* [**breaking**] await completions and return typed errors
- *(screen)* [**breaking**] call ScreenCaptureKit and UIKit through objc2 instead of Swift
- *(build)* [**breaking**] one Swift bridge builder for every crate
- drive the camera, clipboard and screen examples without tokio

## [0.1.0](https://github.com/water-rs/waterkit/releases/tag/waterkit-screen-v0.1.0) - 2026-02-07

### Added

- *(screen)* Screen capture with wgpu texture output
- introduce AI guidance document and refactor audio player shutdown mechanism
- Make platform modules private, adopt `thiserror`, and simplify camera API by removing frame structs.
- add waterkit-build crate for shared build utilities
- Introduce top-level `waterkit` crate with modular features and refactor `codec` module's Apple platform implementation.
- Implement zero-copy video decoding and rendering on macOS using IOSurface and Metal interop
- Enhance screen capture performance with ScreenCaptureKit and optimized ScreenCapturer; add profiling test for benchmarking
- Add raw screen capture functionality for improved performance; implement capture_screen_raw method and update platform support
- Add documentation and implement screen picker functionality for macOS; enhance platform support for screen capture and brightness control
- Add cross-platform screen capture and brightness control functionality

### Fixed

- Fix Android clippy lint and exclude platform-specific crates from coverage
- Address Linux compilation and clippy issues
- *(screen)* Make waterkit-build a universal build dependency
- Correct HEVC codec config extraction and add NV12 to BGRA conversion for Apple video decoding.
- Android JNI type conversion and array handling

### Other

- Fix formatting and remove unused dependencies
- Refactor Android module visibility and improve documentation
- Add Linux, Android and Windows backends
- Decouple kit from WaterUI and update audio dependencies by adding `lofty` and `smol`.
- use proper README
- Standardize workspace Cargo.toml fields, refine crate descriptions, and introduce `thiserror` for improved error handling.
- add MIT/Apache licenses.
- use workspace dependencies throughout and remove unused deps
- Run formatter and add READMEs
- Update dependency and fix lints
- Implement manual H.265 playback pipeline (wip)
- Remove outdated README content and streamline documentation
- Immigrated from `waterui` main repository
