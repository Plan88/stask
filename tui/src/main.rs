mod calendar;
mod cli;
mod color;
mod command;
mod config;
mod external_editor;
mod footer;
mod help;
mod input;
mod key;
mod keymap;
mod keyspec;
mod mcp;
mod note;
mod overlay;
mod query_view;
mod render;
mod status_cycle;
mod status_manage;
mod tree;

use std::collections::HashSet;
use std::error::Error;
use std::path::PathBuf;

use engine::{Db, Status, Task};
use ratatui::crossterm::event;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListState, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::command::id;
use crate::key::key_from_event;

/// Bounds for the note pane: it may grow to a third of the screen but never
/// squeezes the task list out, and small terminals still get a useful pane.
const NOTE_PANE_MIN_LINES: usize = 8;
const NOTE_PANE_MAX_LINES: usize = 20;

fn main() -> Result<(), Box<dyn Error>> {
    let args = match cli::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            eprint_error_chain(&err);
            std::process::exit(2);
        }
    };
    // Answered before touching the config or the database, so they work on
    // any machine.
    match args.mode {
        cli::Mode::Help => {
            print!("{}", cli::usage());
            return Ok(());
        }
        cli::Mode::Version => {
            println!("stask {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        cli::Mode::Tui | cli::Mode::Mcp => {}
    }
    // The config may name the database, so it is read first. A broken config
    // or an unresolvable path is a user mistake, not a crash: explain the
    // whole cause chain and stop before touching the terminal state.
    let config = match load_config(&args) {
        Ok(config) => config,
        Err(err) => {
            eprint_error_chain(&err);
            std::process::exit(1);
        }
    };
    let db_path = match resolve_db_path(&args, &config) {
        Ok(path) => path,
        Err(err) => {
            eprint_error_chain(&err);
            std::process::exit(1);
        }
    };
    // A database this stask cannot open (e.g. one migrated by a newer stask)
    // is reported the same way, so the reason is readable.
    let actor = match args.mode {
        cli::Mode::Tui => "tui",
        // Replaced by the client's own name once it introduces itself.
        cli::Mode::Mcp => "mcp",
        cli::Mode::Help | cli::Mode::Version => unreachable!("answered above"),
    };
    let db = match Db::open(&db_path, actor) {
        Ok(db) => db,
        Err(err) => {
            eprint_error_chain(&err);
            std::process::exit(1);
        }
    };
    if args.mode == cli::Mode::Mcp {
        return mcp::run(db);
    }
    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &db, config);
    ratatui::restore();
    result
}

fn load_config(args: &cli::Args) -> Result<config::Config, config::Error> {
    let path = match &args.config {
        Some(path) => path.clone(),
        None => config::default_path()?,
    };
    config::load_or_init(&path)
}

/// Resolves the database path and makes sure its directory exists, so a
/// first run on a fresh machine just works.
fn resolve_db_path(args: &cli::Args, config: &config::Config) -> Result<PathBuf, config::Error> {
    let path = config::db_path(args.db.clone(), config.db_path.as_deref())?;
    config::ensure_db_dir(&path)?;
    Ok(path)
}

/// Prints an error and every cause below it, so e.g. a key-notation
/// problem inside a config value is fully explained.
fn eprint_error_chain(err: &dyn Error) {
    eprintln!("error: {err}");
    let mut source = err.source();
    while let Some(cause) = source {
        eprintln!("  caused by: {cause}");
        source = cause.source();
    }
}

/// What submitting the input line should do. Decided when the input opens,
/// so every key that opens it shares one submit path.
enum InputAction {
    Create(engine::Placement),
    Rename(i64),
    SetDue(i64),
}

impl InputAction {
    fn prompt(&self) -> &'static str {
        match self {
            Self::Create(_) => "New task: ",
            Self::Rename(_) => "Rename: ",
            Self::SetDue(_) => "Due (YYYY-MM-DD): ",
        }
    }
}

/// Which direction through the edit history a key asked for.
#[derive(Clone, Copy)]
enum History {
    Undo,
    Redo,
}

impl History {
    fn empty_message(self) -> &'static str {
        match self {
            Self::Undo => "nothing to undo",
            Self::Redo => "nothing to redo",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Undo => "undid",
            Self::Redo => "redid",
        }
    }

    /// The status line after a replay. Someone else's step (an agent, or
    /// another stask) is labelled with its actor so the change is not
    /// mistaken for one's own.
    fn done_message(self, outcome: &engine::UndoOutcome) -> String {
        if outcome.own {
            format!("{}: {}", self.verb(), outcome.description)
        } else {
            format!(
                "{} ({}): {}",
                self.verb(),
                outcome.actor,
                outcome.description
            )
        }
    }
}

enum Mode {
    Tree,
    Input {
        editor: input::Editor,
        action: InputAction,
    },
    StatusSelect {
        task_id: i64,
    },
    /// Picking `task_id`'s due date on a month calendar.
    DueSelect {
        task_id: i64,
        state: calendar::CalendarState,
    },
    StatusManage(status_manage::ManageState),
    /// Waiting for the user to confirm deleting `task_id`'s subtree of
    /// `count` tasks. `y` deletes, any other key cancels.
    ConfirmDelete {
        task_id: i64,
        count: i64,
    },
    /// Picking a filter for the tree view. The same menu opened from the
    /// query view lives inside the query state instead, so it can fall back
    /// to browsing.
    FilterSelect,
    Query(query_view::QueryState),
    Help(help::HelpState),
}

struct App {
    /// Status definitions loaded from the database at startup, in display
    /// order. Reloaded whenever they are edited (management UI, undo).
    statuses: Vec<Status>,
    /// Status applied to newly created tasks.
    default_status_id: i64,
    tasks: Vec<Task>,
    /// Which weekday the due-date calendar's rows start on (from config).
    week_start: calendar::WeekStart,
    /// Openness and progress derived from `tasks` and `statuses`; kept in
    /// step with both so rows render from the same facts the filter uses.
    rollup: engine::Rollup,
    expanded: HashSet<i64>,
    rows: Vec<tree::Row>,
    /// Index into `rows`, i.e. cursor position among visible lines.
    selected: usize,
    /// Task shown as the view root; its children render at depth 0. View
    /// state only, never persisted.
    zoom_root: Option<i64>,
    /// Which tasks the tree and the search show. Defaults to hiding
    /// finished work; view state only, never persisted.
    filter: engine::Filter,
    mode: Mode,
    /// One-line notice shown above the footer (e.g. why a delete was
    /// refused). Cleared by the next key press.
    status_line: Option<String>,
    /// Task whose note should be opened in the external editor. Set by the
    /// edit-note command and consumed by the event loop, which owns the
    /// terminal needed for the handover.
    pending_note_edit: Option<i64>,
    /// Subtree captured by the last yank, pasted by p/P. A detached copy
    /// rather than an id, so it stays pasteable after the original is
    /// edited, deleted or undone. In memory only, like a vim register.
    register: Option<engine::TaskSnapshot>,
    keymap: keymap::Keymap,
    dispatcher: keymap::Dispatcher,
    /// Whether the key-hint footer line is shown. Seeded from the config,
    /// toggled at runtime; view state only, never persisted.
    show_footer: bool,
    /// Which tree and query rows show the task id gutter (from config).
    show_task_ids: render::TaskIdDisplay,
    should_quit: bool,
    /// Rows the task tree showed on the last draw; sizes half-page jumps.
    /// 0 until the first draw, which the jump step treats as one row.
    list_height: usize,
    /// Rows the modal popup's list showed on the last draw; sizes the
    /// half-page jumps of the query and help views.
    popup_height: usize,
}

impl App {
    fn new(tasks: Vec<Task>, statuses: Vec<Status>, default_status_id: i64) -> Self {
        let mut app = Self {
            week_start: calendar::WeekStart::default(),
            rollup: engine::Rollup::compute(&tasks, &statuses),
            statuses,
            default_status_id,
            tasks,
            expanded: HashSet::new(),
            rows: Vec::new(),
            selected: 0,
            zoom_root: None,
            filter: engine::Filter::default(),
            mode: Mode::Tree,
            status_line: None,
            pending_note_edit: None,
            register: None,
            keymap: keymap::Keymap::default(),
            dispatcher: keymap::Dispatcher::default(),
            show_footer: true,
            show_task_ids: render::TaskIdDisplay::default(),
            should_quit: false,
            list_height: 0,
            popup_height: 0,
        };
        app.rebuild_rows();
        app
    }

    /// The local date every overdue check compares against.
    fn today() -> String {
        chrono::Local::now().format("%Y-%m-%d").to_string()
    }

    fn today_date() -> chrono::NaiveDate {
        chrono::Local::now().date_naive()
    }

    fn context(&self) -> command::Context {
        match self.mode {
            Mode::Tree => command::Context::Tree,
            Mode::Input { .. } => command::Context::Input,
            Mode::StatusSelect { .. } => command::Context::StatusSelect,
            Mode::DueSelect { .. } => command::Context::DueSelect,
            // While a cell edit or the new-status label is being typed, the
            // active keys are the text-input ones, so show those hints.
            Mode::StatusManage(ref state) => match state.editing {
                status_manage::Editing::Cell(_) | status_manage::Editing::NewStatus(_) => {
                    command::Context::Input
                }
                _ => command::Context::StatusManage,
            },
            Mode::ConfirmDelete { .. } => command::Context::ConfirmDelete,
            Mode::FilterSelect => command::Context::FilterSelect,
            // While the search text is being typed, the active keys are the
            // text-input ones, so show those hints.
            Mode::Query(ref state) => match state.focus {
                query_view::Focus::Edit => command::Context::Input,
                query_view::Focus::Browse => command::Context::Query,
                query_view::Focus::SortMenu => command::Context::SortSelect,
                query_view::Focus::FilterMenu => command::Context::FilterSelect,
            },
            // Same for the help filter text.
            Mode::Help(ref state) => match state.focus {
                help::Focus::Edit => command::Context::Input,
                help::Focus::Browse => command::Context::Help,
            },
        }
    }

    fn rebuild_rows(&mut self) {
        // A zoom root that vanished from the task list would render an
        // empty, inescapable view; dropping the zoom is the safe fallback.
        if let Some(id) = self.zoom_root
            && !self.tasks.iter().any(|task| task.id == id)
        {
            self.zoom_root = None;
        }
        self.rollup = engine::Rollup::compute(&self.tasks, &self.statuses);
        let visible =
            tree::filter_visible_ids(&self.tasks, &self.statuses, self.filter, &Self::today());
        self.rows = tree::build_visible_rows(
            &self.tasks,
            &self.expanded,
            self.zoom_root,
            visible.as_ref(),
        );
        // Collapsing can shrink the row list past the cursor.
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    fn reload(&mut self, db: &Db) -> Result<(), engine::Error> {
        self.tasks = db.list_all()?;
        self.rebuild_rows();
        Ok(())
    }

    /// Re-reads everything after another process (or a failed write)
    /// changed the database under the view. The cursor stays on its task,
    /// and the open mode survives unless the task it works on is gone.
    fn reload_external(&mut self, db: &Db) -> Result<(), engine::Error> {
        let selected = self.selected_task_id();
        // One consistent read, so tasks never refer to statuses this view
        // does not have yet.
        let snapshot = db.load_all()?;
        self.statuses = snapshot.statuses;
        self.tasks = snapshot.tasks;
        self.default_status_id = snapshot.default_status_id;
        self.rebuild_rows();
        if let Some(id) = selected {
            self.select_task(id);
        }
        let target = match &self.mode {
            Mode::Input {
                action: InputAction::Rename(id) | InputAction::SetDue(id),
                ..
            }
            | Mode::StatusSelect { task_id: id }
            | Mode::DueSelect { task_id: id, .. }
            | Mode::ConfirmDelete { task_id: id, .. } => Some(*id),
            _ => None,
        };
        if let Some(id) = target
            && !self.tasks.iter().any(|task| task.id == id)
        {
            self.mode = Mode::Tree;
            self.status_line = Some("the task was deleted by another process".to_string());
            return Ok(());
        }
        match &mut self.mode {
            // The prompt must name what `y` would really delete now.
            Mode::ConfirmDelete { task_id, count } => *count = db.count_subtree(*task_id)?,
            Mode::StatusManage(state) => state.clamp_row(self.statuses.len()),
            Mode::Query(_) => {
                let Mode::Query(mut state) = std::mem::replace(&mut self.mode, Mode::Tree) else {
                    unreachable!("mode was just matched as Query");
                };
                let searched = self.run_search(db, &mut state);
                self.mode = Mode::Query(state);
                searched?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Saves a note edited in the external editor. The editor can stay open
    /// for minutes, so the task may have been deleted meanwhile; the text is
    /// then kept in a file under `keep_dir` rather than lost.
    fn store_edited_note(
        &mut self,
        db: &Db,
        task_id: i64,
        text: &str,
        keep_dir: &std::path::Path,
    ) -> Result<(), engine::Error> {
        match db.set_note(task_id, text) {
            Ok(()) => {
                self.reload(db)?;
                self.select_task(task_id);
                self.status_line = Some("note updated (u to undo)".to_string());
                Ok(())
            }
            Err(engine::Error::TaskNotFound(_)) => {
                let path = keep_dir.join(format!("stask-note-{task_id}.txt"));
                self.reload_external(db)?;
                self.status_line = Some(match std::fs::write(&path, text) {
                    Ok(()) => format!(
                        "the task was deleted meanwhile; your note was saved to {}",
                        path.display()
                    ),
                    Err(err) => format!(
                        "the task was deleted meanwhile, and saving your note failed: {err}"
                    ),
                });
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Moves the cursor to the visible row showing `task_id`, if any.
    fn select_task(&mut self, task_id: i64) {
        if let Some(index) = self
            .rows
            .iter()
            .position(|row| self.tasks[row.task_index].id == task_id)
        {
            self.selected = index;
        }
    }

    /// Handles a key like handle_key, but a recoverable error (a lock, a
    /// task deleted by another process, history that no longer matches)
    /// becomes a message and a reload instead of ending the program.
    fn handle_key_safely(&mut self, db: &Db, key: key::Key) -> Result<(), engine::Error> {
        let result = self.handle_key(db, key);
        self.recover(db, result)
    }

    /// Turns a recoverable error into a message plus a reload of the data
    /// the failed operation may have been working from; anything else is
    /// passed on.
    fn recover(&mut self, db: &Db, result: Result<(), engine::Error>) -> Result<(), engine::Error> {
        let Err(err) = result else {
            return Ok(());
        };
        if !err.is_recoverable() {
            return Err(err);
        }
        if let Err(reload) = self.reload_external(db)
            && !reload.is_recoverable()
        {
            return Err(reload);
        }
        self.status_line = Some(format!("error: {}", error_message(&err)));
        Ok(())
    }

    fn handle_key(&mut self, db: &Db, key: key::Key) -> Result<(), engine::Error> {
        // Notices live until the next key press; handlers below may set a
        // fresh one for this key.
        self.status_line = None;
        match self.mode {
            Mode::Tree => {
                if let Some(command) =
                    self.dispatcher
                        .key(&self.keymap, command::Context::Tree, key)
                {
                    // These write to the database, which run_command (shared
                    // with pure view commands and their tests) cannot reach.
                    match command {
                        id::STATUS_NEXT => self.cycle_status(db, status_cycle::Direction::Next)?,
                        id::STATUS_PREV => self.cycle_status(db, status_cycle::Direction::Prev)?,
                        id::TASK_MOVE_UP => self.move_selected(db, engine::TaskMove::Up)?,
                        id::TASK_MOVE_DOWN => self.move_selected(db, engine::TaskMove::Down)?,
                        id::TASK_INDENT => self.indent_selected(db)?,
                        id::TASK_OUTDENT => self.outdent_selected(db)?,
                        id::TASK_DELETE => self.request_delete(db)?,
                        id::TASK_YANK => self.yank_selected(db)?,
                        id::TASK_PASTE_AFTER => self.paste(db, self.sibling_target())?,
                        id::TASK_PASTE_CHILD => self.paste(db, self.child_target())?,
                        id::UNDO => self.apply_history(db, History::Undo)?,
                        id::REDO => self.apply_history(db, History::Redo)?,
                        id::STATUS_MANAGE => self.open_status_manage(db)?,
                        id::VIEW_SEARCH => self.open_query(db)?,
                        _ => self.run_command(command),
                    }
                }
            }
            Mode::Input { .. } => {
                // The editor consumes the state, so take it out of the mode
                // first; every branch below decides the next mode explicitly.
                let Mode::Input { editor, action } = std::mem::replace(&mut self.mode, Mode::Tree)
                else {
                    unreachable!("mode was just matched as Input");
                };
                match editor.handle_key(key) {
                    input::EditResult::Continue(editor) => {
                        self.mode = Mode::Input { editor, action }
                    }
                    input::EditResult::Submitted(text) => self.submit(db, action, &text)?,
                    input::EditResult::Cancelled => {}
                }
            }
            Mode::StatusManage(_) => {
                // The handler needs the state and &mut self at once, so take
                // the state out; it is restored unless the modal closes.
                let Mode::StatusManage(mut state) = std::mem::replace(&mut self.mode, Mode::Tree)
                else {
                    unreachable!("mode was just matched as StatusManage");
                };
                // On an error the modal stays open, so its undo scope is
                // never left behind without the screen that closes it.
                match self.handle_manage_key(db, &mut state, key) {
                    Ok(true) => self.mode = Mode::StatusManage(state),
                    Ok(false) => {}
                    Err(err) => {
                        self.mode = Mode::StatusManage(state);
                        return Err(err);
                    }
                }
            }
            Mode::ConfirmDelete { task_id, count } => {
                // The prompt is one-shot: whatever the key, the mode ends.
                self.mode = Mode::Tree;
                if key == key::Key::Char('y') {
                    self.delete_and_reselect(db, task_id)?;
                    self.status_line = Some(format!("deleted {count} task(s) (u to undo)"));
                }
            }
            Mode::DueSelect { task_id, state } => {
                if let Some(command) =
                    self.dispatcher
                        .key(&self.keymap, command::Context::DueSelect, key)
                {
                    self.run_due_command(db, task_id, state, command)?;
                }
            }
            Mode::FilterSelect => match key {
                key::Key::Esc => self.mode = Mode::Tree,
                key::Key::Char(c) => {
                    // Unbound keys are ignored so a typo cannot close the
                    // menu or change anything (like the status-select menu).
                    if let Some(filter) = query_view::filter_from_key(&self.statuses, c) {
                        self.filter = filter;
                        self.mode = Mode::Tree;
                        self.rebuild_rows();
                    }
                }
                _ => {}
            },
            Mode::Query(_) => {
                // The handler needs the state and &mut self at once, so take
                // the state out; it is restored unless the view closes.
                let Mode::Query(mut state) = std::mem::replace(&mut self.mode, Mode::Tree) else {
                    unreachable!("mode was just matched as Query");
                };
                match self.handle_query_key(db, &mut state, key) {
                    Ok(true) => self.mode = Mode::Query(state),
                    Ok(false) => {}
                    Err(err) => {
                        self.mode = Mode::Query(state);
                        return Err(err);
                    }
                }
            }
            Mode::Help(_) => {
                // The handler needs the state and &mut self at once, so take
                // the state out; it is restored unless the view closes.
                let Mode::Help(mut state) = std::mem::replace(&mut self.mode, Mode::Tree) else {
                    unreachable!("mode was just matched as Help");
                };
                if self.handle_help_key(&mut state, key) {
                    self.mode = Mode::Help(state);
                }
            }
            Mode::StatusSelect { task_id } => {
                // The keymap is asked first, so its fixed "none" key wins
                // over a status that happens to use the same key.
                let command = self.keymap.lookup(
                    command::Context::StatusSelect,
                    key::KeySeq::from(key).as_slice(),
                );
                let chosen = match (command, key) {
                    (keymap::Lookup::Match(id::STATUS_CLEAR), _) => Some(None),
                    (_, key::Key::Esc) => {
                        self.mode = Mode::Tree;
                        None
                    }
                    // Other keys come from the user's status definitions;
                    // unbound ones are ignored so a typo cannot close the
                    // menu or change anything.
                    (_, key::Key::Char(c)) => self
                        .statuses
                        .iter()
                        .find(|status| status.key == c)
                        .map(|status| Some(status.id)),
                    _ => None,
                };
                if let Some(status_id) = chosen {
                    db.set_status(task_id, status_id)?;
                    self.mode = Mode::Tree;
                    self.reload(db)?;
                    self.select_task(task_id);
                }
            }
        }
        Ok(())
    }

    /// Runs one calendar command for `task_id`'s due date. Moving keeps
    /// the calendar open; setting, clearing and cancelling close it, and
    /// typing switches to the text input prefilled with the cursor date.
    fn run_due_command(
        &mut self,
        db: &Db,
        task_id: i64,
        mut state: calendar::CalendarState,
        command: command::CommandId,
    ) -> Result<(), engine::Error> {
        let due = match command {
            id::DUE_DAY_PREV => {
                state.move_days(-1);
                None
            }
            id::DUE_DAY_NEXT => {
                state.move_days(1);
                None
            }
            id::DUE_WEEK_PREV => {
                state.move_days(-7);
                None
            }
            id::DUE_WEEK_NEXT => {
                state.move_days(7);
                None
            }
            id::DUE_MONTH_PREV => {
                state.move_months(-1);
                None
            }
            id::DUE_MONTH_NEXT => {
                state.move_months(1);
                None
            }
            id::DUE_TODAY => {
                state.cursor = Self::today_date();
                None
            }
            id::DUE_CONFIRM => Some(Some(state.cursor.format("%Y-%m-%d").to_string())),
            id::DUE_CLEAR => Some(None),
            id::DUE_TYPE => {
                self.mode = Mode::Input {
                    editor: input::Editor::with_text(&state.cursor.format("%Y-%m-%d").to_string()),
                    action: InputAction::SetDue(task_id),
                };
                return Ok(());
            }
            id::DUE_CANCEL => {
                self.mode = Mode::Tree;
                return Ok(());
            }
            _ => None,
        };
        match due {
            None => self.mode = Mode::DueSelect { task_id, state },
            Some(due) => {
                db.set_due(task_id, due.as_deref())?;
                self.mode = Mode::Tree;
                self.reload(db)?;
                self.select_task(task_id);
            }
        }
        Ok(())
    }

    fn selected_task_id(&self) -> Option<i64> {
        self.rows
            .get(self.selected)
            .map(|row| self.tasks[row.task_index].id)
    }

    /// Where a new sibling of the selection goes; shared by n and p so
    /// creating and pasting place tasks identically.
    fn sibling_target(&self) -> engine::Placement {
        tree::sibling_target(&self.tasks, &self.rows, self.selected, self.zoom_root)
    }

    /// Where a new child of the selection goes; shared by N and P.
    fn child_target(&self) -> engine::Placement {
        tree::child_target(&self.tasks, &self.rows, self.selected, self.zoom_root)
    }

    fn yank_selected(&mut self, db: &Db) -> Result<(), engine::Error> {
        match self.selected_task_id() {
            Some(task_id) => self.yank(db, task_id),
            None => Ok(()),
        }
    }

    /// Copies the subtree rooted at `task_id` into the register. Reads only,
    /// so it is not an undoable action.
    fn yank(&mut self, db: &Db, task_id: i64) -> Result<(), engine::Error> {
        let snapshot = db.snapshot_subtree(task_id)?;
        self.status_line = Some(format!("yanked {}", snapshot.summary()));
        self.register = Some(snapshot);
        Ok(())
    }

    /// Pastes a fresh copy of the register at `target` and selects it.
    fn paste(&mut self, db: &Db, target: engine::Placement) -> Result<(), engine::Error> {
        let Some(snapshot) = &self.register else {
            self.status_line = Some("nothing yanked".to_string());
            return Ok(());
        };
        let root_id = db.paste_subtree(snapshot, target, self.default_status_id)?;
        self.status_line = Some(format!("pasted {}", snapshot.summary()));
        self.show_new_task(db, root_id)
    }

    /// Reloads after a task was added and puts the cursor on it. The task
    /// may sit under a collapsed parent — or, placed after a sibling another
    /// process moved, somewhere else entirely — so it is revealed from where
    /// the reloaded data says it is.
    fn show_new_task(&mut self, db: &Db, task_id: i64) -> Result<(), engine::Error> {
        self.tasks = db.list_all()?;
        self.reveal_task(task_id);
        Ok(())
    }

    /// Swaps the selected task with its sibling neighbour, keeping the
    /// cursor on the task rather than on its old row.
    fn move_selected(&mut self, db: &Db, direction: engine::TaskMove) -> Result<(), engine::Error> {
        let Some(task_id) = self.selected_task_id() else {
            return Ok(());
        };
        db.move_task(task_id, direction)?;
        self.reload(db)?;
        self.select_task(task_id);
        Ok(())
    }

    /// Makes the selected task a child of its preceding sibling. A no-op for
    /// first siblings, which have nothing above to indent under.
    fn indent_selected(&mut self, db: &Db) -> Result<(), engine::Error> {
        let Some(task_id) = self.selected_task_id() else {
            return Ok(());
        };
        let Some(new_parent) = tree::indent_new_parent(&self.tasks, task_id) else {
            return Ok(());
        };
        db.reparent(
            task_id,
            engine::Placement::Tail {
                parent: Some(new_parent),
            },
        )?;
        // Without expanding the new parent the task would vanish from view.
        self.expanded.insert(new_parent);
        self.reload(db)?;
        self.select_task(task_id);
        Ok(())
    }

    /// Moves the selected task up one level, right after its old parent.
    /// A no-op at the root level and directly under the zoom root.
    fn outdent_selected(&mut self, db: &Db) -> Result<(), engine::Error> {
        let Some(task_id) = self.selected_task_id() else {
            return Ok(());
        };
        let Some(target) = tree::outdent_target(&self.tasks, task_id, self.zoom_root) else {
            return Ok(());
        };
        db.reparent(task_id, target)?;
        self.reload(db)?;
        self.select_task(task_id);
        Ok(())
    }

    /// Brings `task_id` into view and puts the cursor on it: the task may
    /// sit under collapsed ancestors, outside the zoom, or off-cursor. So
    /// the ancestors are expanded and the zoom dropped unless it contains
    /// the task. Shared by undo/redo and the search-result jump.
    fn reveal_task(&mut self, task_id: i64) {
        let ancestors = tree::ancestors_of(&self.tasks, task_id);
        for &ancestor in &ancestors {
            self.expanded.insert(ancestor);
        }
        if let Some(zoom) = self.zoom_root
            && !ancestors.contains(&zoom)
        {
            self.zoom_root = None;
        }
        self.rebuild_rows();
        self.select_task(task_id);
    }

    /// Runs undo or redo and then makes the result visible (reveal_task),
    /// where a successful undo would otherwise look like nothing happened,
    /// and names the change in the status line.
    fn apply_history(&mut self, db: &Db, kind: History) -> Result<(), engine::Error> {
        let outcome = match kind {
            History::Undo => db.undo()?,
            History::Redo => db.redo()?,
        };
        let Some(outcome) = outcome else {
            self.status_line = Some(kind.empty_message().to_string());
            return Ok(());
        };
        // Status edits are undoable too, so both loaded data sets may be
        // stale now.
        self.reload_statuses(db)?;
        self.tasks = db.list_all()?;
        // Tasks the replay removed (e.g. undoing a create) cannot be shown;
        // only the surviving ones steer the view.
        let surviving: Vec<i64> = outcome
            .affected_task_ids
            .iter()
            .copied()
            .filter(|id| self.tasks.iter().any(|task| task.id == *id))
            .collect();
        for &id in &surviving {
            for ancestor in tree::ancestors_of(&self.tasks, id) {
                self.expanded.insert(ancestor);
            }
        }
        match surviving.first() {
            Some(&first) => self.reveal_task(first),
            None => self.rebuild_rows(),
        }
        self.status_line = Some(kind.done_message(&outcome));
        Ok(())
    }

    /// Opens the query view with an empty search, i.e. everything under the
    /// current filter, ready for incremental typing.
    fn open_query(&mut self, db: &Db) -> Result<(), engine::Error> {
        let mut state = query_view::QueryState::new();
        self.run_search(db, &mut state)?;
        self.mode = Mode::Query(state);
        Ok(())
    }

    /// Re-runs the search for the view's current text/sort and the shared
    /// filter, keeping the selection on an existing result.
    fn run_search(&self, db: &Db, state: &mut query_view::QueryState) -> Result<(), engine::Error> {
        state.results = db.search(&state.query(self.filter), &Self::today())?;
        state.clamp_selection();
        Ok(())
    }

    /// Handles one key inside the query view. Returns whether the view
    /// stays open. Tasks are never edited from here: the view is read-only
    /// (yanking only fills the in-memory register), and unbound keys fall
    /// through to nothing.
    fn handle_query_key(
        &mut self,
        db: &Db,
        state: &mut query_view::QueryState,
        key: key::Key,
    ) -> Result<bool, engine::Error> {
        match state.focus {
            query_view::Focus::Edit => {
                // The editor consumes itself on every key, so take it out;
                // every branch below decides the next state explicitly.
                let editor = std::mem::replace(&mut state.editor, input::Editor::new());
                match editor.handle_key(key) {
                    input::EditResult::Continue(editor) => {
                        state.editor = editor;
                        // Searching on every keystroke is what makes the
                        // search incremental.
                        self.run_search(db, state)?;
                    }
                    input::EditResult::Submitted(text) => {
                        // The text stays in the editor so `/` can reopen the
                        // edit with it prefilled.
                        state.editor = input::Editor::with_text(&text);
                        state.focus = query_view::Focus::Browse;
                    }
                    input::EditResult::Cancelled => return Ok(false),
                }
            }
            query_view::Focus::Browse => {
                if let Some(command) =
                    self.dispatcher
                        .key(&self.keymap, command::Context::Query, key)
                {
                    match command {
                        id::QUERY_NEXT => {
                            if state.selected + 1 < state.results.len() {
                                state.selected += 1;
                            }
                        }
                        id::QUERY_PREV => state.selected = state.selected.saturating_sub(1),
                        id::QUERY_FIRST => state.selected = 0,
                        id::QUERY_LAST => state.selected = state.results.len().saturating_sub(1),
                        id::QUERY_HALF_PAGE_DOWN => {
                            state.selected = (state.selected + half_page_step(self.popup_height))
                                .min(state.results.len().saturating_sub(1));
                        }
                        id::QUERY_HALF_PAGE_UP => {
                            state.selected = state
                                .selected
                                .saturating_sub(half_page_step(self.popup_height));
                        }
                        id::QUERY_EDIT => {
                            // Rebuilt so the cursor lands at the end of the
                            // preserved text.
                            state.editor = input::Editor::with_text(state.editor.text());
                            state.focus = query_view::Focus::Edit;
                        }
                        id::QUERY_SORT => state.focus = query_view::Focus::SortMenu,
                        id::VIEW_FILTER => state.focus = query_view::Focus::FilterMenu,
                        id::QUERY_CLOSE => return Ok(false),
                        id::TASK_YANK => {
                            if let Some(task) = state.results.get(state.selected) {
                                self.yank(db, task.id)?;
                            }
                        }
                        id::QUERY_JUMP => {
                            if let Some(task) = state.results.get(state.selected) {
                                self.reveal_task(task.id);
                                return Ok(false);
                            }
                        }
                        _ => {}
                    }
                }
            }
            query_view::Focus::SortMenu => match key {
                key::Key::Esc => state.focus = query_view::Focus::Browse,
                key::Key::Char(c) => {
                    if let Some(sort) = query_view::sort_from_key(c) {
                        state.sort = sort;
                        state.focus = query_view::Focus::Browse;
                        self.run_search(db, state)?;
                    }
                }
                _ => {}
            },
            query_view::Focus::FilterMenu => match key {
                key::Key::Esc => state.focus = query_view::Focus::Browse,
                key::Key::Char(c) => {
                    if let Some(filter) = query_view::filter_from_key(&self.statuses, c) {
                        self.filter = filter;
                        state.focus = query_view::Focus::Browse;
                        self.run_search(db, state)?;
                        // The filter is shared with the tree view, which
                        // must reflect it once the query view closes.
                        self.rebuild_rows();
                    }
                }
                _ => {}
            },
        }
        Ok(true)
    }

    /// Handles one key inside the help view. Returns whether the view stays
    /// open. Pure view logic: nothing here touches the database.
    fn handle_help_key(&mut self, state: &mut help::HelpState, key: key::Key) -> bool {
        match state.focus {
            help::Focus::Edit => {
                // The editor consumes itself on every key, so take it out;
                // every branch below decides the next state explicitly.
                let editor = std::mem::replace(&mut state.editor, input::Editor::new());
                match editor.handle_key(key) {
                    input::EditResult::Continue(editor) => {
                        state.editor = editor;
                        // Every keystroke re-filters the list, so a kept
                        // offset could point past the shrunken list's end.
                        state.scroll = 0;
                    }
                    input::EditResult::Submitted(text) => {
                        // The text stays in the editor so `/` can reopen the
                        // filter with it prefilled, and browsing stays on
                        // the filtered list.
                        state.editor = input::Editor::with_text(&text);
                        state.focus = help::Focus::Browse;
                    }
                    input::EditResult::Cancelled => return false,
                }
            }
            help::Focus::Browse => {
                if let Some(command) =
                    self.dispatcher
                        .key(&self.keymap, command::Context::Help, key)
                {
                    let last = self.help_line_count(state).saturating_sub(1);
                    match command {
                        id::HELP_NEXT => state.scroll = (state.scroll + 1).min(last),
                        id::HELP_PREV => state.scroll = state.scroll.saturating_sub(1),
                        id::HELP_FIRST => state.scroll = 0,
                        id::HELP_LAST => state.scroll = last,
                        id::HELP_HALF_PAGE_DOWN => {
                            state.scroll =
                                (state.scroll + half_page_step(self.popup_height)).min(last);
                        }
                        id::HELP_HALF_PAGE_UP => {
                            state.scroll = state
                                .scroll
                                .saturating_sub(half_page_step(self.popup_height));
                        }
                        id::HELP_FILTER => {
                            // Rebuilt so the cursor lands at the end of the
                            // preserved text.
                            state.editor = input::Editor::with_text(state.editor.text());
                            state.focus = help::Focus::Edit;
                        }
                        id::HELP_CLOSE => return false,
                        _ => {}
                    }
                }
            }
        }
        true
    }

    /// How many lines the help view currently shows under its filter;
    /// bounds the scroll offset.
    fn help_line_count(&self, state: &help::HelpState) -> usize {
        help::filter_lines(
            help::lines(command::COMMANDS, &self.keymap),
            state.editor.text(),
        )
        .len()
    }

    /// Deletes on `d`: a childless task goes instantly — undo covers
    /// mistakes, so a prompt would only cost tempo. Only a subtree, whose
    /// size is not visible at a glance, warrants a confirmation.
    fn request_delete(&mut self, db: &Db) -> Result<(), engine::Error> {
        let Some(row) = self.rows.get(self.selected) else {
            return Ok(());
        };
        let task = &self.tasks[row.task_index];
        let task_id = task.id;
        let count = db.count_subtree(task_id)?;
        if count == 1 {
            let title = task.title.clone();
            self.delete_and_reselect(db, task_id)?;
            self.status_line = Some(format!("deleted \"{title}\" (u to undo)"));
        } else {
            self.status_line = Some(format!("delete {count} task(s)? (y/n)"));
            self.mode = Mode::ConfirmDelete { task_id, count };
        }
        Ok(())
    }

    /// Deletes the subtree and moves the cursor to the nearest surviving
    /// neighbour: next sibling, else previous sibling, else parent.
    fn delete_and_reselect(&mut self, db: &Db, task_id: i64) -> Result<(), engine::Error> {
        // Computed from the pre-delete snapshot; after the reload the
        // deleted task's neighbours are gone from `rows`.
        let fallback = tree::selection_after_delete(&self.tasks, task_id);
        db.delete_subtree(task_id)?;
        self.reload(db)?;
        if let Some(target) = fallback {
            self.select_task(target);
        }
        Ok(())
    }

    /// Moves the selected task's status one step through the display order,
    /// wrapping at both ends, then reloads to reflect the change.
    fn cycle_status(
        &mut self,
        db: &Db,
        direction: status_cycle::Direction,
    ) -> Result<(), engine::Error> {
        let Some(row) = self.rows.get(self.selected) else {
            return Ok(());
        };
        let task = &self.tasks[row.task_index];
        let Some(status_id) =
            status_cycle::adjacent_status_id(&self.statuses, task.status_id, direction)
        else {
            return Ok(());
        };
        let task_id = task.id;
        db.set_status(task_id, status_id)?;
        self.reload(db)?;
        self.select_task(task_id);
        Ok(())
    }

    /// Opens the status-management modal. Its edits form an undo
    /// sub-session: fine-grained undo/redo while it is open, folded into a
    /// single outer step when it closes.
    fn open_status_manage(&mut self, db: &Db) -> Result<(), engine::Error> {
        // Statuses can never be empty (the last row is undeletable), but an
        // empty table would leave the cursor nowhere to sit.
        if self.statuses.is_empty() {
            return Ok(());
        }
        db.begin_undo_scope()?;
        self.mode = Mode::StatusManage(status_manage::ManageState::new());
        Ok(())
    }

    /// Undo or redo inside the status modal. Edits here only touch
    /// statuses, so making the change visible is just reloading the table —
    /// and keeping the cursor on a row that still exists.
    fn apply_manage_history(
        &mut self,
        db: &Db,
        state: &mut status_manage::ManageState,
        kind: History,
    ) -> Result<(), engine::Error> {
        let outcome = match kind {
            History::Undo => db.undo()?,
            History::Redo => db.redo()?,
        };
        let Some(outcome) = outcome else {
            self.status_line = Some(kind.empty_message().to_string());
            return Ok(());
        };
        self.reload_statuses(db)?;
        state.clamp_row(self.statuses.len());
        self.status_line = Some(kind.done_message(&outcome));
        Ok(())
    }

    /// Handles one key inside the status-management modal. Returns whether
    /// the modal stays open.
    fn handle_manage_key(
        &mut self,
        db: &Db,
        state: &mut status_manage::ManageState,
        key: key::Key,
    ) -> Result<bool, engine::Error> {
        // An active capture consumes the state; every branch below decides
        // the next editing state explicitly.
        match std::mem::take(&mut state.editing) {
            status_manage::Editing::None => {
                if let Some(command) =
                    self.dispatcher
                        .key(&self.keymap, command::Context::StatusManage, key)
                {
                    return self.run_manage_command(db, state, command);
                }
            }
            status_manage::Editing::Cell(editor) => match editor.handle_key(key) {
                input::EditResult::Continue(editor) => {
                    state.editing = status_manage::Editing::Cell(editor)
                }
                input::EditResult::Submitted(text) => {
                    self.submit_cell_edit(db, state, text.trim())?
                }
                input::EditResult::Cancelled => {}
            },
            status_manage::Editing::NewStatus(editor) => match editor.handle_key(key) {
                input::EditResult::Continue(editor) => {
                    state.editing = status_manage::Editing::NewStatus(editor)
                }
                input::EditResult::Submitted(text) => {
                    let label = text.trim();
                    // A blank label is treated as a cancel, like elsewhere.
                    if !label.is_empty() {
                        self.submit_new_status(db, state, label)?;
                    }
                }
                input::EditResult::Cancelled => {}
            },
            status_manage::Editing::KeyCapture => match key {
                key::Key::Esc => {}
                key::Key::Char(c) => {
                    let status = &self.statuses[state.row];
                    if status_manage::key_taken(&self.statuses, c, status.id) {
                        self.status_line =
                            Some(format!("key `{c}` is already used by another status"));
                    } else {
                        db.update_status_key(status.id, c)?;
                        self.reload_statuses(db)?;
                    }
                }
                // Non-character keys cannot be a status key; keep waiting.
                _ => state.editing = status_manage::Editing::KeyCapture,
            },
        }
        Ok(true)
    }

    /// Runs a dispatched modal command. Returns whether the modal stays
    /// open.
    fn run_manage_command(
        &mut self,
        db: &Db,
        state: &mut status_manage::ManageState,
        command: command::CommandId,
    ) -> Result<bool, engine::Error> {
        match command {
            id::MANAGE_CLOSE => {
                // Whatever survived the session's own undo becomes one
                // atomic step in the tree-level history.
                db.end_undo_scope("edit statuses")?;
                return Ok(false);
            }
            id::MANAGE_UNDO => self.apply_manage_history(db, state, History::Undo)?,
            id::MANAGE_REDO => self.apply_manage_history(db, state, History::Redo)?,
            id::MANAGE_ROW_NEXT => state.move_down(self.statuses.len()),
            id::MANAGE_ROW_PREV => state.move_up(),
            id::MANAGE_COL_PREV => state.col = state.col.left(),
            id::MANAGE_COL_NEXT => state.col = state.col.right(),
            id::MANAGE_EDIT => {
                let status = &self.statuses[state.row];
                match state.col {
                    status_manage::Column::Label => {
                        state.editing =
                            status_manage::Editing::Cell(input::Editor::with_text(&status.label))
                    }
                    status_manage::Column::Color => {
                        state.editing =
                            status_manage::Editing::Cell(input::Editor::with_text(&status.color))
                    }
                    // Three fixed variants make a toggle faster than any
                    // input prompt.
                    status_manage::Column::Kind => {
                        let next = status_manage::toggle_kind(status.kind);
                        db.update_status_kind(status.id, next)?;
                        self.reload_statuses(db)?;
                    }
                    status_manage::Column::Key => {
                        state.editing = status_manage::Editing::KeyCapture
                    }
                }
            }
            id::MANAGE_ADD => {
                // Refuse up front: without a free key the new status could
                // never be reached from the status-select menu.
                if status_manage::free_key(&self.statuses).is_some() {
                    state.editing = status_manage::Editing::NewStatus(input::Editor::new());
                } else {
                    self.status_line =
                        Some("cannot add a status: every key a-z is already in use".to_string());
                }
            }
            id::MANAGE_DELETE => match db.delete_status(self.statuses[state.row].id) {
                Ok(()) => {
                    self.reload_statuses(db)?;
                    state.clamp_row(self.statuses.len());
                }
                // Refusals are user-visible outcomes, not failures: show why
                // and keep the modal open.
                Err(engine::Error::StatusInUse { count }) => {
                    self.status_line =
                        Some(format!("cannot delete: {count} task(s) use this status"));
                }
                Err(engine::Error::CannotDeleteLastStatus) => {
                    self.status_line = Some("cannot delete the last status".to_string());
                }
                Err(engine::Error::CannotDeleteDefaultStatus) => {
                    self.status_line = Some("cannot delete the default status".to_string());
                }
                Err(other) => return Err(other),
            },
            id::MANAGE_MOVE_DOWN => self.move_status_row(db, state, engine::StatusMove::Down)?,
            id::MANAGE_MOVE_UP => self.move_status_row(db, state, engine::StatusMove::Up)?,
            id::MANAGE_SET_DEFAULT => {
                db.set_default_status(self.statuses[state.row].id)?;
                self.reload_statuses(db)?;
            }
            _ => {}
        }
        Ok(true)
    }

    fn submit_cell_edit(
        &mut self,
        db: &Db,
        state: &status_manage::ManageState,
        text: &str,
    ) -> Result<(), engine::Error> {
        // A blank value is treated as a cancel, like elsewhere.
        if text.is_empty() {
            return Ok(());
        }
        let id = self.statuses[state.row].id;
        match state.col {
            status_manage::Column::Label => db.update_status_label(id, text)?,
            status_manage::Column::Color => {
                // Unknown specs are stored anyway (they only degrade to the
                // default color at render time), but warn about the typo.
                db.update_status_color(id, text)?;
                if color::parse_color(text) == ratatui::style::Color::Reset {
                    self.status_line = Some(format!(
                        "unknown color `{text}` (expected a name or #rrggbb); \
                         it will render as the terminal default"
                    ));
                }
            }
            // Kind and key cells never open a text edit.
            _ => {}
        }
        self.reload_statuses(db)
    }

    fn submit_new_status(
        &mut self,
        db: &Db,
        state: &mut status_manage::ManageState,
        label: &str,
    ) -> Result<(), engine::Error> {
        let Some(key) = status_manage::free_key(&self.statuses) else {
            // Guarded when the input opened; only reachable if the statuses
            // changed underneath, so just report it.
            self.status_line =
                Some("cannot add a status: every key a-z is already in use".to_string());
            return Ok(());
        };
        let created = db.create_status(label, engine::StatusKind::Open, "gray", key)?;
        self.reload_statuses(db)?;
        // Land on the new row so follow-up edits (kind, color) are a single
        // keystroke away.
        state.row = self
            .statuses
            .iter()
            .position(|s| s.id == created.id)
            .unwrap_or(0);
        state.col = status_manage::Column::Label;
        Ok(())
    }

    fn move_status_row(
        &mut self,
        db: &Db,
        state: &mut status_manage::ManageState,
        direction: engine::StatusMove,
    ) -> Result<(), engine::Error> {
        let id = self.statuses[state.row].id;
        db.move_status(id, direction)?;
        self.reload_statuses(db)?;
        // The cursor follows the status it was on, not the table position.
        if let Some(position) = self.statuses.iter().position(|s| s.id == id) {
            state.row = position;
        }
        Ok(())
    }

    /// Re-reads the status list and the default after any status edit, so
    /// the table, the tree rows and new-task creation all see the change.
    fn reload_statuses(&mut self, db: &Db) -> Result<(), engine::Error> {
        self.statuses = db.list_statuses()?;
        self.default_status_id = db.default_status_id()?;
        self.rollup = engine::Rollup::compute(&self.tasks, &self.statuses);
        Ok(())
    }

    fn submit(&mut self, db: &Db, action: InputAction, text: &str) -> Result<(), engine::Error> {
        let trimmed = text.trim();
        match action {
            // An empty input is treated as a cancel; a blank title would
            // only produce noise to clean up.
            InputAction::Create(_) | InputAction::Rename(_) if trimmed.is_empty() => {}
            InputAction::Create(target) => {
                let task = db.create_task(target, trimmed, Some(self.default_status_id))?;
                self.show_new_task(db, task.id)?;
            }
            InputAction::Rename(id) => {
                db.rename_task(id, trimmed)?;
                self.reload(db)?;
                // Reloading rebuilds the rows; put the cursor back on the
                // task that was just renamed.
                self.select_task(id);
            }
            InputAction::SetDue(task_id) => {
                // For a due date, confirming an empty input means "no due
                // date" rather than cancel; Esc is the cancel gesture.
                let due = (!trimmed.is_empty()).then_some(trimmed);
                match db.set_due(task_id, due) {
                    Ok(()) => {
                        self.reload(db)?;
                        self.select_task(task_id);
                    }
                    // A typo should not throw the whole input away: report
                    // it and reopen the editor with the text preserved.
                    Err(err @ engine::Error::InvalidDate(_)) => {
                        self.status_line = Some(err.to_string());
                        self.mode = Mode::Input {
                            editor: input::Editor::with_text(text),
                            action: InputAction::SetDue(task_id),
                        };
                    }
                    Err(other) => return Err(other),
                }
            }
        }
        Ok(())
    }

    fn run_command(&mut self, command: command::CommandId) {
        match command {
            id::QUIT => self.should_quit = true,
            id::SELECT_NEXT => {
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                }
            }
            id::SELECT_PREV => self.selected = self.selected.saturating_sub(1),
            id::SELECT_FIRST => self.selected = 0,
            id::SELECT_LAST => self.selected = self.rows.len().saturating_sub(1),
            id::HALF_PAGE_DOWN => {
                self.selected = (self.selected + half_page_step(self.list_height))
                    .min(self.rows.len().saturating_sub(1));
            }
            id::HALF_PAGE_UP => {
                self.selected = self
                    .selected
                    .saturating_sub(half_page_step(self.list_height));
            }
            // Depth 0 means the parent is the zoom root or nothing at all;
            // either way there is no parent row to land on.
            id::SELECT_PARENT => {
                if let Some(row) = self.rows.get(self.selected)
                    && row.depth > 0
                    && let Some(parent_id) = self.tasks[row.task_index].parent_id
                {
                    self.expanded.remove(&parent_id);
                    self.rebuild_rows();
                    self.select_task(parent_id);
                }
            }
            id::SELECT_FIRST_CHILD => {
                if let Some(row) = self.rows.get(self.selected)
                    && row.has_children
                {
                    let depth = row.depth;
                    self.expanded.insert(self.tasks[row.task_index].id);
                    self.rebuild_rows();
                    // An active filter can hide every child even though
                    // has_children is set, so only move onto a real child.
                    if let Some(next) = self.rows.get(self.selected + 1)
                        && next.depth == depth + 1
                    {
                        self.selected += 1;
                    }
                }
            }
            id::CREATE_TASK => {
                self.mode = Mode::Input {
                    editor: input::Editor::new(),
                    action: InputAction::Create(self.sibling_target()),
                }
            }
            id::CREATE_CHILD => {
                self.mode = Mode::Input {
                    editor: input::Editor::new(),
                    action: InputAction::Create(self.child_target()),
                }
            }
            id::RENAME_TASK => {
                if let Some(row) = self.rows.get(self.selected) {
                    let task = &self.tasks[row.task_index];
                    self.mode = Mode::Input {
                        editor: input::Editor::with_text(&task.title),
                        action: InputAction::Rename(task.id),
                    };
                }
            }
            id::SET_STATUS => {
                if let Some(row) = self.rows.get(self.selected) {
                    self.mode = Mode::StatusSelect {
                        task_id: self.tasks[row.task_index].id,
                    };
                }
            }
            id::SET_DUE => {
                if let Some(row) = self.rows.get(self.selected) {
                    let task = &self.tasks[row.task_index];
                    let cursor = task
                        .due
                        .as_deref()
                        .and_then(|due| chrono::NaiveDate::parse_from_str(due, "%Y-%m-%d").ok())
                        .unwrap_or_else(Self::today_date);
                    self.mode = Mode::DueSelect {
                        task_id: task.id,
                        state: calendar::CalendarState::new(cursor),
                    };
                }
            }
            id::EDIT_NOTE => {
                if let Some(row) = self.rows.get(self.selected) {
                    self.pending_note_edit = Some(self.tasks[row.task_index].id);
                }
            }
            id::ZOOM_IN => {
                if let Some(row) = self.rows.get(self.selected) {
                    self.zoom_root = Some(self.tasks[row.task_index].id);
                    self.rebuild_rows();
                    self.selected = 0;
                }
            }
            id::ZOOM_OUT => {
                if let Some(old_root) = self.zoom_root {
                    self.zoom_root = self
                        .tasks
                        .iter()
                        .find(|task| task.id == old_root)
                        .and_then(|task| task.parent_id);
                    self.rebuild_rows();
                    // Landing back on the subtree we just left keeps the
                    // cursor where the user's attention is.
                    self.select_task(old_root);
                }
            }
            id::VIEW_FILTER => self.mode = Mode::FilterSelect,
            id::HELP => self.mode = Mode::Help(help::HelpState::new()),
            // The binding stays active while the footer is hidden, so the
            // same key brings it back.
            id::TOGGLE_FOOTER => self.show_footer = !self.show_footer,
            id::TOGGLE_EXPAND => {
                if let Some(row) = self.rows.get(self.selected)
                    && row.has_children
                {
                    let id = self.tasks[row.task_index].id;
                    if !self.expanded.remove(&id) {
                        self.expanded.insert(id);
                    }
                    self.rebuild_rows();
                }
            }
            _ => {}
        }
    }
}

/// How often the TUI checks whether another process changed the database.
const EXTERNAL_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether it is time to check for external changes again. Checked on
/// every loop turn, not only when no key arrives, so that held-down keys
/// cannot postpone it.
fn external_check_due(last_check: std::time::Instant, now: std::time::Instant) -> bool {
    now.duration_since(last_check) >= EXTERNAL_CHECK_INTERVAL
}

/// A one-line description of an engine error for the status line. A
/// sqlite failure's own text ("database is locked") says more than the
/// wrapper's "sqlite error".
fn error_message(err: &engine::Error) -> String {
    match err {
        engine::Error::Sqlite(_) => err
            .source()
            .map_or_else(|| err.to_string(), |source| source.to_string()),
        _ => err.to_string(),
    }
}

fn run(
    terminal: &mut ratatui::DefaultTerminal,
    db: &Db,
    config: config::Config,
) -> Result<(), Box<dyn Error>> {
    let mut app = App::new(db.list_all()?, db.list_statuses()?, db.default_status_id()?);
    app.keymap = config.keymap;
    app.show_footer = config.footer;
    app.week_start = config.week_start;
    app.show_task_ids = config.show_task_ids;
    // Shadowed bindings are legal but surprising (the longer sequence can
    // never fire), so say so once at startup.
    let warnings = app.keymap.shadow_warnings();
    if !warnings.is_empty() {
        app.status_line = Some(warnings.join("; "));
    }
    let mut seen_version = db.data_version()?;
    let mut last_check = std::time::Instant::now();
    while !app.should_quit {
        terminal.draw(|frame| draw(frame, &mut app))?;
        // Waiting at most one check interval keeps external changes showing
        // up while no key is pressed.
        if event::poll(EXTERNAL_CHECK_INTERVAL)?
            && let event::Event::Key(key_event) = event::read()?
            && key_event.kind == event::KeyEventKind::Press
            && let Some(key) = key_from_event(&key_event)
        {
            app.handle_key_safely(db, key)?;
        }
        // Handled here rather than in handle_key because the editor session
        // needs the terminal, which only this loop owns. The editor can take
        // minutes, so external changes are checked right after it.
        let mut check_now = false;
        if let Some(task_id) = app.pending_note_edit.take() {
            edit_note(terminal, db, &mut app, task_id)?;
            check_now = true;
        }
        let now = std::time::Instant::now();
        if check_now || external_check_due(last_check, now) {
            last_check = now;
            let version = db.data_version()?;
            if version != seen_version {
                seen_version = version;
                let reloaded = app.reload_external(db);
                app.recover(db, reloaded)?;
            }
        }
    }
    Ok(())
}

/// Runs the selected task's note through the external editor and stores the
/// result. An unchanged note is not written back, so no empty undo step is
/// recorded.
fn edit_note(
    terminal: &mut ratatui::DefaultTerminal,
    db: &Db,
    app: &mut App,
    task_id: i64,
) -> Result<(), Box<dyn Error>> {
    let Some(original) = app
        .tasks
        .iter()
        .find(|task| task.id == task_id)
        .map(|task| task.note.clone())
    else {
        return Ok(());
    };
    match external_editor::edit_in_editor(terminal, &original)? {
        external_editor::EditOutcome::Changed(text) => {
            let stored = app.store_edited_note(db, task_id, &text, &std::env::temp_dir());
            app.recover(db, stored)?;
        }
        external_editor::EditOutcome::Unchanged => {
            app.status_line = Some("note unchanged".to_string());
        }
        external_editor::EditOutcome::Aborted => {
            app.status_line = Some("note edit discarded (editor exited with an error)".to_string());
        }
    }
    Ok(())
}

/// Share of the screen a modal popup covers, matching the proportions of
/// typical editor pickers.
const POPUP_WIDTH_PCT: u16 = 80;
const POPUP_HEIGHT_PCT: u16 = 80;

/// Rows one Ctrl-d/Ctrl-u jump covers: half the visible list, vim-style.
/// At least one row, so the keys work even before the first draw sizes
/// the list.
fn half_page_step(visible_height: usize) -> usize {
    (visible_height / 2).max(1)
}

fn draw(frame: &mut ratatui::Frame, app: &mut App) {
    // The one clock read for rendering: every overdue check compares
    // against this local date.
    let today = App::today();
    // The line above the footer doubles as the text input and the
    // menu candidate lists. The modal views carry their own prompt row
    // inside the popup instead.
    let input_height = match app.mode {
        // The delete prompt lives in the status line, not the input line.
        Mode::Tree
        | Mode::ConfirmDelete { .. }
        | Mode::StatusManage(_)
        | Mode::Help(_)
        | Mode::DueSelect { .. } => 0,
        Mode::Input { .. } | Mode::StatusSelect { .. } | Mode::FilterSelect => 1,
        Mode::Query(ref state) => match state.focus {
            // One-key menus stay on the screen-bottom line, where they are
            // in every other mode.
            query_view::Focus::SortMenu | query_view::Focus::FilterMenu => 1,
            query_view::Focus::Edit | query_view::Focus::Browse => 0,
        },
    };
    // The tree is the base layer even under a popup, so its context line
    // stays meaningful.
    let header_text = render::tree_header(
        app.zoom_root.map(|id| tree::breadcrumb(&app.tasks, id)),
        app.filter,
        &app.statuses,
    );
    let header_height = if header_text.is_some() { 1 } else { 0 };
    let message_height = if app.status_line.is_some() { 1 } else { 0 };
    // A popup covers the middle of the screen, so a task detail pane under
    // it would only compete with the modal for attention.
    let pane_budget =
        (frame.area().height as usize / 3).clamp(NOTE_PANE_MIN_LINES, NOTE_PANE_MAX_LINES);
    let note_lines = if is_modal(&app.mode) {
        Vec::new()
    } else {
        app.rows
            .get(app.selected)
            .map(|row| note::pane_lines(&app.tasks[row.task_index].note, pane_budget))
            .unwrap_or_default()
    };
    // +1 for the pane's own "note" header line.
    let note_height = if note_lines.is_empty() {
        0
    } else {
        note_lines.len() as u16 + 1
    };
    let [
        header_area,
        list_area,
        input_area,
        message_area,
        note_area,
        footer_area,
    ] = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(0),
        Constraint::Length(input_height),
        Constraint::Length(message_height),
        Constraint::Length(note_height),
        // Hiding the footer frees its line for the list.
        Constraint::Length(if app.show_footer { 1 } else { 0 }),
    ])
    .areas(frame.area());
    // Remembered for the half-page jump commands, which need to know how
    // many rows the list showed.
    app.list_height = list_area.height as usize;

    if let Some(text) = &header_text {
        frame.render_widget(
            Paragraph::new(text.as_str()).style(Style::default().add_modifier(Modifier::DIM)),
            header_area,
        );
    }

    let id_width = render::id_width(&app.tasks);
    let list = List::new(app.rows.iter().enumerate().map(|(i, row)| {
        let task = &app.tasks[row.task_index];
        let is_expanded = app.expanded.contains(&task.id);
        let mut line = render::task_line(
            tree::row_prefix(row.depth, row.has_children, is_expanded),
            task,
            &app.statuses,
            &app.rollup,
            &today,
        );
        render::prepend_id_gutter(
            std::slice::from_mut(&mut line),
            app.show_task_ids,
            task.id,
            i == app.selected,
            id_width,
        );
        line
    }))
    .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut list_state = ListState::default();
    if !app.rows.is_empty() {
        list_state.select(Some(app.selected));
    }
    frame.render_stateful_widget(list, list_area, &mut list_state);

    if is_modal(&app.mode) {
        // Remembered for the half-page jump commands of the popup views.
        app.popup_height = draw_popup(frame, app, &today);
    }
    if let Mode::DueSelect { task_id, state } = &app.mode {
        draw_calendar(frame, app, *task_id, state);
    }

    if let Mode::Input { editor, action } = &app.mode {
        frame.render_widget(
            Paragraph::new(input_line(action.prompt(), editor)),
            input_area,
        );
    }
    if let Mode::StatusSelect { .. } = &app.mode {
        frame.render_widget(
            Paragraph::new(render::status_menu_line(
                &app.statuses,
                app.keymap
                    .binding_for(command::Context::StatusSelect, id::STATUS_CLEAR)
                    .map(keyspec::format_seq)
                    .as_deref(),
            )),
            input_area,
        );
    }
    if let Mode::FilterSelect = &app.mode {
        frame.render_widget(
            Paragraph::new(render::filter_menu_line(&app.statuses)),
            input_area,
        );
    }
    if let Mode::Query(state) = &app.mode {
        match state.focus {
            query_view::Focus::SortMenu => {
                frame.render_widget(Paragraph::new(render::sort_menu_line()), input_area);
            }
            query_view::Focus::FilterMenu => {
                frame.render_widget(
                    Paragraph::new(render::filter_menu_line(&app.statuses)),
                    input_area,
                );
            }
            query_view::Focus::Edit | query_view::Focus::Browse => {}
        }
    }

    if let Some(message) = &app.status_line {
        frame.render_widget(Paragraph::new(message.as_str()), message_area);
    }

    if !note_lines.is_empty() {
        let mut lines = vec![Line::styled(
            "note",
            Style::default().add_modifier(Modifier::DIM),
        )];
        lines.extend(note_lines.into_iter().map(Line::from));
        frame.render_widget(Paragraph::new(lines), note_area);
    }

    if app.show_footer {
        let hints = footer::footer_line(
            command::COMMANDS,
            &app.keymap,
            app.context(),
            footer_area.width as usize,
        );
        frame.render_widget(
            Paragraph::new(hints).style(Style::default().add_modifier(Modifier::DIM)),
            footer_area,
        );
    }
}

/// Whether the mode is shown as a popup over the task tree.
fn is_modal(mode: &Mode) -> bool {
    matches!(mode, Mode::StatusManage(_) | Mode::Help(_) | Mode::Query(_))
}

/// Blanks the base-layer characters whose second half the popup's left edge
/// covers. A terminal draws such a character in full, so its right half
/// would bleed over the popup border — CJK titles make this the common case.
fn blank_chars_split_by(frame: &mut ratatui::Frame, popup_area: Rect) {
    if popup_area.x == 0 || popup_area.width == 0 {
        return;
    }
    let column = popup_area.x - 1;
    let buffer = frame.buffer_mut();
    for y in popup_area.y..popup_area.bottom() {
        if buffer[(column, y)].symbol().width() > 1 {
            buffer[(column, y)].set_symbol(" ");
        }
    }
}

/// Draws the current modal view as a centered, bordered popup over the task
/// tree: while text is being captured, a prompt row and a divider lead the
/// list.
/// Returns the rows of the popup's list area, which sizes the half-page
/// jumps of the popup views.
fn draw_popup(frame: &mut ratatui::Frame, app: &App, today: &str) -> usize {
    let popup_area = overlay::centered_rect(frame.area(), POPUP_WIDTH_PCT, POPUP_HEIGHT_PCT);
    let block = Block::bordered().title(popup_title(app, popup_area.width));
    let inner = block.inner(popup_area);
    // The tree underneath would otherwise show through the popup.
    frame.render_widget(Clear, popup_area);
    blank_chars_split_by(frame, popup_area);
    frame.render_widget(block, popup_area);

    let prompt = popup_prompt(app);
    let prompt_height = if prompt.is_some() { 1 } else { 0 };
    let row = Constraint::Length(prompt_height);
    let [prompt_area, divider_area, content_area] =
        Layout::vertical([row, row, Constraint::Min(0)]).areas(inner);

    draw_popup_content(frame, app, today, content_area);
    if let Some(prompt) = prompt {
        draw_divider(frame, popup_area, divider_area);
        frame.render_widget(Paragraph::new(prompt), prompt_area);
    }
    content_area.height as usize
}

/// Draws the due-date calendar as a small bordered popup in the middle of
/// the screen, sized to the month instead of the large modal popup. The
/// top edge is placed as if for the tallest month, so paging between
/// months of four, five and six weeks only moves the bottom edge.
fn draw_calendar(
    frame: &mut ratatui::Frame,
    app: &App,
    task_id: i64,
    state: &calendar::CalendarState,
) {
    let due = app
        .tasks
        .iter()
        .find(|task| task.id == task_id)
        .and_then(|task| task.due.as_deref())
        .and_then(|due| chrono::NaiveDate::parse_from_str(due, "%Y-%m-%d").ok());
    let lines = calendar::lines(state, app.week_start, App::today_date(), due);
    let area = frame.area();
    // Two border columns plus one space of padding on each side.
    let width = (calendar::WIDTH + 4).min(area.width);
    // Two border rows around the lines.
    let tallest = (calendar::MAX_LINES + 2).min(area.height);
    let top = (area.height - tallest) / 2;
    let height = (lines.len() as u16 + 2).min(area.height - top);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + top,
        width,
        height,
    };
    let block = Block::bordered().title(" due ");
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let padded = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(2),
        ..inner
    };
    frame.render_widget(Paragraph::new(lines), padded);
}

/// The popup's border title, cut to what the border can show.
fn popup_title(app: &App, popup_width: u16) -> String {
    let text = match &app.mode {
        // The search text, sort and filter belong together and have no
        // other place in the popup, so the whole header goes in the title.
        Mode::Query(state) => {
            query_view::header(state.editor.text(), state.sort, app.filter, &app.statuses)
        }
        // A confirmed help filter has nowhere else to show once the prompt
        // row is gone, and a silently filtered list looks incomplete.
        Mode::Help(state) => match state.editor.text() {
            "" => "help".to_string(),
            filter => format!("help: {filter}"),
        },
        Mode::StatusManage(_) => "manage statuses".to_string(),
        _ => String::new(),
    };
    // Two border corners plus the space padding the title on each side.
    let budget = popup_width.saturating_sub(4) as usize;
    format!(" {} ", overlay::truncate_to_width(&text, budget))
}

/// The popup's prompt line, if the view is currently capturing input. It is
/// drawn above the list in every view: reading order goes from what is
/// typed to what it acts on, like `fzf --reverse`.
fn popup_prompt(app: &App) -> Option<Line<'_>> {
    match &app.mode {
        Mode::Query(state) => {
            (state.focus == query_view::Focus::Edit).then(|| input_line("Search: ", &state.editor))
        }
        Mode::Help(state) => {
            (state.focus == help::Focus::Edit).then(|| input_line("Filter: ", &state.editor))
        }
        Mode::StatusManage(state) => match &state.editing {
            status_manage::Editing::Cell(editor) => {
                let prompt = match state.col {
                    status_manage::Column::Label => "Label: ",
                    status_manage::Column::Color => "Color: ",
                    _ => "Edit: ",
                };
                Some(input_line(prompt, editor))
            }
            status_manage::Editing::NewStatus(editor) => Some(input_line("New status: ", editor)),
            status_manage::Editing::KeyCapture => {
                Some(Line::from("Press a key for this status (Esc cancels)"))
            }
            status_manage::Editing::None => None,
        },
        _ => None,
    }
}

/// Draws the list of the currently open modal view into the popup's inner
/// area, scrolled so the cursor stays visible.
fn draw_popup_content(frame: &mut ratatui::Frame, app: &App, today: &str, area: Rect) {
    let dim = Style::default().add_modifier(Modifier::DIM);
    match &app.mode {
        Mode::StatusManage(state) => {
            let lines = render::manage_table_lines(&app.statuses, state.row, state.col);
            // The cursor row is one below its status because of the table's
            // own header line, which scrolls away with the rows.
            let offset = overlay::scroll_to_show(state.row + 1, area.height as usize);
            frame.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), area);
        }
        Mode::Help(state) => {
            let lines = help::filter_lines(
                help::lines(command::COMMANDS, &app.keymap),
                state.editor.text(),
            );
            let rendered: Vec<Line> = help::display_lines(&lines)
                .into_iter()
                .skip(state.scroll)
                .collect();
            if rendered.is_empty() {
                frame.render_widget(Paragraph::new("no matching bindings").style(dim), area);
            } else {
                frame.render_widget(Paragraph::new(rendered), area);
            }
        }
        Mode::Query(state) => {
            if state.results.is_empty() {
                frame.render_widget(Paragraph::new("no matches").style(dim), area);
            } else {
                let id_width = render::id_width(&app.tasks);
                let items = state.results.iter().enumerate().map(|(i, task)| {
                    let mut lines = query_view::result_item(
                        task,
                        &app.statuses,
                        &app.tasks,
                        &app.rollup,
                        state.editor.text(),
                        today,
                    );
                    render::prepend_id_gutter(
                        &mut lines,
                        app.show_task_ids,
                        task.id,
                        i == state.selected,
                        id_width,
                    );
                    ratatui::text::Text::from(lines)
                });
                let list = List::new(items)
                    .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
                let mut list_state = ListState::default();
                list_state.select(Some(state.selected));
                frame.render_stateful_widget(list, area, &mut list_state);
            }
        }
        _ => {}
    }
}

/// Separates the popup's list from its prompt row, joined to the border so
/// the box does not look broken open.
fn draw_divider(frame: &mut ratatui::Frame, popup_area: Rect, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let line = symbols::line::HORIZONTAL.repeat(area.width as usize);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().add_modifier(Modifier::DIM)),
        area,
    );
    let buffer = frame.buffer_mut();
    buffer[(popup_area.x, area.y)].set_symbol(symbols::line::VERTICAL_RIGHT);
    buffer[(popup_area.right() - 1, area.y)].set_symbol(symbols::line::VERTICAL_LEFT);
}

/// Renders the input field with a block cursor. Highlighting the char at the
/// cursor avoids display-width math for positioning a real terminal cursor.
fn input_line<'a>(prompt: &'a str, editor: &'a input::Editor) -> Line<'a> {
    let (before, after) = editor.text().split_at(editor.cursor());
    let cursor_len = after.chars().next().map_or(0, char::len_utf8);
    let (at_cursor, rest) = after.split_at(cursor_len);
    let cursor_display = if at_cursor.is_empty() { " " } else { at_cursor };
    Line::from(vec![
        Span::raw(prompt),
        Span::raw(before),
        Span::styled(
            cursor_display,
            Style::default().add_modifier(Modifier::REVERSED),
        ),
        Span::raw(rest),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tail(parent: Option<i64>) -> engine::Placement {
        engine::Placement::Tail { parent }
    }

    fn task(id: i64, parent_id: Option<i64>, display_order: i64) -> Task {
        Task {
            id,
            parent_id,
            display_order,
            title: format!("task {id}"),
            status_id: Some(1),
            due: None,
            note: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn default_status(db: &Db) -> i64 {
        db.default_status_id().unwrap()
    }

    /// Builds an App wired to `db`'s statuses, mirroring startup.
    fn app_for(db: &Db, tasks: Vec<Task>) -> App {
        App::new(
            tasks,
            db.list_statuses().unwrap(),
            db.default_status_id().unwrap(),
        )
    }

    /// Builds an App over plain task fixtures; statuses come from a fresh
    /// seeded database because they always originate there.
    fn test_app(tasks: Vec<Task>) -> App {
        app_for(&Db::open_in_memory("test").unwrap(), tasks)
    }

    fn selected_id(app: &App) -> Option<i64> {
        app.rows
            .get(app.selected)
            .map(|row| app.tasks[row.task_index].id)
    }

    /// The TUI's handle and a second handle (as an MCP server would hold)
    /// on one file database.
    fn shared_db() -> (tempfile::TempDir, Db, Db) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "tui").unwrap();
        let other = Db::open(&path, "mcp:test").unwrap();
        (dir, db, other)
    }

    // Tests the timing of external-change checks.
    // Given: a last check at some instant
    // When: asking just under and exactly at the check interval later
    // Then: the check is not due yet, then due
    #[test]
    fn external_check_is_due_after_the_interval() {
        let last = std::time::Instant::now();
        let just_under = EXTERNAL_CHECK_INTERVAL - std::time::Duration::from_millis(1);

        assert!(!external_check_due(last, last + just_under));
        assert!(external_check_due(last, last + EXTERNAL_CHECK_INTERVAL));
    }

    // Tests that submitting a rename for a task another process deleted
    // is reported instead of ending the program.
    // Given: the TUI renaming "t", which another handle then deletes
    // When: the new title is submitted
    // Then: handling succeeds, an error message is shown, and the TUI is
    //       back in the tree without the task
    #[test]
    fn rename_of_a_task_deleted_elsewhere_is_reported() {
        let (_dir, db, other) = shared_db();
        let t = db
            .create_task(tail(None), "t", Some(db.default_status_id().unwrap()))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::RENAME_TASK);
        other.delete_subtree(t.id).unwrap();

        let result = app.handle_key_safely(&db, key::Key::Enter);

        assert!(result.is_ok(), "got {result:?}");
        assert!(matches!(app.mode, Mode::Tree));
        assert!(app.tasks.is_empty());
        assert!(
            app.status_line
                .as_deref()
                .unwrap_or("")
                .starts_with("error: "),
            "got {:?}",
            app.status_line
        );
    }

    // Tests an error inside the status editor: the editor and its undo
    // scope must survive, so closing it still works.
    // Given: the status editor open, and another handle then creating a
    //        task (so the newest step is not the TUI's)
    // When: undo is pressed in the editor, then the editor is closed and
    //       opened again
    // Then: the undo is refused with a message while the editor stays
    //       open; closing returns to the tree and reopening works
    #[test]
    fn error_in_status_editor_keeps_it_and_its_scope() {
        let (_dir, db, other) = shared_db();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "S");
        other
            .create_task(tail(None), "x", Some(other.default_status_id().unwrap()))
            .unwrap();

        app.handle_key_safely(&db, key::Key::Char('u')).unwrap();
        let stayed_open = matches!(app.mode, Mode::StatusManage(_));
        let message = app.status_line.clone();
        app.handle_key_safely(&db, key::Key::Char('q')).unwrap();
        let closed = matches!(app.mode, Mode::Tree);
        app.handle_key_safely(&db, key::Key::Char('S')).unwrap();

        assert!(stayed_open);
        assert!(message.unwrap_or_default().starts_with("error: "));
        assert!(closed);
        assert!(matches!(app.mode, Mode::StatusManage(_)));
    }

    // Tests undo after a write the history did not record.
    // Given: a task created through the TUI's handle, then deleted by a
    //        plain sqlite connection
    // When: "u" is pressed twice
    // Then: the first press reports the mismatch, and the second finds
    //       nothing to undo instead of failing again
    #[test]
    fn diverged_history_is_reported_once_then_undo_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "tui").unwrap();
        let t = db
            .create_task(tail(None), "t", Some(db.default_status_id().unwrap()))
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("DELETE FROM tasks WHERE id = ?1", [t.id])
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        app.handle_key_safely(&db, key::Key::Char('u')).unwrap();
        let first = app.status_line.clone().unwrap_or_default();
        app.handle_key_safely(&db, key::Key::Char('u')).unwrap();

        assert!(first.contains("undo history"), "got {first}");
        assert_eq!(app.status_line.as_deref(), Some("nothing to undo"));
    }

    // Tests saving an edited note for a task deleted while the editor was
    // open: the text must not be lost.
    // Given: a task deleted by another handle after its note edit began
    // When: the edited text is stored
    // Then: it is written to a file in the given directory, and the message
    //       names that file
    #[test]
    fn edited_note_of_a_deleted_task_is_kept_in_a_file() {
        let (dir, db, other) = shared_db();
        let t = db
            .create_task(tail(None), "t", Some(db.default_status_id().unwrap()))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        other.delete_subtree(t.id).unwrap();

        app.store_edited_note(&db, t.id, "my notes", dir.path())
            .unwrap();

        let kept = dir.path().join(format!("stask-note-{}.txt", t.id));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "my notes");
        assert!(
            app.status_line
                .as_deref()
                .unwrap_or("")
                .contains(&kept.display().to_string())
        );
    }

    // Tests picking up a task another process created.
    // Given: the TUI showing tasks "a" and "b" with the cursor on "b"
    // When: another handle creates "c", and the TUI reloads external changes
    // Then: "c" is listed and the cursor is still on "b"
    #[test]
    fn reload_external_shows_new_tasks_and_keeps_the_cursor() {
        let (_dir, db, other) = shared_db();
        let status = Some(db.default_status_id().unwrap());
        db.create_task(tail(None), "a", status).unwrap();
        let b = db.create_task(tail(None), "b", status).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b.id);

        other.create_task(tail(None), "c", status).unwrap();
        app.reload_external(&db).unwrap();

        assert_eq!(app.tasks.len(), 3);
        assert_eq!(app.rows.len(), 3);
        assert_eq!(selected_id(&app), Some(b.id));
    }

    // Tests renaming a task another process deletes meanwhile.
    // Given: the TUI in the middle of renaming "t"
    // When: another handle deletes "t", and the TUI reloads
    // Then: the input is closed and a message says the task is gone
    #[test]
    fn reload_external_leaves_input_for_a_deleted_task() {
        let (_dir, db, other) = shared_db();
        let t = db
            .create_task(tail(None), "t", Some(db.default_status_id().unwrap()))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::RENAME_TASK);
        press(&mut app, &db, "x");

        other.delete_subtree(t.id).unwrap();
        app.reload_external(&db).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert!(
            app.status_line.as_deref().unwrap_or("").contains("deleted"),
            "got {:?}",
            app.status_line
        );
    }

    // Tests that an unrelated external change leaves typing alone.
    // Given: the TUI in the middle of renaming "t", with "x" typed
    // When: another handle creates a different task, and the TUI reloads
    // Then: the rename input is still open with the typed text
    #[test]
    fn reload_external_keeps_input_while_its_task_exists() {
        let (_dir, db, other) = shared_db();
        let status = Some(db.default_status_id().unwrap());
        db.create_task(tail(None), "t", status).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::RENAME_TASK);
        press(&mut app, &db, "x");
        let typed = match &app.mode {
            Mode::Input { editor, .. } => editor.text().to_string(),
            _ => panic!("rename input should be open"),
        };

        other.create_task(tail(None), "other", status).unwrap();
        app.reload_external(&db).unwrap();

        match &app.mode {
            Mode::Input { editor, .. } => assert_eq!(editor.text(), typed),
            _ => panic!("rename input should still be open"),
        }
    }

    // Tests that a pending delete counts what it would really delete.
    // Given: the TUI asking to confirm deleting "a" (one task)
    // When: another handle adds a child under "a", and the TUI reloads
    // Then: the prompt now counts two tasks
    #[test]
    fn reload_external_recounts_a_pending_delete() {
        let (_dir, db, other) = shared_db();
        let status = Some(db.default_status_id().unwrap());
        let a = db.create_task(tail(None), "a", status).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.mode = Mode::ConfirmDelete {
            task_id: a.id,
            count: 1,
        };

        other
            .create_task(tail(Some(a.id)), "child", status)
            .unwrap();
        app.reload_external(&db).unwrap();

        assert!(matches!(app.mode, Mode::ConfirmDelete { count: 2, .. }));
    }

    // Tests the vim-style half-page jumps in the task tree.
    // Given: ten root tasks and a last-drawn list height of 6 (half: 3)
    // When: half-page down runs twice, then half-page up once
    // Then: the cursor moves 0 → 3 → 6 → 3, one half page per command
    #[test]
    fn half_page_commands_move_cursor_by_half_the_list_height() {
        let mut app = test_app((1..=10).map(|i| task(i, None, i)).collect());
        app.list_height = 6;

        app.run_command(id::HALF_PAGE_DOWN);
        assert_eq!(app.selected, 3);
        app.run_command(id::HALF_PAGE_DOWN);
        assert_eq!(app.selected, 6);
        app.run_command(id::HALF_PAGE_UP);
        assert_eq!(app.selected, 3);
    }

    // Tests clamping of the half-page jumps at both list ends.
    // Given: three root tasks and a list height of 40, so one half page
    //        (20) overshoots the whole list
    // When: half-page down runs, then half-page up
    // Then: the cursor clamps to the last row, then back to the first
    #[test]
    fn half_page_jumps_clamp_at_the_list_ends() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1), task(3, None, 2)]);
        app.list_height = 40;

        app.run_command(id::HALF_PAGE_DOWN);
        assert_eq!(app.selected, 2);
        app.run_command(id::HALF_PAGE_UP);
        assert_eq!(app.selected, 0);
    }

    // Tests the half-page jump before anything has been drawn.
    // Given: ten root tasks and the initial list height of 0
    // When: half-page down runs
    // Then: the cursor still moves (by the minimum step of one row)
    //       instead of panicking or standing still
    #[test]
    fn half_page_jump_before_first_draw_moves_one_row() {
        let mut app = test_app((1..=10).map(|i| task(i, None, i)).collect());

        app.run_command(id::HALF_PAGE_DOWN);

        assert_eq!(app.selected, 1);
    }

    // Tests the half-page jumps of the query view's result list.
    // Given: ten tasks, the query view opened on the empty search (all
    //        results) and a last-drawn popup height of 6 (half: 3)
    // When: Ctrl-d is pressed, then Ctrl-u
    // Then: the result selection moves to 3 and back to 0
    #[test]
    fn query_half_page_moves_selection_by_half_the_popup_height() {
        let db = Db::open_in_memory("test").unwrap();
        for i in 0..10 {
            db.create_task(tail(None), &format!("t{i}"), Some(default_status(&db)))
                .unwrap();
        }
        let mut app = app_for(&db, db.list_all().unwrap());
        app.popup_height = 6;

        app.handle_key(&db, key::Key::Char('/')).unwrap();
        app.handle_key(&db, key::Key::Enter).unwrap();
        app.handle_key(&db, key::Key::Ctrl('d')).unwrap();

        let Mode::Query(state) = &app.mode else {
            panic!("query view must stay open");
        };
        assert_eq!(state.selected, 3);

        app.handle_key(&db, key::Key::Ctrl('u')).unwrap();
        let Mode::Query(state) = &app.mode else {
            panic!("query view must stay open");
        };
        assert_eq!(state.selected, 0);
    }

    // Tests the half-page jumps of the help list.
    // Given: the help view open and a last-drawn popup height of 6 (half: 3)
    // When: Ctrl-d is pressed, then Ctrl-u
    // Then: the scroll offset moves to 3 and back to 0
    #[test]
    fn help_half_page_scrolls_by_half_the_popup_height() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        app.popup_height = 6;

        app.handle_key(&db, key::Key::Char('?')).unwrap();
        app.handle_key(&db, key::Key::Ctrl('d')).unwrap();

        let Mode::Help(state) = &app.mode else {
            panic!("help must stay open");
        };
        assert_eq!(state.scroll, 3);

        app.handle_key(&db, key::Key::Ctrl('u')).unwrap();
        let Mode::Help(state) = &app.mode else {
            panic!("help must stay open");
        };
        assert_eq!(state.scroll, 0);
    }

    // Tests that drawing records the heights that size half-page jumps.
    // Given: a 60x20 terminal, first showing the bare tree, then the help
    //        popup over it
    // When: a frame is rendered in each state
    // Then: the tree records its list rows (19: the screen minus the
    //       footer line) and the popup its inner rows (14: the 80%-high
    //       popup of 16 rows minus its two border rows)
    #[test]
    fn draw_records_list_and_popup_heights() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        rendered_rows(&mut app, 60, 20);
        assert_eq!(app.list_height, 19);

        app.handle_key(&db, key::Key::Char('?')).unwrap();
        rendered_rows(&mut app, 60, 20);
        assert_eq!(app.popup_height, 14);
    }

    // Tests zooming in on the selected task.
    // Given: roots 1 and 2 where root 2 (selected) has a child 21
    // When: the zoom-in command runs
    // Then: task 2 becomes the zoom root and the cursor moves to the first
    //       row of the zoomed view (its child 21)
    #[test]
    fn zoom_in_zooms_on_selection_and_selects_first_row() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(2, None, 1),
            task(21, Some(2), 0),
        ]);
        app.selected = 1;

        app.run_command(id::ZOOM_IN);

        assert_eq!(app.zoom_root, Some(2));
        assert_eq!(app.selected, 0);
        assert_eq!(selected_id(&app), Some(21));
    }

    // Tests zooming out one level.
    // Given: a chain 1 > 11 > 111 zoomed on the middle task 11
    // When: the zoom-out command runs
    // Then: the zoom root becomes the parent task 1, and the cursor lands
    //       on the row showing the previous zoom root 11
    #[test]
    fn zoom_out_steps_to_parent_and_reselects_old_root() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(11, Some(1), 0),
            task(111, Some(11), 0),
        ]);
        app.zoom_root = Some(11);
        app.rebuild_rows();

        app.run_command(id::ZOOM_OUT);

        assert_eq!(app.zoom_root, Some(1));
        assert_eq!(selected_id(&app), Some(11));
    }

    // Tests zooming out from a top-level zoom root.
    // Given: roots 1 and 2 zoomed on root 1
    // When: the zoom-out command runs
    // Then: the zoom is cleared entirely and the cursor lands on the row
    //       showing the previous zoom root 1
    #[test]
    fn zoom_out_from_root_level_clears_zoom() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(2, None, 1),
            task(11, Some(1), 0),
        ]);
        app.zoom_root = Some(1);
        app.rebuild_rows();

        app.run_command(id::ZOOM_OUT);

        assert_eq!(app.zoom_root, None);
        assert_eq!(selected_id(&app), Some(1));
    }

    // Tests zoom-out when not zoomed.
    // Given: an unzoomed view with the cursor on the second root
    // When: the zoom-out command runs
    // Then: nothing changes (no zoom, cursor stays put)
    #[test]
    fn zoom_out_without_zoom_is_a_no_op() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1)]);
        app.selected = 1;

        app.run_command(id::ZOOM_OUT);

        assert_eq!(app.zoom_root, None);
        assert_eq!(app.selected, 1);
    }

    // Tests moving the selection to the parent task.
    // Given: root 1 expanded with children 11 and 12, cursor on 12
    // When: the select-parent command runs
    // Then: the cursor moves to the parent 1 and 1 is collapsed
    #[test]
    fn select_parent_moves_to_parent_and_collapses_it() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(11, Some(1), 0),
            task(12, Some(1), 1),
        ]);
        app.expanded.insert(1);
        app.rebuild_rows();
        app.select_task(12);

        app.run_command(id::SELECT_PARENT);

        assert_eq!(selected_id(&app), Some(1));
        assert!(!app.expanded.contains(&1));
    }

    // Tests that select-parent collapses only the immediate parent.
    // Given: a chain 1 > 11 > 111 fully expanded, cursor on 111
    // When: the select-parent command runs
    // Then: the cursor moves to 11, 11 is collapsed, and 1 stays expanded
    #[test]
    fn select_parent_collapses_only_the_immediate_parent() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(11, Some(1), 0),
            task(111, Some(11), 0),
        ]);
        app.expanded.insert(1);
        app.expanded.insert(11);
        app.rebuild_rows();
        app.select_task(111);

        app.run_command(id::SELECT_PARENT);

        assert_eq!(selected_id(&app), Some(11));
        assert!(!app.expanded.contains(&11));
        assert!(app.expanded.contains(&1));
    }

    // Tests select-parent on a top-level task.
    // Given: two roots with the cursor on the second
    // When: the select-parent command runs
    // Then: nothing changes, there is no parent to move to
    #[test]
    fn select_parent_at_top_level_is_a_no_op() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1)]);
        app.selected = 1;

        app.run_command(id::SELECT_PARENT);

        assert_eq!(selected_id(&app), Some(2));
    }

    // Tests select-parent directly under the zoom root.
    // Given: a chain 1 > 11 > 111 zoomed on 1, cursor on 11 (depth 0)
    // When: the select-parent command runs
    // Then: nothing changes, the parent sits outside the zoomed view
    #[test]
    fn select_parent_under_zoom_root_is_a_no_op() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(11, Some(1), 0),
            task(111, Some(11), 0),
        ]);
        app.zoom_root = Some(1);
        app.rebuild_rows();
        app.select_task(11);

        app.run_command(id::SELECT_PARENT);

        assert_eq!(selected_id(&app), Some(11));
        assert_eq!(app.zoom_root, Some(1));
    }

    // Tests moving the selection to the first child of a collapsed task.
    // Given: root 1 collapsed with children 11 and 12
    // When: the select-first-child command runs
    // Then: task 1 is expanded and the cursor moves to its first child 11
    #[test]
    fn select_first_child_expands_and_moves() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(11, Some(1), 0),
            task(12, Some(1), 1),
        ]);

        app.run_command(id::SELECT_FIRST_CHILD);

        assert!(app.expanded.contains(&1));
        assert_eq!(selected_id(&app), Some(11));
    }

    // Tests select-first-child on an already expanded task.
    // Given: root 1 expanded with child 11, cursor on 1
    // When: the select-first-child command runs
    // Then: the cursor moves to 11 without touching the expansion
    #[test]
    fn select_first_child_moves_when_already_expanded() {
        let mut app = test_app(vec![task(1, None, 0), task(11, Some(1), 0)]);
        app.expanded.insert(1);
        app.rebuild_rows();

        app.run_command(id::SELECT_FIRST_CHILD);

        assert_eq!(selected_id(&app), Some(11));
    }

    // Tests select-first-child on a task without children.
    // Given: two childless roots with the cursor on the first
    // When: the select-first-child command runs
    // Then: nothing changes, there is no child to move to
    #[test]
    fn select_first_child_on_leaf_is_a_no_op() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1)]);

        app.run_command(id::SELECT_FIRST_CHILD);

        assert_eq!(selected_id(&app), Some(1));
        assert!(!app.expanded.contains(&1));
    }

    // Tests the whole help-view key flow.
    // Given: an app in the tree view
    // When: `?` opens the help, `j` scrolls, `/` enters the filter, "zoom"
    //       is typed, Enter returns to browsing, and `q` closes the view
    // Then: each step lands in the expected mode/focus, typing resets the
    //       scroll, and the filter text survives into browsing
    #[test]
    fn help_view_opens_filters_and_closes() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![task(1, None, 0)]);

        app.handle_key(&db, key::Key::Char('?')).unwrap();
        assert!(matches!(app.mode, Mode::Help(_)));

        app.handle_key(&db, key::Key::Char('j')).unwrap();
        let Mode::Help(state) = &app.mode else {
            panic!("help must stay open while scrolling");
        };
        assert_eq!(state.scroll, 1);

        app.handle_key(&db, key::Key::Char('/')).unwrap();
        for c in "zoom".chars() {
            app.handle_key(&db, key::Key::Char(c)).unwrap();
        }
        let Mode::Help(state) = &app.mode else {
            panic!("help must stay open while filtering");
        };
        assert_eq!(state.focus, help::Focus::Edit);
        assert_eq!(state.scroll, 0, "typing must reset the scroll");

        app.handle_key(&db, key::Key::Enter).unwrap();
        let Mode::Help(state) = &app.mode else {
            panic!("help must stay open after confirming the filter");
        };
        assert_eq!(state.focus, help::Focus::Browse);
        assert_eq!(state.editor.text(), "zoom");

        app.handle_key(&db, key::Key::Char('q')).unwrap();
        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests the footer toggle.
    // Given: an app with the footer shown (the default)
    // When: the toggle-footer key `\` is pressed twice in the tree view
    // Then: the footer turns off and back on (the binding stays active
    //       while the footer is hidden)
    #[test]
    fn backslash_toggles_the_footer() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        assert!(app.show_footer);

        app.handle_key(&db, key::Key::Char('\\')).unwrap();
        assert!(!app.show_footer);

        app.handle_key(&db, key::Key::Char('\\')).unwrap();
        assert!(app.show_footer);
    }

    // Tests zoom-in on an empty view.
    // Given: no tasks at all
    // When: the zoom-in command runs
    // Then: nothing changes (there is no task to zoom on)
    #[test]
    fn zoom_in_on_empty_view_is_a_no_op() {
        let mut app = test_app(vec![]);

        app.run_command(id::ZOOM_IN);

        assert_eq!(app.zoom_root, None);
    }

    // Tests that the rename command opens a prefilled input.
    // Given: two root tasks with the cursor on the second one ("task 2")
    // When: the rename command runs
    // Then: the mode becomes Input targeting task 2 for rename, with the
    //       editor prefilled with the current title and the cursor at its end
    #[test]
    fn rename_command_opens_input_prefilled_with_title() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1)]);
        app.selected = 1;

        app.run_command(id::RENAME_TASK);

        let Mode::Input { editor, action } = &app.mode else {
            panic!("rename should enter input mode");
        };
        assert!(matches!(action, InputAction::Rename(2)));
        assert_eq!(editor.text(), "task 2");
        assert_eq!(editor.cursor(), "task 2".len());
    }

    // Tests the rename command on an empty view.
    // Given: no tasks at all
    // When: the rename command runs
    // Then: the mode stays Tree (there is nothing to rename)
    #[test]
    fn rename_command_on_empty_view_is_a_no_op() {
        let mut app = test_app(vec![]);

        app.run_command(id::RENAME_TASK);

        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests submitting a rename end to end.
    // Given: a database task titled "設計" opened for rename
    // When: "する" is typed and the input is confirmed
    // Then: the task is renamed to "設計する" both in the database and in
    //       the reloaded view, and the cursor stays on the same task
    #[test]
    fn submitting_rename_updates_task_and_keeps_selection() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();
        let target = db
            .create_task(tail(None), "設計", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(target.id);

        app.run_command(id::RENAME_TASK);
        for c in "する".chars() {
            app.handle_key(&db, key::Key::Char(c)).unwrap();
        }
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(selected_id(&app), Some(target.id));
        let titles: Vec<String> = db
            .list_all()
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(titles, ["other", "設計する"]);
    }

    // Tests that submitting a blank rename cancels instead of renaming.
    // Given: a database task titled "keep" opened for rename
    // When: the prefilled title is erased down to a single space and confirmed
    // Then: the task keeps its original title and the mode returns to Tree
    #[test]
    fn submitting_blank_rename_is_a_cancel() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "keep", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        app.run_command(id::RENAME_TASK);
        for _ in 0.."keep".len() {
            app.handle_key(&db, key::Key::Backspace).unwrap();
        }
        app.handle_key(&db, key::Key::Char(' ')).unwrap();
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        let reloaded = db.list_all().unwrap();
        assert_eq!(reloaded[0].id, target.id);
        assert_eq!(reloaded[0].title, "keep");
    }

    // Tests that the input prompt names the action being performed.
    // Given: a create action and a rename action
    // When: asking each for its prompt
    // Then: they differ so the user can tell what confirming will do
    #[test]
    fn prompt_distinguishes_create_from_rename() {
        let create = InputAction::Create(engine::Placement::Tail { parent: None });

        assert_eq!(create.prompt(), "New task: ");
        assert_eq!(InputAction::Rename(1).prompt(), "Rename: ");
    }

    // Tests that the set-status command opens the status-select menu.
    // Given: two root tasks with the cursor on the second one
    // When: the set-status command runs
    // Then: the mode becomes StatusSelect targeting the selected task, and
    //       the active context switches accordingly
    #[test]
    fn set_status_command_opens_menu_for_selected_task() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1)]);
        app.selected = 1;

        app.run_command(id::SET_STATUS);

        assert!(matches!(app.mode, Mode::StatusSelect { task_id: 2 }));
        assert_eq!(app.context(), command::Context::StatusSelect);
    }

    // Tests the set-status command on an empty view.
    // Given: no tasks at all
    // When: the set-status command runs
    // Then: the mode stays Tree (there is nothing to change)
    #[test]
    fn set_status_command_on_empty_view_is_a_no_op() {
        let mut app = test_app(vec![]);

        app.run_command(id::SET_STATUS);

        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests applying a status from the menu end to end.
    // Given: two database tasks with the status menu open for the second,
    //        where "d" is the seeded key for the status labelled "Doing"
    // When: the "d" key is pressed
    // Then: the task's status id becomes that status in the database, the
    //       mode returns to Tree, and the cursor stays on the same task
    #[test]
    fn status_key_applies_status_and_keeps_selection() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(target.id);
        app.run_command(id::SET_STATUS);

        app.handle_key(&db, key::Key::Char('d')).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(selected_id(&app), Some(target.id));
        let doing = app.statuses.iter().find(|s| s.key == 'd').unwrap().id;
        let status_ids: Vec<Option<i64>> = db
            .list_all()
            .unwrap()
            .into_iter()
            .map(|t| t.status_id)
            .collect();
        assert_eq!(status_ids, [Some(default_status(&db)), Some(doing)]);
    }

    // Tests turning a task into a category from the status menu.
    // Given: a task with the default status and the status menu open
    // When: "-" is pressed
    // Then: the task has no status, the menu is closed, and the cursor
    //       stays on the task
    #[test]
    fn dash_in_status_menu_clears_the_status() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::SET_STATUS);

        app.handle_key(&db, key::Key::Char('-')).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(db.list_all().unwrap()[0].status_id, None);
        assert_eq!(selected_id(&app), Some(target.id));
    }

    // Tests that the fixed "none" key wins over a status using the same key.
    // Given: a status whose key is "-", and a task with the status menu open
    // When: "-" is pressed
    // Then: the task's status is cleared rather than set to that status
    #[test]
    fn dash_clears_even_when_a_status_uses_it() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_status("dash", engine::StatusKind::Open, "white", '-')
            .unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::SET_STATUS);

        app.handle_key(&db, key::Key::Char('-')).unwrap();

        assert_eq!(db.list_all().unwrap()[0].status_id, None);
    }

    // Tests that the "none" key follows the config.
    // Given: a config binding status.clear to "n" in status_select, and a
    //        task with the status menu open
    // When: "n" is pressed
    // Then: the task's status is cleared
    #[test]
    fn rebound_status_clear_key_clears_the_status() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.keymap = config::parse("[keymap.status_select]\n\"status.clear\" = \"n\"\n")
            .unwrap()
            .keymap;
        app.run_command(id::SET_STATUS);

        app.handle_key(&db, key::Key::Char('n')).unwrap();

        assert_eq!(db.list_all().unwrap()[0].status_id, None);
    }

    // Tests cancelling the status menu.
    // Given: a database task with the status menu open for it
    // When: Esc is pressed
    // Then: the mode returns to Tree and the status is unchanged
    #[test]
    fn esc_cancels_status_menu_without_change() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::SET_STATUS);

        app.handle_key(&db, key::Key::Esc).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(
            db.list_all().unwrap()[0].status_id,
            Some(default_status(&db))
        );
        assert_eq!(selected_id(&app), Some(target.id));
    }

    // Tests that keys not bound to any status are ignored.
    // Given: a database task with the status menu open, where "z" is no
    //        seeded status key
    // When: "z" is pressed
    // Then: the menu stays open and the status is unchanged
    #[test]
    fn unbound_key_in_status_menu_is_ignored() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.run_command(id::SET_STATUS);

        app.handle_key(&db, key::Key::Char('z')).unwrap();

        assert!(matches!(app.mode, Mode::StatusSelect { .. }));
        assert_eq!(
            db.list_all().unwrap()[0].status_id,
            Some(default_status(&db))
        );
    }

    // Tests cycling the selected task's status forward without the menu.
    // Given: two database tasks on the default status, cursor on the second
    // When: Shift+j ("J") is pressed in the Tree context
    // Then: that task moves to the status following the default one in
    //       display order, the mode stays Tree, and the cursor stays put
    #[test]
    fn shift_j_advances_status_to_next_in_display_order() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(target.id);

        app.handle_key(&db, key::Key::Char('J')).unwrap();

        let position = app
            .statuses
            .iter()
            .position(|s| s.id == default_status(&db))
            .unwrap();
        let expected = app.statuses[position + 1].id;
        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(selected_id(&app), Some(target.id));
        let stored = db
            .list_all()
            .unwrap()
            .into_iter()
            .find(|t| t.id == target.id)
            .unwrap();
        assert_eq!(stored.status_id, Some(expected));
        // The untouched sibling keeps its status.
        assert_eq!(
            db.list_all().unwrap()[0].status_id,
            Some(default_status(&db))
        );
    }

    // Tests forward wrap-around of the status cycle.
    // Given: a database task already on the last status in display order
    //        (cancelled kind, so the view filter is widened to All to keep
    //        the task's row selectable)
    // When: Shift+j ("J") is pressed twice
    // Then: the first press clears the status ("none" sits before the first
    //       status), and the second wraps on to the first status
    #[test]
    fn shift_j_from_last_status_passes_none_then_wraps_to_first() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let statuses = db.list_statuses().unwrap();
        db.set_status(target.id, Some(statuses.last().unwrap().id))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.filter = engine::Filter::All;
        app.rebuild_rows();

        app.handle_key(&db, key::Key::Char('J')).unwrap();
        let after_first = db.list_all().unwrap()[0].status_id;
        app.handle_key(&db, key::Key::Char('J')).unwrap();

        assert_eq!(after_first, None);
        assert_eq!(db.list_all().unwrap()[0].status_id, Some(statuses[0].id));
    }

    // Tests cycling the selected task's status backward.
    // Given: a database task on the second status in display order
    // When: Shift+k ("K") is pressed
    // Then: the task moves back to the first status in display order
    #[test]
    fn shift_k_moves_status_to_previous_in_display_order() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let statuses = db.list_statuses().unwrap();
        db.set_status(target.id, Some(statuses[1].id)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        app.handle_key(&db, key::Key::Char('K')).unwrap();

        assert_eq!(db.list_all().unwrap()[0].status_id, Some(statuses[0].id));
    }

    // Tests the status cycle on an empty view.
    // Given: no tasks at all
    // When: Shift+j ("J") is pressed
    // Then: nothing happens and no error is raised
    #[test]
    fn status_cycle_on_empty_view_is_a_no_op() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        app.handle_key(&db, key::Key::Char('J')).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests that new tasks are born with the app's default status.
    // Given: an app whose default status id points at a non-default seeded
    //        status (as if the user had moved the default flag), and an
    //        open create input
    // When: a title is typed and confirmed
    // Then: the created task carries that status id
    #[test]
    fn created_task_uses_default_status() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses = db.list_statuses().unwrap();
        let ready = statuses.iter().find(|s| !s.is_default).unwrap().id;
        let mut app = App::new(vec![], statuses, ready);

        app.run_command(id::CREATE_TASK);
        app.handle_key(&db, key::Key::Char('t')).unwrap();
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(db.list_all().unwrap()[0].status_id, Some(ready));
    }

    /// The calendar's cursor date in DueSelect mode.
    fn calendar_cursor(app: &App) -> chrono::NaiveDate {
        match &app.mode {
            Mode::DueSelect { state, .. } => state.cursor,
            _ => panic!("the due calendar should be open"),
        }
    }

    fn date(text: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    /// Opens the due calendar, switches to typing and empties the prefill.
    fn open_empty_due_text(app: &mut App, db: &Db) {
        app.handle_key(db, key::Key::Char('t')).unwrap();
        app.handle_key(db, key::Key::Char('i')).unwrap();
        let typed = match &app.mode {
            Mode::Input { editor, .. } => editor.text().chars().count(),
            _ => panic!("i should switch to the due text input"),
        };
        for _ in 0..typed {
            app.handle_key(db, key::Key::Backspace).unwrap();
        }
    }

    // Tests that "t" opens the calendar on the current due date.
    // Given: a task with due = 2026-09-15
    // When: "t" is pressed
    // Then: the calendar is open for that task with the cursor on
    //       2026-09-15, in the DueSelect key context
    #[test]
    fn t_opens_the_calendar_on_the_current_due() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-09-15")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        app.handle_key(&db, key::Key::Char('t')).unwrap();

        assert!(matches!(app.mode, Mode::DueSelect { task_id, .. } if task_id == target.id));
        assert_eq!(calendar_cursor(&app), date("2026-09-15"));
        assert_eq!(app.context(), command::Context::DueSelect);
    }

    // Tests the calendar's start for a task without a due date.
    // Given: a task with no due date
    // When: "t" is pressed
    // Then: the cursor is on today
    #[test]
    fn t_opens_the_calendar_on_today_without_a_due() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        app.handle_key(&db, key::Key::Char('t')).unwrap();

        assert_eq!(calendar_cursor(&app), App::today_date());
    }

    // Tests picking a date in the calendar.
    // Given: a task due 2026-09-15 with the calendar open
    // When: "l" (next day) and Enter are pressed
    // Then: the due date is 2026-09-16 and the calendar is closed
    #[test]
    fn calendar_moves_and_sets_the_due_date() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-09-15")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.handle_key(&db, key::Key::Char('t')).unwrap();

        press(&mut app, &db, "l");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(db.list_all().unwrap()[0].due.as_deref(), Some("2026-09-16"));
    }

    // Tests the calendar's other keys.
    // Given: a task due 2026-09-15 with the calendar open
    // When: "j", "H" and "." are pressed in turn, then "-"
    // Then: the cursor goes a week on (09-22), a month back (08-22) and to
    //       today; "-" removes the due date and closes the calendar
    #[test]
    fn calendar_keys_move_by_week_month_and_to_today_and_clear() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-09-15")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.handle_key(&db, key::Key::Char('t')).unwrap();

        press(&mut app, &db, "j");
        let after_week = calendar_cursor(&app);
        press(&mut app, &db, "H");
        let after_month = calendar_cursor(&app);
        press(&mut app, &db, ".");
        let after_today = calendar_cursor(&app);
        press(&mut app, &db, "-");

        assert_eq!(after_week, date("2026-09-22"));
        assert_eq!(after_month, date("2026-08-22"));
        assert_eq!(after_today, App::today_date());
        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(db.list_all().unwrap()[0].due, None);
    }

    // Tests switching from the calendar to typing a date.
    // Given: a task due 2026-09-15 with the calendar moved to 09-16
    // When: "i" is pressed
    // Then: the due text input opens for that task, prefilled with the
    //       cursor date and prompting for the format
    #[test]
    fn i_switches_to_typing_with_the_cursor_date() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-09-15")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.handle_key(&db, key::Key::Char('t')).unwrap();

        press(&mut app, &db, "li");

        let Mode::Input { editor, action } = &app.mode else {
            panic!("i should switch to the due text input");
        };
        assert!(matches!(action, InputAction::SetDue(id) if *id == target.id));
        assert_eq!(editor.text(), "2026-09-16");
        assert_eq!(action.prompt(), "Due (YYYY-MM-DD): ");
    }

    // Tests cancelling the calendar.
    // Given: a task due 2026-09-15 with the calendar open and moved
    // When: Esc is pressed
    // Then: the calendar closes and the due date is unchanged
    #[test]
    fn esc_closes_the_calendar_without_change() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-09-15")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.handle_key(&db, key::Key::Char('t')).unwrap();

        press(&mut app, &db, "l");
        app.handle_key(&db, key::Key::Esc).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(db.list_all().unwrap()[0].due.as_deref(), Some("2026-09-15"));
    }

    // Tests submitting a typed due date end to end.
    // Given: two database tasks with the due text input open (emptied)
    //        for the second
    // When: "2026-09-15" is typed and confirmed
    // Then: the date is persisted, the mode returns to Tree, and the cursor
    //       stays on the same task
    #[test]
    fn submitting_valid_due_persists_and_returns_to_tree() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(target.id);
        open_empty_due_text(&mut app, &db);

        press(&mut app, &db, "2026-09-15");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(selected_id(&app), Some(target.id));
        let dues: Vec<Option<String>> = db.list_all().unwrap().into_iter().map(|t| t.due).collect();
        assert_eq!(dues, [None, Some("2026-09-15".to_string())]);
    }

    // Tests that confirming an emptied due input clears the date.
    // Given: a database task with due = 2026-09-15 and the due text input
    //        open with its prefill erased
    // When: the empty input is confirmed
    // Then: the stored due is NULL again and the mode returns to Tree
    #[test]
    fn submitting_empty_due_clears_the_date() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-09-15")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        open_empty_due_text(&mut app, &db);

        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(db.list_all().unwrap()[0].due, None);
    }

    // Tests that an invalid date keeps the input open for correction.
    // Given: a database task with the due text input open (emptied)
    // When: the malformed date "2026-13-99" is typed and confirmed
    // Then: an error notice appears in the status line, the mode stays
    //       Input with the typed text preserved (nothing to retype), and
    //       the stored due is unchanged
    #[test]
    fn submitting_invalid_due_keeps_input_open_with_text() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        open_empty_due_text(&mut app, &db);

        press(&mut app, &db, "2026-13-99");
        app.handle_key(&db, key::Key::Enter).unwrap();

        let Mode::Input { editor, action } = &app.mode else {
            panic!("invalid date must keep the input open");
        };
        assert!(matches!(action, InputAction::SetDue(_)));
        assert_eq!(editor.text(), "2026-13-99");
        assert!(
            app.status_line
                .as_deref()
                .is_some_and(|line| line.contains("2026-13-99")),
            "status line should name the rejected input, was {:?}",
            app.status_line
        );
        assert_eq!(db.list_all().unwrap()[0].due, None);
    }

    use crate::status_manage::{Column, Editing};

    fn open_manage(app: &mut App, db: &Db) {
        app.handle_key(db, key::Key::Char('S')).unwrap();
    }

    fn manage_state(app: &App) -> &status_manage::ManageState {
        let Mode::StatusManage(state) = &app.mode else {
            panic!("expected the status-management modal to be open");
        };
        state
    }

    fn press(app: &mut App, db: &Db, keys: &str) {
        for c in keys.chars() {
            app.handle_key(db, key::Key::Char(c)).unwrap();
        }
    }

    // Tests that Shift+s opens the status-management modal.
    // Given: an app in the Tree mode
    // When: "S" is pressed
    // Then: the mode becomes StatusManage with the cursor on the first
    //       row's label cell, and the active context switches accordingly
    #[test]
    fn s_uppercase_opens_status_manage_modal() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        open_manage(&mut app, &db);

        let state = manage_state(&app);
        assert_eq!(state.row, 0);
        assert_eq!(state.col, Column::Label);
        assert_eq!(app.context(), command::Context::StatusManage);
    }

    // Tests that tree bindings are inert while the modal is open.
    // Given: an open status-management modal over one task
    // When: "r" (tree rename) is pressed
    // Then: the mode stays StatusManage; no rename input opens
    #[test]
    fn tree_keys_do_not_leak_into_manage_modal() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        open_manage(&mut app, &db);

        app.handle_key(&db, key::Key::Char('r')).unwrap();

        assert!(matches!(app.mode, Mode::StatusManage(_)));
    }

    // Tests cell-cursor movement inside the modal.
    // Given: an open modal over the 5 seeded statuses
    // When: moving down twice, up once, right twice past checks, left once
    // Then: j/k clamp within the rows and h/l walk the columns
    #[test]
    fn manage_navigation_moves_selected_cell() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        press(&mut app, &db, "jj");
        assert_eq!(manage_state(&app).row, 2);
        press(&mut app, &db, "k");
        assert_eq!(manage_state(&app).row, 1);
        press(&mut app, &db, "jjjjjj");
        assert_eq!(manage_state(&app).row, 4, "row clamps at the last status");

        press(&mut app, &db, "l");
        assert_eq!(manage_state(&app).col, Column::Kind);
        press(&mut app, &db, "l");
        assert_eq!(manage_state(&app).col, Column::Color);
        press(&mut app, &db, "h");
        assert_eq!(manage_state(&app).col, Column::Kind);
    }

    // Tests renaming a status through the label cell.
    // Given: an open modal with the cursor on the first row's label cell
    //        (seeded label "Todo")
    // When: Enter opens the prefilled editor, "x" is appended and confirmed
    // Then: the label becomes "Todox" in the database and in the reloaded
    //       app statuses, and the modal stays open
    #[test]
    fn manage_enter_on_label_edits_and_saves() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        app.handle_key(&db, key::Key::Enter).unwrap();
        let state = manage_state(&app);
        let Editing::Cell(editor) = &state.editing else {
            panic!("Enter on the label cell should open a text edit");
        };
        assert_eq!(editor.text(), "Todo", "editor must be prefilled");
        press(&mut app, &db, "x");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(manage_state(&app).editing, Editing::None));
        assert_eq!(app.statuses[0].label, "Todox");
        assert_eq!(db.list_statuses().unwrap()[0].label, "Todox");
    }

    // Tests that submitting a blanked-out label leaves the status alone.
    // Given: a label edit opened on "Todo"
    // When: the prefill is erased entirely and confirmed
    // Then: the label is unchanged (blank input acts as a cancel)
    #[test]
    fn manage_blank_label_submit_is_a_cancel() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        app.handle_key(&db, key::Key::Enter).unwrap();
        for _ in 0.."Todo".chars().count() {
            app.handle_key(&db, key::Key::Backspace).unwrap();
        }
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(app.statuses[0].label, "Todo");
        assert_eq!(db.list_statuses().unwrap()[0].label, "Todo");
    }

    // Tests toggling the kind cell.
    // Given: an open modal with the cursor moved to the kind cell of the
    //        first row (seeded kind open)
    // When: Enter is pressed twice
    // Then: the kind steps open→done→cancelled, persisting each time
    #[test]
    fn manage_enter_on_kind_toggles_through_cycle() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "l");

        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(app.statuses[0].kind, engine::StatusKind::Done);
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(app.statuses[0].kind, engine::StatusKind::Cancelled);
        assert_eq!(
            db.list_statuses().unwrap()[0].kind,
            engine::StatusKind::Cancelled
        );
    }

    // Tests editing the color cell to an unknown color name.
    // Given: a color edit opened on the first row (prefill "gray")
    // When: the prefill is replaced with the typo "grean" and confirmed
    // Then: the value is saved anyway (it only degrades to the default
    //       color at render time) and a notice warns about the unknown name
    #[test]
    fn manage_unknown_color_saves_with_warning() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "ll");

        app.handle_key(&db, key::Key::Enter).unwrap();
        for _ in 0.."gray".len() {
            app.handle_key(&db, key::Key::Backspace).unwrap();
        }
        press(&mut app, &db, "grean");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(app.statuses[0].color, "grean");
        assert_eq!(db.list_statuses().unwrap()[0].color, "grean");
        let message = app.status_line.as_deref().unwrap();
        assert!(message.contains("grean"), "notice should name the color");
    }

    // Tests editing the color cell to an RGB hex value.
    // Given: a color edit opened on the first row (prefill "gray")
    // When: the prefill is replaced with "#ff8800" and confirmed
    // Then: the value is saved and no unknown-color notice appears,
    //       because the hex spec parses to a real color
    #[test]
    fn manage_hex_color_saves_without_warning() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "ll");

        app.handle_key(&db, key::Key::Enter).unwrap();
        for _ in 0.."gray".len() {
            app.handle_key(&db, key::Key::Backspace).unwrap();
        }
        press(&mut app, &db, "#ff8800");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(app.statuses[0].color, "#ff8800");
        assert_eq!(db.list_statuses().unwrap()[0].color, "#ff8800");
        assert_eq!(app.status_line, None, "a valid hex color needs no warning");
    }

    // Tests reassigning a status key through the key cell.
    // Given: a key capture opened on the first row (seeded key 't')
    // When: the unused key "z" is pressed
    // Then: the status key becomes 'z' and the capture ends
    #[test]
    fn manage_key_capture_sets_new_key() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "lll");

        app.handle_key(&db, key::Key::Enter).unwrap();
        assert!(matches!(manage_state(&app).editing, Editing::KeyCapture));
        press(&mut app, &db, "z");

        assert!(matches!(manage_state(&app).editing, Editing::None));
        assert_eq!(app.statuses[0].key, 'z');
        assert_eq!(db.list_statuses().unwrap()[0].key, 'z');
    }

    // Tests that a key already used by another status is rejected.
    // Given: a key capture opened on the first row, where "r" is the seeded
    //        key of another status (Ready)
    // When: "r" is pressed
    // Then: the key stays 't', a notice explains the conflict, and the
    //       capture ends
    #[test]
    fn manage_key_capture_rejects_duplicate_key() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "lll");
        app.handle_key(&db, key::Key::Enter).unwrap();

        press(&mut app, &db, "r");

        assert_eq!(app.statuses[0].key, 't');
        assert_eq!(db.list_statuses().unwrap()[0].key, 't');
        assert!(app.status_line.is_some(), "conflict must be reported");
    }

    // Tests adding a status from the modal.
    // Given: an open modal over the 5 seeded statuses (keys t/r/d/x/c)
    // When: "n" is pressed, "review" is typed and confirmed
    // Then: a 6th status appears at the tail with kind open, color gray and
    //       the first free key 'a', and the cursor moves onto its row
    #[test]
    fn manage_add_creates_status_with_defaults() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        press(&mut app, &db, "n");
        assert!(matches!(manage_state(&app).editing, Editing::NewStatus(_)));
        press(&mut app, &db, "review");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(app.statuses.len(), 6);
        let created = app.statuses.last().unwrap();
        assert_eq!(created.label, "review");
        assert_eq!(created.kind, engine::StatusKind::Open);
        assert_eq!(created.color, "gray");
        assert_eq!(created.key, 'a');
        assert!(!created.is_default);
        assert_eq!(manage_state(&app).row, 5, "cursor follows the new row");
    }

    // Tests the delete guard for a status still in use.
    // Given: one task on the second seeded status and the modal cursor on
    //        that status's row
    // When: "d" is pressed
    // Then: nothing is deleted and the notice reports the using-task count
    #[test]
    fn manage_delete_in_use_shows_count_message() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses = db.list_statuses().unwrap();
        db.create_task(tail(None), "t", Some(statuses[1].id))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        open_manage(&mut app, &db);
        press(&mut app, &db, "j");

        press(&mut app, &db, "D");

        assert_eq!(app.statuses.len(), 5);
        let message = app.status_line.as_deref().unwrap();
        assert!(message.contains('1'), "notice should carry the task count");
    }

    // Tests the delete guard for the default status.
    // Given: the modal cursor on the first row, which is the seeded default
    // When: "D" is pressed
    // Then: nothing is deleted and a notice explains the refusal
    #[test]
    fn manage_delete_default_is_blocked_with_message() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        press(&mut app, &db, "D");

        assert_eq!(app.statuses.len(), 5);
        assert!(app.status_line.is_some());
    }

    // Tests deleting an unprotected status.
    // Given: the modal cursor on the second seeded status, which is neither
    //        the default nor referenced by any task
    // When: "D" is pressed
    // Then: the status disappears from the app list and the database, and
    //       the cursor stays on a valid row
    #[test]
    fn manage_delete_unused_removes_row() {
        let db = Db::open_in_memory("test").unwrap();
        let victim = db.list_statuses().unwrap()[1].id;
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "j");

        press(&mut app, &db, "D");

        assert_eq!(app.statuses.len(), 4);
        assert!(app.statuses.iter().all(|s| s.id != victim));
        assert!(manage_state(&app).row < app.statuses.len());
    }

    // Tests reordering statuses from the modal.
    // Given: the modal cursor on the first seeded status (Todo)
    // When: Ctrl-j is pressed (matching the tree's task-move key)
    // Then: the status swaps with the one below it, both in the app list
    //       and persistently, and the cursor follows the moved row
    #[test]
    fn manage_ctrl_j_moves_status_down_and_follows_it() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        app.handle_key(&db, key::Key::Ctrl('j')).unwrap();

        assert_eq!(app.statuses[0].label, "Ready");
        assert_eq!(app.statuses[1].label, "Todo");
        assert_eq!(db.list_statuses().unwrap()[0].label, "Ready");
        assert_eq!(manage_state(&app).row, 1, "cursor follows the moved row");
    }

    // Tests changing the default status from the modal.
    // Given: the modal cursor moved to the second seeded status
    // When: "*" is pressed
    // Then: that status becomes the default (exactly one default row) and
    //       the app's default-for-new-tasks id follows
    #[test]
    fn manage_star_sets_default_status() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "j");
        let target = app.statuses[1].id;

        press(&mut app, &db, "*");

        assert_eq!(app.default_status_id, target);
        let defaults: Vec<i64> = app
            .statuses
            .iter()
            .filter(|s| s.is_default)
            .map(|s| s.id)
            .collect();
        assert_eq!(defaults, [target]);
        assert_eq!(db.default_status_id().unwrap(), target);
    }

    // Tests both ways of leaving the modal.
    // Given: an open status-management modal
    // When: Esc is pressed; the modal is reopened and "q" is pressed
    // Then: both keys return the app to the Tree mode
    #[test]
    fn esc_and_q_close_manage_modal() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        open_manage(&mut app, &db);
        app.handle_key(&db, key::Key::Esc).unwrap();
        assert!(matches!(app.mode, Mode::Tree));

        open_manage(&mut app, &db);
        press(&mut app, &db, "q");
        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests that a notice disappears on the next key press.
    // Given: a notice raised by trying to delete the default status
    // When: any other key ("j") is pressed
    // Then: the notice is gone
    #[test]
    fn status_line_clears_on_next_key() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "D");
        assert!(app.status_line.is_some());

        press(&mut app, &db, "j");

        assert!(app.status_line.is_none());
    }

    /// Creates root tasks titled a, b, c and returns their ids.
    fn three_roots(db: &Db) -> (i64, i64, i64) {
        let status = default_status(db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let b = db.create_task(tail(None), "b", Some(status)).unwrap().id;
        let c = db.create_task(tail(None), "c", Some(status)).unwrap().id;
        (a, b, c)
    }

    fn root_titles(db: &Db) -> Vec<String> {
        db.list_children(None)
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect()
    }

    // Tests moving the selected task down among its siblings.
    // Given: roots a, b, c with the cursor on a
    // When: Ctrl-j is pressed
    // Then: the persisted order becomes b, a, c and the cursor follows a to
    //       its new position
    #[test]
    fn ctrl_j_moves_task_down_and_cursor_follows() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, ..) = three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(a);

        app.handle_key(&db, key::Key::Ctrl('j')).unwrap();

        assert_eq!(root_titles(&db), ["b", "a", "c"]);
        assert_eq!(selected_id(&app), Some(a));
        assert_eq!(app.selected, 1, "cursor row moved down with the task");
    }

    // Tests moving the selected task up at the top edge.
    // Given: roots a, b, c with the cursor on the first root a
    // When: Ctrl-k is pressed
    // Then: nothing changes (no wrap-around, no error)
    #[test]
    fn ctrl_k_at_top_edge_is_a_no_op() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, ..) = three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(a);

        app.handle_key(&db, key::Key::Ctrl('k')).unwrap();

        assert_eq!(root_titles(&db), ["a", "b", "c"]);
        assert_eq!(selected_id(&app), Some(a));
    }

    // Tests indenting a task under its preceding sibling.
    // Given: roots a, b, c with the cursor on b
    // When: > is pressed
    // Then: b becomes a's child, a is auto-expanded so b stays visible, and
    //       the cursor stays on b
    #[test]
    fn alt_l_indents_under_preceding_sibling_and_expands_it() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, _) = three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);

        app.handle_key(&db, key::Key::Char('>')).unwrap();

        let moved = db
            .list_all()
            .unwrap()
            .into_iter()
            .find(|t| t.id == b)
            .unwrap();
        assert_eq!(moved.parent_id, Some(a));
        assert!(app.expanded.contains(&a), "new parent must be expanded");
        assert_eq!(selected_id(&app), Some(b));
    }

    // Tests indenting the first sibling.
    // Given: roots a, b, c with the cursor on a (no preceding sibling)
    // When: > is pressed
    // Then: nothing changes
    #[test]
    fn alt_l_on_first_sibling_is_a_no_op() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, ..) = three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(a);

        app.handle_key(&db, key::Key::Char('>')).unwrap();

        assert_eq!(root_titles(&db), ["a", "b", "c"]);
        assert!(db.list_all().unwrap().iter().all(|t| t.parent_id.is_none()));
    }

    // Tests outdenting a nested task.
    // Given: root a with child x (a expanded, cursor on x), plus root b
    // When: < is pressed
    // Then: x becomes a root task placed right after its old parent a, and
    //       the cursor stays on x
    #[test]
    fn alt_h_outdents_to_after_old_parent() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        db.create_task(tail(None), "b", Some(status)).unwrap();
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        let mut app = app_for(&db, db.list_all().unwrap());
        app.expanded.insert(a);
        app.rebuild_rows();
        app.select_task(x);

        app.handle_key(&db, key::Key::Char('<')).unwrap();

        assert_eq!(root_titles(&db), ["a", "x", "b"]);
        assert_eq!(selected_id(&app), Some(x));
    }

    // Tests outdenting a root-level task.
    // Given: roots a, b, c with the cursor on b
    // When: < is pressed
    // Then: nothing changes (there is no level above the roots)
    #[test]
    fn alt_h_on_root_task_is_a_no_op() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);

        app.handle_key(&db, key::Key::Char('<')).unwrap();

        assert_eq!(root_titles(&db), ["a", "b", "c"]);
    }

    // Tests that outdenting cannot move a task out of the zoomed subtree.
    // Given: root a > child x, zoomed on a with the cursor on x
    // When: < is pressed
    // Then: x stays a's child and the zoom is untouched
    #[test]
    fn alt_h_inside_zoom_does_not_escape_zoom_root() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        let mut app = app_for(&db, db.list_all().unwrap());
        app.zoom_root = Some(a);
        app.rebuild_rows();
        app.select_task(x);

        app.handle_key(&db, key::Key::Char('<')).unwrap();

        let child = db
            .list_all()
            .unwrap()
            .into_iter()
            .find(|t| t.id == x)
            .unwrap();
        assert_eq!(child.parent_id, Some(a));
        assert_eq!(app.zoom_root, Some(a));
    }

    // Tests that the delete key asks for confirmation with the subtree size.
    // Given: root a with children x and y (3 tasks in the subtree), cursor
    //        on a
    // When: "D" is pressed
    // Then: the mode becomes ConfirmDelete for a with count 3, the prompt
    //       appears in the status line, and nothing is deleted yet
    #[test]
    fn shift_d_asks_for_confirmation_with_subtree_count() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        db.create_task(tail(Some(a)), "x", Some(status)).unwrap();
        db.create_task(tail(Some(a)), "y", Some(status)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "D");

        assert!(matches!(
            app.mode,
            Mode::ConfirmDelete { task_id, count } if task_id == a && count == 3
        ));
        assert_eq!(app.status_line.as_deref(), Some("delete 3 task(s)? (y/n)"));
        assert_eq!(db.list_all().unwrap().len(), 3);
    }

    // Tests that a childless task is deleted instantly, without the prompt.
    // Given: roots a, b, c (all leaves) with the cursor on b
    // When: "D" is pressed
    // Then: b is gone immediately (undo covers mistakes), the cursor lands
    //       on the next sibling c, and the status line names the deleted
    //       task and points at undo
    #[test]
    fn shift_d_on_leaf_deletes_immediately_and_selects_next_sibling() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, c) = three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);

        press(&mut app, &db, "D");

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(root_titles(&db), ["a", "c"]);
        assert_eq!(selected_id(&app), Some(c));
        assert!(db.list_all().unwrap().iter().all(|t| t.id != b));
        assert_eq!(
            app.status_line.as_deref(),
            Some("deleted \"b\" (u to undo)")
        );
    }

    // Tests confirming a subtree delete.
    // Given: root b with child x (2 tasks) among roots a, b, c, with the
    //        delete prompt open for b
    // When: "y" is pressed
    // Then: the subtree is deleted, the cursor lands on the next sibling c,
    //       the mode returns to Tree, and the status line reports the count
    #[test]
    fn y_confirms_subtree_delete_and_selects_next_sibling() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, c) = three_roots(&db);
        db.create_task(tail(Some(b)), "x", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);

        press(&mut app, &db, "Dy");

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(root_titles(&db), ["a", "c"]);
        assert_eq!(selected_id(&app), Some(c));
        assert_eq!(
            app.status_line.as_deref(),
            Some("deleted 2 task(s) (u to undo)")
        );
    }

    // Tests the fallback selection after deleting an only child.
    // Given: root a with the single child x (a expanded, cursor on x)
    // When: the leaf x is deleted via "D" (no confirmation)
    // Then: the cursor falls back to the parent a
    #[test]
    fn delete_only_child_selects_parent() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        let mut app = app_for(&db, db.list_all().unwrap());
        app.expanded.insert(a);
        app.rebuild_rows();
        app.select_task(x);

        press(&mut app, &db, "D");

        assert!(db.list_all().unwrap().iter().all(|t| t.id != x));
        assert_eq!(selected_id(&app), Some(a));
    }

    // Tests cancelling a subtree delete.
    // Given: root b with child x among roots a, b, c, prompt open for b
    // When: any key other than "y" ("n") is pressed
    // Then: nothing is deleted and the mode returns to Tree
    #[test]
    fn any_other_key_cancels_subtree_delete() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots(&db);
        db.create_task(tail(Some(b)), "x", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);

        press(&mut app, &db, "Dn");

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(root_titles(&db), ["a", "b", "c"]);
        assert_eq!(db.list_all().unwrap().len(), 4);
    }

    // Tests the delete key on an empty view.
    // Given: no tasks at all
    // When: "D" is pressed
    // Then: the mode stays Tree (there is nothing to delete)
    #[test]
    fn shift_d_on_empty_view_is_a_no_op() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        press(&mut app, &db, "D");

        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests deleting the last remaining task.
    // Given: a single root task with the cursor on it
    // When: the leaf is deleted via "D" (no confirmation)
    // Then: the view is empty and no cursor row remains (no panic)
    #[test]
    fn delete_last_task_leaves_empty_view() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "only", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "D");

        assert!(app.rows.is_empty());
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests that deleting inside a zoom keeps the zoom.
    // Given: root a > children x, y, zoomed on a with the cursor on x
    // When: the leaf x is deleted via "D" (no confirmation)
    // Then: the zoom root stays a and the cursor lands on the sibling y
    #[test]
    fn delete_inside_zoom_keeps_zoom_root() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        let y = db.create_task(tail(Some(a)), "y", Some(status)).unwrap().id;
        let mut app = app_for(&db, db.list_all().unwrap());
        app.zoom_root = Some(a);
        app.rebuild_rows();
        app.select_task(x);

        press(&mut app, &db, "D");

        assert_eq!(app.zoom_root, Some(a));
        assert_eq!(selected_id(&app), Some(y));
    }

    // Tests the defensive fallback when the zoom root disappears.
    // Given: a view zoomed on a task id that no longer exists in the task
    //        list (e.g. removed by a future delete feature)
    // When: rows are rebuilt
    // Then: the zoom is dropped so the view falls back to the real roots
    //       instead of rendering an empty screen
    #[test]
    fn rebuild_clears_zoom_when_root_is_gone() {
        let mut app = test_app(vec![task(1, None, 0)]);
        app.zoom_root = Some(999);

        app.rebuild_rows();

        assert_eq!(app.zoom_root, None);
        assert_eq!(selected_id(&app), Some(1));
    }

    // Tests that undo brings a restored subtree into view.
    // Given: a collapsed subtree a > x > leaf deleted through the engine,
    //        with the app reloaded afterwards
    // When: "u" is pressed
    // Then: the subtree is back, its inner ancestors are expanded so every
    //       restored task is visible, the cursor lands on the subtree root,
    //       and the status line names the undone action
    #[test]
    fn u_undoes_delete_expands_ancestors_and_selects_restored_task() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        db.create_task(tail(Some(x)), "leaf", Some(status)).unwrap();
        db.delete_subtree(a).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "u");

        assert_eq!(db.list_all().unwrap().len(), 3);
        assert!(
            app.expanded.contains(&a),
            "restored parent must be expanded"
        );
        assert!(
            app.expanded.contains(&x),
            "restored parent must be expanded"
        );
        assert_eq!(selected_id(&app), Some(a));
        assert_eq!(app.status_line.as_deref(), Some("undid: delete \"a\""));
    }

    // Tests undo with an empty history.
    // Given: an app over a database where nothing has been changed
    // When: "u" is pressed
    // Then: nothing happens except a "nothing to undo" notice
    #[test]
    fn u_with_empty_history_reports_nothing_to_undo() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        press(&mut app, &db, "u");

        assert_eq!(app.status_line.as_deref(), Some("nothing to undo"));
        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests undoing a creation, where no affected task survives.
    // Given: a task created through the app's input flow
    // When: "u" is pressed
    // Then: the task is gone again, the view is empty without a crash, and
    //       the status line names the undone creation
    #[test]
    fn u_after_create_removes_task_and_reports() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        app.run_command(id::CREATE_TASK);
        press(&mut app, &db, "t");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(db.list_all().unwrap().len(), 1);

        press(&mut app, &db, "u");

        assert!(db.list_all().unwrap().is_empty());
        assert!(app.rows.is_empty());
        assert_eq!(app.status_line.as_deref(), Some("undid: create \"t\""));
    }

    // Tests creating a sibling while another process moves the selected
    // task: the new task follows the sibling instead of landing at its old
    // position.
    // Given: roots p (expanded) and q, task x under p selected, and sibling
    //        creation started in the TUI
    // When: a second handle moves x under q, then the title is submitted
    // Then: the new task sits under q right after x, and the cursor is on it
    #[test]
    fn sibling_created_after_a_task_moved_meanwhile_follows_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "tui").unwrap();
        let mcp = Db::open(&path, "mcp:test").unwrap();
        let status = db.default_status_id().unwrap();
        let p = db.create_task(tail(None), "p", Some(status)).unwrap();
        let q = db.create_task(tail(None), "q", Some(status)).unwrap();
        let x = db.create_task(tail(Some(p.id)), "x", Some(status)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.expanded.insert(p.id);
        app.rebuild_rows();
        app.select_task(x.id);
        app.run_command(id::CREATE_TASK);

        mcp.reparent(x.id, tail(Some(q.id))).unwrap();
        press(&mut app, &db, "new");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert_eq!(child_titles(&db, q.id), ["x", "new"]);
        let selected = app.selected_task_id().unwrap();
        assert_eq!(
            db.list_all()
                .unwrap()
                .into_iter()
                .find(|t| t.id == selected)
                .unwrap()
                .title,
            "new"
        );
    }

    // Tests that undoing another process's step names who made it.
    // Given: a file database where a second handle (actor "mcp:test")
    //        created task "X", and the TUI app loaded on its own handle
    // When: "u" is pressed in the TUI
    // Then: the task is gone and the status line reads
    //       `undid (mcp:test): create "X"`
    #[test]
    fn u_on_another_actors_step_names_the_actor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let db = Db::open(&path, "tui").unwrap();
        let mcp = Db::open(&path, "mcp:test").unwrap();
        let status = mcp.default_status_id().unwrap();
        mcp.create_task(tail(None), "X", Some(status)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "u");

        assert!(db.list_all().unwrap().is_empty());
        assert_eq!(
            app.status_line.as_deref(),
            Some("undid (mcp:test): create \"X\"")
        );
    }

    // Tests that undo drops the zoom when the restored task is outside it.
    // Given: two roots a and b, with a deleted through the engine and the
    //        app zoomed on b
    // When: "u" is pressed
    // Then: the zoom is cleared so the restored root a is visible, and the
    //       cursor lands on it
    #[test]
    fn u_unzooms_when_restored_task_is_outside_zoom() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let b = db.create_task(tail(None), "b", Some(status)).unwrap().id;
        db.create_task(tail(Some(b)), "inside", Some(status))
            .unwrap();
        db.delete_subtree(a).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.zoom_root = Some(b);
        app.rebuild_rows();

        press(&mut app, &db, "u");

        assert_eq!(app.zoom_root, None);
        assert_eq!(selected_id(&app), Some(a));
    }

    // Tests that undo keeps the zoom when the restored task is inside it.
    // Given: root b > child x, with x deleted through the engine and the
    //        app zoomed on b
    // When: "u" is pressed
    // Then: the zoom stays on b and the cursor lands on the restored x
    #[test]
    fn u_keeps_zoom_when_restored_task_is_inside_zoom() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let b = db.create_task(tail(None), "b", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(b)), "x", Some(status)).unwrap().id;
        db.delete_subtree(x).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.zoom_root = Some(b);
        app.rebuild_rows();

        press(&mut app, &db, "u");

        assert_eq!(app.zoom_root, Some(b));
        assert_eq!(selected_id(&app), Some(x));
    }

    // Tests redo after an undo.
    // Given: a deleted root whose deletion was undone via "u"
    // When: "U" is pressed
    // Then: the task is deleted again and the status line names the redone
    //       action; a further "U" reports nothing to redo
    #[test]
    fn shift_u_redoes_the_undone_delete() {
        let db = Db::open_in_memory("test").unwrap();
        let a = db
            .create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap()
            .id;
        db.delete_subtree(a).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "u");
        assert_eq!(db.list_all().unwrap().len(), 1);

        press(&mut app, &db, "U");

        assert!(db.list_all().unwrap().is_empty());
        assert_eq!(app.status_line.as_deref(), Some("redid: delete \"a\""));

        press(&mut app, &db, "U");
        assert_eq!(app.status_line.as_deref(), Some("nothing to redo"));
    }

    // Tests that undoing a status edit refreshes the loaded statuses.
    // Given: a status renamed through the engine, with the app started
    //        after the rename
    // When: "u" is pressed
    // Then: the app's status list shows the original label again and the
    //       status line names the undone action
    #[test]
    fn u_after_status_edit_reloads_statuses() {
        let db = Db::open_in_memory("test").unwrap();
        let victim = db.list_statuses().unwrap()[1].id;
        let old_label = db.list_statuses().unwrap()[1].label.clone();
        db.update_status_label(victim, "renamed").unwrap();
        let mut app = app_for(&db, vec![]);
        assert_eq!(app.statuses[1].label, "renamed");

        press(&mut app, &db, "u");

        assert_eq!(app.statuses[1].label, old_label);
        let message = app.status_line.as_deref().unwrap();
        assert!(message.starts_with("undid: rename status"));
    }

    /// Renames the label of the modal's current row by appending `suffix`.
    fn append_to_label(app: &mut App, db: &Db, suffix: &str) {
        app.handle_key(db, key::Key::Enter).unwrap();
        press(app, db, suffix);
        app.handle_key(db, key::Key::Enter).unwrap();
    }

    // Tests that a modal session lands as one outer undo step.
    // Given: a status-management session with two edits (a label rename and
    //        a reorder), closed with Esc
    // When: "u" is pressed once back in the tree
    // Then: both edits are reverted together (full status snapshot match),
    //       the status line names the session, and "U" reapplies it whole
    #[test]
    fn u_after_modal_close_reverts_whole_session() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses_before = db.list_statuses().unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        append_to_label(&mut app, &db, "x");
        press(&mut app, &db, "J");
        let statuses_edited = db.list_statuses().unwrap();
        app.handle_key(&db, key::Key::Esc).unwrap();

        press(&mut app, &db, "u");
        assert_eq!(db.list_statuses().unwrap(), statuses_before);
        assert_eq!(app.statuses, statuses_before);
        assert_eq!(app.status_line.as_deref(), Some("undid: edit statuses"));

        press(&mut app, &db, "U");
        assert_eq!(db.list_statuses().unwrap(), statuses_edited);
        assert_eq!(app.status_line.as_deref(), Some("redid: edit statuses"));
    }

    // Tests that undo inside the modal cannot reach earlier task edits.
    // Given: a task created before the modal was opened, and a modal with
    //        no edits of its own
    // When: "u" is pressed inside the modal
    // Then: the task survives, the modal stays open, and the status line
    //       reports there is nothing to undo
    #[test]
    fn modal_undo_does_not_descend_into_pre_modal_history() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        app.run_command(id::CREATE_TASK);
        press(&mut app, &db, "t");
        app.handle_key(&db, key::Key::Enter).unwrap();
        open_manage(&mut app, &db);

        press(&mut app, &db, "u");

        assert!(matches!(app.mode, Mode::StatusManage(_)));
        assert_eq!(app.status_line.as_deref(), Some("nothing to undo"));
        assert_eq!(db.list_all().unwrap().len(), 1);
    }

    // Tests fine-grained undo and redo inside the modal.
    // Given: an open modal in which the first status's label was renamed
    // When: "u" and then "U" are pressed inside the modal
    // Then: the undo restores the old label in the reloaded table and names
    //       the edit; the redo brings the new label back
    #[test]
    fn modal_undo_and_redo_step_through_session_edits() {
        let db = Db::open_in_memory("test").unwrap();
        let old_label = db.list_statuses().unwrap()[0].label.clone();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        append_to_label(&mut app, &db, "x");

        press(&mut app, &db, "u");
        assert!(matches!(app.mode, Mode::StatusManage(_)));
        assert_eq!(app.statuses[0].label, old_label);
        let message = app.status_line.as_deref().unwrap();
        assert!(message.starts_with("undid: rename status"));

        press(&mut app, &db, "U");
        assert_eq!(app.statuses[0].label, format!("{old_label}x"));
        let message = app.status_line.as_deref().unwrap();
        assert!(message.starts_with("redid: rename status"));
    }

    // Tests that an edit-free modal session leaves the history untouched.
    // Given: a task creation undone before the modal (redo holds it), and a
    //        modal opened and closed without edits
    // When: "U" is pressed back in the tree
    // Then: the stashed redo still works and recreates the task — no empty
    //       "edit statuses" step was recorded in either direction
    #[test]
    fn modal_without_edits_leaves_history_untouched() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        app.run_command(id::CREATE_TASK);
        press(&mut app, &db, "t");
        app.handle_key(&db, key::Key::Enter).unwrap();
        press(&mut app, &db, "u");
        assert!(db.list_all().unwrap().is_empty());
        open_manage(&mut app, &db);
        app.handle_key(&db, key::Key::Esc).unwrap();

        press(&mut app, &db, "U");

        assert_eq!(app.status_line.as_deref(), Some("redid: create \"t\""));
        assert_eq!(db.list_all().unwrap().len(), 1);
    }

    // Tests that a modal undo which empties the table cursor row clamps it.
    // Given: a modal session whose only edit is adding a status, with the
    //        cursor left on the new last row
    // When: "u" is pressed inside the modal
    // Then: the added status is gone and the cursor sits on a valid row
    #[test]
    fn modal_undo_of_add_clamps_cursor_row() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        press(&mut app, &db, "n");
        press(&mut app, &db, "review");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(manage_state(&app).row, 5);

        press(&mut app, &db, "u");

        assert_eq!(app.statuses.len(), 5);
        assert!(manage_state(&app).row < app.statuses.len());
    }

    // Tests that "e" requests an external-editor session for the selection.
    // Given: two database tasks with the cursor on the second one
    // When: "e" is pressed in the Tree context
    // Then: the app records a pending note edit for that task (the event
    //       loop, which owns the terminal, performs the actual handover)
    //       and stays in Tree mode
    #[test]
    fn e_requests_note_edit_for_selected_task() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(target.id);

        app.handle_key(&db, key::Key::Char('e')).unwrap();

        assert_eq!(app.pending_note_edit, Some(target.id));
        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests "e" on an empty view.
    // Given: no tasks at all
    // When: "e" is pressed
    // Then: no note edit is requested
    #[test]
    fn e_on_empty_view_requests_nothing() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        app.handle_key(&db, key::Key::Char('e')).unwrap();

        assert_eq!(app.pending_note_edit, None);
    }

    /// Creates roots a, b, c where b has children x and y, and returns the
    /// ids of (a, b, c).
    fn three_roots_with_b_subtree(db: &Db) -> (i64, i64, i64) {
        let (a, b, c) = three_roots(db);
        let status = default_status(db);
        db.create_task(tail(Some(b)), "x", Some(status)).unwrap();
        db.create_task(tail(Some(b)), "y", Some(status)).unwrap();
        (a, b, c)
    }

    // Tests yanking a task that has children.
    // Given: roots a, b, c where b has children x and y, cursor on b
    // When: "y" is pressed
    // Then: the status line names b and the subtree size, and the database
    //       is unchanged
    #[test]
    fn y_yanks_subtree_and_reports_its_size() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);
        let tasks_before = db.list_all().unwrap();

        press(&mut app, &db, "y");

        assert_eq!(app.status_line.as_deref(), Some("yanked \"b\" (3 tasks)"));
        assert_eq!(db.list_all().unwrap(), tasks_before);
    }

    // Tests yanking with nothing selected.
    // Given: an empty tree
    // When: "y" is pressed, then "p"
    // Then: the yank does nothing (no error, no message), and the paste
    //       reports that nothing was yanked
    #[test]
    fn y_on_empty_tree_does_nothing() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        press(&mut app, &db, "y");

        assert_eq!(app.status_line, None);

        press(&mut app, &db, "p");

        assert_eq!(app.status_line.as_deref(), Some("nothing yanked"));
    }

    /// Id of the root-level task at `position` in display order.
    fn root_id_at(db: &Db, position: usize) -> i64 {
        db.list_children(None).unwrap()[position].id
    }

    fn child_titles(db: &Db, parent_id: i64) -> Vec<String> {
        db.list_children(Some(parent_id))
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect()
    }

    // Tests pasting before anything was yanked.
    // Given: roots a, b, c and an empty register
    // When: "p" is pressed
    // Then: the status line says nothing is yanked and the database is
    //       unchanged
    #[test]
    fn p_with_empty_register_reports_nothing_yanked() {
        let db = Db::open_in_memory("test").unwrap();
        three_roots(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        let tasks_before = db.list_all().unwrap();

        press(&mut app, &db, "p");

        assert_eq!(app.status_line.as_deref(), Some("nothing yanked"));
        assert_eq!(db.list_all().unwrap(), tasks_before);
    }

    // Tests pasting a yanked subtree as the next sibling.
    // Given: roots a, b, c where b has children x and y; b is yanked and
    //        the cursor then moved to a
    // When: "p" is pressed
    // Then: a copy of b with its children lands right after a, the cursor
    //       sits on the copy, the copy stays collapsed, and the status line
    //       names what was pasted
    #[test]
    fn p_pastes_copy_after_selected_task_and_selects_it() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);
        press(&mut app, &db, "y");
        app.select_task(a);

        press(&mut app, &db, "p");

        assert_eq!(root_titles(&db), ["a", "b", "b", "c"]);
        let copy = root_id_at(&db, 1);
        assert_ne!(copy, b);
        assert_eq!(child_titles(&db, copy), ["x", "y"]);
        assert_eq!(selected_id(&app), Some(copy));
        assert!(!app.expanded.contains(&copy));
        assert_eq!(app.status_line.as_deref(), Some("pasted \"b\" (3 tasks)"));
    }

    // Tests that the register is independent of the yanked tasks.
    // Given: roots a, b, c where b has children x and y; b is yanked, then
    //        its subtree is deleted ("D" opens the prompt, "y" answers it),
    //        which leaves the cursor on c
    // When: "p" is pressed
    // Then: the full copy of b is pasted after c
    #[test]
    fn p_pastes_after_the_yanked_task_was_deleted() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);
        press(&mut app, &db, "y");
        press(&mut app, &db, "D");
        let confirm_delete = "y";
        press(&mut app, &db, confirm_delete);
        assert_eq!(root_titles(&db), ["a", "c"]);

        press(&mut app, &db, "p");

        assert_eq!(root_titles(&db), ["a", "c", "b"]);
        assert_eq!(child_titles(&db, root_id_at(&db, 2)), ["x", "y"]);
    }

    // Tests undoing a paste.
    // Given: roots a, b, c where b has children x and y; b is yanked and
    //        pasted after it
    // When: "u" is pressed
    // Then: the whole copy disappears in one step and the tasks are exactly
    //       as before the paste
    #[test]
    fn u_after_p_removes_the_whole_copy() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);
        let tasks_before = db.list_all().unwrap();
        press(&mut app, &db, "yp");

        press(&mut app, &db, "u");

        assert_eq!(db.list_all().unwrap(), tasks_before);
    }

    // Tests pasting as the last child of a collapsed task.
    // Given: roots a, b, c where b has children x and y and is collapsed;
    //        a is yanked and the cursor then moved to b
    // When: "P" is pressed
    // Then: a copy of a becomes b's last child, b is expanded so the copy
    //       is visible, and the cursor sits on the copy
    #[test]
    fn shift_p_pastes_copy_as_last_child_and_expands_parent() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(a);
        press(&mut app, &db, "y");
        app.select_task(b);

        press(&mut app, &db, "P");

        assert_eq!(child_titles(&db, b), ["x", "y", "a"]);
        let copy = db.list_children(Some(b)).unwrap()[2].id;
        assert!(app.expanded.contains(&b));
        assert_eq!(selected_id(&app), Some(copy));
    }

    // Tests that pasting does not consume the register.
    // Given: roots a, b, c where b has children x and y; b is yanked and
    //        the cursor stays on b
    // When: "p" is pressed twice
    // Then: two distinct copies of b, each with children x and y, follow
    //       the original
    #[test]
    fn p_twice_pastes_two_distinct_copies() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);
        press(&mut app, &db, "y");

        press(&mut app, &db, "pp");

        assert_eq!(root_titles(&db), ["a", "b", "b", "b", "c"]);
        let (first, second) = (root_id_at(&db, 2), root_id_at(&db, 3));
        assert!(first != b && second != b && first != second);
        assert_eq!(child_titles(&db, first), ["x", "y"]);
        assert_eq!(child_titles(&db, second), ["x", "y"]);
    }

    // Tests that a second yank replaces the register.
    // Given: roots a, b, c where b has children x and y; a is yanked, then
    //        b is yanked
    // When: "p" is pressed on b
    // Then: the pasted copy is of b (with x and y), not of a
    #[test]
    fn y_again_overwrites_the_register() {
        let db = Db::open_in_memory("test").unwrap();
        let (a, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(a);
        press(&mut app, &db, "y");
        app.select_task(b);
        press(&mut app, &db, "y");

        press(&mut app, &db, "p");

        assert_eq!(root_titles(&db), ["a", "b", "b", "c"]);
        assert_eq!(child_titles(&db, root_id_at(&db, 2)), ["x", "y"]);
        assert_eq!(app.status_line.as_deref(), Some("pasted \"b\" (3 tasks)"));
    }

    // Tests pasting a subtree into itself.
    // Given: roots a, b, c where b has children x and y; b is yanked and
    //        the cursor stays on b
    // When: "P" is pressed
    // Then: b's children become x, y and a copy of b whose own children are
    //       just x and y: the copy holds the subtree as it was at yank time
    //       and does not include itself
    #[test]
    fn shift_p_into_own_subtree_copies_the_yank_time_snapshot() {
        let db = Db::open_in_memory("test").unwrap();
        let (_, b, _) = three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        app.select_task(b);
        press(&mut app, &db, "y");

        press(&mut app, &db, "P");

        assert_eq!(child_titles(&db, b), ["x", "y", "b"]);
        let copy = db.list_children(Some(b)).unwrap()[2].id;
        assert_eq!(child_titles(&db, copy), ["x", "y"]);
        assert_eq!(db.count_subtree(b).unwrap(), 6);
    }

    // Tests pasting into a tree that became empty.
    // Given: a single root task a, which is yanked and then deleted (a
    //        leaf, so without a prompt), leaving the tree empty
    // When: "p" is pressed
    // Then: a copy of a is created at the root level and selected
    #[test]
    fn p_into_empty_tree_creates_root_copy_and_selects_it() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "a", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "y");
        press(&mut app, &db, "D");
        assert!(db.list_all().unwrap().is_empty());

        press(&mut app, &db, "p");

        assert_eq!(root_titles(&db), ["a"]);
        assert_eq!(selected_id(&app), Some(root_id_at(&db, 0)));
    }

    use crate::query_view::Focus;

    fn query_state(app: &App) -> &query_view::QueryState {
        let Mode::Query(state) = &app.mode else {
            panic!("expected the query view to be open");
        };
        state
    }

    fn result_titles(app: &App) -> Vec<String> {
        query_state(app)
            .results
            .iter()
            .map(|task| task.title.clone())
            .collect()
    }

    /// The seeded status whose kind is done ("Done").
    fn done_status(db: &Db) -> i64 {
        db.list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.kind == engine::StatusKind::Done)
            .unwrap()
            .id
    }

    // Tests that "f" opens the filter menu and "o" narrows the view.
    // Given: one done root task, visible under the default all filter
    // When: "f" is pressed, then "o"
    // Then: the menu opens (FilterSelect context), the filter becomes
    //       Open, the mode returns to Tree, and the done task's row is gone
    #[test]
    fn f_then_o_hides_finished_tasks_in_tree() {
        let db = Db::open_in_memory("test").unwrap();
        let done = db
            .create_task(tail(None), "done work", Some(done_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        assert_eq!(
            selected_id(&app),
            Some(done.id),
            "the default filter shows done tasks"
        );

        press(&mut app, &db, "f");
        assert!(matches!(app.mode, Mode::FilterSelect));
        assert_eq!(app.context(), command::Context::FilterSelect);
        press(&mut app, &db, "o");

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(app.filter, engine::Filter::Open);
        assert!(app.rows.is_empty(), "the open filter hides done tasks");
    }

    // Tests narrowing the tree to categories (tasks without a status).
    // Given: a category and a task with the default status
    // When: "f" then "-" are pressed
    // Then: the filter becomes NoStatus and only the category's row is left
    #[test]
    fn f_then_dash_shows_only_categories() {
        let db = Db::open_in_memory("test").unwrap();
        let category = db.create_task(tail(None), "category", None).unwrap();
        db.create_task(tail(None), "task", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "f-");

        assert_eq!(app.filter, engine::Filter::NoStatus);
        assert_eq!(app.rows.len(), 1);
        assert_eq!(selected_id(&app), Some(category.id));
    }

    // Tests filtering the tree to one status from the menu.
    // Given: a task on the default status and one on the "Doing" status
    //        (seeded menu key "d")
    // When: "f" then "d" are pressed
    // Then: the filter becomes Status(Doing) and only that task's row is
    //       left in the tree
    #[test]
    fn f_then_status_key_filters_tree_to_that_status() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "other", Some(default_status(&db)))
            .unwrap();
        let statuses = db.list_statuses().unwrap();
        let doing = statuses.iter().find(|s| s.key == 'd').unwrap().id;
        let target = db
            .create_task(tail(None), "doing work", Some(doing))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "fd");

        assert_eq!(app.filter, engine::Filter::Status(doing));
        assert_eq!(app.rows.len(), 1);
        assert_eq!(selected_id(&app), Some(target.id));
    }

    // Tests cancelling the filter menu.
    // Given: the filter menu opened from the tree
    // When: Esc is pressed
    // Then: the mode returns to Tree and the filter is unchanged
    #[test]
    fn esc_cancels_filter_menu_without_change() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "f");

        app.handle_key(&db, key::Key::Esc).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(app.filter, engine::Filter::All);
    }

    // Tests that keys not bound to any filter are ignored.
    // Given: the filter menu opened from the tree, where "z" names neither
    //        a fixed choice nor a seeded status key
    // When: "z" is pressed
    // Then: the menu stays open and the filter is unchanged
    #[test]
    fn unbound_key_in_filter_menu_is_ignored() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        press(&mut app, &db, "fz");

        assert!(matches!(app.mode, Mode::FilterSelect));
        assert_eq!(app.filter, engine::Filter::All);
    }

    // Tests that "/" opens the query view listing everything under the
    // current filter.
    // Given: an open task and a done task under the default all filter
    // When: "/" is pressed
    // Then: the mode becomes Query with the text edit focused (Input
    //       context for the footer) and the results hold both tasks — the
    //       empty query means "filter and sort only"
    #[test]
    fn slash_opens_query_with_all_tasks_under_filter() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "open work", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "done work", Some(done_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "/");

        assert_eq!(query_state(&app).focus, Focus::Edit);
        assert_eq!(app.context(), command::Context::Input);
        assert_eq!(result_titles(&app), ["open work", "done work"]);
    }

    // Tests that every keystroke of the search text re-runs the search.
    // Given: tasks "design" and "deploy", with the query edit open
    // When: "de" then "s" are typed
    // Then: after "de" both tasks match; after "des" only "design" is left
    #[test]
    fn typing_in_query_edit_reruns_search_incrementally() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        db.create_task(tail(None), "design", Some(status)).unwrap();
        db.create_task(tail(None), "deploy", Some(status)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "/de");
        assert_eq!(result_titles(&app), ["design", "deploy"]);

        press(&mut app, &db, "s");
        assert_eq!(result_titles(&app), ["design"]);
    }

    // Tests that a Japanese two-character word in a note is found.
    // Given: a task whose note contains "設計" and one that does not
    // When: "設計" is typed into the query edit
    // Then: only the task with the note hit remains in the results
    #[test]
    fn query_finds_japanese_word_in_note() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let hit = db.create_task(tail(None), "auth", Some(status)).unwrap();
        db.set_note(hit.id, "JWT の設計を検討").unwrap();
        db.create_task(tail(None), "other", Some(status)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());

        press(&mut app, &db, "/設計");

        assert_eq!(result_titles(&app), ["auth"]);
    }

    // Tests leaving the query edit with Esc.
    // Given: an open query edit
    // When: Esc is pressed
    // Then: the mode returns to Tree
    #[test]
    fn esc_in_query_edit_returns_to_tree() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "/");

        app.handle_key(&db, key::Key::Esc).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests browsing the results after confirming the search text.
    // Given: three matching tasks and the query edit open
    // When: Enter confirms the text, then j/j/k and ge/gg move the cursor
    // Then: the focus is Browse (Query context) and the selection follows
    //       each movement, clamped to the result range
    #[test]
    fn enter_switches_to_browse_where_jk_and_gg_ge_move() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        for title in ["a", "b", "c"] {
            db.create_task(tail(None), title, Some(status)).unwrap();
        }
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/");

        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(query_state(&app).focus, Focus::Browse);
        assert_eq!(app.context(), command::Context::Query);

        press(&mut app, &db, "jj");
        assert_eq!(query_state(&app).selected, 2);
        press(&mut app, &db, "j");
        assert_eq!(query_state(&app).selected, 2, "clamped at the last item");
        press(&mut app, &db, "k");
        assert_eq!(query_state(&app).selected, 1);
        press(&mut app, &db, "gg");
        assert_eq!(query_state(&app).selected, 0);
        press(&mut app, &db, "ge");
        assert_eq!(query_state(&app).selected, 2);
    }

    // Tests reopening the text edit from the browse focus.
    // Given: a browsed query whose text is "de"
    // When: "/" is pressed
    // Then: the focus returns to Edit with the text preserved and the
    //       cursor at its end, ready to continue typing
    #[test]
    fn slash_in_browse_reopens_edit_with_text_preserved() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "design", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/de");
        app.handle_key(&db, key::Key::Enter).unwrap();

        press(&mut app, &db, "/");

        let state = query_state(&app);
        assert_eq!(state.focus, Focus::Edit);
        assert_eq!(state.editor.text(), "de");
        assert_eq!(state.editor.cursor(), "de".len());
    }

    // Tests picking a sort order from the sort menu.
    // Given: tasks created in the order b (due 2026-02-01), a (due
    //        2026-01-01), c (no due), browsed with the default tree order
    // When: "," opens the sort menu and "d" picks the due sort
    // Then: the results reorder to earliest due first with the dateless
    //       task last, and the focus returns to Browse
    #[test]
    fn comma_then_d_sorts_results_by_due() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let b = db.create_task(tail(None), "b", Some(status)).unwrap();
        db.set_due(b.id, Some("2026-02-01")).unwrap();
        let a = db.create_task(tail(None), "a", Some(status)).unwrap();
        db.set_due(a.id, Some("2026-01-01")).unwrap();
        db.create_task(tail(None), "c", Some(status)).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(result_titles(&app), ["b", "a", "c"], "tree order at first");

        press(&mut app, &db, ",");
        assert_eq!(query_state(&app).focus, Focus::SortMenu);
        assert_eq!(app.context(), command::Context::SortSelect);
        press(&mut app, &db, "d");

        let state = query_state(&app);
        assert_eq!(state.focus, Focus::Browse);
        assert_eq!(state.sort, engine::Sort::Due);
        assert_eq!(result_titles(&app), ["a", "b", "c"]);
    }

    // Tests cancelling the sort menu.
    // Given: an open sort menu over a browsed query
    // When: Esc is pressed
    // Then: the focus returns to Browse with the sort unchanged
    #[test]
    fn esc_cancels_sort_menu_without_change() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "/");
        app.handle_key(&db, key::Key::Enter).unwrap();
        press(&mut app, &db, ",");

        app.handle_key(&db, key::Key::Esc).unwrap();

        let state = query_state(&app);
        assert_eq!(state.focus, Focus::Browse);
        assert_eq!(state.sort, engine::Sort::TreeOrder);
    }

    // Tests changing the filter from inside the query view.
    // Given: an open task and a done task, browsed under the default all
    //        filter (results show both)
    // When: "f" opens the filter menu and "o" picks the open filter
    // Then: the results drop the done task, the shared app filter becomes
    //       Open (so the tree follows), and the focus is Browse
    #[test]
    fn f_in_browse_refilters_results_and_tree() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "open work", Some(default_status(&db)))
            .unwrap();
        db.create_task(tail(None), "done work", Some(done_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(result_titles(&app), ["open work", "done work"]);

        press(&mut app, &db, "f");
        assert_eq!(query_state(&app).focus, Focus::FilterMenu);
        assert_eq!(app.context(), command::Context::FilterSelect);
        press(&mut app, &db, "o");

        assert_eq!(query_state(&app).focus, Focus::Browse);
        assert_eq!(app.filter, engine::Filter::Open);
        assert_eq!(result_titles(&app), ["open work"]);
        assert_eq!(app.rows.len(), 1, "the tree follows the shared filter");
    }

    // Tests both ways of leaving the browse focus.
    // Given: a browsed query
    // When: "q" is pressed; the query is reopened and Esc is pressed
    // Then: both keys return the app to the Tree mode
    #[test]
    fn q_and_esc_close_query_browse() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);

        press(&mut app, &db, "/");
        app.handle_key(&db, key::Key::Enter).unwrap();
        press(&mut app, &db, "q");
        assert!(matches!(app.mode, Mode::Tree));

        press(&mut app, &db, "/");
        app.handle_key(&db, key::Key::Enter).unwrap();
        app.handle_key(&db, key::Key::Esc).unwrap();
        assert!(matches!(app.mode, Mode::Tree));
    }

    // Tests yanking a search result and pasting it in the tree.
    // Given: roots a, b, c where b has children x and y, cursor on a, and
    //        the query view browsing the search "b" (only b matches)
    // When: "y" is pressed; then Esc closes the view and "p" is pressed
    // Then: the view stays open in Browse focus with b's subtree announced
    //       in the status line, and back in the tree the copy of b is
    //       pasted after a
    #[test]
    fn y_in_query_browse_yanks_result_for_pasting_in_tree() {
        let db = Db::open_in_memory("test").unwrap();
        three_roots_with_b_subtree(&db);
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/b");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(result_titles(&app), ["b"]);

        press(&mut app, &db, "y");

        assert_eq!(query_state(&app).focus, Focus::Browse);
        assert_eq!(app.status_line.as_deref(), Some("yanked \"b\" (3 tasks)"));

        app.handle_key(&db, key::Key::Esc).unwrap();
        press(&mut app, &db, "p");

        assert_eq!(root_titles(&db), ["a", "b", "b", "c"]);
        assert_eq!(child_titles(&db, root_id_at(&db, 1)), ["x", "y"]);
    }

    // Tests that task-editing keys are inert while browsing results.
    // Given: a browsed query over one task
    // When: the tree keys "r" (rename), "D" (delete) and "t" (due) are
    //       pressed
    // Then: the query view stays open in Browse focus and the task is
    //       untouched — the query view is read-only
    #[test]
    fn edit_keys_are_inert_while_browsing() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "keep", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/");
        app.handle_key(&db, key::Key::Enter).unwrap();

        press(&mut app, &db, "rDt");

        assert_eq!(query_state(&app).focus, Focus::Browse);
        let tasks = db.list_all().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "keep");
        assert_eq!(tasks[0].due, None);
    }

    // Tests jumping from a result to its place in the tree.
    // Given: a chain a > x > leaf (all collapsed) plus a root b, with the
    //        app zoomed on b and the query browsing a hit on "leaf"
    // When: Enter is pressed on the result
    // Then: the app returns to the tree, drops the zoom (the target is
    //       outside it), expands the target's ancestors and selects it
    #[test]
    fn enter_jumps_to_result_expanding_ancestors_and_unzooming() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        let leaf = db
            .create_task(tail(Some(x)), "leaf", Some(status))
            .unwrap()
            .id;
        let b = db.create_task(tail(None), "b", Some(status)).unwrap().id;
        let mut app = app_for(&db, db.list_all().unwrap());
        app.zoom_root = Some(b);
        app.rebuild_rows();
        press(&mut app, &db, "/leaf");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert_eq!(result_titles(&app), ["leaf"]);

        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(app.zoom_root, None);
        assert!(app.expanded.contains(&a), "ancestors must be expanded");
        assert!(app.expanded.contains(&x), "ancestors must be expanded");
        assert_eq!(selected_id(&app), Some(leaf));
    }

    // Tests that a jump inside the zoomed subtree keeps the zoom.
    // Given: root a > child x with the app zoomed on a, browsing a hit on x
    // When: Enter is pressed on the result
    // Then: the zoom stays on a and the cursor lands on x
    #[test]
    fn enter_jump_inside_zoom_keeps_zoom_root() {
        let db = Db::open_in_memory("test").unwrap();
        let status = default_status(&db);
        let a = db.create_task(tail(None), "a", Some(status)).unwrap().id;
        let x = db.create_task(tail(Some(a)), "x", Some(status)).unwrap().id;
        let mut app = app_for(&db, db.list_all().unwrap());
        app.zoom_root = Some(a);
        app.rebuild_rows();
        press(&mut app, &db, "/x");
        app.handle_key(&db, key::Key::Enter).unwrap();

        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Tree));
        assert_eq!(app.zoom_root, Some(a));
        assert_eq!(selected_id(&app), Some(x));
    }

    // Tests browsing an empty result list.
    // Given: a query whose text matches nothing, confirmed into browse
    // When: movement keys and Enter are pressed
    // Then: nothing crashes and the jump is a no-op (the view stays open,
    //       there is nothing to jump to)
    #[test]
    fn browse_with_no_matches_ignores_movement_and_jump() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "design", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/zzz");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert!(query_state(&app).results.is_empty());

        press(&mut app, &db, "jk");
        app.handle_key(&db, key::Key::Enter).unwrap();

        assert!(matches!(app.mode, Mode::Query(_)));
    }

    // Tests yanking from an empty result list.
    // Given: a query whose text matches nothing, confirmed into browse, and
    //        an empty register
    // When: "y" is pressed; then Esc closes the view and "p" is pressed
    // Then: the yank is a no-op (no panic, the view stays in Browse focus,
    //       the status line is unchanged), and the paste in the tree
    //       reports that nothing was yanked
    #[test]
    fn y_in_browse_with_no_matches_yanks_nothing() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_task(tail(None), "design", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/zzz");
        app.handle_key(&db, key::Key::Enter).unwrap();
        assert!(query_state(&app).results.is_empty());
        let status_before = app.status_line.clone();

        press(&mut app, &db, "y");

        assert_eq!(query_state(&app).focus, Focus::Browse);
        assert_eq!(app.status_line, status_before);

        app.handle_key(&db, key::Key::Esc).unwrap();
        press(&mut app, &db, "p");

        assert_eq!(app.status_line.as_deref(), Some("nothing yanked"));
        assert_eq!(root_titles(&db), ["design"]);
    }

    /// Renders one frame into an off-screen terminal and returns its rows as
    /// plain strings, so layout assertions can read the screen as text.
    fn rendered_rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    // Tests drawing the due-date calendar, on a normal and a tiny screen.
    // Given: a task due 2026-12-24 with the calendar open
    // When: frames are rendered at 60x20 and at 10x4
    // Then: the normal frame shows the month title and weekday line inside
    //       the popup; the tiny one renders without panicking
    #[test]
    fn calendar_popup_is_drawn_and_survives_a_tiny_screen() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        db.set_due(target.id, Some("2026-12-24")).unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        app.handle_key(&db, key::Key::Char('t')).unwrap();

        let screen = rendered_rows(&mut app, 60, 20).join("\n");
        rendered_rows(&mut app, 10, 4);

        assert!(screen.contains("December 2026"), "{screen}");
        assert!(screen.contains("Mo Tu We Th Fr Sa Su"), "{screen}");
    }

    // Tests that the calendar's top edge stays put while months of four,
    // five and six weeks change only its height.
    // Given: a task with the calendar open on 2026-12 (five weeks)
    // When: frames are rendered there, on 2027-02 (four weeks) and on
    //       2027-05 (six weeks)
    // Then: the popup's top border is on the same row in all three
    #[test]
    fn calendar_top_edge_stays_put_across_month_heights() {
        let db = Db::open_in_memory("test").unwrap();
        let target = db
            .create_task(tail(None), "t", Some(default_status(&db)))
            .unwrap();
        let mut app = app_for(&db, db.list_all().unwrap());
        let top_row = |app: &mut App, month: &str| {
            app.mode = Mode::DueSelect {
                task_id: target.id,
                state: calendar::CalendarState::new(date(&format!("{month}-01"))),
            };
            rendered_rows(app, 60, 20)
                .iter()
                .position(|row| row.contains("┌ due"))
                .unwrap()
        };

        let five = top_row(&mut app, "2026-12");
        let four = top_row(&mut app, "2027-02");
        let six = top_row(&mut app, "2027-05");

        assert_eq!((four, six), (five, five));
    }

    // Tests that a modal view is drawn as a popup over the task tree.
    // Given: two root tasks and the help view open, on a 60x20 terminal
    // When: a frame is rendered
    // Then: the popup is a bordered box centered at 80% of the screen, the
    //       task tree is still visible above it, and the footer keeps the
    //       bottom line
    #[test]
    fn modal_is_drawn_as_a_bordered_popup_over_the_tree() {
        let mut app = test_app(vec![task(1, None, 0), task(2, None, 1)]);
        app.mode = Mode::Help(help::HelpState::new());

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(rows[0].contains("task 1"), "row 0 was: {}", rows[0]);
        assert!(rows[1].contains("task 2"), "row 1 was: {}", rows[1]);
        // 80% of 60x20, centered: 48x16 at (6, 2).
        assert_eq!(rows[2].chars().nth(6), Some('\u{250c}'));
        assert_eq!(rows[2].chars().nth(53), Some('\u{2510}'));
        assert_eq!(rows[17].chars().nth(6), Some('\u{2514}'));
        assert_eq!(rows[17].chars().nth(53), Some('\u{2518}'));
        assert!(rows[2].contains("help"), "title was: {}", rows[2]);
        assert!(!rows[19].trim().is_empty(), "the footer must stay visible");
    }

    /// The rendered rows of the tasks `ids`, in the order given.
    fn task_rows(rows: &[String], ids: &[i64]) -> Vec<String> {
        ids.iter()
            .map(|id| {
                let title = format!("task {id}");
                rows.iter()
                    .find(|row| row.contains(&title))
                    .unwrap_or_else(|| panic!("no row for {title}"))
                    .clone()
            })
            .collect()
    }

    /// The screen column where `text` starts in `row`. Counts characters,
    /// not bytes, because tree markers and popup borders are multibyte.
    fn column(row: &str, text: &str) -> Option<usize> {
        row.find(text).map(|at| row[..at].chars().count())
    }

    /// The column just past `text` in `row`, e.g. where a "#id" ends.
    fn column_after(row: &str, text: &str) -> Option<usize> {
        column(row, text).map(|start| start + text.chars().count())
    }

    // Tests the id gutter on every tree row.
    // Given: root tasks 7, 12 and 9 (one- and two-digit ids) with
    //        show_task_ids = always, on a 60x20 terminal
    // When: a frame is rendered
    // Then: every row carries its own "#id", and the ids end in the same
    //       column, so the shorter ones are right-aligned
    #[test]
    fn tree_shows_every_id_right_aligned() {
        let ids = [7, 12, 9];
        let mut app = test_app(vec![task(7, None, 0), task(12, None, 1), task(9, None, 2)]);
        app.show_task_ids = render::TaskIdDisplay::Always;

        let rows = task_rows(&rendered_rows(&mut app, 60, 20), &ids);

        let id_ends: Vec<Option<usize>> = ids
            .iter()
            .zip(&rows)
            .map(|(id, row)| {
                let id = format!("#{id}");
                row.find(&id).map(|start| start + id.len())
            })
            .collect();
        assert!(id_ends.iter().all(Option::is_some), "rows were: {rows:?}");
        assert!(
            id_ends.iter().all(|end| *end == id_ends[0]),
            "rows were: {rows:?}"
        );
    }

    // Tests the id gutter that follows the cursor in the tree.
    // Given: root tasks 7, 12 and 9 with the cursor on task 12 and
    //        show_task_ids = selected, on a 60x20 terminal
    // When: a frame is rendered
    // Then: only the selected row carries an id, and every title starts in
    //       the column past the full-width gutter, a space and the row
    //       prefix, because unselected rows keep the gutter as blanks
    #[test]
    fn tree_shows_the_id_only_on_the_selected_row() {
        let ids = [7, 12, 9];
        let mut app = test_app(vec![task(7, None, 0), task(12, None, 1), task(9, None, 2)]);
        app.show_task_ids = render::TaskIdDisplay::Selected;
        app.selected = 1;

        let rows = task_rows(&rendered_rows(&mut app, 60, 20), &ids);

        assert!(rows[1].contains("#12"), "row was: {}", rows[1]);
        assert!(!rows[0].contains('#'), "row was: {}", rows[0]);
        assert!(!rows[2].contains('#'), "row was: {}", rows[2]);
        // "#12" sizes the gutter; one space and the root leaf prefix follow.
        let title_start = "#12".len() + 1 + tree::row_prefix(0, false, false).chars().count();
        for row in &rows {
            assert_eq!(
                column(row, "task"),
                Some(title_start),
                "rows were: {rows:?}"
            );
        }
    }

    // Tests that the id gutter can be turned off.
    // Given: root tasks 7, 12 and 9 with show_task_ids = never, on a 60x20
    //        terminal
    // When: a frame is rendered
    // Then: no row of the screen carries a "#", and each task row starts
    //       right at its row prefix, so no blank gutter is left behind
    #[test]
    fn tree_shows_no_ids_when_turned_off() {
        let ids = [7, 12, 9];
        let mut app = test_app(vec![task(7, None, 0), task(12, None, 1), task(9, None, 2)]);
        app.show_task_ids = render::TaskIdDisplay::Never;

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(
            rows.iter().all(|row| !row.contains('#')),
            "rows were: {rows:?}"
        );
        let prefix = tree::row_prefix(0, false, false);
        for (id, row) in ids.iter().zip(task_rows(&rows, &ids)) {
            assert!(
                row.starts_with(&format!("{prefix}task {id}")),
                "row was: {row}"
            );
        }
    }

    // Tests that the tree gutter is sized by every task, not the visible
    // rows.
    // Given: task 7 under task 1 and an unrelated root task 123, zoomed into
    //        task 1 with show_task_ids = always, on a 60x20 terminal
    // When: a frame is rendered
    // Then: only task 7 is listed, yet its gutter is the four columns of
    //       "#123", so "#7" is right-aligned to "  #7 "
    #[test]
    fn tree_sizes_the_id_gutter_by_all_tasks_while_zoomed() {
        let mut app = test_app(vec![
            task(1, None, 0),
            task(7, Some(1), 0),
            task(123, None, 1),
        ]);
        app.show_task_ids = render::TaskIdDisplay::Always;
        app.zoom_root = Some(1);
        app.rebuild_rows();

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(
            !rows.iter().any(|row| row.contains("task 123")),
            "rows were: {rows:?}"
        );
        let row = &task_rows(&rows, &[7])[0];
        assert!(row.starts_with("  #7 "), "row was: {row}");
    }

    // Tests the gutter on nested rows.
    // Given: task 3 expanded with its child task 12, show_task_ids = always,
    //        on a 60x20 terminal
    // When: a frame is rendered
    // Then: "#3" and "#12" end in the same column, since the gutter sits
    //       ahead of the tree indentation, and the child's title starts two
    //       columns right of its parent's (one depth level of indentation)
    #[test]
    fn tree_aligns_ids_of_nested_rows_ahead_of_the_indentation() {
        let mut app = test_app(vec![task(3, None, 0), task(12, Some(3), 0)]);
        app.show_task_ids = render::TaskIdDisplay::Always;
        app.expanded.insert(3);
        app.rebuild_rows();

        let rows = task_rows(&rendered_rows(&mut app, 60, 20), &[3, 12]);

        assert!(
            column_after(&rows[0], "#3").is_some(),
            "rows were: {rows:?}"
        );
        assert_eq!(column_after(&rows[0], "#3"), column_after(&rows[1], "#12"));
        assert_eq!(
            column(&rows[1], "task 12"),
            column(&rows[0], "task 3").map(|start| start + 2),
            "rows were: {rows:?}"
        );
    }

    // Tests that the search prompt moves inside the popup, above its results.
    // Given: the query view open with search text being typed, on a 60x20
    //        terminal whose popup spans rows 2..17
    // When: a frame is rendered
    // Then: the popup title carries the search header, and the prompt sits
    //       on the popup's first inner line over a divider joined to the
    //       border
    #[test]
    fn query_popup_carries_the_header_and_a_prompt_above_the_results() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "/design");

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(
            rows[2].contains("search: design | sort:"),
            "title was: {}",
            rows[2]
        );
        assert!(
            rows[3].contains("Search: design"),
            "prompt row was: {}",
            rows[3]
        );
        assert_eq!(rows[4].chars().nth(6), Some('\u{251c}'));
        assert_eq!(rows[4].chars().nth(53), Some('\u{2524}'));
        assert!(
            rows[4][9..30].chars().all(|c| c == '\u{2500}'),
            "divider was: {}",
            rows[4]
        );
    }

    // Tests that the help filter prompt sits above the bindings it narrows.
    // Given: the help view with "zoom" being typed into the filter, on a
    //        60x20 terminal whose popup spans rows 2..17
    // When: a frame is rendered
    // Then: the prompt is the popup's first inner row, a divider joined to
    //       the border follows it, and the matching bindings come below
    #[test]
    fn help_filter_prompt_sits_above_the_bindings() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "?/zoom");

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(
            rows[3].contains("Filter: zoom"),
            "prompt row was: {}",
            rows[3]
        );
        assert_eq!(rows[4].chars().nth(6), Some('\u{251c}'));
        assert_eq!(rows[4].chars().nth(53), Some('\u{2524}'));
        // The title also echoes the filter, so only the list rows are read.
        let list_rows = &rows[5..17];
        assert!(
            list_rows.iter().any(|row| row.contains("zoom")),
            "matching bindings must follow the divider, list was: {list_rows:#?}"
        );
    }

    // Tests that a cell editor puts its input at the popup's top, like the
    // query and help prompts, so every modal reads from input to list.
    // Given: the status management modal with a label edit open, on a 60x20
    //        terminal whose popup spans rows 2..17
    // When: a frame is rendered
    // Then: the prompt is the popup's first inner row, a divider joined to
    //       the border follows, and the table header sits below it
    #[test]
    fn status_cell_editor_keeps_its_prompt_above_the_table() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);
        app.handle_key(&db, key::Key::Enter).unwrap();

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(rows[3].contains("Label: "), "prompt row was: {}", rows[3]);
        assert_eq!(rows[4].chars().nth(6), Some('\u{251c}'));
        assert_eq!(rows[4].chars().nth(53), Some('\u{2524}'));
        assert!(
            rows[5].contains("Label ") && rows[5].contains("Color"),
            "table header row was: {}",
            rows[5]
        );
    }

    // Tests that the status popup names itself as a management screen.
    // Given: the status management modal open
    // When: the popup title is built with room to spare
    // Then: it reads as an action, not just a list of statuses
    #[test]
    fn status_manage_popup_title_names_the_screen() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        open_manage(&mut app, &db);

        assert_eq!(popup_title(&app, 40), " manage statuses ");
    }

    // Tests that a popup title too long for the border is cut.
    // Given: the query view with a long search text and a narrow popup
    // When: the title is built
    // Then: it fits inside the border and ends with an ellipsis
    #[test]
    fn popup_title_is_cut_to_the_border_width() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "/a very long search text indeed");

        let title = popup_title(&app, 20);

        assert_eq!(unicode_width::UnicodeWidthStr::width(title.as_str()), 18);
        assert!(title.ends_with("\u{2026} "), "title was: {title}");
    }

    // Tests that the status table scrolls with its cursor.
    // Given: more statuses than fit in a short popup, cursor on the last row
    // When: the popup content is laid out
    // Then: the offset scrolls the table just far enough to show the cursor
    //       row, counting the table's own header line
    #[test]
    fn status_table_scrolls_to_keep_the_cursor_visible() {
        let selected_row = 9;
        let popup_height = 5;

        let offset = overlay::scroll_to_show(selected_row + 1, popup_height);

        assert_eq!(offset, 6);
    }

    // Tests that the popup edge cannot cut a double-width character in half.
    // Given: tasks whose titles place a CJK character across the popup's
    //        left border (id gutter off), with the help view open
    // When: a frame is rendered
    // Then: the character left of the border is blanked, so the terminal
    //       cannot draw its right half over the border
    #[test]
    fn popup_edge_blanks_a_half_covered_wide_char() {
        let db = Db::open_in_memory("test").unwrap();
        for _ in 0..5 {
            // "  a" puts the third character across columns 5 and 6, and the
            // popup border sits at column 6 on a 60 column screen.
            db.create_task(
                tail(None),
                "a\u{3042}\u{3044}\u{3046}",
                Some(default_status(&db)),
            )
            .unwrap();
        }
        let mut app = app_for(&db, db.list_all().unwrap());
        // The id gutter would shift the titles off the border column.
        app.show_task_ids = render::TaskIdDisplay::Never;
        press(&mut app, &db, "?");

        let rows = rendered_rows(&mut app, 60, 20);

        // Cells map one to one onto characters here: the right half of a
        // wide character is stored as a space and only its left half is
        // drawn.
        assert_eq!(rows[3].chars().nth(5), Some(' '), "row 3 was: {}", rows[3]);
        assert_eq!(rows[3].chars().nth(6), Some('\u{2502}'));
    }

    // Tests that a confirmed help filter stays visible while browsing.
    // Given: the help view filtered by "zoom" and confirmed back to browse,
    //        where the prompt row is hidden
    // When: a frame is rendered
    // Then: the popup title shows the active filter
    #[test]
    fn help_popup_title_shows_the_active_filter() {
        let db = Db::open_in_memory("test").unwrap();
        let mut app = app_for(&db, vec![]);
        press(&mut app, &db, "?/zoom");
        app.handle_key(&db, key::Key::Enter).unwrap();

        let rows = rendered_rows(&mut app, 60, 20);

        assert!(rows[2].contains("help: zoom"), "title was: {}", rows[2]);
    }

    // Tests that a long result list scrolls inside the popup.
    // Given: 20 matching tasks with the cursor on the last one, on a 70x12
    //        terminal whose popup fits only seven result rows
    // When: a frame is rendered
    // Then: the selected result is the popup's last content row and the
    //       earlier results have scrolled out of the popup
    #[test]
    fn query_results_scroll_inside_the_popup() {
        let db = Db::open_in_memory("test").unwrap();
        for i in 0..20 {
            db.create_task(tail(None), &format!("task {i}"), Some(default_status(&db)))
                .unwrap();
        }
        let mut app = app_for(&db, db.list_all().unwrap());
        press(&mut app, &db, "/task");
        app.handle_key(&db, key::Key::Enter).unwrap();
        press(&mut app, &db, &"j".repeat(19));

        let rows = rendered_rows(&mut app, 70, 12);

        // 80% of 70x12, centered: the popup spans rows 1..9, so its content
        // rows are 2..8.
        assert!(rows[8].contains("task 19"), "row 8 was: {}", rows[8]);
        assert!(!rows[2].contains("task 0 "), "row 2 was: {}", rows[2]);
    }

    /// Searches "plan" over eight filler tasks, "plan nine" (task 9),
    /// "plan ten" (task 10, whose note "the plan notes" matches too) and
    /// `trailing_fillers` more filler tasks, with the id gutter in
    /// `display` mode. The database is returned to outlive the app's use.
    fn plan_search(display: render::TaskIdDisplay, trailing_fillers: usize) -> (Db, App) {
        let db = Db::open_in_memory("test").unwrap();
        let status = Some(default_status(&db));
        for _ in 0..8 {
            db.create_task(tail(None), "filler", status).unwrap();
        }
        db.create_task(tail(None), "plan nine", status).unwrap();
        let ten = db.create_task(tail(None), "plan ten", status).unwrap();
        db.set_note(ten.id, "the plan notes").unwrap();
        for _ in 0..trailing_fillers {
            db.create_task(tail(None), "filler", status).unwrap();
        }
        let mut app = app_for(&db, db.list_all().unwrap());
        app.show_task_ids = display;
        press(&mut app, &db, "/plan");
        (db, app)
    }

    /// The query popup's rows on a 70x20 screen, cut to its columns: 80%
    /// of 70x20, centered, spans rows 2..17 and columns 7..62. The tree
    /// rows to its left may carry ids of their own.
    fn query_popup_rows(app: &mut App) -> Vec<String> {
        rendered_rows(app, 70, 20)[2..18]
            .iter()
            .map(|row| row.chars().skip(7).collect())
            .collect()
    }

    fn popup_row_with<'a>(popup: &'a [String], text: &str) -> &'a str {
        popup
            .iter()
            .find(|row| row.contains(text))
            .unwrap_or_else(|| panic!("no popup row with {text:?}: {popup:?}"))
    }

    // Tests the id gutter in the query popup.
    // Given: eight filler tasks, then "plan nine" (task 9) and "plan ten"
    //        (task 10, whose note matches) with show_task_ids = always, and
    //        "plan" searched, on a 70x20 terminal
    // When: a frame is rendered
    // Then: inside the popup both results carry their id, ending in the
    //       same column, and the note snippet stays indented two columns
    //       past the title, i.e. shifted by the gutter like the title
    #[test]
    fn query_shows_every_id_and_indents_the_snippet() {
        let (_db, mut app) = plan_search(render::TaskIdDisplay::Always, 0);

        let popup = query_popup_rows(&mut app);

        let row_with = |text: &str| popup_row_with(&popup, text);
        let id_end = |title: &str, id: &str| column_after(row_with(title), id);
        assert!(id_end("plan nine", "#9").is_some(), "popup was: {popup:?}");
        assert_eq!(id_end("plan nine", "#9"), id_end("plan ten", "#10"));
        assert_eq!(
            column(row_with("the plan notes"), "the plan notes"),
            column(row_with("plan ten"), "plan ten").map(|start| start + 2)
        );
    }

    // Tests that the query gutter is sized by every task, not the results.
    // Given: the "plan" search over tasks up to id 100, where only tasks 9
    //        and 10 match, with show_task_ids = always, on a 70x20 terminal
    // When: a frame is rendered
    // Then: the gutter is the four columns of "#100", so task 9's row
    //       reads "  #9 " right after the popup border
    #[test]
    fn query_sizes_the_id_gutter_by_all_tasks() {
        let (_db, mut app) = plan_search(render::TaskIdDisplay::Always, 90);
        assert!(app.tasks.iter().any(|task| task.id == 100));

        let popup = query_popup_rows(&mut app);

        assert!(
            !popup.iter().any(|row| row.contains("filler")),
            "popup was: {popup:?}"
        );
        let row = popup_row_with(&popup, "plan nine");
        assert!(row.contains("│  #9 plan nine"), "row was: {row}");
    }

    // Tests the query gutter that follows the popup's own cursor.
    // Given: the "plan" search with its two results, the second one
    //        selected in the popup while the tree cursor stays on the first
    //        row, show_task_ids = selected, on a 70x20 terminal
    // When: a frame is rendered
    // Then: inside the popup only the second result's row carries a "#";
    //       the first result's row and the note snippet line carry none
    #[test]
    fn query_shows_the_id_only_on_the_selected_result() {
        let (_db, mut app) = plan_search(render::TaskIdDisplay::Selected, 0);
        let Mode::Query(state) = &mut app.mode else {
            panic!("expected the query view to be open");
        };
        state.selected = 1;
        let titles: Vec<String> = state.results.iter().map(|t| t.title.clone()).collect();
        assert_eq!(app.selected, 0);

        let popup = query_popup_rows(&mut app);

        let id_rows: Vec<&String> = popup.iter().filter(|row| row.contains('#')).collect();
        assert_eq!(id_rows.len(), 1, "popup was: {popup:?}");
        assert!(id_rows[0].contains(&titles[1]), "popup was: {popup:?}");
        assert!(!popup_row_with(&popup, &titles[0]).contains('#'));
        assert!(!popup_row_with(&popup, "the plan notes").contains('#'));
    }
}
