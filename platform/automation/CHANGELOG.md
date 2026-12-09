# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.1](https://github.com/water-rs/waterkit/compare/waterkit-automation-v0.3.0...waterkit-automation-v0.3.1) - 2026-12-09

### Added

- *(automation)* add HDR dynamic range and in-place mode updates to VirtualDisplay

### Fixed

- *(automation)* keep HDR HiDPI virtual displays at requested point size and await apply_mode
- *(automation)* clear IndependentOutput via SkyLight when extending virtual displays

### Other

- *(automation)* mark non-macOS trials stub const
