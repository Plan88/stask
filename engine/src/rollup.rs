use std::collections::HashMap;

use crate::{Filter, Status, StatusKind, Task};

/// Derived per-task facts that depend on a task's children, computed once
/// for the whole tree so the TUI, search and agents all judge tasks the
/// same way.
///
/// - **Effectively open**: a task with a status is open when its kind is
///   open (an unknown status id counts as open, so broken data stays
///   visible). A task without a status (a category) is open when it has no
///   children, or when one of its direct children is effectively open. A
///   child that has a status is trusted as is; what lies below it is not
///   looked at, matching how progress counts.
/// - **Progress** (categories with children only): of the direct children,
///   how many are no longer effectively open. Cancelled children are left
///   out, and so are child categories that themselves have nothing to
///   count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollup {
    open: HashMap<i64, bool>,
    progress: HashMap<i64, (usize, usize)>,
}

impl Rollup {
    /// Computes the facts for every task in one bottom-up pass. Walks with
    /// an explicit stack because tree depth is unbounded.
    pub fn compute(tasks: &[Task], statuses: &[Status]) -> Self {
        let kind_of: HashMap<i64, StatusKind> = statuses.iter().map(|s| (s.id, s.kind)).collect();
        let mut children: HashMap<Option<i64>, Vec<&Task>> = HashMap::new();
        for task in tasks {
            children.entry(task.parent_id).or_default().push(task);
        }
        // Preorder puts every parent before its children, so walking it
        // backwards meets every child before its parent.
        let mut preorder: Vec<&Task> = Vec::with_capacity(tasks.len());
        let mut stack: Vec<&Task> = children.get(&None).cloned().unwrap_or_default();
        while let Some(task) = stack.pop() {
            preorder.push(task);
            if let Some(group) = children.get(&Some(task.id)) {
                stack.extend(group.iter().copied());
            }
        }

        let mut rollup = Self {
            open: HashMap::with_capacity(tasks.len()),
            progress: HashMap::new(),
        };
        for task in preorder.into_iter().rev() {
            let open = match task.status_id {
                // An unknown status counts as open so broken data stays
                // visible instead of vanishing.
                Some(status_id) => kind_of
                    .get(&status_id)
                    .is_none_or(|kind| *kind == StatusKind::Open),
                None => match children.get(&Some(task.id)) {
                    None => true,
                    Some(group) => {
                        let (done, total) = rollup.count(group, &kind_of, &children);
                        if total > 0 {
                            rollup.progress.insert(task.id, (done, total));
                        }
                        group
                            .iter()
                            .any(|child| rollup.is_effectively_open(child.id))
                    }
                },
            };
            rollup.open.insert(task.id, open);
        }
        rollup
    }

    /// Progress over a category's direct children, which are already
    /// computed: those not effectively open are done, and cancelled
    /// children and child categories with nothing to count are left out.
    fn count(
        &self,
        group: &[&Task],
        kind_of: &HashMap<i64, StatusKind>,
        children: &HashMap<Option<i64>, Vec<&Task>>,
    ) -> (usize, usize) {
        let counted = group.iter().filter(|child| match child.status_id {
            Some(status_id) => kind_of.get(&status_id) != Some(&StatusKind::Cancelled),
            None => {
                self.progress.contains_key(&child.id) || !children.contains_key(&Some(child.id))
            }
        });
        counted.fold((0, 0), |(done, total), child| {
            let finished = !self.is_effectively_open(child.id);
            (done + usize::from(finished), total + 1)
        })
    }

    /// Whether the task still needs work. Unknown ids are not open.
    pub fn is_effectively_open(&self, id: i64) -> bool {
        self.open.get(&id).copied().unwrap_or(false)
    }

    /// `(done, total)` for a category with something to count; None for
    /// tasks with a status, leaves, and categories whose children are all
    /// left out.
    pub fn progress(&self, id: i64) -> Option<(usize, usize)> {
        self.progress.get(&id).copied()
    }

    /// Whether `task` itself satisfies `filter`. `today` is `YYYY-MM-DD`;
    /// stored dates are canonical, so string comparison orders them.
    pub fn matches(&self, task: &Task, filter: Filter, today: &str) -> bool {
        match filter {
            Filter::All => true,
            Filter::Open => self.is_effectively_open(task.id),
            // A finished task's past due date is history, not a problem.
            Filter::Overdue => {
                self.is_effectively_open(task.id)
                    && task.due.as_deref().is_some_and(|due| due < today)
            }
            Filter::Status(status_id) => task.status_id == Some(status_id),
            Filter::NoStatus => task.status_id.is_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODO: i64 = 1;
    const DONE: i64 = 2;
    const CANCELLED: i64 = 3;

    fn statuses() -> Vec<Status> {
        [
            (TODO, StatusKind::Open),
            (DONE, StatusKind::Done),
            (CANCELLED, StatusKind::Cancelled),
        ]
        .into_iter()
        .enumerate()
        .map(|(order, (id, kind))| Status {
            id,
            label: format!("s{id}"),
            kind,
            color: "white".to_string(),
            key: 'x',
            display_order: order as i64,
            is_default: id == TODO,
        })
        .collect()
    }

    fn task(id: i64, parent_id: Option<i64>, status_id: Option<i64>) -> Task {
        Task {
            id,
            parent_id,
            display_order: id,
            title: format!("t{id}"),
            status_id,
            due: None,
            note: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn rollup(tasks: &[Task]) -> Rollup {
        Rollup::compute(tasks, &statuses())
    }

    // Tests openness of tasks that carry a status, including broken data.
    // Given: tasks with an open, a done, a cancelled and an unknown status
    // When: the rollup is computed
    // Then: the open and the unknown one are open; done and cancelled not
    #[test]
    fn task_with_status_is_open_by_its_kind() {
        let tasks = [
            task(1, None, Some(TODO)),
            task(2, None, Some(DONE)),
            task(3, None, Some(CANCELLED)),
            task(4, None, Some(999)),
        ];

        let r = rollup(&tasks);

        assert!(r.is_effectively_open(1));
        assert!(!r.is_effectively_open(2));
        assert!(!r.is_effectively_open(3));
        assert!(r.is_effectively_open(4));
    }

    // Tests openness of categories (no status) from their direct children.
    // Given: a childless category 1; category 2 with only a done child;
    //        category 3 with a done and a todo child; category 4 over
    //        category 5 over a todo task
    // When: the rollup is computed
    // Then: 1 is open (nothing done yet), 2 is not, 3 is, and 4 is open
    //       through its open child category 5
    #[test]
    fn category_is_open_through_its_direct_children() {
        let tasks = [
            task(1, None, None),
            task(2, None, None),
            task(21, Some(2), Some(DONE)),
            task(3, None, None),
            task(31, Some(3), Some(DONE)),
            task(32, Some(3), Some(TODO)),
            task(4, None, None),
            task(5, Some(4), None),
            task(51, Some(5), Some(TODO)),
        ];

        let r = rollup(&tasks);

        assert!(r.is_effectively_open(1));
        assert!(!r.is_effectively_open(2));
        assert!(r.is_effectively_open(3));
        assert!(r.is_effectively_open(5));
        assert!(r.is_effectively_open(4));
    }

    // Tests that a child with a status is trusted as is (U3): a todo
    // subtask under a done task does not reopen the category above.
    // Given: category 1 > done task 11 > todo subtask 111
    // When: the rollup is computed
    // Then: 1 is not open, and its progress is 1/1 — the two agree
    #[test]
    fn done_child_hides_its_open_subtasks_from_the_category() {
        let tasks = [
            task(1, None, None),
            task(11, Some(1), Some(DONE)),
            task(111, Some(11), Some(TODO)),
        ];

        let r = rollup(&tasks);

        assert!(!r.is_effectively_open(1));
        assert_eq!(r.progress(1), Some((1, 1)));
    }

    // Tests what progress counts.
    // Given: category 1 with a done child, a todo child, a cancelled child,
    //        a closed child category (its only child done), and a child
    //        category whose only child is cancelled
    // When: the rollup is computed
    // Then: progress is 2/3 — the cancelled child and the category with
    //       nothing to count are left out, the closed category counts done
    #[test]
    fn progress_counts_direct_children_except_left_out_ones() {
        let tasks = [
            task(1, None, None),
            task(11, Some(1), Some(DONE)),
            task(12, Some(1), Some(TODO)),
            task(13, Some(1), Some(CANCELLED)),
            task(14, Some(1), None),
            task(141, Some(14), Some(DONE)),
            task(15, Some(1), None),
            task(151, Some(15), Some(CANCELLED)),
        ];

        let r = rollup(&tasks);

        assert_eq!(r.progress(1), Some((2, 3)));
        assert_eq!(r.progress(15), None);
    }

    // Tests which tasks have no progress at all.
    // Given: a task with a status and children, a childless category, and
    //        a category whose children are all cancelled
    // When: the rollup is computed
    // Then: none of them has progress
    #[test]
    fn progress_is_none_without_anything_to_count() {
        let tasks = [
            task(1, None, Some(TODO)),
            task(11, Some(1), Some(DONE)),
            task(2, None, None),
            task(3, None, None),
            task(31, Some(3), Some(CANCELLED)),
        ];

        let r = rollup(&tasks);

        assert_eq!(r.progress(1), None);
        assert_eq!(r.progress(2), None);
        assert_eq!(r.progress(3), None);
    }

    // Tests that the computation does not recurse on deep trees.
    // Given: a chain of 3000 nested categories ending in a todo task
    // When: the rollup is computed
    // Then: it finishes, and the top category is open with progress 0/1
    #[test]
    fn deep_tree_is_computed_without_recursion() {
        let mut tasks: Vec<Task> = (1..=3000)
            .map(|id| task(id, (id > 1).then_some(id - 1), None))
            .collect();
        tasks.push(task(3001, Some(3000), Some(TODO)));

        let r = rollup(&tasks);

        assert!(r.is_effectively_open(1));
        assert_eq!(r.progress(1), Some((0, 1)));
    }

    // Tests each filter against the rollup.
    // Given: an open todo task due yesterday, a done task due yesterday, an
    //        open category, and a closed category (its only child done)
    // When: each is matched against Open, Overdue, Status(TODO), NoStatus
    //       and All, with today = 2026-01-02
    // Then: Open takes the effectively open ones, Overdue only the open
    //       task past its date, Status and NoStatus look at the task's own
    //       status, and All takes everything
    #[test]
    fn matches_applies_each_filter() {
        let mut overdue = task(1, None, Some(TODO));
        overdue.due = Some("2026-01-01".to_string());
        let mut finished = task(2, None, Some(DONE));
        finished.due = Some("2026-01-01".to_string());
        let open_category = task(3, None, None);
        let closed_category = task(4, None, None);
        let tasks = [
            overdue.clone(),
            finished.clone(),
            open_category.clone(),
            closed_category.clone(),
            task(41, Some(4), Some(DONE)),
        ];
        let r = rollup(&tasks);
        let matching = |filter| -> Vec<i64> {
            [&overdue, &finished, &open_category, &closed_category]
                .into_iter()
                .filter(|t| r.matches(t, filter, "2026-01-02"))
                .map(|t| t.id)
                .collect()
        };

        assert_eq!(matching(Filter::Open), [1, 3]);
        assert_eq!(matching(Filter::Overdue), [1]);
        assert_eq!(matching(Filter::Status(TODO)), [1]);
        assert_eq!(matching(Filter::NoStatus), [3, 4]);
        assert_eq!(matching(Filter::All), [1, 2, 3, 4]);
    }
}
