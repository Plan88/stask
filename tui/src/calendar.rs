//! The month calendar for picking a due date: where the cursor is, how it
//! moves, and how a month lays out in weeks. Pure, so it is tested without
//! a terminal.

use chrono::{Datelike, Days, Months, NaiveDate};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// Columns one calendar line takes: seven two-digit days and six spaces.
pub const WIDTH: u16 = 20;

/// Lines the tallest month takes: the title, the weekday names and six
/// weeks.
pub const MAX_LINES: u16 = 8;

/// Which weekday a calendar row starts on (`week_start` in the config).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WeekStart {
    #[default]
    Monday,
    Sunday,
}

/// The date the calendar's cursor is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarState {
    pub cursor: NaiveDate,
}

impl CalendarState {
    pub fn new(cursor: NaiveDate) -> Self {
        Self { cursor }
    }

    /// Moves by whole days (negative: back). Stays put at the end of the
    /// representable range rather than failing.
    pub fn move_days(&mut self, days: i64) {
        let step = Days::new(days.unsigned_abs());
        let moved = if days >= 0 {
            self.cursor.checked_add_days(step)
        } else {
            self.cursor.checked_sub_days(step)
        };
        self.cursor = moved.unwrap_or(self.cursor);
    }

    /// Moves by whole months, keeping the day of the month where it exists
    /// and otherwise landing on the month's last day (Jan 31 → Feb 28).
    pub fn move_months(&mut self, months: i32) {
        // chrono clamps a missing day to the target month's last day.
        let step = Months::new(months.unsigned_abs());
        let moved = if months >= 0 {
            self.cursor.checked_add_months(step)
        } else {
            self.cursor.checked_sub_months(step)
        };
        self.cursor = moved.unwrap_or(self.cursor);
    }
}

/// The weeks of `year`-`month`, each as seven cells starting at
/// `week_start`; cells outside the month are None.
pub fn month_grid(year: i32, month: u32, week_start: WeekStart) -> Vec<[Option<u32>; 7]> {
    let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else {
        return Vec::new();
    };
    let days_in_month = first
        .checked_add_months(Months::new(1))
        .and_then(|next| next.pred_opt())
        .map_or(31, |last| last.day());
    let offset = match week_start {
        WeekStart::Monday => first.weekday().num_days_from_monday(),
        WeekStart::Sunday => first.weekday().num_days_from_sunday(),
    } as usize;
    let cells: Vec<Option<u32>> = std::iter::repeat_n(None, offset)
        .chain((1..=days_in_month).map(Some))
        .collect();
    cells
        .chunks(7)
        .map(|week| {
            let mut row = [None; 7];
            row[..week.len()].copy_from_slice(week);
            row
        })
        .collect()
}

/// The lines of the calendar showing the cursor's month: the month and
/// year, the weekday names, then one line per week. The cursor's day is
/// reversed, today underlined, and the task's current due date bold.
pub fn lines(
    state: &CalendarState,
    week_start: WeekStart,
    today: NaiveDate,
    due: Option<NaiveDate>,
) -> Vec<Line<'static>> {
    let cursor = state.cursor;
    let title = cursor.format("%B %Y").to_string();
    let weekdays = match week_start {
        WeekStart::Monday => "Mo Tu We Th Fr Sa Su",
        WeekStart::Sunday => "Su Mo Tu We Th Fr Sa",
    };
    let mut lines = vec![
        Line::from(format!("{title:^width$}", width = WIDTH as usize)),
        Line::styled(weekdays, Style::default().add_modifier(Modifier::DIM)),
    ];
    let style_of = |day: u32| {
        let date = cursor.with_day(day);
        let mut style = Style::default();
        if date == Some(cursor) {
            style = style.add_modifier(Modifier::REVERSED);
        }
        if date == Some(today) {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        if date.is_some() && date == due {
            style = style.add_modifier(Modifier::BOLD);
        }
        style
    };
    for week in month_grid(cursor.year(), cursor.month(), week_start) {
        // Cells after the month's last day are left off, so no line ends in
        // blanks.
        let shown = week
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |last| last + 1);
        let mut spans = Vec::with_capacity(shown * 2);
        for (index, cell) in week[..shown].iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
            }
            spans.push(match cell {
                Some(day) => Span::styled(format!("{day:>2}"), style_of(*day)),
                None => Span::raw("  "),
            });
        }
        lines.push(Line::from(spans));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The style of the span showing `day` on the week lines.
    fn day_style(lines: &[Line<'static>], day: u32) -> Style {
        lines[2..]
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.trim() == day.to_string())
            .unwrap_or_else(|| panic!("day {day} not shown"))
            .style
    }

    fn text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    // Tests the calendar's look.
    // Given: the cursor and today on 2026-12-04 and the due date on 12-24
    // When: the lines are built starting on Monday, and on Sunday
    // Then: the title names the month, the weekday line follows the week
    //       start, the first week lines up under it, the cursor's day is
    //       reversed and underlined (it is also today), the due day bold
    #[test]
    fn lines_show_the_month_and_mark_cursor_today_and_due() {
        let state = CalendarState::new(date("2026-12-04"));
        let today = date("2026-12-04");
        let due = Some(date("2026-12-24"));

        let monday = lines(&state, WeekStart::Monday, today, due);
        let sunday = lines(&state, WeekStart::Sunday, today, due);

        assert_eq!(text(&monday[0]).trim(), "December 2026");
        assert_eq!(text(&monday[1]), "Mo Tu We Th Fr Sa Su");
        assert_eq!(text(&monday[2]), "    1  2  3  4  5  6");
        assert_eq!(text(&sunday[1]), "Su Mo Tu We Th Fr Sa");
        assert_eq!(text(&sunday[2]), "       1  2  3  4  5");
        let cursor = day_style(&monday, 4);
        assert!(cursor.add_modifier.contains(Modifier::REVERSED));
        assert!(cursor.add_modifier.contains(Modifier::UNDERLINED));
        assert!(day_style(&monday, 24).add_modifier.contains(Modifier::BOLD));
        assert_eq!(day_style(&monday, 5), Style::default());
    }

    fn date(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    fn moved_days(from: &str, days: i64) -> NaiveDate {
        let mut state = CalendarState::new(date(from));
        state.move_days(days);
        state.cursor
    }

    fn moved_months(from: &str, months: i32) -> NaiveDate {
        let mut state = CalendarState::new(date(from));
        state.move_months(months);
        state.cursor
    }

    // Tests moving by days and weeks across month and year ends.
    // Given: cursors near the end of 2026
    // When: moved by +1, -1 and +7 days
    // Then: they land on the right calendar dates
    #[test]
    fn days_move_across_month_and_year_ends() {
        assert_eq!(moved_days("2026-12-31", 1), date("2027-01-01"));
        assert_eq!(moved_days("2027-01-01", -1), date("2026-12-31"));
        assert_eq!(moved_days("2026-12-28", 7), date("2027-01-04"));
    }

    // Tests moving by months, which keeps the day or clamps to the month end.
    // Given: cursors on the 15th and on month ends
    // When: moved by +1 and -1 months
    // Then: the 15th stays the 15th (across the year end), and a day the
    //       target month lacks becomes that month's last day
    #[test]
    fn months_move_keeping_the_day_or_clamping() {
        assert_eq!(moved_months("2026-12-15", 1), date("2027-01-15"));
        assert_eq!(moved_months("2026-01-31", 1), date("2026-02-28"));
        assert_eq!(moved_months("2026-03-31", -1), date("2026-02-28"));
        assert_eq!(moved_months("2027-01-15", -1), date("2026-12-15"));
    }

    // Tests the layout of December 2026, which starts on a Tuesday.
    // Given: December 2026 (31 days, the 1st a Tuesday)
    // When: its grid is built starting on Monday and on Sunday
    // Then: Monday-start leaves one empty cell before the 1st, Sunday-start
    //       two; both take five rows and end with the 31st
    #[test]
    fn grid_places_the_first_day_by_week_start() {
        let monday = month_grid(2026, 12, WeekStart::Monday);
        let sunday = month_grid(2026, 12, WeekStart::Sunday);

        assert_eq!(
            monday[0],
            [None, Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)]
        );
        assert_eq!(
            sunday[0],
            [None, None, Some(1), Some(2), Some(3), Some(4), Some(5)]
        );
        assert_eq!(monday.len(), 5);
        assert_eq!(sunday.len(), 5);
        assert_eq!(
            monday[4],
            [Some(28), Some(29), Some(30), Some(31), None, None, None]
        );
    }

    // Tests a month that fills whole weeks.
    // Given: February 2021 (28 days, the 1st a Monday)
    // When: its grid is built starting on Monday
    // Then: it is exactly four full rows
    #[test]
    fn grid_of_a_month_filling_whole_weeks_has_no_empty_cells() {
        let grid = month_grid(2021, 2, WeekStart::Monday);

        assert_eq!(grid.len(), 4);
        assert!(grid.iter().flatten().all(Option::is_some));
    }
}
