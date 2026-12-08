# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.2.0](https://github.com/Plan88/stask/compare/stask-engine-v2.1.0...stask-engine-v2.2.0) - 2026-12-08

### Added

- show task ids in the TUI

### Other

- restore the key override comment in the README config example

## [2.1.0](https://github.com/Plan88/stask/compare/stask-engine-v2.0.0...stask-engine-v2.1.0) - 2026-12-04

### Added

- add --help and --version

## [2.0.0](https://github.com/Plan88/stask/compare/stask-engine-v1.3.1...stask-engine-v2.0.0) - 2026-12-04

### Added

- pick due dates on a month calendar
- add Db::create_tree and Db::set_actor
- add Error::is_recoverable for UIs that reload and carry on
- keep categories without status when pasting
- [**breaking**] filter searches in memory with Rollup
- [**breaking**] add Rollup for effective openness, progress and filters
- [**breaking**] make a task's status optional
- [**breaking**] place tasks with a Placement instead of parent + display order
- [**breaking**] share a persistent undo history between processes
- add the shared undo history tables to schema v2
- [**breaking**] migrate to schema v2 with AUTOINCREMENT ids and nullable status
- [**breaking**] report newer databases as Error::UnsupportedSchema
- add Db::load_all returning a consistent Snapshot
- add Db::data_version to detect other connections' commits
- take the write lock up front in write transactions
- open databases in WAL mode
- add Error::is_busy for lock timeouts
- [**breaking**] hide rusqlite behind SqliteError and make Error non_exhaustive
- add opaque SqliteError wrapping rusqlite errors

### Fixed

- keep edits undone in a scope from coming back through redo
- pin the busy timeout and stamp writes under the write lock
- read subtree snapshots and searches in one transaction
- keep read-only databases openable when switching to WAL

### Other

- document categories, the shared undo, MCP and upgrading to 2.0
- run schema migrations in one transaction
- pin busy classification, retries and lock waiting
- build undo descriptions inside the write transaction

## [1.3.1](https://github.com/Plan88/stask/compare/stask-engine-v1.3.0...stask-engine-v1.3.1) - 2026-12-04

### Fixed

- reject databases with a newer schema version

## [1.3.0](https://github.com/Plan88/stask/compare/stask-engine-v1.2.0...stask-engine-v1.3.0) - 2026-10-12

### Added

- copy and paste task subtrees with y / p / P

## [1.2.0](https://github.com/Plan88/stask/compare/stask-engine-v1.1.0...stask-engine-v1.2.0) - 2026-09-29

### Added

- collapse the parent when h moves the selection onto it

## [1.1.0](https://github.com/Plan88/stask/compare/stask-engine-v1.0.0...stask-engine-v1.1.0) - 2026-09-19

### Added

- navigate the hierarchy with h/l, moving zoom to H/L

### Other

- keep a changelog per crate instead of one at the root

## [1.0.0](https://github.com/Plan88/stask/compare/stask-engine-v0.1.1...stask-engine-v1.0.0) - 2026-09-18

### Other

- Commit to a stable release
- Raise the minimum supported Rust version to 1.98
