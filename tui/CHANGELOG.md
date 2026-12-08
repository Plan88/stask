# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.2.0](https://github.com/Plan88/stask/compare/stask-v2.1.0...stask-v2.2.0) - 2026-12-08

### Added

- show task ids in the TUI

### Other

- restore the key override comment in the README config example

## [2.1.0](https://github.com/Plan88/stask/compare/stask-v2.0.0...stask-v2.1.0) - 2026-12-04

### Added

- add --help and --version

## [2.0.0](https://github.com/Plan88/stask/compare/stask-v1.3.1...stask-v2.0.0) - 2026-12-04

### Added

- pick due dates on a month calendar
- let agents create, edit, delete and undo tasks over MCP
- serve the task database over MCP with read-only tools
- [**breaking**] parse arguments strictly and recognise the mcp subcommand
- keep the TUI running on recoverable errors and follow external changes
- show progress on category rows and judge overdue by openness
- filter to tasks without a status with - in the filter menu
- include none in the J/K status cycle, before the first status
- show the none key in the status menu
- clear a task's status with - in the status menu
- add the status.clear command, bound to - in the status menu
- [**breaking**] filter searches in memory with Rollup
- [**breaking**] add Rollup for effective openness, progress and filters
- [**breaking**] make a task's status optional
- [**breaking**] place tasks with a Placement instead of parent + display order
- [**breaking**] share a persistent undo history between processes
- [**breaking**] migrate to schema v2 with AUTOINCREMENT ids and nullable status
- [**breaking**] report newer databases as Error::UnsupportedSchema

### Fixed

- keep the due calendar's top edge fixed across month heights
- tell agents that an empty category counts as open
- refuse misspelled MCP arguments, blank titles and depth 0

### Other

- render the due-date calendar popup
- document categories, the shared undo, MCP and upgrading to 2.0
- wrap the MCP instructions string like its neighbours
- render search results with the app's Rollup
- drive the filter menu keys and display from one table
- filter the TUI tree with Rollup

## [1.3.1](https://github.com/Plan88/stask/compare/stask-v1.3.0...stask-v1.3.1) - 2026-12-04

### Fixed

- reject databases with a newer schema version

## [1.3.0](https://github.com/Plan88/stask/compare/stask-v1.2.0...stask-v1.3.0) - 2026-10-12

### Added

- copy and paste task subtrees with y / p / P

## [1.2.0](https://github.com/Plan88/stask/compare/stask-v1.1.0...stask-v1.2.0) - 2026-09-29

### Added

- collapse the parent when h moves the selection onto it

## [1.1.0](https://github.com/Plan88/stask/compare/stask-v1.0.0...stask-v1.1.0) - 2026-09-19

### Added

- navigate the hierarchy with h/l, moving zoom to H/L

### Other

- keep a changelog per crate instead of one at the root

## [1.0.0](https://github.com/Plan88/stask/compare/stask-v0.1.1...stask-v1.0.0) - 2026-09-18

### Other

- Commit to a stable release
- Raise the minimum supported Rust version to 1.98

## [0.1.1](https://github.com/Plan88/stask/compare/stask-v0.1.0...stask-v0.1.1) - 2026-09-17

### Other

- Sort the config test imports to satisfy rustfmt
