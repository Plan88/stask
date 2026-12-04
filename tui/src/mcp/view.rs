//! What the MCP tools return: plain serializable views of tasks and
//! statuses, built from the engine's types. The engine stays free of serde;
//! this is the only place that decides what agents get to see.

use std::collections::HashMap;

use engine::{Rollup, Status, StatusKind, Task};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct StatusView {
    pub id: i64,
    pub label: String,
    /// open, done or cancelled.
    pub kind: String,
    /// The key that picks this status in the TUI.
    pub key: String,
    /// Whether new tasks get this status.
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// One task as listed, without its note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TaskView {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub title: String,
    pub status_id: Option<i64>,
    /// The status label; null for a category (a task without a status).
    pub status: Option<String>,
    /// Whether the task still needs work. A task with a status is open when
    /// the status's kind is open. A category is open while it has no
    /// children yet, or while one of its direct children is open.
    pub open: bool,
    /// For categories: how many direct children are finished (not open),
    /// out of those that count. Cancelled children do not count, nor do
    /// child categories with nothing to count; an empty child category
    /// counts as not finished.
    pub progress: Option<Progress>,
    pub due: Option<String>,
    pub child_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PathEntry {
    pub id: i64,
    pub title: String,
}

/// One task with everything about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub task: TaskView,
    pub note: String,
    /// Ancestors from the root down to the parent.
    pub path: Vec<PathEntry>,
    pub children: Vec<TaskView>,
    pub created_at: String,
    pub updated_at: String,
}

/// Everything needed to describe tasks, read once.
pub struct Catalog {
    pub tasks: Vec<Task>,
    pub statuses: Vec<Status>,
    pub rollup: Rollup,
    child_count: HashMap<i64, usize>,
}

impl Catalog {
    pub fn new(tasks: Vec<Task>, statuses: Vec<Status>) -> Self {
        let rollup = Rollup::compute(&tasks, &statuses);
        let mut child_count = HashMap::new();
        for task in &tasks {
            if let Some(parent) = task.parent_id {
                *child_count.entry(parent).or_insert(0) += 1;
            }
        }
        Self {
            tasks,
            statuses,
            rollup,
            child_count,
        }
    }

    pub fn task(&self, id: i64) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == id)
    }

    pub fn task_view(&self, task: &Task) -> TaskView {
        TaskView {
            id: task.id,
            parent_id: task.parent_id,
            title: task.title.clone(),
            status_id: task.status_id,
            status: task.status_id.map(|id| {
                self.statuses
                    .iter()
                    .find(|status| status.id == id)
                    .map_or_else(|| format!("unknown status {id}"), |s| s.label.clone())
            }),
            open: self.rollup.is_effectively_open(task.id),
            progress: self
                .rollup
                .progress(task.id)
                .map(|(done, total)| Progress { done, total }),
            due: task.due.clone(),
            child_count: self.child_count.get(&task.id).copied().unwrap_or(0),
        }
    }

    /// Direct children in display order.
    pub fn children(&self, parent: Option<i64>) -> Vec<&Task> {
        let mut children: Vec<&Task> = self
            .tasks
            .iter()
            .filter(|task| task.parent_id == parent)
            .collect();
        children.sort_by_key(|task| task.display_order);
        children
    }

    pub fn detail(&self, task: &Task) -> TaskDetail {
        let mut path = Vec::new();
        let mut current = task.parent_id;
        while let Some(id) = current {
            let Some(ancestor) = self.task(id) else { break };
            path.push(PathEntry {
                id: ancestor.id,
                title: ancestor.title.clone(),
            });
            current = ancestor.parent_id;
        }
        path.reverse();
        TaskDetail {
            task: self.task_view(task),
            note: task.note.clone(),
            path,
            children: self
                .children(Some(task.id))
                .into_iter()
                .map(|child| self.task_view(child))
                .collect(),
            created_at: task.created_at.clone(),
            updated_at: task.updated_at.clone(),
        }
    }
}

pub fn status_view(status: &Status) -> StatusView {
    StatusView {
        id: status.id,
        label: status.label.clone(),
        kind: match status.kind {
            StatusKind::Open => "open",
            StatusKind::Done => "done",
            StatusKind::Cancelled => "cancelled",
        }
        .to_string(),
        key: status.key.to_string(),
        is_default: status.is_default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::{Db, Placement};

    fn tail(parent: Option<i64>) -> Placement {
        Placement::Tail { parent }
    }

    fn status_id(db: &Db, label: &str) -> i64 {
        db.list_statuses()
            .unwrap()
            .into_iter()
            .find(|s| s.label == label)
            .unwrap()
            .id
    }

    // Tests the listed view of a category and of a task with a status.
    // Given: category "work" with a Done child "a" and a Todo child "b"
    // When: views of "work" and "a" are built
    // Then: "work" has no status, is open, has progress 1/2 and 2 children;
    //       "a" has the label "Done", is not open and has no progress
    #[test]
    fn task_view_resolves_labels_openness_and_progress() {
        let db = Db::open_in_memory("test").unwrap();
        let work = db.create_task(tail(None), "work", None).unwrap();
        let a = db
            .create_task(tail(Some(work.id)), "a", Some(status_id(&db, "Done")))
            .unwrap();
        db.create_task(tail(Some(work.id)), "b", Some(status_id(&db, "Todo")))
            .unwrap();
        let catalog = Catalog::new(db.list_all().unwrap(), db.list_statuses().unwrap());

        let work_view = catalog.task_view(catalog.task(work.id).unwrap());
        let a_view = catalog.task_view(catalog.task(a.id).unwrap());

        assert_eq!(work_view.status, None);
        assert!(work_view.open);
        assert_eq!(work_view.progress, Some(Progress { done: 1, total: 2 }));
        assert_eq!(work_view.child_count, 2);
        assert_eq!(a_view.status.as_deref(), Some("Done"));
        assert!(!a_view.open);
        assert_eq!(a_view.progress, None);
    }

    // Tests the detailed view: note, ancestor path and children.
    // Given: chain root > mid > leaf, where mid has a note
    // When: the detail of mid is built
    // Then: it carries the note, the path [root], and the child leaf
    #[test]
    fn task_detail_has_note_path_and_children() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(status_id(&db, "Todo"));
        let root = db.create_task(tail(None), "root", todo).unwrap();
        let mid = db.create_task(tail(Some(root.id)), "mid", todo).unwrap();
        db.set_note(mid.id, "details").unwrap();
        let leaf = db.create_task(tail(Some(mid.id)), "leaf", todo).unwrap();
        let catalog = Catalog::new(db.list_all().unwrap(), db.list_statuses().unwrap());

        let detail = catalog.detail(catalog.task(mid.id).unwrap());

        assert_eq!(detail.note, "details");
        assert_eq!(
            detail.path,
            [PathEntry {
                id: root.id,
                title: "root".to_string()
            }]
        );
        assert_eq!(
            detail.children.iter().map(|c| c.id).collect::<Vec<_>>(),
            [leaf.id]
        );
    }
}
