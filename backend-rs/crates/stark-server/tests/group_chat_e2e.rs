//! Black-box group chat e2e: a real `stark-server` process, a temp harness
//! root, and a local OpenAI-compatible mock provider. No paid model calls.

use std::net::TcpListener as StdTcpListener;
use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

async fn mock_completion(Json(body): Json<Value>) -> Response {
    let prompt = body.to_string();
    let content = if prompt.contains("planning lead") {
        r#"```json
{"summary":"Mock plan","milestones":[{"title":"Build","detail":"Deliver","items":[{"title":"Write it","detail":"Create the deliverable","acceptance":[],"owner":null,"requires_approval":false}]}]}
```"#
    } else if prompt.contains("participant in the group project")
        || prompt.contains("Orchestrator in the group chat")
        || prompt.contains("team standup")
    {
        "Mock reply from the team."
    } else {
        "Group item complete"
    };
    let frame = json!({"choices":[{"delta":{"content":content}}]}).to_string();
    let stop = json!({"choices":[{"delta":{},"finish_reason":"stop"}]}).to_string();
    let stream = format!("data: {frame}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(stream))
        .unwrap()
}

async fn start_mock_provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/chat/completions", post(mock_completion));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}")
}

fn free_port() -> u16 {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn write_mock_config(root: &Path, base_url: &str) {
    let config_dir = root.join(".deep_agents").join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = json!({
        "version": 1,
        "active": "opencode",
        "providers": {
            "opencode": {
                "label": "Mock",
                "base_url": base_url,
                "key_env": "STARK_E2E_KEY",
                "default_model": "mock",
                "models": {"mock": {"id": "mock", "label": "Mock", "reasoning": false}}
            }
        },
        "matrix": {
            "opencode": {
                "orchestrator": {"model": "mock", "thinking": "none"},
                "workspace": {"model": "mock", "thinking": "none"},
                "specialist": {"model": "mock", "thinking": "none"}
            }
        }
    });
    std::fs::write(
        config_dir.join("providers.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    std::fs::write(root.join(".env"), "STARK_E2E_KEY=test\n").unwrap();
}

async fn wait_for_reply(
    client: &reqwest::Client,
    base: &str,
    project_id: &str,
    after_seq: i64,
    senders: &[String],
) -> Value {
    let mut last = Value::Null;
    for _ in 0..240 {
        if let Ok(response) = client
            .get(format!("{base}/api/groups/{project_id}?events=200"))
            .send()
            .await
            && let Ok(detail) = response.json::<Value>().await
        {
            last = detail.clone();
            let messages = detail["messages"].as_array().cloned().unwrap_or_default();
            let mut seen: Vec<String> = Vec::new();
            for message in messages {
                if message["seq"].as_i64().unwrap_or(0) <= after_seq {
                    continue;
                }
                if message["kind"] == "reply"
                    && message["to"] == "owner"
                    && let Some(from) = message["from"].as_str()
                {
                    seen.push(from.to_string());
                }
            }
            if senders.iter().all(|sender| seen.contains(sender)) {
                return detail;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("timed out waiting for replies from {senders:?}; last detail: {last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_chat_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("work");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = start_mock_provider().await;
    write_mock_config(root, &provider);
    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");
    let binary = env!("CARGO_BIN_EXE_stark-server");
    let stdout = std::fs::File::create(root.join("server.log")).unwrap();
    let stderr = std::fs::File::create(root.join("server.err.log")).unwrap();
    let mut child = tokio::process::Command::new(binary)
        .env("STARK_HARNESS_ROOT", root)
        .env("STARK_HOST", "127.0.0.1")
        .env("STARK_PORT", port.to_string())
        .env("STARK_APP_VERSION", "e2e")
        .env("STARK_NETWORK_PROXY", "off")
        .env("STARK_NETWORK_ALLOW_LOCAL", "1")
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr))
        .spawn()
        .expect("spawn stark-server");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut healthy = false;
    for _ in 0..180 {
        if client
            .get(format!("{base}/api/health"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            healthy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if !healthy {
        let err = std::fs::read_to_string(root.join("server.err.log")).unwrap_or_default();
        let out = std::fs::read_to_string(root.join("server.log")).unwrap_or_default();
        panic!("stark-server did not become healthy\nstdout:\n{out}\nstderr:\n{err}");
    }

    let workspace_body: Value = client
        .post(format!("{base}/api/workspaces"))
        .json(&json!({"path": workspace, "name": "E2E"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let workspace_id = workspace_body["id"].as_str().unwrap().to_string();
    let created: Value = client
        .post(format!("{base}/api/groups"))
        .json(&json!({
            "title": "E2E chat",
            "goal": "Talk to the team",
            "workspace_id": workspace_id,
            "members": [{"agent_key": "developer", "amount": 2}],
            "milestones": [{"id": "m1", "title": "Build"}],
            "start_mode": "now",
            "plan_review": false,
            "auto_plan": false,
            "standup_minutes": 30,
            "max_parallel": 2
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let project_id = created["id"].as_str().unwrap().to_string();
    let detail: Value = client
        .get(format!("{base}/api/groups/{project_id}?events=200"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let members = detail["members"].as_array().cloned().unwrap_or_default();
    let first = members[0]["display"].as_str().unwrap().to_string();
    let second = members[1]["display"].as_str().unwrap().to_string();

    let sent: Value = client
        .post(format!("{base}/api/groups/{project_id}/messages"))
        .json(&json!({"body": "How is the migration going?", "to": [first], "intent": "ask"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_seq = sent["seq"].as_i64().unwrap();
    let after_first = wait_for_reply(
        &client,
        &base,
        &project_id,
        first_seq,
        std::slice::from_ref(&first),
    )
    .await;
    assert!(
        after_first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["from"] == first && message["reply_to"] == first_seq),
        "direct reply must thread to the owner message"
    );

    let sent: Value = client
        .post(format!("{base}/api/groups/{project_id}/messages"))
        .json(&json!({"body": "Everyone: status?", "to": ["everyone"], "intent": "ask"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let all_seq = sent["seq"].as_i64().unwrap();
    let mut expected = vec![first.clone(), second.clone(), "Orchestrator".to_string()];
    expected.sort();
    let after_all = wait_for_reply(&client, &base, &project_id, all_seq, &expected).await;
    assert!(
        after_all["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["kind"] == "reply" && message["to"] == "owner")
            .count()
            >= 3
    );
    assert!(
        after_all["project"]["next_standup_at"]
            .as_f64()
            .is_some_and(|value| value > 0.0)
    );
    let runs = after_all["runs"].as_array().cloned().unwrap_or_default();
    assert!(runs.iter().any(|run| run["kind"] == "chat"));
    assert!(runs.iter().any(|run| run["kind"] == "supervisor"));

    let _ = child.kill().await;
    let _ = child.wait().await;
}
