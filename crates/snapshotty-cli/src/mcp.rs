use serde_json::{Value, json};
use snapshotty_core::SnapshottyPaths;
use snapshotty_proto::{
    AGENT_SESSION_ENV_KEY, AgentCallParams, AgentCallResult, AgentToolDescriptor, AgentToolList,
    AgentToolsParams, CliError, CliErrorCode,
};
use std::io::BufRead;
use std::path::PathBuf;
use std::time::Duration;

use crate::client::{CliSocketClient, SessionOptions};
use crate::output::{sort_json_value, write_stderr_str, write_stdout_str};

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub const SERVER_NAME: &str = "snapshotty";

pub trait McpToolBackend {
    fn list_tools(&mut self) -> Result<Vec<AgentToolDescriptor>, CliError>;
    fn call_tool(&mut self, name: &str, arguments: &str) -> Result<AgentCallResult, CliError>;
}

/// Opens a fresh Unix socket connection per tool call so an agent thinking longer than
/// the server's idle timeout continues working without stale connections.
pub struct SocketToolBackend {
    pub session: String,
    pub socket_path: PathBuf,
    pub options: SessionOptions,
}

impl SocketToolBackend {
    pub fn new(session: String, options: SessionOptions) -> Self {
        Self {
            session,
            socket_path: SnapshottyPaths::resolve().cli_socket_path(),
            options,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_socket_path(
        session: String,
        socket_path: PathBuf,
        options: SessionOptions,
    ) -> Self {
        Self {
            session,
            socket_path,
            options,
        }
    }
}

impl McpToolBackend for SocketToolBackend {
    fn list_tools(&mut self) -> Result<Vec<AgentToolDescriptor>, CliError> {
        let mut client = CliSocketClient::open_at(&self.socket_path, &self.options)?;
        let list: AgentToolList = client.call(
            "agent.tools",
            &AgentToolsParams {
                session: self.session.clone(),
            },
        )?;
        Ok(list.tools)
    }

    fn call_tool(&mut self, name: &str, arguments: &str) -> Result<AgentCallResult, CliError> {
        let mut client = CliSocketClient::open_at(&self.socket_path, &self.options)?;
        client.call(
            "agent.call",
            &AgentCallParams {
                session: self.session.clone(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        )
    }
}

pub struct McpMessageHandler<B: McpToolBackend> {
    pub backend: B,
    pub server_version: String,
}

impl<B: McpToolBackend> McpMessageHandler<B> {
    pub fn new(backend: B, server_version: impl Into<String>) -> Self {
        Self {
            backend,
            server_version: server_version.into(),
        }
    }

    /// Processes a single JSON-RPC 2.0 line. Returns `None` for notifications or incoming responses.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return Some(encode_error(-32700, "Parse error", Value::Null)),
        };

        let Some(obj) = value.as_object() else {
            return Some(encode_error(-32700, "Parse error", Value::Null));
        };

        let Some(method) = obj.get("method").and_then(|m| m.as_str()) else {
            // Incoming response to something we never sent; ignore.
            return None;
        };

        // Notifications have no id (or null id) and never receive a response.
        let id = match obj.get("id") {
            Some(id) if !id.is_null() => id.clone(),
            _ => return None,
        };

        let params = obj
            .get("params")
            .and_then(|p| p.as_object())
            .cloned()
            .unwrap_or_default();

        match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(|v| v.as_str());
                let version = requested
                    .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[1]);
                Some(encode_result(
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": SERVER_NAME, "version": self.server_version },
                        "instructions": "Tools that annotate the screenshot open in Snapshotty's Annotate window. Call get_scene first unless the prompt already includes the scene."
                    }),
                    id,
                ))
            }
            "ping" => Some(encode_result(json!({}), id)),
            "tools/list" => match self.backend.list_tools() {
                Ok(descriptors) => {
                    let tools: Vec<Value> = descriptors
                        .into_iter()
                        .map(|t| {
                            let schema = serde_json::from_str::<Value>(&t.input_schema)
                                .ok()
                                .filter(|v| v.is_object())
                                .unwrap_or_else(|| json!({ "type": "object" }));
                            json!({
                                "name": t.name,
                                "description": t.description,
                                "inputSchema": schema,
                            })
                        })
                        .collect();
                    Some(encode_result(json!({ "tools": tools }), id))
                }
                Err(err) => Some(encode_error(-32603, &describe_cli_error(&err), id)),
            },
            "tools/call" => {
                let Some(name) = params.get("name").and_then(|n| n.as_str()) else {
                    return Some(encode_error(-32602, "tools/call needs a tool name", id));
                };
                let args_val = params
                    .get("arguments")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let args_sorted = sort_json_value(args_val);
                let args_json =
                    serde_json::to_string(&args_sorted).unwrap_or_else(|_| "{}".to_string());

                match self.backend.call_tool(name, &args_json) {
                    Ok(res) => {
                        let mut content = vec![json!({
                            "type": "text",
                            "text": res.text,
                        })];
                        if let Some(image) = res.image {
                            content.push(json!({
                                "type": "image",
                                "data": image.base64,
                                "mimeType": image.mime_type,
                            }));
                        }
                        Some(encode_result(
                            json!({
                                "content": content,
                                "isError": res.is_error,
                            }),
                            id,
                        ))
                    }
                    Err(err) => {
                        // A tool error the model can read beats a protocol error it cannot.
                        Some(encode_result(
                            json!({
                                "content": [{ "type": "text", "text": describe_cli_error(&err) }],
                                "isError": true,
                            }),
                            id,
                        ))
                    }
                }
            }
            _ => Some(encode_error(
                -32601,
                &format!("Method not found: {method}"),
                id,
            )),
        }
    }
}

fn describe_cli_error(err: &CliError) -> String {
    match err.code {
        CliErrorCode::NotAuthorized => {
            "This Snapshotty session has ended. Stop and reply to the user.".to_string()
        }
        _ => match &err.hint {
            Some(hint) => format!("{} ({hint})", err.message),
            None => err.message.clone(),
        },
    }
}

fn encode_result(result: Value, id: Value) -> String {
    serialize_json_line(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
}

fn encode_error(code: i32, message: &str, id: Value) -> String {
    serialize_json_line(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    }))
}

fn serialize_json_line(value: Value) -> String {
    let sorted = sort_json_value(value);
    serde_json::to_string(&sorted).unwrap_or_else(|_| {
        r#"{"error":{"code":-32603,"message":"Could not encode response"},"id":null,"jsonrpc":"2.0"}"#
            .to_string()
    })
}

pub fn resolve_mcp_session_token(flag_session: Option<&str>) -> Result<String, CliError> {
    let token = flag_session
        .map(str::to_string)
        .or_else(|| std::env::var(AGENT_SESSION_ENV_KEY).ok())
        .unwrap_or_default();
    if token.trim().is_empty() {
        return Err(CliError::new(
            CliErrorCode::InvalidArguments,
            "snapshotty mcp: no session token. Snapshotty starts this command itself for Annotate's AI prompt.",
        ));
    }
    Ok(token)
}

pub fn run_mcp_stdio(
    flag_session: Option<&str>,
    timeout_secs: f64,
    cli_version: &str,
) -> Result<(), i32> {
    let token = match resolve_mcp_session_token(flag_session) {
        Ok(t) => t,
        Err(err) => {
            write_stderr_str(&format!("{}\n", err.message));
            return Err(err.code.exit_code());
        }
    };

    let options = SessionOptions::new(
        Duration::from_secs_f64(timeout_secs),
        Duration::from_secs(1),
        false,
        cli_version,
    );
    let backend = SocketToolBackend::new(token, options);
    let mut handler = McpMessageHandler::new(backend, cli_version);

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handler.handle_line(trimmed) {
            write_stdout_str(&format!("{response}\n"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_proto::{
        AgentImage, HelloRequest, HelloResponse, PROTOCOL_VERSION, WireRequest, WireResponse,
        read_frame, write_frame,
    };
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    fn spawn_mcp_socket_server(socket_path: &std::path::Path, valid_token: &'static str) {
        let listener = UnixListener::bind(socket_path).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                while let Ok(req) = read_frame::<_, WireRequest>(&mut stream) {
                    let resp = match req.method.as_str() {
                        "hello" => {
                            let _: HelloRequest = serde_json::from_value(req.params).unwrap();
                            WireResponse::ok(
                                req.id,
                                serde_json::to_value(HelloResponse {
                                    protocol_version: PROTOCOL_VERSION.into(),
                                    app_version: "1.0.0".into(),
                                    app_build: None,
                                })
                                .unwrap(),
                            )
                        }
                        "agent.tools" => {
                            let p: AgentToolsParams = serde_json::from_value(req.params).unwrap();
                            if p.session != valid_token {
                                WireResponse::err(
                                    req.id,
                                    CliError::new(CliErrorCode::NotAuthorized, "Unknown session"),
                                )
                            } else {
                                WireResponse::ok(
                                    req.id,
                                    serde_json::to_value(AgentToolList {
                                        tools: vec![AgentToolDescriptor {
                                            name: "add_box".into(),
                                            description: "Draw a box.".into(),
                                            input_schema: r#"{"properties":{"target":{"type":"string"}},"type":"object"}"#.into(),
                                        }],
                                    })
                                    .unwrap(),
                                )
                            }
                        }
                        "agent.call" => {
                            let p: AgentCallParams = serde_json::from_value(req.params).unwrap();
                            if p.session != valid_token {
                                WireResponse::err(
                                    req.id,
                                    CliError::new(CliErrorCode::NotAuthorized, "Unknown session"),
                                )
                            } else {
                                WireResponse::ok(
                                    req.id,
                                    serde_json::to_value(AgentCallResult {
                                        text: format!(
                                            r#"{{"called":"{}","args":{}}}"#,
                                            p.name, p.arguments
                                        ),
                                        is_error: false,
                                        image: Some(AgentImage {
                                            mime_type: "image/jpeg".into(),
                                            base64: "AAAA".into(),
                                        }),
                                    })
                                    .unwrap(),
                                )
                            }
                        }
                        _ => WireResponse::err(
                            req.id,
                            CliError::new(CliErrorCode::UnknownMethod, "Unknown"),
                        ),
                    };
                    let _ = write_frame(&mut stream, &resp);
                }
            }
        });
    }

    #[test]
    fn mcp_full_stdio_flow_against_mock_unix_socket() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("mcp.sock");
        spawn_mcp_socket_server(&sock, "valid-tok");

        let opts = SessionOptions::new(
            Duration::from_secs(2),
            Duration::from_secs(1),
            false,
            "1.0.0",
        );
        let backend = SocketToolBackend::with_socket_path("valid-tok".into(), sock.clone(), opts);
        let mut handler = McpMessageHandler::new(backend, "1.0.0");

        // 1. initialize (2025-03-26)
        let init_resp: Value = serde_json::from_str(
            &handler
                .handle_line(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(init_resp["id"], 0);
        assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "snapshotty");
        assert!(init_resp["result"]["capabilities"]["tools"].is_object());

        // Unknown protocol version falls back to supported version
        let init_fallback: Value = serde_json::from_str(
            &handler
                .handle_line(r#"{"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#)
                .unwrap(),
        )
        .unwrap();
        assert!(
            SUPPORTED_PROTOCOL_VERSIONS
                .contains(&init_fallback["result"]["protocolVersion"].as_str().unwrap())
        );

        // 2. notifications/initialized produces no response
        assert!(
            handler
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );

        // 3. tools/list forwards agent.tools over Unix socket
        let list_resp: Value = serde_json::from_str(
            &handler
                .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_resp["result"]["tools"][0]["name"], "add_box");
        assert_eq!(
            list_resp["result"]["tools"][0]["inputSchema"]["type"],
            "object"
        );

        // 4. tools/call forwards agent.call over Unix socket with text + base64 image content
        let call_resp: Value = serde_json::from_str(
            &handler
                .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_box","arguments":{"target":{"text":"Sign in"}}}}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(call_resp["result"]["isError"], false);
        let content = call_resp["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert!(content[0]["text"].as_str().unwrap().contains("add_box"));
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["data"], "AAAA");
        assert_eq!(content[1]["mimeType"], "image/jpeg");
    }

    #[test]
    fn mcp_expired_and_missing_token_handling_and_jsonrpc_errors() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("mcp_expired.sock");
        spawn_mcp_socket_server(&sock, "valid-tok");

        let opts = SessionOptions::new(
            Duration::from_secs(2),
            Duration::from_secs(1),
            false,
            "1.0.0",
        );
        let backend = SocketToolBackend::with_socket_path("expired-tok".into(), sock, opts);
        let mut handler = McpMessageHandler::new(backend, "1.0.0");

        // Expired token on tools/call becomes isError: true tool result
        let call_resp: Value = serde_json::from_str(
            &handler
                .handle_line(
                    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_box"}}"#,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(call_resp["result"]["isError"], true);
        let err_text = call_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(err_text.contains("session has ended"));

        // Unknown method -> -32601
        let unknown: Value = serde_json::from_str(
            &handler
                .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(unknown["error"]["code"], -32601);

        // Parse error -> -32700
        let garbage: Value =
            serde_json::from_str(&handler.handle_line("not json").unwrap()).unwrap();
        assert_eq!(garbage["error"]["code"], -32700);

        // Missing/empty token -> InvalidArguments
        let err = resolve_mcp_session_token(Some("   ")).unwrap_err();
        assert_eq!(err.code, CliErrorCode::InvalidArguments);
        assert_eq!(err.code.exit_code(), 2);
    }
}
