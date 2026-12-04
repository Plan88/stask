/// Which neighbour a task swaps display order with when reordered within
/// its sibling group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskMove {
    Up,
    Down,
}

/// Where a task goes when it is created, moved or pasted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// At the end of `parent`'s children (`None`: the root level).
    Tail { parent: Option<i64> },
    /// Right after this sibling, under the sibling's parent. The parent is
    /// read from the sibling when the write happens, so the task always
    /// lands next to it even if another process moved it meanwhile.
    After(i64),
}

/// One task of a tree created in one step (`Db::create_tree`). The tree is
/// a flat list: `parent` is the index of an earlier entry, or None for a
/// task placed at the tree's placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub parent: Option<usize>,
    pub title: String,
    pub note: String,
    /// None makes a category.
    pub status_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub display_order: i64,
    pub title: String,
    /// None for a plain category: a task that only groups its children.
    pub status_id: Option<i64>,
    pub due: Option<String>,
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A copy of a task subtree's content, detached from the database: it stays
/// pasteable after the original tasks are edited or deleted.
///
/// The nodes form a flat preorder list rather than nested children because
/// derived Drop, Clone, PartialEq and Debug recurse into nested values,
/// which would tie stack usage to the (unbounded) tree depth. Invariant:
/// `nodes[0]` is the root and every other node's `parent` is a smaller
/// index. Fields stay crate-private so no caller can break that invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub(crate) nodes: Vec<SnapshotNode>,
}

impl TaskSnapshot {
    /// Names the snapshot for messages and undo descriptions, e.g. `"a"`
    /// for one task or `"a" (3 tasks)` for a subtree.
    pub fn summary(&self) -> String {
        let title = self.nodes.first().map_or("", |root| root.title.as_str());
        tree_summary(title, self.nodes.len())
    }
}

/// Names a group of tasks by its first title, e.g. `"a"` for one task or
/// `"a" (3 tasks)`.
pub(crate) fn tree_summary(first_title: &str, count: usize) -> String {
    match count {
        0 | 1 => format!("\"{first_title}\""),
        count => format!("\"{first_title}\" ({count} tasks)"),
    }
}

/// One task of a snapshot. Only the content that a duplicate keeps is
/// stored; status, due date and timestamps are chosen when pasting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotNode {
    /// Index of the parent node in the snapshot; None only for the root.
    pub(crate) parent: Option<usize>,
    pub(crate) title: String,
    pub(crate) note: String,
    /// Whether the original had a status. Only "no status" is kept on
    /// paste: a copy of a category stays a category, while every other
    /// copy starts over with the status given to paste.
    pub(crate) had_status: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(parent: Option<usize>, title: &str) -> SnapshotNode {
        SnapshotNode {
            parent,
            title: title.to_string(),
            note: String::new(),
            had_status: true,
        }
    }

    // Tests the summary of a single-task snapshot.
    // Given: a snapshot holding only the root "a"
    // When: summary is called
    // Then: it is the quoted title alone, with no task count
    #[test]
    fn summary_of_single_node_is_quoted_title() {
        let snapshot = TaskSnapshot {
            nodes: vec![node(None, "a")],
        };

        let summary = snapshot.summary();

        assert_eq!(summary, "\"a\"");
    }

    // Tests the summary of a multi-task snapshot.
    // Given: a snapshot of root "a" with two descendants
    // When: summary is called
    // Then: it is the quoted root title followed by the total task count
    #[test]
    fn summary_of_subtree_counts_all_tasks() {
        let snapshot = TaskSnapshot {
            nodes: vec![node(None, "a"), node(Some(0), "b"), node(Some(1), "c")],
        };

        let summary = snapshot.summary();

        assert_eq!(summary, "\"a\" (3 tasks)");
    }
}
