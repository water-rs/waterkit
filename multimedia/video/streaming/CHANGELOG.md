# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0](https://github.com/water-rs/waterkit/compare/waterkit-video-streaming-v0.3.1...waterkit-video-streaming-v0.4.0) - 2026-12-10

### Fixed

- *(video-streaming)* enable zenwave/rustls-ring on non-Apple targets

## [0.3.1](https://github.com/water-rs/waterkit/compare/waterkit-video-streaming-v0.3.0...waterkit-video-streaming-v0.3.1) - 2026-12-09

### Added

- *(hotkey)* add cross-platform system-wide global keyboard shortcuts ([#469](https://github.com/water-rs/waterkit/pull/469))

### Other

- *(deps)* update zenwave to 0.14.0

## [0.3.0](https://github.com/water-rs/waterkit/compare/waterkit-video-streaming-v0.2.0...waterkit-video-streaming-v0.3.0) - 2026-11-16

### Added

- *(automation)* virtual displays and cursor-free input on macOS

### Fixed

- satisfy Rust 1.100 clippy lints

### Other

- *(deps)* upgrade workspace crates to latest

## [0.2.0](https://github.com/water-rs/waterkit/compare/waterkit-video-streaming-v0.1.4...waterkit-video-streaming-v0.2.0) - 2026-10-16

### Added

- *(store)* in-app purchases and subscriptions ([#153](https://github.com/water-rs/waterkit/pull/153))
- *(wallet)* add waterkit-wallet for Google Wallet and Apple Wallet passes
- *(menu)* native menu bar crate
- *(otp)* add SMS one-time-code retrieval crate
- *(language)* translate on device through the OS translation services
- *(vision)* add the waterkit-vision request framework

### Fixed

- *(vision)* drop an unused import and link the vision module in the README
- clear the lints and test-build errors that workspace clippy exposes
- *(video-streaming)* hand MoveFileExW verbatim paths on Windows

### Other

- *(deps)* update every dependency to its latest release
- Merge pull request #208 from water-rs/feat/159-translation
- Merge pull request #236 from water-rs/feat/223-menu-bar
- Merge remote-tracking branch 'origin/dev' into feat/159-translation
- Merge remote-tracking branch 'origin/dev' into feat/159-translation
- Merge origin/dev into feat/156-wallet; save passes through a library-owned activity
- Merge remote-tracking branch 'origin/dev' into feat/223-menu-bar
- Merge remote-tracking branch 'origin/dev' into feat/159-translation
- Merge remote-tracking branch 'origin/dev' into feat/151-sms-otp
- Merge remote-tracking branch 'origin/dev' into ci/173-workspace-tests

## [0.1.2](https://github.com/water-rs/waterkit/compare/waterkit-video-streaming-v0.1.1...waterkit-video-streaming-v0.1.2) - 2026-09-11

### Other

- *(deps)* zenwave 0.6.1
