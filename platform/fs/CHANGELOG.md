# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0](https://github.com/water-rs/waterkit/compare/waterkit-fs-v0.4.0...waterkit-fs-v0.5.0) - 2027-01-01

### Fixed

- resolve workspace Clippy findings on Rust 1.101

## [0.2.0](https://github.com/water-rs/waterkit/compare/waterkit-fs-v0.1.4...waterkit-fs-v0.2.0) - 2026-10-16

### Other

- *(fs)* [**breaking**] call Foundation through objc2 instead of Swift
- *(build)* [**breaking**] one Swift bridge builder for every crate
- *(codec)* [**breaking**] split AV1 software decode and encode; gate the Swift bridge toolchain on Apple hosts; package the YUV shader

## [0.1.2](https://github.com/water-rs/waterkit/compare/waterkit-fs-v0.1.1...waterkit-fs-v0.1.2) - 2026-09-11

### Fixed

- *(fs)* port the web backend to the current indexed_db_futures API

## [0.1.0](https://github.com/water-rs/waterkit/releases/tag/waterkit-fs-v0.1.0) - 2026-02-07

### Added

- Make platform modules private, adopt `thiserror`, and simplify camera API by removing frame structs.
- add waterkit-build crate for shared build utilities
- Add cross-platform file system utilities with support for iOS, Android, and desktop

### Other

- Refactor Android module visibility and improve documentation
- Fix lints
- use proper README
- Standardize workspace Cargo.toml fields, refine crate descriptions, and introduce `thiserror` for improved error handling.
- use workspace dependencies throughout and remove unused deps
- Run formatter and add READMEs
- Update dependency and fix lints
- Implement manual H.265 playback pipeline (wip)
