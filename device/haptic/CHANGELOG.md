# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0](https://github.com/water-rs/waterkit/compare/waterkit-haptic-v0.4.0...waterkit-haptic-v0.5.0) - 2027-01-01

### Fixed

- resolve workspace Clippy findings on Rust 1.101

## [0.3.1](https://github.com/water-rs/waterkit/compare/waterkit-haptic-v0.3.0...waterkit-haptic-v0.3.1) - 2026-12-09

### Other

- declare exact R8 keep rules for all Kotlin helpers

## [0.3.0](https://github.com/water-rs/waterkit/compare/waterkit-haptic-v0.2.0...waterkit-haptic-v0.3.0) - 2026-11-16

### Fixed

- replace zbus 6 zvariant aliases

## [0.2.0](https://github.com/water-rs/waterkit/compare/waterkit-haptic-v0.1.4...waterkit-haptic-v0.2.0) - 2026-10-16

### Fixed

- clear the clippy lints of every wasm32 build
- *(android)* compile Kotlin helpers on the application classpath ([#108](https://github.com/water-rs/waterkit/pull/108))

### Other

- *(haptic)* drop the link-only build script and the harness framework hunk
- *(haptic)* [**breaking**] call Core Haptics through objc2 instead of Swift
- *(build)* [**breaking**] one Swift bridge builder for every crate
- *(codec)* [**breaking**] split AV1 software decode and encode; gate the Swift bridge toolchain on Apple hosts; package the YUV shader

## [0.1.0](https://github.com/water-rs/waterkit/releases/tag/waterkit-haptic-v0.1.0) - 2026-02-07

### Added

- Make platform modules private, adopt `thiserror`, and simplify camera API by removing frame structs.
- add waterkit-build crate for shared build utilities
- Add cross-platform haptic feedback support with platform-specific implementations

### Fixed

- *(haptic)* Collapse nested if-let for clippy
- *(haptic)* Fix VibrationDevice API for windows-rs 0.62

### Other

- Fix Windows async operations for windows-rs 0.62
- Refactor Android module visibility and improve documentation
- Fix lints
- apply rustfmt to dialog, haptic, camera, audio, biometric, location
- Refractor haptic API
- use proper README
- Standardize workspace Cargo.toml fields, refine crate descriptions, and introduce `thiserror` for improved error handling.
- Run formatter and add READMEs
- Update dependency and fix lints
- Implement manual H.265 playback pipeline (wip)
