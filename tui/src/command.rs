/// Stable identifier for a command; referenced by the keymap and, later, by
/// user configuration files.
pub type CommandId = &'static str;

/// Which part of the UI currently receives keys. Bindings and footer hints
/// are resolved per context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Context {
    Tree,
    Input,
    StatusSelect,
    StatusManage,
    /// The delete-confirmation prompt. It consumes keys directly (y or
    /// anything else), so no commands are bound here; the variant exists so
    /// the footer shows no misleading tree hints while it is open.
    ConfirmDelete,
    /// Browsing flat search results.
    Query,
    /// The one-key filter menu. Its choice keys come from the status
    /// definitions, so only the cancel key lives in the keymap.
    FilterSelect,
    /// The one-key sort menu of the query view; same shape as FilterSelect.
    SortSelect,
    /// The searchable key-binding list.
    Help,
    /// The month calendar for picking a due date.
    DueSelect,
}

/// Contexts by their user-facing names, in the order the help list shows
/// them. The names are what `[keymap.<context>]` config tables use.
/// ConfirmDelete is absent: it consumes its keys directly and binds no
/// commands, so there is nothing to list or override.
pub const CONTEXT_NAMES: &[(Context, &str)] = &[
    (Context::Tree, "tree"),
    (Context::Query, "query"),
    (Context::Help, "help"),
    (Context::Input, "input"),
    (Context::StatusSelect, "status_select"),
    (Context::DueSelect, "due_select"),
    (Context::StatusManage, "status_manage"),
    (Context::FilterSelect, "filter_select"),
    (Context::SortSelect, "sort_select"),
];

pub fn context_from_name(name: &str) -> Option<Context> {
    CONTEXT_NAMES
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(context, _)| *context)
}

/// A user-invocable operation. Every key-hint display (footer, help) is
/// generated from this table plus the keymap, so what is shown can never
/// drift from what the keys actually do.
#[derive(Debug, Clone, Copy)]
pub struct Command {
    pub id: CommandId,
    pub label: &'static str,
    pub context: Context,
    /// Footer display priority: higher shows first, 0 hides the command
    /// from the footer.
    pub hint_priority: u8,
}

pub mod id {
    use super::CommandId;

    pub const QUIT: CommandId = "app.quit";
    pub const UNDO: CommandId = "app.undo";
    pub const REDO: CommandId = "app.redo";
    pub const SELECT_NEXT: CommandId = "tree.select_next";
    pub const SELECT_PREV: CommandId = "tree.select_prev";
    pub const SELECT_FIRST: CommandId = "tree.select_first";
    pub const SELECT_LAST: CommandId = "tree.select_last";
    pub const SELECT_PARENT: CommandId = "tree.select_parent";
    pub const SELECT_FIRST_CHILD: CommandId = "tree.select_first_child";
    pub const HALF_PAGE_DOWN: CommandId = "tree.half_page_down";
    pub const HALF_PAGE_UP: CommandId = "tree.half_page_up";
    pub const CREATE_TASK: CommandId = "task.create";
    pub const CREATE_CHILD: CommandId = "task.create_child";
    pub const RENAME_TASK: CommandId = "task.rename";
    pub const TASK_YANK: CommandId = "task.yank";
    pub const TASK_PASTE_AFTER: CommandId = "task.paste_after";
    pub const TASK_PASTE_CHILD: CommandId = "task.paste_child";
    pub const SET_STATUS: CommandId = "task.set_status";
    pub const SET_DUE: CommandId = "task.set_due";
    pub const EDIT_NOTE: CommandId = "task.edit_note";
    pub const STATUS_NEXT: CommandId = "task.status_next";
    pub const STATUS_PREV: CommandId = "task.status_prev";
    pub const STATUS_CANCEL: CommandId = "status.cancel";
    pub const STATUS_CLEAR: CommandId = "status.clear";
    pub const DUE_DAY_PREV: CommandId = "due.day_prev";
    pub const DUE_DAY_NEXT: CommandId = "due.day_next";
    pub const DUE_WEEK_PREV: CommandId = "due.week_prev";
    pub const DUE_WEEK_NEXT: CommandId = "due.week_next";
    pub const DUE_MONTH_PREV: CommandId = "due.month_prev";
    pub const DUE_MONTH_NEXT: CommandId = "due.month_next";
    pub const DUE_TODAY: CommandId = "due.today";
    pub const DUE_CLEAR: CommandId = "due.clear";
    pub const DUE_TYPE: CommandId = "due.type";
    pub const DUE_CONFIRM: CommandId = "due.confirm";
    pub const DUE_CANCEL: CommandId = "due.cancel";
    pub const STATUS_MANAGE: CommandId = "status.manage";
    pub const MANAGE_ROW_NEXT: CommandId = "statuses.row_next";
    pub const MANAGE_ROW_PREV: CommandId = "statuses.row_prev";
    pub const MANAGE_COL_PREV: CommandId = "statuses.col_prev";
    pub const MANAGE_COL_NEXT: CommandId = "statuses.col_next";
    pub const MANAGE_EDIT: CommandId = "statuses.edit_cell";
    pub const MANAGE_ADD: CommandId = "statuses.add";
    pub const MANAGE_DELETE: CommandId = "statuses.delete";
    pub const MANAGE_MOVE_DOWN: CommandId = "statuses.move_down";
    pub const MANAGE_MOVE_UP: CommandId = "statuses.move_up";
    pub const MANAGE_SET_DEFAULT: CommandId = "statuses.set_default";
    pub const MANAGE_CLOSE: CommandId = "statuses.close";
    pub const MANAGE_UNDO: CommandId = "statuses.undo";
    pub const MANAGE_REDO: CommandId = "statuses.redo";
    pub const TASK_MOVE_UP: CommandId = "task.move_up";
    pub const TASK_MOVE_DOWN: CommandId = "task.move_down";
    pub const TASK_INDENT: CommandId = "task.indent";
    pub const TASK_OUTDENT: CommandId = "task.outdent";
    pub const TASK_DELETE: CommandId = "task.delete";
    pub const TOGGLE_EXPAND: CommandId = "task.toggle_expand";
    pub const ZOOM_IN: CommandId = "view.zoom_in";
    pub const ZOOM_OUT: CommandId = "view.zoom_out";
    pub const VIEW_FILTER: CommandId = "view.filter";
    pub const VIEW_SEARCH: CommandId = "view.search";
    pub const QUERY_NEXT: CommandId = "query.select_next";
    pub const QUERY_PREV: CommandId = "query.select_prev";
    pub const QUERY_FIRST: CommandId = "query.select_first";
    pub const QUERY_LAST: CommandId = "query.select_last";
    pub const QUERY_HALF_PAGE_DOWN: CommandId = "query.half_page_down";
    pub const QUERY_HALF_PAGE_UP: CommandId = "query.half_page_up";
    pub const QUERY_EDIT: CommandId = "query.edit";
    pub const QUERY_SORT: CommandId = "query.sort";
    pub const QUERY_JUMP: CommandId = "query.jump";
    pub const QUERY_CLOSE: CommandId = "query.close";
    pub const FILTER_CANCEL: CommandId = "filter.cancel";
    pub const SORT_CANCEL: CommandId = "sort.cancel";
    pub const INPUT_CONFIRM: CommandId = "input.confirm";
    pub const INPUT_CANCEL: CommandId = "input.cancel";
    pub const HELP: CommandId = "app.help";
    pub const TOGGLE_FOOTER: CommandId = "view.toggle_footer";
    pub const HELP_NEXT: CommandId = "help.scroll_down";
    pub const HELP_PREV: CommandId = "help.scroll_up";
    pub const HELP_FIRST: CommandId = "help.first";
    pub const HELP_LAST: CommandId = "help.last";
    pub const HELP_HALF_PAGE_DOWN: CommandId = "help.half_page_down";
    pub const HELP_HALF_PAGE_UP: CommandId = "help.half_page_up";
    pub const HELP_FILTER: CommandId = "help.filter";
    pub const HELP_CLOSE: CommandId = "help.close";
}

/// The command table. Footer hint priorities follow one band scheme so
/// every context orders its hints the same way:
///   90s: help (the gateway to every other key) and cursor basics
///        (taught by the tree footer, hidden elsewhere)
///   80s: the screen's core verbs
///   60s: view switches and long jumps
///   30s: destructive actions and undo/redo
///   20s: screen exits and meta (close/cancel is always 21)
///   0:   hidden power-user shortcuts (still listed in the help)
pub const COMMANDS: &[Command] = &[
    Command {
        id: id::SELECT_NEXT,
        label: "down",
        context: Context::Tree,
        hint_priority: 96,
    },
    Command {
        id: id::SELECT_PREV,
        label: "up",
        context: Context::Tree,
        hint_priority: 95,
    },
    Command {
        id: id::TOGGLE_EXPAND,
        label: "expand",
        context: Context::Tree,
        hint_priority: 94,
    },
    Command {
        id: id::SELECT_PARENT,
        label: "parent",
        context: Context::Tree,
        hint_priority: 93,
    },
    Command {
        id: id::SELECT_FIRST_CHILD,
        label: "first child",
        context: Context::Tree,
        hint_priority: 92,
    },
    Command {
        id: id::CREATE_TASK,
        label: "new task",
        context: Context::Tree,
        hint_priority: 89,
    },
    Command {
        id: id::CREATE_CHILD,
        label: "sub task",
        context: Context::Tree,
        hint_priority: 88,
    },
    Command {
        id: id::RENAME_TASK,
        label: "rename",
        context: Context::Tree,
        hint_priority: 87,
    },
    Command {
        id: id::TASK_YANK,
        label: "yank",
        context: Context::Tree,
        hint_priority: 86,
    },
    Command {
        id: id::TASK_PASTE_AFTER,
        label: "paste",
        context: Context::Tree,
        hint_priority: 85,
    },
    Command {
        id: id::TASK_PASTE_CHILD,
        label: "paste child",
        context: Context::Tree,
        hint_priority: 84,
    },
    Command {
        id: id::SET_STATUS,
        label: "status",
        context: Context::Tree,
        hint_priority: 83,
    },
    Command {
        id: id::SET_DUE,
        label: "due",
        context: Context::Tree,
        hint_priority: 82,
    },
    Command {
        id: id::EDIT_NOTE,
        label: "note",
        context: Context::Tree,
        hint_priority: 81,
    },
    // Hidden from the footer (priority 0): power-user shortcuts that would
    // crowd out the discoverable commands; the help list still shows them.
    Command {
        id: id::STATUS_NEXT,
        label: "status next",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::STATUS_PREV,
        label: "status prev",
        context: Context::Tree,
        hint_priority: 0,
    },
    // Hidden from the footer: structure editing is a power-user gesture and
    // four Alt chords would crowd out the discoverable commands.
    Command {
        id: id::TASK_MOVE_UP,
        label: "move up",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::TASK_MOVE_DOWN,
        label: "move down",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::TASK_INDENT,
        label: "indent",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::TASK_OUTDENT,
        label: "outdent",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::TASK_DELETE,
        label: "delete",
        context: Context::Tree,
        hint_priority: 36,
    },
    Command {
        id: id::UNDO,
        label: "undo",
        context: Context::Tree,
        hint_priority: 35,
    },
    Command {
        id: id::REDO,
        label: "redo",
        context: Context::Tree,
        hint_priority: 34,
    },
    Command {
        id: id::ZOOM_IN,
        label: "zoom in",
        context: Context::Tree,
        hint_priority: 66,
    },
    Command {
        id: id::ZOOM_OUT,
        label: "zoom out",
        context: Context::Tree,
        hint_priority: 65,
    },
    Command {
        id: id::VIEW_SEARCH,
        label: "search",
        context: Context::Tree,
        hint_priority: 64,
    },
    Command {
        id: id::SELECT_FIRST,
        label: "first",
        context: Context::Tree,
        hint_priority: 62,
    },
    Command {
        id: id::SELECT_LAST,
        label: "last",
        context: Context::Tree,
        hint_priority: 61,
    },
    Command {
        id: id::VIEW_FILTER,
        label: "filter",
        context: Context::Tree,
        hint_priority: 63,
    },
    // Hidden from the footer: half-page jumps are a power-user gesture on
    // top of the plain movement keys the footer already shows.
    Command {
        id: id::HALF_PAGE_DOWN,
        label: "half page down",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::HALF_PAGE_UP,
        label: "half page up",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::QUIT,
        label: "quit",
        context: Context::Tree,
        hint_priority: 21,
    },
    Command {
        id: id::HELP,
        label: "help",
        context: Context::Tree,
        hint_priority: 97,
    },
    // Hidden from the footer: toggling the footer is discovered through the
    // help list, and a hint for hiding hints would be self-defeating there.
    Command {
        id: id::TOGGLE_FOOTER,
        label: "toggle footer",
        context: Context::Tree,
        hint_priority: 0,
    },
    Command {
        id: id::HELP_FILTER,
        label: "filter",
        context: Context::Help,
        hint_priority: 86,
    },
    Command {
        id: id::HELP_CLOSE,
        label: "close",
        context: Context::Help,
        hint_priority: 21,
    },
    // Hidden from the footer: plain cursor movement that every other screen
    // already teaches.
    Command {
        id: id::HELP_NEXT,
        label: "down",
        context: Context::Help,
        hint_priority: 0,
    },
    Command {
        id: id::HELP_PREV,
        label: "up",
        context: Context::Help,
        hint_priority: 0,
    },
    Command {
        id: id::HELP_FIRST,
        label: "first",
        context: Context::Help,
        hint_priority: 0,
    },
    Command {
        id: id::HELP_LAST,
        label: "last",
        context: Context::Help,
        hint_priority: 0,
    },
    Command {
        id: id::HELP_HALF_PAGE_DOWN,
        label: "half page down",
        context: Context::Help,
        hint_priority: 0,
    },
    Command {
        id: id::HELP_HALF_PAGE_UP,
        label: "half page up",
        context: Context::Help,
        hint_priority: 0,
    },
    Command {
        id: id::INPUT_CONFIRM,
        label: "confirm",
        context: Context::Input,
        hint_priority: 86,
    },
    Command {
        id: id::INPUT_CANCEL,
        label: "cancel",
        context: Context::Input,
        hint_priority: 21,
    },
    // The status keys themselves come from the status definitions in the
    // database, not the keymap; the footer for this context shows the
    // generated candidate list, so only the fixed keys live here.
    Command {
        id: id::STATUS_CANCEL,
        label: "cancel",
        context: Context::StatusSelect,
        hint_priority: 21,
    },
    Command {
        id: id::STATUS_CLEAR,
        label: "none",
        context: Context::StatusSelect,
        hint_priority: 0,
    },
    Command {
        id: id::DUE_CONFIRM,
        label: "set",
        context: Context::DueSelect,
        hint_priority: 30,
    },
    Command {
        id: id::DUE_DAY_PREV,
        label: "prev day",
        context: Context::DueSelect,
        hint_priority: 0,
    },
    Command {
        id: id::DUE_DAY_NEXT,
        label: "next day",
        context: Context::DueSelect,
        hint_priority: 0,
    },
    Command {
        id: id::DUE_WEEK_PREV,
        label: "prev week",
        context: Context::DueSelect,
        hint_priority: 0,
    },
    Command {
        id: id::DUE_WEEK_NEXT,
        label: "next week",
        context: Context::DueSelect,
        hint_priority: 0,
    },
    Command {
        id: id::DUE_MONTH_PREV,
        label: "prev month",
        context: Context::DueSelect,
        hint_priority: 26,
    },
    Command {
        id: id::DUE_MONTH_NEXT,
        label: "next month",
        context: Context::DueSelect,
        hint_priority: 25,
    },
    Command {
        id: id::DUE_TODAY,
        label: "today",
        context: Context::DueSelect,
        hint_priority: 24,
    },
    Command {
        id: id::DUE_CLEAR,
        label: "no due",
        context: Context::DueSelect,
        hint_priority: 23,
    },
    Command {
        id: id::DUE_TYPE,
        label: "type a date",
        context: Context::DueSelect,
        hint_priority: 22,
    },
    Command {
        id: id::DUE_CANCEL,
        label: "cancel",
        context: Context::DueSelect,
        hint_priority: 21,
    },
    Command {
        id: id::STATUS_MANAGE,
        label: "manage statuses",
        context: Context::Tree,
        hint_priority: 22,
    },
    Command {
        id: id::MANAGE_EDIT,
        label: "edit",
        context: Context::StatusManage,
        hint_priority: 86,
    },
    Command {
        id: id::MANAGE_ADD,
        label: "add",
        context: Context::StatusManage,
        hint_priority: 85,
    },
    Command {
        id: id::MANAGE_DELETE,
        label: "delete",
        context: Context::StatusManage,
        hint_priority: 84,
    },
    Command {
        id: id::MANAGE_SET_DEFAULT,
        label: "default",
        context: Context::StatusManage,
        hint_priority: 83,
    },
    Command {
        id: id::MANAGE_MOVE_DOWN,
        label: "move down",
        context: Context::StatusManage,
        hint_priority: 82,
    },
    Command {
        id: id::MANAGE_MOVE_UP,
        label: "move up",
        context: Context::StatusManage,
        hint_priority: 81,
    },
    Command {
        id: id::MANAGE_CLOSE,
        label: "close",
        context: Context::StatusManage,
        hint_priority: 21,
    },
    Command {
        id: id::MANAGE_UNDO,
        label: "undo",
        context: Context::StatusManage,
        hint_priority: 35,
    },
    Command {
        id: id::MANAGE_REDO,
        label: "redo",
        context: Context::StatusManage,
        hint_priority: 34,
    },
    Command {
        id: id::QUERY_JUMP,
        label: "jump",
        context: Context::Query,
        hint_priority: 86,
    },
    Command {
        id: id::QUERY_EDIT,
        label: "search",
        context: Context::Query,
        hint_priority: 85,
    },
    Command {
        id: id::QUERY_SORT,
        label: "sort",
        context: Context::Query,
        hint_priority: 84,
    },
    // The filter is shared with the tree view, so the command id is too.
    Command {
        id: id::VIEW_FILTER,
        label: "filter",
        context: Context::Query,
        hint_priority: 83,
    },
    // Yanking from the results only fills the in-memory register, so the
    // query view stays read-only; pasting happens back in the tree.
    Command {
        id: id::TASK_YANK,
        label: "yank",
        context: Context::Query,
        hint_priority: 82,
    },
    Command {
        id: id::QUERY_CLOSE,
        label: "close",
        context: Context::Query,
        hint_priority: 21,
    },
    // Hidden from the footer: plain cursor movement that every other screen
    // already teaches.
    Command {
        id: id::QUERY_NEXT,
        label: "down",
        context: Context::Query,
        hint_priority: 0,
    },
    Command {
        id: id::QUERY_PREV,
        label: "up",
        context: Context::Query,
        hint_priority: 0,
    },
    Command {
        id: id::QUERY_FIRST,
        label: "first",
        context: Context::Query,
        hint_priority: 0,
    },
    Command {
        id: id::QUERY_LAST,
        label: "last",
        context: Context::Query,
        hint_priority: 0,
    },
    Command {
        id: id::QUERY_HALF_PAGE_DOWN,
        label: "half page down",
        context: Context::Query,
        hint_priority: 0,
    },
    Command {
        id: id::QUERY_HALF_PAGE_UP,
        label: "half page up",
        context: Context::Query,
        hint_priority: 0,
    },
    // Like the status-select menu, the choice keys of these menus come from
    // the data they present, so only the cancel key lives in the keymap.
    Command {
        id: id::FILTER_CANCEL,
        label: "cancel",
        context: Context::FilterSelect,
        hint_priority: 21,
    },
    Command {
        id: id::SORT_CANCEL,
        label: "cancel",
        context: Context::SortSelect,
        hint_priority: 21,
    },
    // Hidden from the footer: plain cursor movement that every other screen
    // already teaches.
    Command {
        id: id::MANAGE_ROW_NEXT,
        label: "down",
        context: Context::StatusManage,
        hint_priority: 0,
    },
    Command {
        id: id::MANAGE_ROW_PREV,
        label: "up",
        context: Context::StatusManage,
        hint_priority: 0,
    },
    Command {
        id: id::MANAGE_COL_PREV,
        label: "left",
        context: Context::StatusManage,
        hint_priority: 0,
    },
    Command {
        id: id::MANAGE_COL_NEXT,
        label: "right",
        context: Context::StatusManage,
        hint_priority: 0,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    // Tests that footer priorities never tie within a context.
    // Given: the command table
    // When: collecting every visible (context, priority) pair
    // Then: no pair repeats — the footer order is fully decided by the
    //       priorities, never by the incidental table order
    #[test]
    fn visible_hint_priorities_are_unique_per_context() {
        let mut seen = std::collections::HashSet::new();
        for cmd in COMMANDS {
            if cmd.hint_priority == 0 {
                continue;
            }
            assert!(
                seen.insert((cmd.context, cmd.hint_priority)),
                "`{}` reuses priority {} in {:?}",
                cmd.id,
                cmd.hint_priority,
                cmd.context
            );
        }
    }
}
