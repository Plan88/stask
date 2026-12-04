//! The work behind each MCP tool, as plain functions over a `Db`, so it can
//! be tested without a protocol in between. Errors are messages for the
//! agent to read.

use engine::{Db, Filter, Query, Sort, Status};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::view::{Catalog, StatusView, TaskDetail, TaskView, status_view};

/// Most tasks one listing returns; agents get `truncated: true` beyond it.
pub const MAX_LISTED: usize = 500;

/// A status, by id or by label (case-insensitive, must match exactly one).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StatusRef {
    Id(i64),
    Label(String),
}

/// Which tasks to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilterArg {
    #[default]
    All,
    /// Tasks that still need work.
    Open,
    /// Open tasks whose due date has passed.
    Overdue,
    /// Categories: tasks without a status.
    NoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortArg {
    /// Parents before children, siblings in their manual order.
    #[default]
    Tree,
    /// Earliest due date first; tasks without one last.
    Due,
    /// Most recently updated first.
    Updated,
    /// Most recently created first.
    Created,
    Title,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct StatusList {
    pub statuses: Vec<StatusView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TaskList {
    pub tasks: Vec<TaskView>,
    /// More tasks matched than were returned.
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTasksArgs {
    /// List under this task; omit for the whole tree from the roots.
    pub parent_id: Option<i64>,
    /// How many levels below the parent to include (1 = direct children);
    /// omit for all levels.
    pub depth: Option<usize>,
    pub filter: Option<FilterArg>,
    /// Keep only tasks with this status (overrides `filter`).
    pub status: Option<StatusRef>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskIdArgs {
    pub id: i64,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchTasksArgs {
    /// Text to find in titles and notes (ASCII letters ignore case).
    pub text: Option<String>,
    pub filter: Option<FilterArg>,
    /// Keep only tasks with this status (overrides `filter`).
    pub status: Option<StatusRef>,
    pub sort: Option<SortArg>,
}

/// Turns an engine error into a message for the agent. A sqlite failure's
/// own text says more than the wrapper's "sqlite error".
pub fn message(err: &engine::Error) -> String {
    match err {
        engine::Error::Sqlite(_) => std::error::Error::source(err)
            .map_or_else(|| err.to_string(), |source| source.to_string()),
        _ => err.to_string(),
    }
}

/// Finds the status `reference` names; errors list the choices.
pub fn resolve_status(statuses: &[Status], reference: &StatusRef) -> Result<i64, String> {
    let matches: Vec<&Status> = match reference {
        StatusRef::Id(id) => statuses.iter().filter(|s| s.id == *id).collect(),
        StatusRef::Label(label) => {
            let wanted = label.to_lowercase();
            statuses
                .iter()
                .filter(|s| s.label.to_lowercase() == wanted)
                .collect()
        }
    };
    match matches.as_slice() {
        [status] => Ok(status.id),
        found => {
            let choices = statuses
                .iter()
                .map(|s| format!("{} (id {})", s.label, s.id))
                .collect::<Vec<_>>()
                .join(", ");
            let problem = if found.is_empty() {
                "no status matches"
            } else {
                "more than one status matches"
            };
            Err(format!("{problem} {reference:?}; statuses are: {choices}"))
        }
    }
}

/// The engine filter for a tool's `filter` / `status` pair.
fn engine_filter(
    statuses: &[Status],
    filter: Option<FilterArg>,
    status: Option<&StatusRef>,
) -> Result<Filter, String> {
    if let Some(status) = status {
        return Ok(Filter::Status(resolve_status(statuses, status)?));
    }
    Ok(match filter.unwrap_or_default() {
        FilterArg::All => Filter::All,
        FilterArg::Open => Filter::Open,
        FilterArg::Overdue => Filter::Overdue,
        FilterArg::NoStatus => Filter::NoStatus,
    })
}

fn capped(catalog: &Catalog, tasks: Vec<&engine::Task>) -> TaskList {
    TaskList {
        truncated: tasks.len() > MAX_LISTED,
        tasks: tasks
            .into_iter()
            .take(MAX_LISTED)
            .map(|task| catalog.task_view(task))
            .collect(),
    }
}

fn catalog(db: &Db) -> Result<Catalog, String> {
    let snapshot = db.load_all().map_err(|e| message(&e))?;
    Ok(Catalog::new(snapshot.tasks, snapshot.statuses))
}

pub fn list_statuses(db: &Db) -> Result<StatusList, String> {
    let statuses = db.list_statuses().map_err(|e| message(&e))?;
    Ok(StatusList {
        statuses: statuses.iter().map(status_view).collect(),
    })
}

pub fn list_tasks(db: &Db, args: ListTasksArgs, today: &str) -> Result<TaskList, String> {
    if args.depth == Some(0) {
        return Err("depth must be at least 1 (1 = direct children)".to_string());
    }
    let catalog = catalog(db)?;
    if let Some(parent) = args.parent_id
        && catalog.task(parent).is_none()
    {
        return Err(engine::Error::TaskNotFound(parent).to_string());
    }
    let filter = engine_filter(&catalog.statuses, args.filter, args.status.as_ref())?;
    let max_depth = args.depth.unwrap_or(usize::MAX);
    // Depth-first with an explicit stack (tree depth is unbounded), pushing
    // siblings in reverse so they pop in display order.
    let mut stack: Vec<(&engine::Task, usize)> = catalog
        .children(args.parent_id)
        .into_iter()
        .rev()
        .map(|task| (task, 1))
        .collect();
    let mut found = Vec::new();
    while let Some((task, depth)) = stack.pop() {
        if catalog.rollup.matches(task, filter, today) {
            found.push(task);
        }
        if depth < max_depth {
            stack.extend(
                catalog
                    .children(Some(task.id))
                    .into_iter()
                    .rev()
                    .map(|child| (child, depth + 1)),
            );
        }
    }
    Ok(capped(&catalog, found))
}

pub fn get_task(db: &Db, args: TaskIdArgs) -> Result<TaskDetail, String> {
    let catalog = catalog(db)?;
    let task = catalog
        .task(args.id)
        .ok_or_else(|| engine::Error::TaskNotFound(args.id).to_string())?;
    Ok(catalog.detail(task))
}

pub fn search_tasks(db: &Db, args: SearchTasksArgs, today: &str) -> Result<TaskList, String> {
    let catalog = catalog(db)?;
    let query = Query {
        text: args.text,
        filter: engine_filter(&catalog.statuses, args.filter, args.status.as_ref())?,
        sort: match args.sort.unwrap_or_default() {
            SortArg::Tree => Sort::TreeOrder,
            SortArg::Due => Sort::Due,
            SortArg::Updated => Sort::Updated,
            SortArg::Created => Sort::Created,
            SortArg::Title => Sort::Title,
        },
    };
    let results = db.search(&query, today).map_err(|e| message(&e))?;
    let tasks = results
        .iter()
        .filter_map(|found| catalog.task(found.id))
        .collect();
    Ok(capped(&catalog, tasks))
}

/// Most nodes one create_tasks call may create.
pub const MAX_NODES: usize = 200;

/// Where a task goes: under `parent_id` at the end (omit both, or give
/// null, for the top level), or right after the task `after_id`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementArg {
    pub parent_id: Option<i64>,
    pub after_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskArgs {
    pub title: String,
    /// Where to put it; omit for the end of the top level.
    pub placement: Option<PlacementArg>,
    /// Its status; omit for the default status.
    pub status: Option<StatusRef>,
    /// Create a category (a task without a status) instead.
    pub as_category: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeArg {
    pub title: String,
    /// Index of an earlier node in `nodes` to nest under; omit to place
    /// this node at the call's placement.
    pub parent_index: Option<usize>,
    pub note: Option<String>,
    pub status: Option<StatusRef>,
    pub as_category: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTasksArgs {
    /// Where the nodes without parent_index go; omit for the top level.
    pub placement: Option<PlacementArg>,
    /// The tasks, parents before their children (at most 200).
    pub nodes: Vec<NodeArg>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameTaskArgs {
    pub id: i64,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetStatusArgs {
    pub id: i64,
    pub status: StatusRef,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetDueArgs {
    pub id: i64,
    /// YYYY-MM-DD.
    pub due: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetNoteArgs {
    pub id: i64,
    /// The whole new note (Markdown); replaces the old one.
    pub note: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveTaskArgs {
    pub id: i64,
    pub placement: PlacementArg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CreatedTasks {
    /// The new tasks, in the order of `nodes`.
    pub tasks: Vec<TaskView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Deleted {
    /// How many tasks were removed (the task and its descendants).
    pub deleted: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct HistoryResult {
    /// What was undone or redone; null when there was nothing to do.
    pub description: Option<String>,
}

fn engine_placement(arg: Option<PlacementArg>) -> Result<engine::Placement, String> {
    match arg.unwrap_or_default() {
        PlacementArg {
            parent_id: Some(_),
            after_id: Some(_),
        } => Err("give either parent_id or after_id, not both".to_string()),
        PlacementArg {
            after_id: Some(sibling),
            ..
        } => Ok(engine::Placement::After(sibling)),
        PlacementArg { parent_id, .. } => Ok(engine::Placement::Tail { parent: parent_id }),
    }
}

/// The status a new task gets: the one named, none for a category, or
/// the default.
fn new_status(
    db: &Db,
    statuses: &[Status],
    status: Option<&StatusRef>,
    as_category: Option<bool>,
) -> Result<Option<i64>, String> {
    match (status, as_category.unwrap_or(false)) {
        (Some(_), true) => Err("give either status or as_category, not both".to_string()),
        (None, true) => Ok(None),
        (Some(status), false) => resolve_status(statuses, status).map(Some),
        (None, false) => db.default_status_id().map(Some).map_err(|e| message(&e)),
    }
}

/// A title as stored: trimmed, and never blank (as in the TUI).
fn title(raw: &str) -> Result<String, String> {
    let title = raw.trim();
    if title.is_empty() {
        return Err("title must not be blank".to_string());
    }
    Ok(title.to_string())
}

fn statuses(db: &Db) -> Result<Vec<Status>, String> {
    db.list_statuses().map_err(|e| message(&e))
}

/// The task as it is now, after a write.
fn view_of(db: &Db, id: i64) -> Result<TaskView, String> {
    let catalog = catalog(db)?;
    let task = catalog
        .task(id)
        .ok_or_else(|| engine::Error::TaskNotFound(id).to_string())?;
    Ok(catalog.task_view(task))
}

pub fn create_task(db: &Db, args: CreateTaskArgs) -> Result<TaskView, String> {
    let placement = engine_placement(args.placement)?;
    let status = new_status(db, &statuses(db)?, args.status.as_ref(), args.as_category)?;
    let title = title(&args.title)?;
    let task = db
        .create_task(placement, &title, status)
        .map_err(|e| message(&e))?;
    view_of(db, task.id)
}

pub fn create_tasks(db: &Db, args: CreateTasksArgs) -> Result<CreatedTasks, String> {
    if args.nodes.is_empty() {
        return Err("nodes is empty".to_string());
    }
    if args.nodes.len() > MAX_NODES {
        return Err(format!("at most {MAX_NODES} nodes per call"));
    }
    let placement = engine_placement(args.placement)?;
    let statuses = statuses(db)?;
    let nodes = args
        .nodes
        .into_iter()
        .enumerate()
        .map(|(index, node)| {
            let built = (|| {
                Ok(engine::NewTask {
                    parent: node.parent_index,
                    status_id: new_status(db, &statuses, node.status.as_ref(), node.as_category)?,
                    title: title(&node.title)?,
                    note: node.note.unwrap_or_default(),
                })
            })();
            // With up to 200 nodes, the agent needs to know which one.
            built.map_err(|err: String| format!("node {index}: {err}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let ids = db.create_tree(placement, &nodes).map_err(|e| message(&e))?;
    let catalog = catalog(db)?;
    Ok(CreatedTasks {
        tasks: ids
            .iter()
            .filter_map(|id| catalog.task(*id))
            .map(|task| catalog.task_view(task))
            .collect(),
    })
}

/// Runs one engine write on a task and returns the task afterwards.
fn edit(
    db: &Db,
    id: i64,
    write: impl FnOnce() -> Result<(), engine::Error>,
) -> Result<TaskView, String> {
    write().map_err(|e| message(&e))?;
    view_of(db, id)
}

pub fn rename_task(db: &Db, args: RenameTaskArgs) -> Result<TaskView, String> {
    let title = title(&args.title)?;
    edit(db, args.id, || db.rename_task(args.id, &title))
}

pub fn set_status(db: &Db, args: SetStatusArgs) -> Result<TaskView, String> {
    let status = resolve_status(&statuses(db)?, &args.status)?;
    edit(db, args.id, || db.set_status(args.id, Some(status)))
}

pub fn clear_status(db: &Db, args: TaskIdArgs) -> Result<TaskView, String> {
    edit(db, args.id, || db.set_status(args.id, None))
}

pub fn set_due(db: &Db, args: SetDueArgs) -> Result<TaskView, String> {
    edit(db, args.id, || db.set_due(args.id, Some(&args.due)))
}

pub fn clear_due(db: &Db, args: TaskIdArgs) -> Result<TaskView, String> {
    edit(db, args.id, || db.set_due(args.id, None))
}

pub fn set_note(db: &Db, args: SetNoteArgs) -> Result<TaskView, String> {
    edit(db, args.id, || db.set_note(args.id, &args.note))
}

pub fn move_task(db: &Db, args: MoveTaskArgs) -> Result<TaskView, String> {
    let placement = engine_placement(Some(args.placement))?;
    edit(db, args.id, || db.reparent(args.id, placement))
}

pub fn delete_task(db: &Db, args: TaskIdArgs) -> Result<Deleted, String> {
    let deleted = db.delete_subtree(args.id).map_err(|e| message(&e))?;
    Ok(Deleted { deleted })
}

fn history(
    outcome: Result<Option<engine::UndoOutcome>, engine::Error>,
) -> Result<HistoryResult, String> {
    let outcome = outcome.map_err(|e| message(&e))?;
    Ok(HistoryResult {
        description: outcome.map(|o| o.description),
    })
}

/// Undoes this session's latest step; fails if someone else made the
/// latest step, so an agent never takes back a person's work.
pub fn undo(db: &Db) -> Result<HistoryResult, String> {
    history(db.undo_own())
}

/// Redoes the step this session undid last.
pub fn redo(db: &Db) -> Result<HistoryResult, String> {
    history(db.redo_own())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::Placement;

    const TODAY: &str = "2026-12-04";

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

    fn titles(list: &TaskList) -> Vec<&str> {
        list.tasks.iter().map(|t| t.title.as_str()).collect()
    }

    // Tests naming a status by label, ignoring case.
    // Given: the seeded statuses
    // When: "doing" and "DONE" are resolved
    // Then: they give the ids of "Doing" and "Done"
    #[test]
    fn status_label_matches_ignoring_case() {
        let db = Db::open_in_memory("test").unwrap();
        let statuses = db.list_statuses().unwrap();

        assert_eq!(
            resolve_status(&statuses, &StatusRef::Label("doing".to_string())),
            Ok(status_id(&db, "Doing"))
        );
        assert_eq!(
            resolve_status(&statuses, &StatusRef::Label("DONE".to_string())),
            Ok(status_id(&db, "Done"))
        );
    }

    // Tests ambiguous and unknown labels and ids.
    // Given: the seeded statuses plus a second one labelled "todo"
    // When: "Todo", "nope" and id 999 are resolved
    // Then: each fails, and the message lists the statuses to choose from
    #[test]
    fn unresolvable_status_lists_the_choices() {
        let db = Db::open_in_memory("test").unwrap();
        db.create_status("todo", engine::StatusKind::Open, "red", 'q')
            .unwrap();
        let statuses = db.list_statuses().unwrap();

        for reference in [
            StatusRef::Label("Todo".to_string()),
            StatusRef::Label("nope".to_string()),
            StatusRef::Id(999),
        ] {
            let err = resolve_status(&statuses, &reference).unwrap_err();
            assert!(err.contains("Doing"), "{reference:?}: {err}");
        }
    }

    // Tests naming a status by id.
    // Given: the seeded statuses
    // When: the id of "Ready" is resolved
    // Then: it is returned as is
    #[test]
    fn status_id_is_accepted() {
        let db = Db::open_in_memory("test").unwrap();
        let ready = status_id(&db, "Ready");

        assert_eq!(
            resolve_status(&db.list_statuses().unwrap(), &StatusRef::Id(ready)),
            Ok(ready)
        );
    }

    // Tests listing the statuses.
    // Given: the seeded statuses
    // When: list_statuses runs
    // Then: all five come back in display order, with kind and default
    #[test]
    fn list_statuses_returns_every_status() {
        let db = Db::open_in_memory("test").unwrap();

        let list = list_statuses(&db).unwrap();

        let labels: Vec<&str> = list.statuses.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Todo", "Ready", "Doing", "Done", "Cancelled"]);
        assert_eq!(list.statuses[3].kind, "done");
        assert!(list.statuses[0].is_default);
    }

    // Tests listing a subtree in tree order, limited in depth.
    // Given: roots p (with child c, which has child g) and q
    // When: the whole tree, p's subtree, and p's direct children are listed
    // Then: the orders are p c g q / c g / c
    #[test]
    fn list_tasks_walks_the_tree_to_the_given_depth() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(status_id(&db, "Todo"));
        let p = db.create_task(tail(None), "p", todo).unwrap();
        let c = db.create_task(tail(Some(p.id)), "c", todo).unwrap();
        db.create_task(tail(Some(c.id)), "g", todo).unwrap();
        db.create_task(tail(None), "q", todo).unwrap();

        let all = list_tasks(&db, ListTasksArgs::default(), TODAY).unwrap();
        let under_p = list_tasks(
            &db,
            ListTasksArgs {
                parent_id: Some(p.id),
                ..ListTasksArgs::default()
            },
            TODAY,
        )
        .unwrap();
        let children_of_p = list_tasks(
            &db,
            ListTasksArgs {
                parent_id: Some(p.id),
                depth: Some(1),
                ..ListTasksArgs::default()
            },
            TODAY,
        )
        .unwrap();

        assert_eq!(titles(&all), ["p", "c", "g", "q"]);
        assert_eq!(titles(&under_p), ["c", "g"]);
        assert_eq!(titles(&children_of_p), ["c"]);
        assert!(!all.truncated);
    }

    // Tests listing with a filter and with a status.
    // Given: a Todo task, a Done task and a category with a Todo child
    // When: listing with filter open, with filter no_status, and with
    //       status "done"
    // Then: open gives the Todo task, the category and its child;
    //       no_status gives the category; "done" gives the Done task
    #[test]
    fn list_tasks_applies_filter_and_status() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(status_id(&db, "Todo"));
        db.create_task(tail(None), "todo", todo).unwrap();
        db.create_task(tail(None), "done", Some(status_id(&db, "Done")))
            .unwrap();
        let cat = db.create_task(tail(None), "cat", None).unwrap();
        db.create_task(tail(Some(cat.id)), "child", todo).unwrap();
        let with = |filter, status| {
            list_tasks(
                &db,
                ListTasksArgs {
                    filter,
                    status,
                    ..ListTasksArgs::default()
                },
                TODAY,
            )
            .unwrap()
        };

        assert_eq!(
            titles(&with(Some(FilterArg::Open), None)),
            ["todo", "cat", "child"]
        );
        assert_eq!(titles(&with(Some(FilterArg::NoStatus), None)), ["cat"]);
        assert_eq!(
            titles(&with(None, Some(StatusRef::Label("done".to_string())))),
            ["done"]
        );
    }

    // Tests the size cap of a listing.
    // Given: MAX_LISTED + 1 tasks
    // When: they are listed and searched
    // Then: both return MAX_LISTED tasks with truncated set
    #[test]
    fn listings_are_capped_and_say_so() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(status_id(&db, "Todo"));
        for n in 0..=MAX_LISTED {
            db.create_task(tail(None), &format!("t{n}"), todo).unwrap();
        }

        let listed = list_tasks(&db, ListTasksArgs::default(), TODAY).unwrap();
        let found = search_tasks(&db, SearchTasksArgs::default(), TODAY).unwrap();

        assert_eq!(listed.tasks.len(), MAX_LISTED);
        assert!(listed.truncated);
        assert_eq!(found.tasks.len(), MAX_LISTED);
        assert!(found.truncated);
    }

    // Tests getting one task, and a missing one.
    // Given: a task "t" with a note
    // When: get_task runs for it and for id 999
    // Then: the first returns its note; the second fails naming the id
    #[test]
    fn get_task_returns_detail_or_not_found() {
        let db = Db::open_in_memory("test").unwrap();
        let t = db
            .create_task(tail(None), "t", Some(status_id(&db, "Todo")))
            .unwrap();
        db.set_note(t.id, "the note").unwrap();

        let detail = get_task(&db, TaskIdArgs { id: t.id }).unwrap();
        let missing = get_task(&db, TaskIdArgs { id: 999 }).unwrap_err();

        assert_eq!(detail.note, "the note");
        assert!(missing.contains("999"), "{missing}");
    }

    // Tests searching by text with a sort.
    // Given: tasks "design b", "design a" and "other"
    // When: searching for "DESIGN" sorted by title
    // Then: "design a" and "design b" come back in that order
    #[test]
    fn search_tasks_matches_text_and_sorts() {
        let db = Db::open_in_memory("test").unwrap();
        let todo = Some(status_id(&db, "Todo"));
        for title in ["design b", "design a", "other"] {
            db.create_task(tail(None), title, todo).unwrap();
        }

        let found = search_tasks(
            &db,
            SearchTasksArgs {
                text: Some("DESIGN".to_string()),
                sort: Some(SortArg::Title),
                ..SearchTasksArgs::default()
            },
            TODAY,
        )
        .unwrap();

        assert_eq!(titles(&found), ["design a", "design b"]);
    }

    fn create(db: &Db, title: &str, placement: Option<PlacementArg>) -> TaskView {
        create_task(
            db,
            CreateTaskArgs {
                title: title.to_string(),
                placement,
                status: None,
                as_category: None,
            },
        )
        .unwrap()
    }

    fn under(parent_id: i64) -> Option<PlacementArg> {
        Some(PlacementArg {
            parent_id: Some(parent_id),
            after_id: None,
        })
    }

    // Tests creating tasks with each placement and status choice.
    // Given: an empty database
    // When: a task "a" is created at the top, "b" under a with status
    //       "done", "c" after a as a category
    // Then: a gets the default status, b is Done under a, c is a category
    //       right after a
    #[test]
    fn create_task_places_and_sets_status() {
        let db = Db::open_in_memory("test").unwrap();

        let a = create(&db, "a", None);
        let b = create_task(
            &db,
            CreateTaskArgs {
                title: "b".to_string(),
                placement: under(a.id),
                status: Some(StatusRef::Label("done".to_string())),
                as_category: None,
            },
        )
        .unwrap();
        let c = create_task(
            &db,
            CreateTaskArgs {
                title: "c".to_string(),
                placement: Some(PlacementArg {
                    parent_id: None,
                    after_id: Some(a.id),
                }),
                status: None,
                as_category: Some(true),
            },
        )
        .unwrap();

        assert_eq!(a.status.as_deref(), Some("Todo"));
        assert_eq!(
            (b.parent_id, b.status.as_deref()),
            (Some(a.id), Some("Done"))
        );
        assert_eq!((c.parent_id, c.status.as_deref()), (None, None));
    }

    // Tests the create_task argument errors.
    // Given: an empty database
    // When: creating with both parent_id and after_id, with a status and
    //       as_category, and under a missing parent
    // Then: each fails with a message and nothing is created
    #[test]
    fn create_task_rejects_contradictory_or_missing_targets() {
        let db = Db::open_in_memory("test").unwrap();
        let attempt = |placement, status, as_category| {
            create_task(
                &db,
                CreateTaskArgs {
                    title: "t".to_string(),
                    placement,
                    status,
                    as_category,
                },
            )
        };

        let both = attempt(
            Some(PlacementArg {
                parent_id: Some(1),
                after_id: Some(1),
            }),
            None,
            None,
        );
        let category_with_status = attempt(None, Some(StatusRef::Id(1)), Some(true));
        let missing_parent = attempt(under(999), None, None);

        assert!(both.unwrap_err().contains("after_id"));
        assert!(category_with_status.unwrap_err().contains("as_category"));
        assert!(missing_parent.unwrap_err().contains("999"));
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests the single-task edits and their engine errors.
    // Given: a task "t"
    // When: it is renamed, given status "Doing" then cleared, given a due
    //       date then cleared, given a note; and each edit is tried on
    //       task 999 and with a bad date
    // Then: every edit shows in the returned task, and the failures name
    //       the problem
    #[test]
    fn single_task_edits_apply_or_report() {
        let db = Db::open_in_memory("test").unwrap();
        let t = create(&db, "t", None);

        let renamed = rename_task(
            &db,
            RenameTaskArgs {
                id: t.id,
                title: "u".to_string(),
            },
        )
        .unwrap();
        let doing = set_status(
            &db,
            SetStatusArgs {
                id: t.id,
                status: StatusRef::Label("Doing".to_string()),
            },
        )
        .unwrap();
        let cleared = clear_status(&db, TaskIdArgs { id: t.id }).unwrap();
        let due = set_due(
            &db,
            SetDueArgs {
                id: t.id,
                due: "2026-12-31".to_string(),
            },
        )
        .unwrap();
        let no_due = clear_due(&db, TaskIdArgs { id: t.id }).unwrap();
        set_note(
            &db,
            SetNoteArgs {
                id: t.id,
                note: "n".to_string(),
            },
        )
        .unwrap();

        assert_eq!(renamed.title, "u");
        assert_eq!(doing.status.as_deref(), Some("Doing"));
        assert_eq!(cleared.status, None);
        assert_eq!(due.due.as_deref(), Some("2026-12-31"));
        assert_eq!(no_due.due, None);
        assert_eq!(get_task(&db, TaskIdArgs { id: t.id }).unwrap().note, "n");
        let missing = rename_task(
            &db,
            RenameTaskArgs {
                id: 999,
                title: "x".to_string(),
            },
        );
        assert!(missing.unwrap_err().contains("999"));
        let bad_date = set_due(
            &db,
            SetDueArgs {
                id: t.id,
                due: "tomorrow".to_string(),
            },
        );
        assert!(bad_date.unwrap_err().contains("tomorrow"));
    }

    // Tests moving and deleting.
    // Given: tasks a and b at the top, b with a child
    // When: b is moved under a, moving a under b is tried, and then b is
    //       deleted
    // Then: the move lands b under a; the cycle is refused; the delete
    //       reports 2 tasks gone
    #[test]
    fn move_and_delete_tasks() {
        let db = Db::open_in_memory("test").unwrap();
        let a = create(&db, "a", None);
        let b = create(&db, "b", None);
        create(&db, "child", under(b.id));

        let moved = move_task(
            &db,
            MoveTaskArgs {
                id: b.id,
                placement: under(a.id).unwrap(),
            },
        )
        .unwrap();
        let cycle = move_task(
            &db,
            MoveTaskArgs {
                id: a.id,
                placement: under(b.id).unwrap(),
            },
        );
        let deleted = delete_task(&db, TaskIdArgs { id: b.id }).unwrap();

        assert_eq!(moved.parent_id, Some(a.id));
        assert!(cycle.unwrap_err().contains("cannot move"));
        assert_eq!(deleted.deleted, 2);
        assert!(delete_task(&db, TaskIdArgs { id: b.id }).is_err());
    }

    fn node(title: &str, parent_index: Option<usize>) -> NodeArg {
        NodeArg {
            title: title.to_string(),
            parent_index,
            note: None,
            status: None,
            as_category: None,
        }
    }

    // Tests creating a tree in one call, undone in one step.
    // Given: nodes [project (category), design (under 0), build (under 0)]
    // When: create_tasks runs and then undo
    // Then: the tree exists with project as a category holding two
    //       children; one undo removes all three
    #[test]
    fn create_tasks_builds_a_tree_undone_in_one_step() {
        let db = Db::open_in_memory("test").unwrap();
        let mut project = node("project", None);
        project.as_category = Some(true);

        let created = create_tasks(
            &db,
            CreateTasksArgs {
                placement: None,
                nodes: vec![project, node("design", Some(0)), node("build", Some(0))],
            },
        )
        .unwrap();
        let after_create = db.list_all().unwrap().len();
        let undone = undo(&db).unwrap();

        assert_eq!(created.tasks[0].status, None);
        assert_eq!(created.tasks[0].child_count, 2);
        assert_eq!(created.tasks[1].parent_id, Some(created.tasks[0].id));
        assert_eq!(after_create, 3);
        assert!(undone.description.is_some());
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests the create_tasks limits.
    // Given: an empty database
    // When: a node names a later node as its parent, and when 201 nodes
    //       are sent
    // Then: both fail and nothing is created
    #[test]
    fn create_tasks_rejects_bad_parents_and_too_many_nodes() {
        let db = Db::open_in_memory("test").unwrap();

        let forward = create_tasks(
            &db,
            CreateTasksArgs {
                placement: None,
                nodes: vec![node("x", Some(1)), node("y", None)],
            },
        );
        let too_many = create_tasks(
            &db,
            CreateTasksArgs {
                placement: None,
                nodes: (0..=MAX_NODES)
                    .map(|n| node(&format!("t{n}"), None))
                    .collect(),
            },
        );

        assert!(forward.is_err());
        assert!(too_many.unwrap_err().contains("200"));
        assert!(db.list_all().unwrap().is_empty());
    }

    // Tests that an agent undoes and redoes only its own steps.
    // Given: two handles on one file; the agent ("mcp:test") created a task
    // When: the agent undoes and redoes; then the TUI renames the task and
    //       the agent tries to undo
    // Then: the agent's own undo and redo work; the last undo fails naming
    //       the TUI, and the rename stays
    #[test]
    fn agent_undoes_only_its_own_steps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stask.db");
        let agent = Db::open(&path, "mcp:test").unwrap();
        let tui = Db::open(&path, "tui").unwrap();
        let t = create(&agent, "t", None);

        let undone = undo(&agent).unwrap();
        let redone = redo(&agent).unwrap();
        tui.rename_task(t.id, "renamed").unwrap();
        let refused = undo(&agent);

        assert!(undone.description.is_some() && redone.description.is_some());
        assert!(refused.unwrap_err().contains("tui"));
        assert_eq!(
            get_task(&agent, TaskIdArgs { id: t.id })
                .unwrap()
                .task
                .title,
            "renamed"
        );
        assert_eq!(
            undo(&Db::open_in_memory("x").unwrap()).unwrap().description,
            None
        );
    }

    // Tests that misspelled argument keys are refused instead of ignored:
    // an unknown key inside placement would otherwise read as "top level".
    // Given: placement and tool arguments with keys the schema lacks
    // When: they are parsed
    // Then: parsing fails
    #[test]
    fn unknown_argument_keys_are_refused() {
        let placement =
            serde_json::from_value::<PlacementArg>(serde_json::json!({ "before_id": 1 }));
        let move_args = serde_json::from_value::<MoveTaskArgs>(
            serde_json::json!({ "id": 1, "placement": {}, "extra": true }),
        );
        let list_args =
            serde_json::from_value::<ListTasksArgs>(serde_json::json!({ "parentId": 1 }));

        assert!(placement.is_err());
        assert!(move_args.is_err());
        assert!(list_args.is_err());
    }

    // Tests that a depth of 0 is refused rather than read as 1.
    // Given: a database with one task
    // When: list_tasks runs with depth 0
    // Then: it fails naming depth
    #[test]
    fn depth_zero_is_refused() {
        let db = Db::open_in_memory("test").unwrap();
        create(&db, "t", None);

        let result = list_tasks(
            &db,
            ListTasksArgs {
                depth: Some(0),
                ..ListTasksArgs::default()
            },
            TODAY,
        );

        assert!(result.unwrap_err().contains("depth"));
    }

    // Tests that titles are trimmed and must not be blank, as in the TUI.
    // Given: an empty database
    // When: a task is created as "  padded  ", one as "   ", a rename to
    //       "" is tried, and a tree with a blank second node is sent
    // Then: the first is stored as "padded"; the others fail, the tree
    //       error naming node 1, and nothing else is created
    #[test]
    fn titles_are_trimmed_and_must_not_be_blank() {
        let db = Db::open_in_memory("test").unwrap();

        let padded = create(&db, "  padded  ", None);
        let blank = create_task(
            &db,
            CreateTaskArgs {
                title: "   ".to_string(),
                placement: None,
                status: None,
                as_category: None,
            },
        );
        let renamed = rename_task(
            &db,
            RenameTaskArgs {
                id: padded.id,
                title: String::new(),
            },
        );
        let tree = create_tasks(
            &db,
            CreateTasksArgs {
                placement: None,
                nodes: vec![node("ok", None), node(" ", Some(0))],
            },
        );

        assert_eq!(padded.title, "padded");
        assert!(blank.unwrap_err().contains("title"));
        assert!(renamed.unwrap_err().contains("title"));
        assert!(tree.unwrap_err().contains("node 1"));
        assert_eq!(db.list_all().unwrap().len(), 1);
    }

    // Tests that a bad status in a tree names the node.
    // Given: an empty database
    // When: create_tasks gets a second node with an unknown status label
    // Then: the error starts with "node 1"
    #[test]
    fn create_tasks_errors_name_the_node() {
        let db = Db::open_in_memory("test").unwrap();
        let mut bad = node("b", None);
        bad.status = Some(StatusRef::Label("nope".to_string()));

        let result = create_tasks(
            &db,
            CreateTasksArgs {
                placement: None,
                nodes: vec![node("a", None), bad],
            },
        );

        assert!(result.unwrap_err().starts_with("node 1: "));
    }
}
