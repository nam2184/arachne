//! Runs `arachne acp` as an editor would, against a small model server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

/// Asks for one file, and says "done" once it sees the tool's result.
fn answer(mut stream: TcpStream) {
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
    let body: Value = serde_json::from_slice(&body).unwrap();
    let last = body["messages"].as_array().unwrap().iter().rev();
    let last = last.map(|m| m["role"].as_str().unwrap()).find(|role| *role != "system");
    let (delta, reason) = match last {
        Some("tool") => (json!({ "content": "done" }), "stop"),
        _ => {
            let arguments = json!({ "path": "note.txt", "content": "hello" }).to_string();
            let function = json!({ "name": "write", "arguments": arguments });
            let call = json!({ "index": 0, "id": "c1", "type": "function", "function": function });
            (json!({ "tool_calls": [call] }), "tool_calls")
        }
    };
    let choice = |delta: Value, reason: Value| {
        let choices = json!([{ "index": 0, "delta": delta, "finish_reason": reason }]);
        format!("data: {}\n\n", json!({ "id": "1", "choices": choices }))
    };
    let events = choice(delta, Value::Null) + &choice(json!({}), json!(reason)) + "data: [DONE]\n\n";
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{events}",
        events.len()
    );
}

struct Editor {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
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
        }
    }

    /// Returns the result and how often the agent asked for permission.
    fn call(&mut self, method: &str, params: Value, reply: &str) -> (Value, usize) {
        self.next += 1;
        let id = self.next;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut asked = 0;
        loop {
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0, "arachne ended");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "session/request_permission" {
                asked += 1;
                let outcome = json!({ "outcome": "selected", "optionId": reply });
                let result = json!({ "outcome": outcome });
                self.send(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }));
            } else if message["id"] == id {
                assert!(message["error"].is_null(), "{method}: {message}");
                return (message["result"].clone(), asked);
            }
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.input, "{message}").unwrap();
    }
}

#[test]
fn a_change_waits_for_the_users_word() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", server.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in server.incoming().flatten() {
            answer(stream);
        }
    });
    let home = std::env::temp_dir().join(format!("arachne-acp-{}", uuid::Uuid::new_v4()));
    let folder = home.join("job");
    std::fs::create_dir_all(&folder).unwrap();
    let set = Command::new(env!("CARGO_BIN_EXE_arachne"))
        .args(["provider", "set", "vllm", "BASE_URL", &address])
        .env("ARACHNE_CLI_HOME", &home)
        .status();
    assert!(set.unwrap().success());

    let mut editor = Editor::start(&home);
    editor.call("initialize", json!({ "protocolVersion": 1 }), "");
    let new = json!({ "cwd": folder, "mcpServers": [] });
    let (session, _) = editor.call("session/new", new, "");
    let id = &session["sessionId"];
    let model = json!({ "sessionId": id, "configId": "model", "value": "vllm/test" });
    editor.call("session/set_config_option", model, "");
    let text = json!([{ "type": "text", "text": "Write the note" }]);
    let prompt = json!({ "sessionId": id, "prompt": text });

    let (end, asked) = editor.call("session/prompt", prompt.clone(), "reject");
    assert_eq!((end["stopReason"].as_str(), asked), (Some("end_turn"), 1));
    assert!(!folder.join("note.txt").exists());

    let (_, asked) = editor.call("session/prompt", prompt, "once");
    assert_eq!(asked, 1);
    assert_eq!(std::fs::read_to_string(folder.join("note.txt")).unwrap(), "hello");

    drop(editor.input);
    assert!(editor.child.wait().unwrap().success());
    std::fs::remove_dir_all(&home).ok();
}
