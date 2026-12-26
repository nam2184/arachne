//! Runs `arachne acp` as an editor would, against a small model server.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

/// A local HTTP server that answers every request with what `answer` makes of
/// its body, each on a thread of its own.
fn serve(content_type: &'static str, answer: impl Fn(Value) -> String + Send + Sync + 'static) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", server.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in server.incoming().flatten() {
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || respond(stream, content_type, &*answer));
        }
    });
    address
}

fn respond(mut stream: TcpStream, content_type: &str, answer: &dyn Fn(Value) -> String) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = answer(serde_json::from_slice(&body).unwrap_or(Value::Null));
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn stream_of(delta: Value, reason: &str) -> String {
    let choice = |delta: Value, reason: Value| {
        let choices = json!([{ "index": 0, "delta": delta, "finish_reason": reason }]);
        format!("data: {}\n\n", json!({ "id": "1", "choices": choices }))
    };
    choice(delta, Value::Null) + &choice(json!({}), json!(reason)) + "data: [DONE]\n\n"
}

fn says(text: &str) -> String {
    stream_of(json!({ "content": text }), "stop")
}

fn calls(name: &str, arguments: Value) -> String {
    let function = json!({ "name": name, "arguments": arguments.to_string() });
    let id = format!("c{}", uuid::Uuid::new_v4().simple());
    let call = json!({ "index": 0, "id": id, "type": "function", "function": function });
    stream_of(json!({ "tool_calls": [call] }), "tool_calls")
}

/// The role of the last message that is not a setting.
fn last_role(body: &Value) -> String {
    let messages = body["messages"].as_array().unwrap().iter().rev();
    let mut roles = messages.map(|message| message["role"].as_str().unwrap());
    roles.find(|role| *role != "system").unwrap().to_string()
}

/// A home folder for Arachne with the model server at `address`.
fn home(address: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("arachne-acp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let set = Command::new(env!("CARGO_BIN_EXE_arachne"))
        .args(["provider", "set", "vllm", "BASE_URL", &format!("{address}/v1")])
        .env("ARACHNE_CLI_HOME", &home)
        .status();
    assert!(set.unwrap().success());
    home
}

struct Editor {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
    /// Answers to other requests than the one a `call` waits for.
    early: HashMap<u64, Value>,
    /// What came in besides answers: updates and questions.
    seen: Vec<Value>,
    /// Sessions whose questions get another answer than the `reply` of a call.
    replies: HashMap<String, &'static str>,
}

impl Editor {
    fn start(home: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_arachne"))
            .arg("acp")
            .env("ARACHNE_CLI_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 1000,
            early: HashMap::new(),
            seen: Vec::new(),
            replies: HashMap::new(),
        }
    }

    /// Opens a session that uses the model server.
    fn open(&mut self, folder: &Path, servers: Value) -> String {
        std::fs::create_dir_all(folder).unwrap();
        let new = json!({ "cwd": folder, "mcpServers": servers });
        let id = self.call("session/new", new, "").0["sessionId"].as_str().unwrap().to_string();
        let model = json!({ "sessionId": id, "configId": "model", "value": "vllm/test" });
        self.call("session/set_config_option", model, "");
        id
    }

    fn begin(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params }));
        self.next
    }

    fn prompt(&mut self, session: &str, text: &str) -> u64 {
        let text = json!([{ "type": "text", "text": text }]);
        self.begin("session/prompt", json!({ "sessionId": session, "prompt": text }))
    }

    /// Returns the result and how often the agent asked for permission.
    fn call(&mut self, method: &str, params: Value, reply: &str) -> (Value, usize) {
        let id = self.begin(method, params);
        self.end(id, reply)
    }

    fn end(&mut self, id: u64, reply: &str) -> (Value, usize) {
        let mut asked = 0;
        loop {
            if let Some(message) = self.early.remove(&id) {
                assert!(message["error"].is_null(), "{message}");
                return (message["result"].clone(), asked);
            }
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0, "arachne ended");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"].is_null() {
                self.early.insert(message["id"].as_u64().unwrap(), message);
                continue;
            }
            if message["method"] == "session/request_permission" {
                asked += 1;
                let session = message["params"]["sessionId"].as_str().unwrap();
                let reply = self.replies.get(session).copied().unwrap_or(reply);
                let outcome = json!({ "outcome": "selected", "optionId": reply });
                let result = json!({ "outcome": outcome });
                self.send(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }));
            }
            self.seen.push(message);
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.input, "{message}").unwrap();
    }

    fn close(mut self, home: &Path) {
        drop(self.input);
        assert!(self.child.wait().unwrap().success());
        std::fs::remove_dir_all(home).ok();
    }
}

#[test]
fn a_change_waits_for_the_users_word() {
    // Asks for one file, and says "done" once it sees the tool's result.
    let model = serve("text/event-stream", |body| match last_role(&body).as_str() {
        "tool" => says("done"),
        _ => calls("write", json!({ "path": "note.txt", "content": "hello" })),
    });
    let home = home(&model);
    let mut editor = Editor::start(&home);
    editor.call("initialize", json!({ "protocolVersion": 1 }), "");
    let folder = home.join("job");
    let id = editor.open(&folder, json!([]));

    let prompt = editor.prompt(&id, "Write the note");
    let (end, asked) = editor.end(prompt, "reject");
    assert_eq!((end["stopReason"].as_str(), asked), (Some("end_turn"), 1));
    assert!(!folder.join("note.txt").exists());

    let prompt = editor.prompt(&id, "Write the note");
    let (_, asked) = editor.end(prompt, "once");
    assert_eq!(asked, 1);
    assert_eq!(std::fs::read_to_string(folder.join("note.txt")).unwrap(), "hello");
    editor.close(&home);
}

/// A door that stays shut until the test opens it.
#[derive(Default)]
struct Door(Mutex<bool>, Condvar);

impl Door {
    fn pass(&self) {
        let shut = self.0.lock().unwrap();
        let wait = self.1.wait_timeout_while(shut, Duration::from_secs(60), |open| !*open);
        assert!(!wait.unwrap().1.timed_out(), "the door stayed shut");
    }

    fn open(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
}

/// The number in "job 3".
fn job_of(body: &Value) -> usize {
    let text = body["messages"].to_string();
    let at = text.find("job ").expect("a job") + 4;
    text[at..].chars().next().and_then(|c| c.to_digit(10)).unwrap() as usize
}

#[test]
fn one_process_answers_many_chats_at_once() {
    const CHATS: usize = 6;
    // The server has two worker threads. Every chat gets its first answer only
    // when the model has heard from all of them.
    let all = Barrier::new(CHATS);
    let never = Arc::new(Door::default());
    let hangs = Arc::clone(&never);
    let model = serve("text/event-stream", move |body| {
        let job = job_of(&body);
        let tools: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str()?.strip_prefix("mcp__"))
            .collect();
        assert_eq!(tools, [format!("server{job}__who")]);
        let results = body["messages"].as_array().unwrap().iter();
        match results.filter(|message| message["role"] == "tool").count() {
            0 => {
                all.wait();
                if job == 5 {
                    hangs.pass();
                }
                calls("write", json!({ "path": "note.txt", "content": format!("chat {job}") }))
            }
            1 => calls(&format!("mcp__server{job}__who"), json!({})),
            _ => says(&format!("{job} is done")),
        }
    });
    let home = home(&model);
    let mut editor = Editor::start(&home);
    editor.call("initialize", json!({ "protocolVersion": 1 }), "");

    let chats: Vec<(String, PathBuf)> = (0..CHATS)
        .map(|job| {
            let server = serve("application/json", move |body| {
                let result = match body["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({
                        "protocolVersion": body["params"]["protocolVersion"],
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "who", "version": "1" },
                    }),
                    "tools/list" => json!({ "tools": [{
                        "name": "who",
                        "description": "Who are you?",
                        "inputSchema": { "type": "object", "properties": {} },
                    }]}),
                    "tools/call" => json!({
                        "content": [{ "type": "text", "text": format!("I serve {job}") }],
                    }),
                    _ => json!({}),
                };
                json!({ "jsonrpc": "2.0", "id": body["id"], "result": result }).to_string()
            });
            let name = format!("server{job}");
            let servers = json!([{ "type": "http", "name": name, "url": server, "headers": [] }]);
            let folder = home.join(format!("job{job}"));
            (editor.open(&folder, servers), folder)
        })
        .collect();
    editor.replies.insert(chats[4].0.clone(), "reject");

    let prompts: Vec<u64> = (0..CHATS)
        .map(|job| editor.prompt(&chats[job].0, &format!("Do job {job}")))
        .collect();
    for job in 0..5 {
        let (end, _) = editor.end(prompts[job], "once");
        assert_eq!(end["stopReason"], "end_turn", "chat {job}");
    }
    // The others are done while the last still hangs, and it can be stopped.
    editor.send(json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": chats[5].0 },
    }));
    assert_eq!(editor.end(prompts[5], "once").0["stopReason"], "cancelled");
    never.open();

    for (job, (id, folder)) in chats.iter().enumerate() {
        let note = std::fs::read_to_string(folder.join("note.txt")).ok();
        // Chat 4 may not write, and chat 5 was stopped before it could.
        assert_eq!(note, (job < 4).then(|| format!("chat {job}")));
        let updates: String = editor
            .seen
            .iter()
            .filter(|message| message["params"]["sessionId"] == id.as_str())
            .map(|message| message.to_string())
            .collect();
        assert_eq!(updates.contains(&format!("{job} is done")), job < 5);
        for other in (0..CHATS).filter(|other| *other != job) {
            assert!(!updates.contains(&format!("{other} is done")));
            assert!(!updates.contains(&format!("I serve {other}")));
        }
    }
    editor.close(&home);
}

#[test]
fn a_client_sees_and_steers_subagents() {
    let work = Arc::new(Door::default());
    let door = Arc::clone(&work);
    let model = serve("text/event-stream", move |body| {
        let text = body["messages"].to_string();
        if text.contains("You are a subagent") {
            if !text.contains("also look at b") {
                door.pass();
            }
            return says("looked");
        }
        if text.contains("quick question") {
            return says("quick answer");
        }
        match text.contains("in the background") {
            true => says("It runs."),
            false => calls("task", json!({
                "subagent_type": "explore",
                "description": "look at a",
                "prompt": "look at a",
                "background": true,
            })),
        }
    });
    let home = home(&model);
    let mut editor = Editor::start(&home);
    let wants = json!({ "_meta": { "arachne": { "subagents": true } } });
    editor.call("initialize", json!({ "protocolVersion": 1, "clientCapabilities": wants }), "");
    let id = editor.open(&home.join("job"), json!([]));
    let list = |editor: &mut Editor| {
        let all = editor.call("_arachne/subagents/list", json!({ "sessionId": id }), "").0;
        all["subagents"].as_array().unwrap().clone()
    };
    let first = editor.prompt(&id, "Look at a");
    let running = loop {
        let is_answered = editor.seen.iter().any(|message| {
            message["params"]["sessionId"] == id.as_str()
                && message["params"]["update"]["content"]["text"] == "It runs."
        });
        match list(&mut editor).pop() {
            Some(subagent) if is_answered && subagent["state"] == "running" => break subagent,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let subagent = running["id"].as_str().unwrap().to_string();
    assert_eq!(running["description"], "look at a");

    // The agent has answered, so the user can go on while the subagent works.
    let second = editor.prompt(&id, "quick question");
    assert_eq!(editor.end(first, "").0["stopReason"], "end_turn");
    let steer = json!({ "sessionId": id, "subagentId": subagent, "message": "also look at b" });
    editor.call("_arachne/subagents/message", steer, "");
    work.open();
    assert_eq!(editor.end(second, "").0["stopReason"], "end_turn");
    assert_eq!(list(&mut editor)[0]["state"], "finished");

    let from_subagent: Vec<&Value> = editor
        .seen
        .iter()
        .map(|message| &message["params"])
        .filter(|params| params["sessionId"] == subagent.as_str())
        .collect();
    assert!(!from_subagent.is_empty());
    assert_eq!(from_subagent[0]["_meta"]["arachne"]["parentSessionId"], id.as_str());
    editor.close(&home);
}
