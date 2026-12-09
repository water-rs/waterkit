# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.1](https://github.com/water-rs/waterkit/compare/waterkit-secret-v0.3.0...waterkit-secret-v0.3.1) - 2026-12-09

### Added

- *(secret)* Keychain access groups on Apple platforms

## [0.2.0](https://github.com/water-rs/waterkit/compare/waterkit-secret-v0.1.4...waterkit-secret-v0.2.0) - 2026-10-16

### Fixed

- clear the clippy lints of every wasm32 build

### Other

- *(deps)* update every dependency to its latest release

## [0.1.3](https://github.com/water-rs/waterkit/compare/waterkit-secret-v0.1.2...waterkit-secret-v0.1.3) - 2026-09-17

### Other

- run full feature matrix on simulators and add macOS passkey harness ([#61](https://github.com/water-rs/waterkit/pull/61))

## [0.1.0](https://github.com/water-rs/waterkit/releases/tag/waterkit-secret-v0.1.0) - 2026-02-07

### Added

- Make platform modules private, adopt `thiserror`, and simplify camera API by removing frame structs.
- Implement cross-platform secure storage with platform-specific APIs for iOS, Android, Windows, and Linux

### Fixed

- Address Linux platform compile errors

### Other

- Refactor Android module visibility and improve documentation
- use proper README
- Standardize workspace Cargo.toml fields, refine crate descriptions, and introduce `thiserror` for improved error handling.
- Run formatter and add READMEs
- Update dependency and fix lints
- Implement manual H.265 playback pipeline (wip)
