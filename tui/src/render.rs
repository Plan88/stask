use engine::{Rollup, Status, Task};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::color::parse_color;
use crate::status_manage::Column;

/// Which tree and query rows show the task id gutter (`show_task_ids` in
/// the config).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskIdDisplay {
    #[default]
    Always,
    Selected,
    Never,
}

/// Builds one tree row: tree prefix, title, the status as ` [label]` in the
/// status color, then the due date if one is set. A status id missing from
/// the list renders as the raw id in dark gray, keeping it visible instead
/// of hiding the data. A task without a status (a category) shows its
/// progress as ` done/total` instead, or nothing when there is nothing to
/// count. `today` (as `YYYY-MM-DD`) is passed in so rendering stays a pure
/// function of its inputs.
pub fn task_line<'a>(
    prefix: String,
    task: &'a Task,
    statuses: &'a [Status],
    rollup: &Rollup,
    today: &str,
) -> Line<'a> {
    let mut spans = vec![Span::raw(prefix), Span::raw(task.title.as_str())];
    let gray = Style::default().fg(Color::DarkGray);
    match task.status_id {
        Some(status_id) => spans.push(match statuses.iter().find(|s| s.id == status_id) {
            Some(status) => Span::styled(
                format!(" [{}]", status.label),
                Style::default().fg(parse_color(&status.color)),
            ),
            None => Span::styled(format!(" [{status_id}]"), gray),
        }),
        None => {
            if let Some((done, total)) = rollup.progress(task.id) {
                spans.push(Span::styled(format!(" {done}/{total}"), gray));
            }
        }
    }
    if let Some(due) = &task.due {
        // Stored dates are canonical YYYY-MM-DD (enforced on write), so
        // plain string comparison is a correct date comparison. Only tasks
        // that still need work count as overdue.
        let overdue = due.as_str() < today && rollup.is_effectively_open(task.id);
        let style = if overdue {
            Style::default().fg(Color::Red)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(format!(" {due}"), style));
    }
    Line::from(spans)
}

/// Columns the id gutter's `#<id>` takes, sized by the largest id among
/// all tasks rather than the visible rows, so the column stays put across
/// zooms and searches. Zero when there are no tasks.
pub fn id_width(tasks: &[Task]) -> usize {
    tasks
        .iter()
        .map(|task| task.id)
        .max()
        .map_or(0, |id| format!("#{id}").len())
}

/// Puts the id gutter in front of a row's lines: `#<id>` right-aligned to
/// `width` and dimmed on the first line, blanks of the same width on the
/// rest so wrapped content stays aligned. `Selected` keeps the gutter on
/// every row but fills it only on the selected one, so titles do not shift
/// as the cursor moves.
pub fn prepend_id_gutter(
    lines: &mut [Line<'_>],
    display: TaskIdDisplay,
    id: i64,
    is_selected: bool,
    width: usize,
) {
    let shows_id = match display {
        TaskIdDisplay::Always => true,
        TaskIdDisplay::Selected => is_selected,
        TaskIdDisplay::Never => return,
    };
    let blank = " ".repeat(width + 1);
    for (i, line) in lines.iter_mut().enumerate() {
        let gutter = if i == 0 && shows_id {
            Span::styled(
                format!("{:>width$} ", format!("#{id}")),
                Style::default().add_modifier(Modifier::DIM),
            )
        } else {
            Span::raw(blank.clone())
        };
        line.spans.insert(0, gutter);
    }
}

/// Builds the status-select candidate line straight from the status list,
/// e.g. `t Todo  r Ready  d Doing`. The statuses are the single source
/// of truth for these keys, so the display can never drift from what the
/// keys actually do. `none_key` is the key currently bound to clearing the
/// status (from the keymap, for the same reason); it leads the line, as
/// "none" leads the J/K cycle.
pub fn status_menu_line(statuses: &[Status], none_key: Option<&str>) -> String {
    none_key
        .map(|key| format!("{key} none"))
        .into_iter()
        .chain(
            statuses
                .iter()
                .map(|status| format!("{} {}", status.key, status.label)),
        )
        .collect::<Vec<_>>()
        .join("  ")
}

/// Builds the filter-menu candidate line: the fixed choices around one
/// entry per status (whose keys come from the status definitions, like the
/// status-select menu). The fixed keys win over a status that happens to
/// use the same letter, matching how the menu resolves key presses.
pub fn filter_menu_line(statuses: &[Status]) -> String {
    use crate::query_view::{FILTER_KEYS_AFTER_STATUSES, FILTER_KEYS_BEFORE_STATUSES, filter_name};
    let fixed = |keys: &[(char, engine::Filter)]| -> Vec<String> {
        keys.iter()
            .map(|(key, filter)| format!("{key} {}", filter_name(*filter, statuses)))
            .collect()
    };
    let mut entries = fixed(&FILTER_KEYS_BEFORE_STATUSES);
    entries.extend(
        statuses
            .iter()
            .map(|status| format!("{} {}", status.key, status.label)),
    );
    entries.extend(fixed(&FILTER_KEYS_AFTER_STATUSES));
    entries.join("  ")
}

/// Builds the sort-menu candidate line shown while picking a result order.
pub fn sort_menu_line() -> String {
    crate::query_view::SORT_KEYS
        .iter()
        .map(|(key, sort)| format!("{key} {}", crate::query_view::sort_name(*sort)))
        .collect::<Vec<_>>()
        .join("  ")
}

/// Builds the tree view's header line: the breadcrumb when zoomed, a
/// `filter: …` note when the filter differs from the default (otherwise the
/// user could forget why tasks are missing), or both. None when there is
/// nothing to say, so the header row can be dropped entirely.
pub fn tree_header(
    breadcrumb: Option<String>,
    filter: engine::Filter,
    statuses: &[Status],
) -> Option<String> {
    let filter_note = (filter != engine::Filter::default()).then(|| {
        format!(
            "filter: {}",
            crate::query_view::filter_name(filter, statuses)
        )
    });
    match (breadcrumb, filter_note) {
        (None, None) => None,
        (Some(path), None) => Some(path),
        (None, Some(note)) => Some(note),
        (Some(path), Some(note)) => Some(format!("{path} | {note}")),
    }
}

/// Builds the status-management table: a dim header plus one line per
/// status. The label cell is drawn in the status's own color, which doubles
/// as the color preview; the selected cell is drawn reversed.
pub fn manage_table_lines(
    statuses: &[Status],
    selected_row: usize,
    selected_col: Column,
) -> Vec<Line<'static>> {
    const GAP: &str = "  ";
    let label_width = column_width("Label", statuses.iter().map(|s| s.label.as_str()));
    let kind_width = column_width("Kind", statuses.iter().map(|s| s.kind.as_str()));
    let color_width = column_width("Color", statuses.iter().map(|s| s.color.as_str()));
    let key_width = "Key".width();

    let header = Line::from(Span::styled(
        [
            pad("Label", label_width),
            pad("Kind", kind_width),
            pad("Color", color_width),
            pad("Key", key_width),
            "Default".to_string(),
        ]
        .join(GAP),
        Style::default().add_modifier(Modifier::DIM),
    ));

    let mut lines = vec![header];
    for (row, status) in statuses.iter().enumerate() {
        let cell_style = |col: Column, base: Style| {
            if row == selected_row && col == selected_col {
                base.add_modifier(Modifier::REVERSED)
            } else {
                base
            }
        };
        lines.push(Line::from(vec![
            Span::styled(
                pad(&status.label, label_width),
                cell_style(
                    Column::Label,
                    Style::default().fg(parse_color(&status.color)),
                ),
            ),
            Span::raw(GAP),
            Span::styled(
                pad(status.kind.as_str(), kind_width),
                cell_style(Column::Kind, Style::default()),
            ),
            Span::raw(GAP),
            Span::styled(
                pad(&status.color, color_width),
                cell_style(Column::Color, Style::default()),
            ),
            Span::raw(GAP),
            Span::styled(
                pad(&status.key.to_string(), key_width),
                cell_style(Column::Key, Style::default()),
            ),
            Span::raw(GAP),
            Span::raw(if status.is_default { "*" } else { "" }),
        ]));
    }
    lines
}

fn column_width<'a>(header: &str, cells: impl Iterator<Item = &'a str>) -> usize {
    cells
        .map(|cell| cell.width())
        .chain(std::iter::once(header.width()))
        .max()
        .unwrap_or(0)
}

/// Pads with trailing spaces to `width` display columns, so multibyte
/// labels line up with the ASCII cells around them.
fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Db;
    use ratatui::style::{Color, Style};

    fn seeded_statuses() -> Vec<Status> {
        Db::open_in_memory("test").unwrap().list_statuses().unwrap()
    }

    /// A fixed "today" for the due-date tests, so they never depend on the
    /// clock.
    const TODAY: &str = "2026-09-12";

    fn task_with_status(status_id: i64) -> Task {
        Task {
            id: 1,
            parent_id: None,
            display_order: 0,
            title: "design".to_string(),
            status_id: Some(status_id),
            due: None,
            note: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn rollup_of(tasks: &[&Task], statuses: &[Status]) -> Rollup {
        let tasks: Vec<Task> = tasks.iter().map(|&t| t.clone()).collect();
        Rollup::compute(&tasks, statuses)
    }

    /// A task under `parent_id` (None: a root) with the given status.
    fn child(id: i64, parent_id: Option<i64>, status_id: Option<i64>) -> Task {
        Task {
            id,
            parent_id,
            title: format!("t{id}"),
            status_id,
            ..task_with_status(1)
        }
    }

    // Tests that a category (no status) shows its progress instead of a
    // status label.
    // Given: category "t1" with two done children and one todo child
    // When: its row line is built
    // Then: the line is the title followed by a dark gray " 2/3"
    #[test]
    fn task_line_shows_progress_for_a_category() {
        let statuses = seeded_statuses();
        let done = Some(status_id_by_label(&statuses, "Done"));
        let todo = Some(status_id_by_label(&statuses, "Todo"));
        let category = child(1, None, None);
        let children = [
            child(11, Some(1), done),
            child(12, Some(1), done),
            child(13, Some(1), todo),
        ];
        let all: Vec<&Task> = std::iter::once(&category).chain(&children).collect();

        let line = task_line(
            String::new(),
            &category,
            &statuses,
            &rollup_of(&all, &statuses),
            TODAY,
        );

        let contents: Vec<String> = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(contents, ["", "t1", " 2/3"]);
        assert_eq!(line.spans[2].style.fg, Some(Color::DarkGray));
    }

    // Tests a category with nothing to count.
    // Given: a childless category, and a category whose only child is
    //        cancelled
    // When: their row lines are built
    // Then: each shows just its title, with no status and no progress
    #[test]
    fn task_line_shows_nothing_for_a_category_without_progress() {
        let statuses = seeded_statuses();
        let cancelled = Some(status_id_by_label(&statuses, "Cancelled"));
        let empty = child(1, None, None);
        let only_cancelled = child(2, None, None);
        let gone = child(21, Some(2), cancelled);
        let rollup = rollup_of(&[&empty, &only_cancelled, &gone], &statuses);

        for category in [&empty, &only_cancelled] {
            let line = task_line(String::new(), category, &statuses, &rollup, TODAY);
            let contents: Vec<String> = line.spans.iter().map(|s| s.content.to_string()).collect();
            assert_eq!(contents, ["".to_string(), category.title.clone()]);
        }
    }

    // Tests the overdue highlight on categories, which follows effective
    // openness.
    // Given: two categories due before today, one over a todo child and one
    //        over a done child
    // When: their row lines are built
    // Then: only the one with open work left has a red due date
    #[test]
    fn task_line_reddens_an_overdue_category_only_while_open() {
        let statuses = seeded_statuses();
        let todo = Some(status_id_by_label(&statuses, "Todo"));
        let done = Some(status_id_by_label(&statuses, "Done"));
        let mut open = child(1, None, None);
        open.due = Some("2026-09-11".to_string());
        let mut closed = child(2, None, None);
        closed.due = Some("2026-09-11".to_string());
        let (open_child, closed_child) = (child(11, Some(1), todo), child(21, Some(2), done));
        let rollup = rollup_of(&[&open, &closed, &open_child, &closed_child], &statuses);

        let red = |task: &Task| {
            task_line(String::new(), task, &statuses, &rollup, TODAY)
                .spans
                .last()
                .unwrap()
                .style
                .fg
                == Some(Color::Red)
        };

        assert!(red(&open));
        assert!(!red(&closed));
    }

    fn status_id_by_label(statuses: &[Status], label: &str) -> i64 {
        statuses.iter().find(|s| s.label == label).unwrap().id
    }

    // Tests rendering a row whose status is in the status list.
    // Given: a task carrying the id of the seeded status labelled "Doing"
    //        (color yellow)
    // When: the row line is built with a tree prefix
    // Then: the line spans are prefix, title, and " [Doing]" where only the
    //       status span carries the yellow foreground
    #[test]
    fn task_line_shows_status_label_in_its_color() {
        let statuses = seeded_statuses();
        let doing = statuses.iter().find(|s| s.label == "Doing").unwrap();
        let task = task_with_status(doing.id);

        let line = task_line(
            "▸ ".to_string(),
            &task,
            &statuses,
            &rollup_of(&[&task], &statuses),
            TODAY,
        );

        let contents: Vec<String> = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(contents, ["▸ ", "design", " [Doing]"]);
        assert_eq!(line.spans[0].style, Style::default());
        assert_eq!(line.spans[1].style, Style::default());
        assert_eq!(line.spans[2].style.fg, Some(Color::Yellow));
    }

    // Tests rendering a row with a due date that is not overdue.
    // Given: an open-status task due three days after the fixed today
    // When: the row line is built
    // Then: the date follows the status as a dim " 2026-09-15" span
    //       without the red overdue color
    #[test]
    fn task_line_shows_future_due_dimmed() {
        let statuses = seeded_statuses();
        let mut task = task_with_status(status_id_by_label(&statuses, "Doing"));
        task.due = Some("2026-09-15".to_string());

        let line = task_line(
            String::new(),
            &task,
            &statuses,
            &rollup_of(&[&task], &statuses),
            TODAY,
        );

        let due_span = line.spans.last().unwrap();
        assert_eq!(due_span.content, " 2026-09-15");
        assert!(due_span.style.add_modifier.contains(Modifier::DIM));
        assert_ne!(due_span.style.fg, Some(Color::Red));
    }

    // Tests rendering a row without a due date.
    // Given: a task whose due is NULL
    // When: the row line is built
    // Then: the line ends with the status span; no empty due span is added
    #[test]
    fn task_line_without_due_adds_no_due_span() {
        let statuses = seeded_statuses();
        let task = task_with_status(status_id_by_label(&statuses, "Doing"));

        let line = task_line(
            String::new(),
            &task,
            &statuses,
            &rollup_of(&[&task], &statuses),
            TODAY,
        );

        let contents: Vec<String> = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(contents, ["", "design", " [Doing]"]);
    }

    // Tests the overdue highlight for still-open tasks.
    // Given: a task on an open-kind status, due the day before the fixed
    //        today
    // When: the row line is built
    // Then: the date renders in red — an overdue task that can still be
    //       worked on demands attention
    #[test]
    fn task_line_shows_overdue_open_task_in_red() {
        let statuses = seeded_statuses();
        let mut task = task_with_status(status_id_by_label(&statuses, "Doing"));
        task.due = Some("2026-09-11".to_string());

        let line = task_line(
            String::new(),
            &task,
            &statuses,
            &rollup_of(&[&task], &statuses),
            TODAY,
        );

        let due_span = line.spans.last().unwrap();
        assert_eq!(due_span.content, " 2026-09-11");
        assert_eq!(due_span.style.fg, Some(Color::Red));
    }

    // Tests that finished tasks never get the overdue highlight.
    // Given: a task on a done-kind status ("Done"), due before the fixed
    //        today
    // When: the row line is built
    // Then: the date renders dim, not red — a completed task cannot be
    //       overdue no matter its date
    #[test]
    fn task_line_does_not_redden_overdue_done_task() {
        let statuses = seeded_statuses();
        let mut task = task_with_status(status_id_by_label(&statuses, "Done"));
        task.due = Some("2026-09-11".to_string());

        let line = task_line(
            String::new(),
            &task,
            &statuses,
            &rollup_of(&[&task], &statuses),
            TODAY,
        );

        let due_span = line.spans.last().unwrap();
        assert_eq!(due_span.content, " 2026-09-11");
        assert_ne!(due_span.style.fg, Some(Color::Red));
        assert!(due_span.style.add_modifier.contains(Modifier::DIM));
    }

    // Tests the status-select candidate line.
    // Given: the five seeded statuses
    // When: the menu line is built
    // Then: every status appears as "<key> <label>" in display order,
    //       separated by two spaces
    #[test]
    fn status_menu_line_lists_key_and_label_per_status() {
        let statuses = seeded_statuses();

        let line = status_menu_line(&statuses, None);

        assert_eq!(line, "t Todo  r Ready  d Doing  x Done  c Cancelled");
    }

    // Tests that the "none" choice leads the status menu under its key.
    // Given: the five seeded statuses, and "none" bound to "-" or to "n"
    // When: the menu line is built
    // Then: it starts with "<key> none", the place "none" takes in the
    //       J/K cycle, followed by the statuses
    #[test]
    fn status_menu_line_leads_with_the_none_key() {
        let statuses = seeded_statuses();

        assert_eq!(
            status_menu_line(&statuses, Some("-")),
            "- none  t Todo  r Ready  d Doing  x Done  c Cancelled"
        );
        assert!(status_menu_line(&statuses, Some("n")).starts_with("n none  t Todo"));
    }

    // Tests the filter-menu candidate line.
    // Given: the five seeded statuses
    // When: the filter menu line is built
    // Then: it lists all/open, one "<key> <label>" entry per status, then
    //       the no-status and overdue choices, in that order
    #[test]
    fn filter_menu_line_lists_fixed_choices_and_statuses() {
        let statuses = seeded_statuses();

        let line = filter_menu_line(&statuses);

        assert_eq!(
            line,
            "a all  o open  t Todo  r Ready  d Doing  x Done  c Cancelled  - none  ! overdue"
        );
    }

    // Tests the sort-menu candidate line.
    // Given: the fixed sort choices
    // When: the sort menu line is built
    // Then: it lists every sort order with its one-key shortcut
    #[test]
    fn sort_menu_line_lists_all_sort_orders() {
        assert_eq!(
            sort_menu_line(),
            "d due  u updated  c created  t title  - tree order"
        );
    }

    // Tests the tree header for every breadcrumb/filter combination.
    // Given: the seeded statuses
    // When: the header is built with and without a breadcrumb, under the
    //       default (all) filter and the open filter
    // Then: the default filter adds nothing (None without a breadcrumb),
    //       while a non-default filter is always announced
    #[test]
    fn tree_header_names_non_default_filter() {
        let statuses = seeded_statuses();
        use engine::Filter;

        assert_eq!(tree_header(None, Filter::All, &statuses), None);
        assert_eq!(
            tree_header(Some("work".to_string()), Filter::All, &statuses),
            Some("work".to_string())
        );
        assert_eq!(
            tree_header(None, Filter::Open, &statuses),
            Some("filter: open".to_string())
        );
        assert_eq!(
            tree_header(Some("work".to_string()), Filter::Open, &statuses),
            Some("work | filter: open".to_string())
        );
        assert_eq!(
            tree_header(None, Filter::NoStatus, &statuses),
            Some("filter: none".to_string())
        );
    }

    // Tests rendering a row whose status id is not in the status list.
    // Given: a task with status id 999, which no status defines (possible
    //        only through outside edits of the database file)
    // When: the row line is built
    // Then: the raw id appears as " [999]" in dark gray, so broken data
    //       stays visible instead of silently disappearing
    #[test]
    fn task_line_shows_unknown_status_id_in_dark_gray() {
        let statuses = seeded_statuses();
        let task = task_with_status(999);

        let line = task_line(
            String::new(),
            &task,
            &statuses,
            &rollup_of(&[&task], &statuses),
            TODAY,
        );

        let contents: Vec<String> = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(contents, ["", "design", " [999]"]);
        assert_eq!(line.spans[2].style.fg, Some(Color::DarkGray));
    }

    // Tests the layout and styling of the status-management table.
    // Given: the five seeded statuses with the cursor on the label cell of
    //        the first row
    // When: the table lines are built
    // Then: a dim header comes first; each status renders as one line whose
    //       label cell carries the status color (the color preview), only
    //       the selected cell is reversed, and only the default row shows
    //       the "*" mark
    #[test]
    fn manage_table_marks_selection_color_and_default() {
        let statuses = seeded_statuses();

        let lines = manage_table_lines(&statuses, 0, Column::Label);

        assert_eq!(lines.len(), 6, "header plus one line per status");
        assert!(
            lines[0]
                .spans
                .iter()
                .all(|s| s.style.add_modifier.contains(Modifier::DIM)),
            "header must be dim"
        );

        // Row 0 (Todo, gray, default, selected on Label).
        let first = &lines[1];
        assert!(first.spans[0].content.starts_with("Todo"));
        assert_eq!(first.spans[0].style.fg, Some(Color::Gray));
        assert!(
            first.spans[0]
                .style
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !first.spans[2]
                .style
                .add_modifier
                .contains(Modifier::REVERSED),
            "only the selected cell is reversed"
        );
        assert_eq!(
            first.spans.last().unwrap().content,
            "*",
            "the default row carries the mark"
        );

        // Row 2 (Doing, yellow, not default, not selected).
        let third = &lines[3];
        assert_eq!(third.spans[0].style.fg, Some(Color::Yellow));
        assert!(
            !third.spans[0]
                .style
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(third.spans.last().unwrap().content, "");
    }

    // Tests that the selected-cell highlight follows the column cursor.
    // Given: the seeded statuses with the cursor on the key cell of row 1
    // When: the table lines are built
    // Then: the key cell of row 1 is reversed and shows that status's key,
    //       while its label cell is not reversed
    #[test]
    fn manage_table_highlights_the_selected_key_cell() {
        let statuses = seeded_statuses();

        let lines = manage_table_lines(&statuses, 1, Column::Key);

        // Spans per row: label, gap, kind, gap, color, gap, key, gap, mark.
        let row = &lines[2];
        let key_cell = &row.spans[6];
        assert!(key_cell.content.starts_with(statuses[1].key));
        assert!(key_cell.style.add_modifier.contains(Modifier::REVERSED));
        assert!(!row.spans[0].style.add_modifier.contains(Modifier::REVERSED));
    }

    // Tests the id gutter width.
    // Given: task sets whose largest id is 9 and 10, and no tasks at all
    // When: the gutter width is computed
    // Then: it is the digit count plus one for the "#" (2 and 3), and 0
    //       for no tasks
    #[test]
    fn id_width_counts_the_largest_id_and_the_hash() {
        let one_digit = [child(3, None, None), child(9, None, None)];
        let two_digits = [child(10, None, None), child(4, None, None)];

        assert_eq!(id_width(&one_digit), 2);
        assert_eq!(id_width(&two_digits), 3);
        assert_eq!(id_width(&[]), 0);
    }

    fn contents(line: &Line) -> Vec<String> {
        line.spans.iter().map(|s| s.content.to_string()).collect()
    }

    // Tests the gutter on every row.
    // Given: a one-line row for task 7
    // When: the Always gutter is prepended at widths 2 and 4
    // Then: the row starts with a dim "#7 ", right-aligned to "  #7 " at
    //       width 4, ahead of the untouched row content
    #[test]
    fn id_gutter_always_shows_the_id_right_aligned_and_dim() {
        for (width, gutter) in [(2, "#7 "), (4, "  #7 ")] {
            let mut lines = [Line::from("title")];

            prepend_id_gutter(&mut lines, TaskIdDisplay::Always, 7, false, width);

            assert_eq!(contents(&lines[0]), [gutter, "title"]);
            assert!(lines[0].spans[0].style.add_modifier.contains(Modifier::DIM));
        }
    }

    // Tests the gutter that follows the cursor.
    // Given: one-line rows for task 7 at width 3
    // When: the Selected gutter is prepended to a selected and an
    //       unselected row
    // Then: the selected row shows " #7 "; the other gets blanks of the
    //       same width, so both titles start in the same column
    #[test]
    fn id_gutter_selected_shows_the_id_only_on_the_selected_row() {
        let mut selected = [Line::from("title")];
        let mut other = [Line::from("title")];

        prepend_id_gutter(&mut selected, TaskIdDisplay::Selected, 7, true, 3);
        prepend_id_gutter(&mut other, TaskIdDisplay::Selected, 7, false, 3);

        assert_eq!(contents(&selected[0]), [" #7 ", "title"]);
        assert_eq!(contents(&other[0]), ["    ", "title"]);
    }

    // Tests the hidden gutter.
    // Given: a selected one-line row for task 7
    // When: the Never gutter is prepended
    // Then: the row is unchanged
    #[test]
    fn id_gutter_never_leaves_the_row_unchanged() {
        let mut lines = [Line::from("title")];

        prepend_id_gutter(&mut lines, TaskIdDisplay::Never, 7, true, 2);

        assert_eq!(lines, [Line::from("title")]);
    }

    // Tests the gutter on a two-line row.
    // Given: a row of two lines (a query result with a note snippet)
    // When: the Always gutter is prepended at width 2
    // Then: the first line gets "#7 " and the second line blanks of the
    //       same width, so the snippet stays under the title
    #[test]
    fn id_gutter_indents_continuation_lines() {
        let mut lines = [Line::from("title"), Line::from("snippet")];

        prepend_id_gutter(&mut lines, TaskIdDisplay::Always, 7, false, 2);

        assert_eq!(contents(&lines[0]), ["#7 ", "title"]);
        assert_eq!(contents(&lines[1]), ["   ", "snippet"]);
    }
}
