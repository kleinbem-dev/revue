use crate::config::RevueConfig;
use crate::reviewer::{ReviewOutput, review_diff_content};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

const MAX_CONCURRENT_MCP_REVIEWS: usize = 4;
const MAX_IN_FLIGHT_MCP_REVIEWS: usize = 16;

#[derive(Deserialize, Debug)]
struct JsonRpcRequest {
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

#[derive(Serialize, Debug)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

/// Ensures every spawned MCP tool call emits a JSON-RPC response via a pre-reserved
/// bounded channel slot even if the task unwinds.
struct ResponseGuard {
    permit: Option<mpsc::OwnedPermit<String>>,
    req_id: Option<Value>,
}

impl ResponseGuard {
    fn send_result(mut self, result: Value) {
        if let (Some(permit), Some(id)) = (self.permit.take(), self.req_id.take()) {
            let response = JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            };
            if let Ok(serialized) = serde_json::to_string(&response) {
                permit.send(serialized);
            }
        }
    }
}

impl Drop for ResponseGuard {
    fn drop(&mut self) {
        if let (Some(permit), Some(id)) = (self.permit.take(), self.req_id.take()) {
            let err = JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(json!({
                    "code": -32603,
                    "message": "Internal error: review task terminated unexpectedly"
                })),
            };
            if let Ok(serialized) = serde_json::to_string(&err) {
                permit.send(serialized);
            }
        }
    }
}

fn tool_error(message: impl Into<String>) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": message.into()
        }],
        "isError": true
    })
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {
            "tools": {}
        },
        "serverInfo": {
            "name": "revue",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn tools_list_result() -> Value {
    json!({
        "tools": [
            {
                "name": "revue_inspect",
                "description": "Run Revue two-pass code review (Detective + Judge) on a unified git diff. Returns structured findings, severity, lines, and suggested fixes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "diff": {
                            "type": "string",
                            "description": "The git diff text (e.g. from `git diff` or `git show`)"
                        }
                    },
                    "required": ["diff"]
                }
            },
            {
                "name": "revue_rules",
                "description": "List the active code review rules, architectural bounds, and conventions configured in Revue.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            }
        ]
    })
}

fn format_inspect_result(outcome: Result<(ReviewOutput, String)>) -> Value {
    match outcome {
        Ok((output, provider_used)) => {
            let result_json = json!({
                "provider_used": provider_used,
                "summary": output.summary,
                "findings_count": output.issues.len(),
                "findings": output.issues
            });
            json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&result_json).unwrap_or_default()
                }]
            })
        }
        Err(e) => tool_error(format!("Review failed: {}", e)),
    }
}

fn handle_revue_rules(config_path: Option<&str>) -> Value {
    match RevueConfig::find_and_load(config_path) {
        Ok(cfg) => {
            let rules_json = json!({
                "language": cfg.review.language,
                "two_pass": cfg.review.two_pass,
                "min_severity": cfg.review.min_severity,
                "tone": cfg.review.tone,
                "ignore": cfg.review.ignore,
                "rules": cfg.review.rules,
            });
            json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&rules_json).unwrap_or_default()
                }]
            })
        }
        Err(e) => tool_error(format!("Failed to load configuration: {}", e)),
    }
}

#[derive(Debug, PartialEq)]
enum DispatchOutcome {
    Reply(Value),
    Error { code: i64, message: String },
    SpawnInspect { diff: String },
    Ignore,
}

fn handle_revue_inspect_args(args: &Value, in_flight_count: usize) -> DispatchOutcome {
    let diff = args
        .get("diff")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if diff.trim().is_empty() {
        return DispatchOutcome::Reply(tool_error("Error: 'diff' argument cannot be empty."));
    }
    if in_flight_count >= MAX_IN_FLIGHT_MCP_REVIEWS {
        return DispatchOutcome::Reply(tool_error(
            "Error: too many concurrent review requests in flight; retry shortly.",
        ));
    }
    DispatchOutcome::SpawnInspect { diff }
}

fn dispatch_tool_call(
    params: Option<Value>,
    config_path: Option<&str>,
    in_flight_count: usize,
) -> DispatchOutcome {
    let params = params.unwrap_or(Value::Null);
    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").unwrap_or(&Value::Null);

    match tool_name {
        "revue_inspect" => handle_revue_inspect_args(args, in_flight_count),
        "revue_rules" => DispatchOutcome::Reply(handle_revue_rules(config_path)),
        _ => DispatchOutcome::Reply(tool_error(format!("Unknown tool: {}", tool_name))),
    }
}

fn dispatch_method(
    req: JsonRpcRequest,
    config_path: Option<&str>,
    in_flight_count: usize,
) -> DispatchOutcome {
    let id = req.id.unwrap_or(Value::Null);
    match req.method.as_str() {
        "initialize" => DispatchOutcome::Reply(initialize_result()),
        "notifications/initialized" | "initialized" => DispatchOutcome::Ignore,
        "ping" => DispatchOutcome::Reply(json!({})),
        "tools/list" => DispatchOutcome::Reply(tools_list_result()),
        "tools/call" => dispatch_tool_call(req.params, config_path, in_flight_count),
        method if !id.is_null() => DispatchOutcome::Error {
            code: -32601,
            message: format!("Method not found: {}", method),
        },
        _ => DispatchOutcome::Ignore,
    }
}

fn spawn_inspect_task(
    in_flight: &mut JoinSet<()>,
    permit: mpsc::OwnedPermit<String>,
    sem: Arc<Semaphore>,
    req_id: Value,
    diff: String,
    config_path: Option<String>,
) {
    in_flight.spawn(async move {
        let guard = ResponseGuard {
            permit: Some(permit),
            req_id: Some(req_id),
        };
        let Ok(_permit) = sem.acquire_owned().await else {
            return;
        };
        let outcome = review_diff_content(&diff, config_path.as_deref()).await;
        guard.send_result(format_inspect_result(outcome));
    });
}

const STDOUT_QUEUE_CAPACITY: usize = 64;

pub async fn run_mcp_server(config_path: Option<&str>) -> Result<()> {
    crate::sandbox::set_config_path(config_path);
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin).lines();

    // Serialize all outgoing JSON-RPC frames through a bounded channel and single writer task
    // so concurrent responses never interleave and a stalled stdout applies backpressure.
    let (out_tx, mut out_rx) = mpsc::channel::<String>(STDOUT_QUEUE_CAPACITY);
    let writer_handle = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = out_rx.recv().await {
            stdout.write_all(frame.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    });

    let mut in_flight: JoinSet<()> = JoinSet::new();
    let review_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_REVIEWS));
    let owned_config_path = config_path.map(str::to_string);

    loop {
        // Reap finished background review tasks opportunistically.
        while in_flight.try_join_next().is_some() {}

        let next = tokio::select! {
            _ = out_tx.closed() => {
                in_flight.abort_all();
                break;
            }
            Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {
                continue;
            }
            line = reader.next_line() => line,
        };
        let Ok(Some(line)) = next else {
            break;
        };

        // Reap any tasks that completed concurrently with receiving the next line
        // so finished tasks never count against MAX_IN_FLIGHT_MCP_REVIEWS.
        while in_flight.try_join_next().is_some() {}

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                if out_tx.send(err_resp.to_string()).await.is_err() {
                    in_flight.abort_all();
                    break;
                }
                continue;
            }
        };

        let id = req.id.clone().unwrap_or(Value::Null);
        let frame = match dispatch_method(req, config_path, in_flight.len()) {
            DispatchOutcome::Ignore => None,
            DispatchOutcome::Reply(result) => Some(serde_json::to_string(&JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            })?),
            DispatchOutcome::Error { code, message } => {
                Some(serde_json::to_string(&JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: None,
                    error: Some(json!({ "code": code, "message": message })),
                })?)
            }
            DispatchOutcome::SpawnInspect { diff } => {
                // Reserve a bounded stdout slot up front so even a panic Drop guard can
                // deliver an error response without awaiting or allocating unboundedly.
                let Ok(permit) = out_tx.clone().reserve_owned().await else {
                    in_flight.abort_all();
                    break;
                };
                spawn_inspect_task(
                    &mut in_flight,
                    permit,
                    review_semaphore.clone(),
                    id,
                    diff,
                    owned_config_path.clone(),
                );
                None
            }
        };

        if let Some(payload) = frame
            && out_tx.send(payload).await.is_err()
        {
            in_flight.abort_all();
            break;
        }
    }

    // Drain any in-flight reviews before closing stdout so piped callers receive all responses,
    // aborting immediately if stdout closes mid-drain.
    while !in_flight.is_empty() {
        tokio::select! {
            _ = out_tx.closed() => {
                in_flight.abort_all();
                break;
            }
            _ = in_flight.join_next() => {}
        }
    }
    drop(out_tx);
    writer_handle
        .await
        .map_err(|e| anyhow::anyhow!("MCP stdout writer task panicked: {e}"))??;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_initialize_and_notifications() {
        let init_req: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
                .unwrap();
        let DispatchOutcome::Reply(res) = dispatch_method(init_req, None, 0) else {
            panic!("expected Reply for initialize");
        };
        assert_eq!(res["protocolVersion"], "2024-11-05");
        assert_eq!(res["serverInfo"]["name"], "revue");

        for notif in ["notifications/initialized", "initialized"] {
            let req = JsonRpcRequest {
                id: None,
                method: notif.to_string(),
                params: None,
            };
            assert_eq!(dispatch_method(req, None, 0), DispatchOutcome::Ignore);
        }

        let ping = JsonRpcRequest {
            id: Some(json!(2)),
            method: "ping".to_string(),
            params: None,
        };
        assert_eq!(
            dispatch_method(ping, None, 0),
            DispatchOutcome::Reply(json!({}))
        );
    }

    #[test]
    fn test_mcp_tools_list_schema() {
        let req = JsonRpcRequest {
            id: Some(json!(2)),
            method: "tools/list".to_string(),
            params: None,
        };
        let DispatchOutcome::Reply(res) = dispatch_method(req, None, 0) else {
            panic!("expected Reply for tools/list");
        };
        let tools = res["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "revue_inspect");
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["diff"]));
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["diff"]["type"],
            "string"
        );
        assert_eq!(tools[1]["name"], "revue_rules");
    }

    #[test]
    fn test_revue_inspect_empty_diff_and_saturation_errors() {
        for args in [json!({}), json!({"diff": ""}), json!({"diff": "   \n\t  "})] {
            let req = JsonRpcRequest {
                id: Some(json!(3)),
                method: "tools/call".to_string(),
                params: Some(json!({
                    "name": "revue_inspect",
                    "arguments": args
                })),
            };
            let DispatchOutcome::Reply(res) = dispatch_method(req, None, 0) else {
                panic!("expected Reply error for empty diff");
            };
            assert_eq!(res["isError"], true);
            assert!(
                res["content"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("cannot be empty")
            );
        }

        let saturated_req = JsonRpcRequest {
            id: Some(json!(4)),
            method: "tools/call".to_string(),
            params: Some(json!({
                "name": "revue_inspect",
                "arguments": { "diff": "--- a/x\n+++ b/x\n+y\n" }
            })),
        };
        let DispatchOutcome::Reply(sat_res) =
            dispatch_method(saturated_req, None, MAX_IN_FLIGHT_MCP_REVIEWS)
        else {
            panic!("expected Reply saturation error");
        };
        assert_eq!(sat_res["isError"], true);
        assert!(
            sat_res["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("too many concurrent review requests")
        );

        let valid_req = JsonRpcRequest {
            id: Some(json!(5)),
            method: "tools/call".to_string(),
            params: Some(json!({
                "name": "revue_inspect",
                "arguments": { "diff": "--- a/x\n+++ b/x\n+y\n" }
            })),
        };
        assert_eq!(
            dispatch_method(valid_req, None, MAX_IN_FLIGHT_MCP_REVIEWS - 1),
            DispatchOutcome::SpawnInspect {
                diff: "--- a/x\n+++ b/x\n+y\n".to_string()
            }
        );
    }

    #[test]
    fn test_unknown_tool_and_unknown_method_responses() {
        let unknown_tool = JsonRpcRequest {
            id: Some(json!(6)),
            method: "tools/call".to_string(),
            params: Some(json!({ "name": "nonexistent_tool", "arguments": {} })),
        };
        let DispatchOutcome::Reply(res) = dispatch_method(unknown_tool, None, 0) else {
            panic!("expected Reply for unknown tool");
        };
        assert_eq!(res["isError"], true);
        assert_eq!(res["content"][0]["text"], "Unknown tool: nonexistent_tool");

        let unknown_method = JsonRpcRequest {
            id: Some(json!(7)),
            method: "custom/unknown".to_string(),
            params: None,
        };
        assert_eq!(
            dispatch_method(unknown_method, None, 0),
            DispatchOutcome::Error {
                code: -32601,
                message: "Method not found: custom/unknown".to_string(),
            }
        );

        let unknown_notification = JsonRpcRequest {
            id: None,
            method: "custom/notify".to_string(),
            params: None,
        };
        assert_eq!(
            dispatch_method(unknown_notification, None, 0),
            DispatchOutcome::Ignore
        );
    }

    #[test]
    fn test_format_inspect_result_success_and_error() {
        let ok = format_inspect_result(Ok((
            ReviewOutput {
                summary: "Clean diff".to_string(),
                issues: Vec::new(),
            },
            "ollama".to_string(),
        )));
        assert!(ok.get("isError").is_none());
        let parsed: Value = serde_json::from_str(ok["content"][0]["text"].as_str().unwrap())
            .expect("pretty JSON text");
        assert_eq!(parsed["provider_used"], "ollama");
        assert_eq!(parsed["summary"], "Clean diff");
        assert_eq!(parsed["findings_count"], 0);

        let err = format_inspect_result(Err(anyhow::anyhow!("provider offline")));
        assert_eq!(err["isError"], true);
        assert_eq!(err["content"][0]["text"], "Review failed: provider offline");
    }

    #[test]
    fn test_revue_rules_reports_config_load_error() {
        let res = handle_revue_rules(Some("/nonexistent/revue-mcp-bad.yaml"));
        assert_eq!(res["isError"], true);
        assert!(
            res["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("Failed to load configuration")
        );
    }
}
