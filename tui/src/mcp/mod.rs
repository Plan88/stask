//! `stask mcp`: serves the task database to AI agents (Claude Code, Codex)
//! as an MCP server over stdio. Every change an agent makes lands in the
//! shared undo history under its own name, so a person can take it back
//! with `u` in the TUI.

use std::sync::{Arc, Mutex, PoisonError};

use engine::Db;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    Implementation, InitializeRequestParams, InitializeResult, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};

mod tools;
mod view;

const INSTRUCTIONS: &str = "\
stask is a personal task manager. Tasks form a tree of any depth; each task \
has a title, an optional note (Markdown), an optional due date (YYYY-MM-DD) \
and a status. Statuses are user-defined (see list_statuses); each has a kind: \
open, done or cancelled. A task without a status is a category: it only \
groups its children. A category counts as open (still needing work) while it \
has no children yet, or while one of its direct children is open; a child \
with a status is judged by that status alone. A person may be using the \
same tasks in the stask TUI at the same time. Every change you make is \
recorded under your name, and the person can undo it; you can undo only \
your own latest change. The person may refer to a task as `#42`, meaning \
the task with id 42; the TUI can show each task's id that way.";

/// The server state shared by every tool call. Tools run one at a time on
/// a single-threaded runtime, so the lock is never contended; it exists
/// because the tool router requires a `Sync` server.
#[derive(Clone)]
pub struct StaskServer {
    db: Arc<Mutex<Db>>,
    tool_router: ToolRouter<Self>,
}

impl StaskServer {
    pub fn new(db: Db) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            tool_router: Self::tool_router(),
        }
    }

    /// Runs `f` with the database. A panic in an earlier tool call poisons
    /// the lock, but every change is guarded by a database transaction and
    /// the handle holds no other state worth distrusting, so carrying on is
    /// safe.
    fn with_db<T>(&self, f: impl FnOnce(&Db) -> T) -> T {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        f(&db)
    }

    /// Records the client's name as the actor of every later change, so a
    /// person sees e.g. `undid (mcp:claude-code): ...` in the TUI.
    fn adopt_client_name(&self, name: &str) {
        if !name.is_empty() {
            let mut db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
            db.set_actor(&format!("mcp:{name}"));
        }
    }
}

/// Today as `YYYY-MM-DD` in local time, for overdue checks.
fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

#[tool_router]
impl StaskServer {
    #[tool(
        description = "List the statuses tasks can have, with their kind (open, done, cancelled).",
        annotations(read_only_hint = true)
    )]
    async fn list_statuses(&self) -> Result<Json<tools::StatusList>, String> {
        self.with_db(tools::list_statuses).map(Json)
    }

    #[tool(
        description = "List tasks in tree order (parents before children), without notes. \
                       Returns at most 500; `truncated` tells when more matched.",
        annotations(read_only_hint = true)
    )]
    async fn list_tasks(
        &self,
        Parameters(args): Parameters<tools::ListTasksArgs>,
    ) -> Result<Json<tools::TaskList>, String> {
        self.with_db(|db| tools::list_tasks(db, args, &today()))
            .map(Json)
    }

    #[tool(
        description = "Get one task with its note, its path from the root, and its direct children.",
        annotations(read_only_hint = true)
    )]
    async fn get_task(
        &self,
        Parameters(args): Parameters<tools::TaskIdArgs>,
    ) -> Result<Json<view::TaskDetail>, String> {
        self.with_db(|db| tools::get_task(db, args)).map(Json)
    }

    #[tool(
        description = "Search task titles and notes. Returns at most 500; `truncated` tells when more matched.",
        annotations(read_only_hint = true)
    )]
    async fn search_tasks(
        &self,
        Parameters(args): Parameters<tools::SearchTasksArgs>,
    ) -> Result<Json<tools::TaskList>, String> {
        self.with_db(|db| tools::search_tasks(db, args, &today()))
            .map(Json)
    }

    #[tool(
        description = "Create one task. Omit status for the default status, or set as_category \
                       for a task without a status that only groups its children.",
        annotations(destructive_hint = false)
    )]
    async fn create_task(
        &self,
        Parameters(args): Parameters<tools::CreateTaskArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::create_task(db, args)).map(Json)
    }

    #[tool(
        description = "Create a tree of up to 200 tasks in one step (undone together). `nodes` is a \
                       flat list; a node nests under an earlier node via parent_index.",
        annotations(destructive_hint = false)
    )]
    async fn create_tasks(
        &self,
        Parameters(args): Parameters<tools::CreateTasksArgs>,
    ) -> Result<Json<tools::CreatedTasks>, String> {
        self.with_db(|db| tools::create_tasks(db, args)).map(Json)
    }

    #[tool(description = "Rename a task.", annotations(destructive_hint = false))]
    async fn rename_task(
        &self,
        Parameters(args): Parameters<tools::RenameTaskArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::rename_task(db, args)).map(Json)
    }

    #[tool(
        description = "Set a task's status, by id or label.",
        annotations(destructive_hint = false)
    )]
    async fn set_status(
        &self,
        Parameters(args): Parameters<tools::SetStatusArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::set_status(db, args)).map(Json)
    }

    #[tool(
        description = "Remove a task's status, making it a category.",
        annotations(destructive_hint = false)
    )]
    async fn clear_status(
        &self,
        Parameters(args): Parameters<tools::TaskIdArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::clear_status(db, args)).map(Json)
    }

    #[tool(
        description = "Set a task's due date (YYYY-MM-DD).",
        annotations(destructive_hint = false)
    )]
    async fn set_due(
        &self,
        Parameters(args): Parameters<tools::SetDueArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::set_due(db, args)).map(Json)
    }

    #[tool(
        description = "Remove a task's due date.",
        annotations(destructive_hint = false)
    )]
    async fn clear_due(
        &self,
        Parameters(args): Parameters<tools::TaskIdArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::clear_due(db, args)).map(Json)
    }

    #[tool(
        description = "Replace a task's whole note (Markdown).",
        annotations(destructive_hint = false)
    )]
    async fn set_note(
        &self,
        Parameters(args): Parameters<tools::SetNoteArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::set_note(db, args)).map(Json)
    }

    #[tool(
        description = "Move a task (with its subtree) under another task or right after one.",
        annotations(destructive_hint = false)
    )]
    async fn move_task(
        &self,
        Parameters(args): Parameters<tools::MoveTaskArgs>,
    ) -> Result<Json<view::TaskView>, String> {
        self.with_db(|db| tools::move_task(db, args)).map(Json)
    }

    #[tool(
        description = "Delete a task and all of its descendants. Returns how many were removed.",
        annotations(destructive_hint = true)
    )]
    async fn delete_task(
        &self,
        Parameters(args): Parameters<tools::TaskIdArgs>,
    ) -> Result<Json<tools::Deleted>, String> {
        self.with_db(|db| tools::delete_task(db, args)).map(Json)
    }

    #[tool(
        description = "Undo your own latest change. Fails if the latest change in the shared \
                       history was made by someone else (e.g. the person in the TUI)."
    )]
    async fn undo(&self) -> Result<Json<tools::HistoryResult>, String> {
        self.with_db(tools::undo).map(Json)
    }

    #[tool(description = "Redo the change you undid last.")]
    async fn redo(&self) -> Result<Json<tools::HistoryResult>, String> {
        self.with_db(tools::redo).map(Json)
    }
}
#[tool_handler(router = self.tool_router)]
impl ServerHandler for StaskServer {
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        self.adopt_client_name(&request.client_info.name);
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("stask", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Serves `db` over stdin/stdout until the client disconnects.
pub fn run(db: Db) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let service = StaskServer::new(db).serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}
