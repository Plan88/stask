# stask

A keyboard-driven TUI task manager, built in Rust — that AI agents can work
in too.

Tasks form a tree of unlimited depth. Each task carries a title, a due date, a
user-defined status (or none, for a plain category), and a free-form Markdown
note. Long-form editing is delegated to your `$EDITOR`, so you keep your own
editor, config and muscle memory instead of learning a built-in one.

`stask mcp` serves the same tasks to AI agents such as Claude Code and Codex
over MCP. Their changes show up live in the TUI and can be undone with `u`.

![The task tree: nested tasks with statuses and due dates, the selected task's note below, and the key hints in the footer](https://raw.githubusercontent.com/Plan88/stask/main/img/tree.png)

Incremental search shows matches as a flat list with each task's parent path:

![The search view: results as a flat list, each with its parent path](https://raw.githubusercontent.com/Plan88/stask/main/img/search.png)

Statuses are yours to define — label, kind, color and selection key, edited in-app:

![The status management view: a table of label, kind, color, key and default](https://raw.githubusercontent.com/Plan88/stask/main/img/status.png)

## Features

- **Task tree with unlimited depth** — subtasks all the way down. Zoom into
  any task to make it the view root (its ancestors collapse into a breadcrumb
  header), so deep hierarchies never squeeze the screen.
- **Custom statuses** — statuses live in the database, not in code. Edit them
  in an in-app management modal: label, kind (`open` / `done` / `cancelled`),
  color, selection key, order, and which one new tasks get.
- **Categories** — a task without a status only groups its children, like
  "project A". Its row shows the progress of its direct children (`2/3`)
  instead of a status, and it counts as open while it is empty or one of its
  children is.
- **Markdown notes via `$EDITOR`** — each task has one free-form note. Press
  `e` and the note opens in your editor (`vi` if `$EDITOR` is unset); saving
  and quitting lands the whole edit as a single undo step.
- **Search, filter, sort** — incremental full-text search over titles and
  notes. Results are a flat list with each task's parent path. Filter by
  status or overdue, sort by due date, update time, creation time, or title.
  The filter is shared with the tree view.
- **Undo / redo** — every data change is undoable (`u` / `U`), implemented as
  a trigger-based SQLite undo log, so nothing is missed. The history is kept
  in the database (the last 1000 steps), survives restarts, and is shared by
  everything that opens the file: `u` takes back an agent's change as well as
  your own, and names who made it. Undo always reveals the affected task —
  expanding ancestors and dropping the zoom if needed — and says what it
  undid.
- **AI agents via MCP** — `stask mcp` lets Claude Code, Codex or any MCP
  client list, search, create, edit and delete tasks. A running TUI picks up
  their changes within a second.
- **Discoverable keybindings** — a one-line footer shows the keys for the
  current context, and `?` opens a searchable list of every binding. Both are
  generated from the single keymap definition, so they can never drift from
  the actual bindings — including your overrides.
- **Configurable keymap** — every binding can be replaced per context in a
  TOML config file, referenced by the command ids shown in the `?` help.
- **Single binary, local data** — a SQLite file under your XDG data
  directory. No server, no sync, no accounts.

## Installation

Requires a recent stable Rust toolchain (Rust 1.98+, edition 2024).

```sh
cargo install stask
```

Or from source:

```sh
git clone https://github.com/Plan88/stask.git
cd stask
cargo install --path tui
```

Either way this installs the `stask` binary.

## Usage

```sh
stask            # the TUI
stask mcp        # an MCP server on stdin/stdout, for AI agents
```

Options (before or after `mcp`):

| Flag | Meaning |
|---|---|
| `--config <path>` | Use this config file instead of the default location |
| `--db <path>` | Use this database file (overrides the config) |
| `-h`, `--help` | Show the usage |
| `-V`, `--version` | Show the version |

Flags take their value as the next argument (`--db x`; `--db=x` is not
accepted). Unknown arguments, and a flag given twice, are errors.

On first run, stask writes a commented default config and creates the
database, so a fresh machine just works.

### Default keys (tree view)

Press `?` inside the app for the complete, always-accurate list. The
essentials:

| Key | Action |
|---|---|
| `j` / `k` (or `↓` / `↑`) | Move down / up |
| `gg` / `ge` | First / last row |
| `Ctrl-d` / `Ctrl-u` | Half page down / up |
| `Tab` | Expand / collapse |
| `h` / `l` | To parent task (collapsing it) / to first child (expanding it) |
| `H` / `L` | Zoom out / zoom in |
| `n` / `N` | New sibling task / new subtask |
| `r` | Rename |
| `y` | Yank (copy) the task with its subtree |
| `p` / `P` | Paste the yanked copy as the next sibling / last subtask |
| `s` | Set status (one key per status; `-` removes the status, making the task a category) |
| `J` / `K` | Cycle status forward / backward (no status comes before the first status) |
| `t` | Set due date on a month calendar (see below) |
| `e` | Edit note in `$EDITOR` |
| `Ctrl-j` / `Ctrl-k` | Move task down / up among siblings |
| `>` / `<` | Indent / outdent |
| `D` | Delete (childless tasks delete instantly — undo covers mistakes; subtrees ask for confirmation with a count) |
| `u` / `U` | Undo / redo |
| `/` | Search |
| `f` | Filter (all / open / per-status / `-` no status / overdue) |
| `S` | Manage statuses |
| `\` | Toggle the footer hints |
| `?` | Help |
| `q` | Quit |

In the due-date calendar: `h` / `l` move a day, `j` / `k` a week (arrow keys
work too), `H` / `L` a month, `.` jumps to today, `Enter` sets the date, `-`
removes the due date, `i` switches to typing a date (`YYYY-MM-DD`), and `Esc`
cancels.

In the search view: type to search incrementally, `Enter` on a result jumps
to it in the tree, `y` yanks it for pasting in the tree, `,` picks the sort
order, `f` the filter.

Text inputs (titles, due dates, search text) support the readline-style
keys: `Ctrl-a` / `Ctrl-e` jump to the start / end, `Ctrl-k` / `Ctrl-u`
delete to the end / start, and `Ctrl-w` deletes the previous word.

## AI agents (MCP)

`stask mcp` is an MCP server over stdio. Register it with your agent, using
the full path of the binary if it is not on the agent's `PATH`.

Claude Code:

```sh
claude mcp add stask -- stask mcp
# or a separate database:  claude mcp add stask -- stask mcp --db ~/agent-tasks.db
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.stask]
command = "stask"
args = ["mcp"]
```

The agent gets tools to read (`list_statuses`, `list_tasks`, `get_task`,
`search_tasks`), to write (`create_task`, `create_tasks` for a whole tree in
one step, `rename_task`, `set_status` / `clear_status`, `set_due` /
`clear_due`, `set_note`, `move_task`, `delete_task`), and `undo` / `redo`.

- **Who did what** — each change is recorded under the name the client
  gives itself, as `mcp:<client name>`, so `u` in the TUI says e.g.
  `undid (mcp:<client name>): create "write tests"`.
- **Agents undo only their own steps** — the agent's `undo` fails when the
  newest step in the shared history is someone else's, and its `redo` cannot
  bring back a step you undid.
- **Point at a task by its id** — the tree and search results show each
  task's id at the left edge of its row (`#42`); mention it to point an
  agent at that exact task. `show_task_ids` in the config limits it to the
  selected row or hides it.
- **Which calls need your approval is up to your client.** The read tools are
  marked read-only and `delete_task` destructive, but stask asks for nothing
  itself. In Claude Code, list the tools under `permissions` in
  `settings.json`, e.g. `"allow": ["mcp__stask__list_tasks"]`,
  `"ask": ["mcp__stask__delete_task"]`. In Codex, set it per tool:

  ```toml
  [mcp_servers.stask.tools.set_note]
  approval_mode = "approve"
  ```

## Upgrading from 1.x

stask 2.0 migrates the database file the first time it opens it, and the
change is one-way.

- **Close every running 1.x stask before starting 2.0**, and back up
  `tasks.db` first if you may want to go back.
- stask 1.3.1 refuses a migrated database with a clear error. **1.3.0 and
  earlier do not check, so never open a migrated database with them.**
- The migration runs in one transaction: if it fails, the file stays exactly
  as it was. The only expected failure is a 1.x database edited by hand so
  that a task points at a missing task or status. stask then names how many
  rows are broken; find them with
  `sqlite3 tasks.db "PRAGMA foreign_key_check;"`, fix or delete those rows,
  and start stask again.
- The database is now in WAL mode, so `tasks.db-wal` and `tasks.db-shm` may
  sit next to it while stask runs. Copy or sync the file only while no stask
  is running (or with `sqlite3 tasks.db ".backup copy.db"`), or recent
  changes may be missing from the copy.

## Configuration

Config file: `$XDG_CONFIG_HOME/stask/config.toml`
(`~/.config/stask/config.toml` when `$XDG_CONFIG_HOME` is unset).

Database: `$XDG_DATA_HOME/stask/tasks.db`
(`~/.local/share/stask/tasks.db` when `$XDG_DATA_HOME` is unset), overridable
with `db_path` in the config or the `--db` flag.

```toml
# Show the one-line key hints at the bottom (toggled at runtime with \).
footer = true

# The first day of the week in the due-date calendar: "monday" (default)
# or "sunday".
# week_start = "sunday"

# Which rows show the task id (#42) at their left edge: "always"
# (default), "selected" (only the row under the cursor) or "never".
# show_task_ids = "selected"

# Where the task database file lives. A leading ~ is expanded.
# db_path = "~/Dropbox/stask/tasks.db"

# Key overrides. One table per context (tree, query, help, input,
# status_select, due_select, status_manage, filter_select, sort_select);
# keys are command ids as shown in the ? help, values are a key sequence
# or a list of key sequences, replacing that command's default keys.
# Plain characters concatenate ("gg"); special keys are written <tab>
# <enter> <esc> <backspace> <left> <right> <up> <down> <alt-x> <ctrl-x>;
# a literal < is <lt>.
[keymap.tree]
"task.delete" = "x"
"tree.select_first" = ["gg", "<alt-g>"]
```

The note editor is taken from `$EDITOR` (arguments are supported, e.g.
`EDITOR="code --wait"`) and falls back to `vi`.

## Design notes

- **Workspace layout** — `stask-engine` (in `engine/`) holds the domain
  model, persistence and search (plain Rust, no UI dependency); `stask` (in
  `tui/`) is the ratatui front end and owns the binary. Tests concentrate in
  the engine.
- **Undo** — each connection installs TEMP triggers on `tasks` / `statuses`
  that file every row change, with the row as it was (as JSON), under the
  current step in the shared `undo_steps` / `undo_log` tables. New operations
  are covered automatically, and a write outside a step is refused, so a
  missed path fails loudly in tests. Replay uses fixed SQL templates (nothing
  stored is ever executed as SQL) and requires every statement to hit exactly
  one row; if the data no longer matches — someone wrote without recording —
  it changes nothing, clears the history that can no longer replay, and says
  so. Ownership is per opened handle (a session), the name shown is the
  actor. The status-management modal forms an undo sub-session: fine-grained
  undo inside, folded into one step when it closes.
- **Several processes, one file** — the database runs in WAL mode, every
  write takes the write lock up front (waiting up to 5 s for another
  process), and multi-statement reads use one read transaction. The TUI
  checks `PRAGMA data_version` every 500 ms and reloads when another process
  committed; errors caused by such changes (a task deleted meanwhile, a busy
  lock) become a message instead of ending the program.
- **Openness in one place** — whether a task still needs work and a
  category's progress are computed once per load by `Rollup` in the engine;
  the tree, search, overdue highlighting and the MCP tools all use it.
- **Search** — everything is read once and filtered in memory behind a
  `Query` abstraction (a literal substring match on titles and notes,
  ignoring ASCII case). At personal scale this is milliseconds.
- **View state stays in memory** — expansion, zoom, cursor and filter are
  never persisted and never enter the undo history; undo touches data only.

## Development

```sh
cargo test                     # run all tests
cargo clippy -- -D warnings    # lint
cargo fmt                      # format
```

## License

[MIT](LICENSE)
