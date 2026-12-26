use crate::config::RevueConfig;
use crate::reviewer::review_diff_content;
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
        Err(e) => json!({
            "content": [{
                "type": "text",
                "text": format!("Failed to load configuration: {}", e)
            }],
            "isError": true
        }),
    }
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

        let resp_result: Option<Value> = match req.method.as_str() {
            "initialize" => Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "revue",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),

            "notifications/initialized" | "initialized" => {
                // Notifications don't get a response
                continue;
            }

            "ping" => Some(json!({})),

            "tools/list" => Some(json!({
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
            })),

            "tools/call" => {
                let params = req.params.unwrap_or(Value::Null);
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(Value::Null);

                match tool_name {
                    "revue_inspect" => {
                        let diff_str = args
                            .get("diff")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if diff_str.trim().is_empty() {
                            Some(json!({
                                "content": [{
                                    "type": "text",
                                    "text": "Error: 'diff' argument cannot be empty."
                                }],
                                "isError": true
                            }))
                        } else if in_flight.len() >= MAX_IN_FLIGHT_MCP_REVIEWS {
                            Some(json!({
                                "content": [{
                                    "type": "text",
                                    "text": "Error: too many concurrent review requests in flight; retry shortly."
                                }],
                                "isError": true
                            }))
                        } else {
                            // Reserve a bounded stdout slot up front so even a panic Drop guard can
                            // deliver an error response without awaiting or allocating unboundedly.
                            let Ok(permit) = out_tx.clone().reserve_owned().await else {
                                in_flight.abort_all();
                                break;
                            };
                            let cfg_path = owned_config_path.clone();
                            let req_id = id.clone();
                            let sem = review_semaphore.clone();
                            in_flight.spawn(async move {
                                let guard = ResponseGuard {
                                    permit: Some(permit),
                                    req_id: Some(req_id),
                                };
                                let Ok(_permit) = sem.acquire_owned().await else {
                                    return;
                                };
                                let result = match review_diff_content(&diff_str, cfg_path.as_deref())
                                    .await
                                {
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
                                    Err(e) => json!({
                                        "content": [{
                                            "type": "text",
                                            "text": format!("Review failed: {}", e)
                                        }],
                                        "isError": true
                                    }),
                                };
                                guard.send_result(result);
                            });
                            None
                        }
                    }

                    "revue_rules" => Some(handle_revue_rules(config_path)),

                    _ => Some(json!({
                        "content": [{
                            "type": "text",
                            "text": format!("Unknown tool: {}", tool_name)
                        }],
                        "isError": true
                    })),
                }
            }

            _ => {
                if !id.is_null() {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("Method not found: {}", req.method) }
                    });
                    if out_tx.send(err_resp.to_string()).await.is_err() {
                        in_flight.abort_all();
                        break;
                    }
                }
                continue;
            }
        };

        if let Some(result) = resp_result {
            let response = JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            };
            if out_tx
                .send(serde_json::to_string(&response)?)
                .await
                .is_err()
            {
                in_flight.abort_all();
                break;
            }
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
    fn test_mcp_initialize_structure() {
        let req_json = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let req: JsonRpcRequest = serde_json::from_str(req_json).unwrap();
        assert_eq!(req.method, "initialize");
        assert_eq!(req.id, Some(json!(1)));
    }

    #[test]
    fn test_mcp_tools_list_structure() {
        let req_json = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let req: JsonRpcRequest = serde_json::from_str(req_json).unwrap();
        assert_eq!(req.method, "tools/list");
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
