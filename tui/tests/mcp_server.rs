use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

/// A running `stask mcp` on a fresh database, spoken to as an MCP client
/// would: one JSON-RPC message per line on stdin/stdout.
struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    dir: tempfile::TempDir,
}

impl Server {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_stask"))
            .arg("mcp")
            .arg("--db")
            .arg(dir.path().join("stask.db"))
            .arg("--config")
            .arg(dir.path().join("config.toml"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            dir,
        }
    }

    fn send(&mut self, message: serde_json::Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn receive(&mut self) -> serde_json::Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line:?}"))
    }

    fn initialize(&mut self) -> serde_json::Value {
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0" }
            }
        }));
        let response = self.receive();
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        response
    }
}

impl Server {
    fn db_path(&self) -> std::path::PathBuf {
        self.dir.path().join("stask.db")
    }

    /// Sends one request and returns its result (or error) object.
    fn request(&mut self, id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        let response = self.receive();
        assert_eq!(response["id"], id, "got {response}");
        response
    }

    fn call(&mut self, id: i64, tool: &str, arguments: serde_json::Value) -> serde_json::Value {
        self.request(
            id,
            "tools/call",
            serde_json::json!({ "name": tool, "arguments": arguments }),
        )["result"]
            .clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Tests that `stask mcp` speaks MCP over stdio.
// Given: `stask mcp` started on a fresh database
// When: a client sends initialize
// Then: the reply names the server "stask", offers tools, and carries
//       instructions that explain the data model and the `#42` id notation
#[test]
fn mcp_server_answers_initialize() {
    let mut server = Server::start();

    let response = server.initialize();

    let result = &response["result"];
    assert_eq!(result["serverInfo"]["name"], "stask", "got {response}");
    assert!(
        result["capabilities"]["tools"].is_object(),
        "got {response}"
    );
    let instructions = result["instructions"].as_str().unwrap_or_default();
    assert!(instructions.contains("status"), "got {instructions:?}");
    // Agents misread empty categories without this rule spelled out.
    assert!(
        instructions.contains("no children yet"),
        "got {instructions:?}"
    );
    // The TUI can show ids as `#42`; agents cannot map that to an id otherwise.
    assert!(instructions.contains("#42"), "got {instructions:?}");
}

// Tests that the read-only tools are offered and marked as such.
// Given: an initialized `stask mcp`
// When: the client lists the tools
// Then: list_statuses, list_tasks, get_task and search_tasks are offered,
//       each with readOnlyHint set
#[test]
fn mcp_server_lists_read_only_tools() {
    let mut server = Server::start();
    server.initialize();

    let tools = server.request(2, "tools/list", serde_json::json!({}))["result"]["tools"].clone();

    for name in ["list_statuses", "list_tasks", "get_task", "search_tasks"] {
        let tool = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing from {tools}"));
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{name}: {tool}");
    }
}

// Tests calling a tool end to end.
// Given: an initialized `stask mcp` on a fresh database
// When: the client calls list_statuses
// Then: the structured result lists the five seeded statuses
#[test]
fn mcp_server_runs_a_tool() {
    let mut server = Server::start();
    server.initialize();

    let result = server.call(2, "list_statuses", serde_json::json!({}));

    let statuses = result["structuredContent"]["statuses"].as_array().cloned();
    assert_eq!(statuses.map(|s| s.len()), Some(5), "got {result}");
}

// Tests that an agent's change is recorded under the client's name.
// Given: `stask mcp` initialized by a client named "test-client"
// When: the client creates a task, and a TUI handle on the same file undoes
//       the latest step
// Then: the undo names the actor "mcp:test-client" and the task is gone
#[test]
fn mcp_changes_carry_the_client_name() {
    let mut server = Server::start();
    server.initialize();

    let created = server.call(
        2,
        "create_task",
        serde_json::json!({ "title": "from agent" }),
    );
    let tui = engine::Db::open(&server.db_path(), "tui").unwrap();
    let undone = tui.undo().unwrap().unwrap();

    assert_eq!(
        created["structuredContent"]["title"], "from agent",
        "got {created}"
    );
    assert_eq!(undone.actor, "mcp:test-client");
    assert!(tui.list_all().unwrap().is_empty());
}

// Tests that engine errors come back as tool errors, not protocol errors.
// Given: an initialized `stask mcp` on a fresh database
// When: the client deletes task 999
// Then: the result is marked isError and its text names the task
#[test]
fn mcp_tool_errors_are_reported_as_results() {
    let mut server = Server::start();
    server.initialize();

    let result = server.call(2, "delete_task", serde_json::json!({ "id": 999 }));

    assert_eq!(result["isError"], true, "got {result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("999")
    );
}

// Tests the hints clients use to decide when to ask for approval.
// Given: an initialized `stask mcp`
// When: the client lists the tools
// Then: delete_task is destructive and create_task is not
#[test]
fn mcp_marks_only_deletion_as_destructive() {
    let mut server = Server::start();
    server.initialize();

    let tools = server.request(2, "tools/list", serde_json::json!({}))["result"]["tools"].clone();
    let hint = |name: &str| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing"))["annotations"]["destructiveHint"]
            .clone()
    };

    assert_eq!(hint("delete_task"), true);
    assert_eq!(hint("create_task"), false);
}
