//! Opt-in protocol acceptance test using the installed Codex, never the user's CODEX_HOME.
use crate::{chat_proxy::ActivationTarget, codex::ConfigManager, models::ProviderProfile};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

struct AppServer {
    child: Child,
    stdin: ChildStdin,
    messages: mpsc::Receiver<Value>,
    notifications: VecDeque<Value>,
    next_id: u64,
}

impl AppServer {
    fn start(binary: &std::ffi::OsStr, home: &Path, cwd: &Path) -> Self {
        let mut command = Command::new(binary);
        command
            .args(["app-server", "--stdio"])
            .env("CODEX_HOME", home)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(
                std::fs::File::create(home.join("app-server.stderr.log")).unwrap(),
            ));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().expect("start isolated Codex app-server");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(message) = serde_json::from_str(&line) {
                    if sender.send(message).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            messages,
            notifications: VecDeque::new(),
            next_id: 0,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn receive(&self) -> Value {
        self.messages
            .recv_timeout(Duration::from_secs(30))
            .expect("Codex must respond within 30 seconds")
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id": id, "method": method, "params": params}));
        loop {
            let message = self.receive();
            if message["id"].as_u64() == Some(id) && message.get("method").is_none() {
                assert!(message.get("error").is_none(), "{method}: {message}");
                return message["result"].clone();
            }
            assert!(
                message.get("id").is_none(),
                "unexpected server request: {message}"
            );
            self.notifications.push_back(message);
        }
    }

    fn completed(&mut self, turn_id: &str) {
        loop {
            let message = self
                .notifications
                .pop_front()
                .unwrap_or_else(|| self.receive());
            if message["method"] == "turn/completed" && message["params"]["turn"]["id"] == turn_id {
                assert_eq!(
                    message["params"]["turn"]["status"], "completed",
                    "{message}"
                );
                return;
            }
            assert!(
                message.get("id").is_none(),
                "unexpected server request: {message}"
            );
        }
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// The previous turn's instructions can remain in the conversation history.
fn latest_persistent_instruction(request: &Value) -> Option<&str> {
    request["input"]
        .as_array()?
        .iter()
        .rev()
        .filter(|item| item["role"] == "developer")
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .find(|text| text.starts_with("<persistent_mode>"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires CODEX_BIN pointing to an installed Codex; uses only an isolated local mock"]
async fn fast_mode_native_cli_sends_selected_tier_and_preserves_reasoning() {
    let binary =
        std::env::var_os("CODEX_BIN").expect("set CODEX_BIN to the installed Codex executable");
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let router = axum::Router::new().route(
        "/v1/responses",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let captured = captured.clone();
            async move {
                let mut requests = captured.lock().unwrap();
                requests.push(body);
                let id = format!("resp_{}", requests.len());
                let output = json!({
                    "id": format!("msg_{}", requests.len()),
                    "type": "message", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": "OK", "annotations": []}]
                });
                let events = [
                    json!({"type": "response.created", "response": {
                        "id": id, "object": "response", "status": "in_progress", "output": []
                    }}),
                    json!({"type": "response.output_item.done", "output_index": 0, "item": output}),
                    json!({"type": "response.completed", "response": {
                        "id": id, "object": "response", "status": "completed", "output": [output],
                        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                    }}),
                ];
                let stream = events
                    .iter()
                    .map(|event| {
                        format!(
                            "event: {}\ndata: {event}\n\n",
                            event["type"].as_str().unwrap()
                        )
                    })
                    .collect::<String>();
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    stream,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    let cwd = temp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let provider: ProviderProfile = serde_json::from_value(json!({
        "id": "local-mock", "name": "Local mock", "baseUrl": format!("http://{address}/v1"),
        "apiKey": "local-mock-key",
        "availableModels": ["relay-fast-test", "relay-priority-test"],
        "modelsDevMeta": {
            "relay-fast-test": {
                "serviceTiers": [{"id": "fast", "name": "Fast", "description": ""}],
                "supportedReasoningLevels": ["low", "high"]
            },
            "relay-priority-test": {
                "serviceTiers": [{"id": "priority", "name": "Fast", "description": ""}],
                "supportedReasoningLevels": ["low", "high", "persistent"]
            }
        }
    }))
    .unwrap();
    std::fs::write(
        home.join("config.toml"),
        "model = \"relay-priority-test\"\n\
         service_tier = \"default\"\nmodel_reasoning_effort = \"high\"\n\
         approval_policy = \"never\"\nsandbox_mode = \"read-only\"\n\
         [features]\nfast_mode = true\n\
         [analytics]\nenabled = false\n",
    )
    .unwrap();
    let manager = ConfigManager::default();
    let target = ActivationTarget {
        base_url: provider.base_url.clone(),
        proxy_api_key: None,
    };
    let preview = manager
        .preview_provider(&home, &provider, &target, true)
        .unwrap();
    manager.apply(&preview.operation_id).unwrap();
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let document = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert!(document.get("model_reasoning_effort").is_none());
    let mut client = AppServer::start(&binary, &home, &cwd);
    client.rpc(
        "initialize",
        json!({
            "clientInfo": {"name": "codex_tools_test", "version": "1"},
            "capabilities": {"experimentalApi": true}
        }),
    );
    client.send(json!({"method": "initialized"}));
    let models = client.rpc("model/list", json!({"includeHidden": true}));
    let cases = [
        ("relay-priority-test", "priority", true),
        ("relay-fast-test", "fast", false),
    ];
    let mut turn_count = 0;
    for (model_id, fast_tier, supports_persistent) in cases {
        let model = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["model"] == model_id)
            .expect("generated provider model must be visible to native Codex");
        assert_eq!(model["serviceTiers"][0]["id"], fast_tier, "{model}");
        assert_eq!(model["additionalSpeedTiers"], json!(["fast"]));
        assert_eq!(model["defaultServiceTier"], Value::Null);
        assert_eq!(
            model["supportedReasoningEfforts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|level| level["reasoningEffort"] == "persistent"),
            supports_persistent
        );
        let mut start = json!({
            "cwd": cwd, "approvalPolicy": "never", "sandbox": "read-only", "ephemeral": true
        });
        let mut turns = Vec::new();
        if supports_persistent {
            assert_eq!(model["defaultReasoningEffort"], "persistent");
            turns.push(("default", None));
        } else {
            start["model"] = json!(model_id);
        }
        let thread = client.rpc("thread/start", start);
        assert_eq!(thread["model"], model_id);
        turns.extend([(fast_tier, Some("high")), ("default", Some("high"))]);
        if supports_persistent {
            turns.extend([("default", Some("persistent")), ("default", Some("high"))]);
        }
        let mut was_persistent = false;
        for (tier, effort) in turns {
            // Per-turn selection must not use the legacy, persistent serviceTier override.
            let mut params = json!({
                "threadId": thread["thread"]["id"], "serviceTierForTurn": tier,
                "input": [{"type": "text", "text": "Reply OK without using tools."}]
            });
            if let Some(effort) = effort {
                params["effort"] = json!(effort);
            }
            let turn = client.rpc("turn/start", params);
            client.completed(turn["turn"]["id"].as_str().unwrap());
            turn_count += 1;
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), turn_count, "one upstream request per turn");
            let request = requests.last().unwrap();
            assert_eq!(request["model"], model_id);
            if tier == "default" {
                assert!(
                    request
                        .get("service_tier")
                        .is_none_or(|tier| tier.is_null() || tier == "default"),
                    "standard mode must not send a fast tier"
                );
            } else {
                assert_eq!(request["service_tier"], fast_tier);
            }
            let persistent = effort.is_none() || effort == Some("persistent");
            if persistent {
                assert_eq!(request["reasoning"]["effort"], "disabled");
                assert!(latest_persistent_instruction(request).is_some());
            } else {
                assert_eq!(request["reasoning"]["effort"], "high");
                if was_persistent {
                    assert!(
                        latest_persistent_instruction(request)
                            .is_some_and(|text| text.contains("no longer apply"))
                    );
                }
            }
            was_persistent = persistent;
        }
    }
    drop(client);
    server.abort();
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        config
    );
}
