use crate::cli::{
    client_builder_with_trust, read_token, resolve_server, validate_server, EXIT_OK, EXIT_SOFTWARE,
    EXIT_USAGE,
};
use clap::Args;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Clone, Args)]
pub struct McpArgs {
    /// OctoStore authority. Overrides OCTOSTORE_URL (defaults to https://api.octostore.io).
    #[arg(long)]
    pub server: Option<String>,
    /// Permit credentials over cleartext HTTP to a non-loopback development server.
    #[arg(long)]
    pub allow_insecure_http: bool,
}

#[derive(Clone)]
pub struct McpClient {
    server: String,
    client: Client,
    token: Option<String>,
}

impl McpClient {
    pub fn new(server: String, token: Option<String>) -> Result<Self, String> {
        let mut builder = client_builder_with_trust()?;
        if reqwest::Url::parse(&server)
            .ok()
            .as_ref()
            .is_some_and(|u| matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "::1")))
        {
            builder = builder.no_proxy();
        }
        let client = builder
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .user_agent(format!("octostore-mcp/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("failed to build MCP HTTP client: {e}"))?;
        Ok(Self {
            server: server.trim_end_matches('/').to_string(),
            client,
            token,
        })
    }

    fn require_token(&self) -> Result<&str, String> {
        self.token.as_deref().ok_or_else(|| {
            "lock tools require OCTOSTORE_TOKEN_FILE, OCTOSTORE_TOKEN, or `octostore auth init`"
                .to_string()
        })
    }

    async fn send_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        authenticated: bool,
    ) -> Result<Value, String> {
        let url = format!("{}{}", self.server, path);
        let mut req = self.client.request(method, &url);
        if authenticated {
            req = req.bearer_auth(self.require_token()?);
        }
        if let Some(payload) = body {
            req = req.json(&payload);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("request to {path} failed: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("failed to read response body: {e}"))?;
        let parsed: Value = serde_json::from_str(&text)
            .unwrap_or_else(|_| json!({"status_code": status.as_u16(), "body": text}));
        if status.is_success() || status == reqwest::StatusCode::CONFLICT {
            Ok(parsed)
        } else {
            Err(format!("HTTP {}: {}", status.as_u16(), parsed))
        }
    }
}

pub fn mcp_tools_manifest() -> Vec<Value> {
    vec![
        json!({
            "name": "election_create",
            "description": "Create a shared account-free leader election room ID to distribute to candidate agents.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": "election_campaign",
            "description": "Campaign for leadership in a shared election room. Returns leader (with fencing term and leader_token) or follower.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "election_id": { "type": "string" },
                    "candidate_id": { "type": "string" },
                    "ttl_seconds": { "type": "integer", "minimum": 5, "maximum": 300 },
                    "metadata": { "type": "string" }
                },
                "required": ["election_id", "candidate_id"]
            }
        }),
        json!({
            "name": "election_renew",
            "description": "Renew leadership for an active election room using the issued leader_token.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "election_id": { "type": "string" },
                    "leader_token": { "type": "string" },
                    "ttl_seconds": { "type": "integer", "minimum": 5, "maximum": 300 }
                },
                "required": ["election_id", "leader_token"]
            }
        }),
        json!({
            "name": "election_resign",
            "description": "Resign leadership cleanly so a waiting candidate can take over immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "election_id": { "type": "string" },
                    "leader_token": { "type": "string" }
                },
                "required": ["election_id", "leader_token"]
            }
        }),
        json!({
            "name": "election_status",
            "description": "Read the current leader or vacant state of an election room.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "election_id": { "type": "string" }
                },
                "required": ["election_id"]
            }
        }),
        json!({
            "name": "lock_acquire",
            "description": "Acquire an exclusive task lock (max_holders=1) or a counting semaphore slot (max_holders=2..1000).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "ttl_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 },
                    "metadata": { "type": "string" },
                    "max_holders": { "type": "integer", "minimum": 1, "maximum": 1000 },
                    "lock_delay_seconds": { "type": "integer", "minimum": 0, "maximum": 30 }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "lock_renew",
            "description": "Renew an active lock or semaphore slot, optionally updating its metadata checkpoint.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "lease_id": { "type": "string" },
                    "ttl_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 },
                    "metadata": { "type": "string" }
                },
                "required": ["name", "lease_id"]
            }
        }),
        json!({
            "name": "lock_release",
            "description": "Release a held lock or semaphore slot cleanly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "lease_id": { "type": "string" }
                },
                "required": ["name", "lease_id"]
            }
        }),
        json!({
            "name": "lock_status",
            "description": "Inspect whether a lock or counting semaphore is free or held.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "lock_list",
            "description": "List currently held locks, optionally filtered by a prefix.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "lock_claim_any",
            "description": "Atomically scan 1..64 candidate lock names in order and acquire the first available one.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "names": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 64
                    },
                    "ttl_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 },
                    "metadata": { "type": "string" }
                },
                "required": ["names"]
            }
        }),
        json!({
            "name": "lock_handoff",
            "description": "Atomically hand off an active lock to the next worker or user with a fresh lease_id and incremented fencing token.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "lease_id": { "type": "string" },
                    "to_user": { "type": "string" },
                    "ttl_seconds": { "type": "integer", "minimum": 1, "maximum": 3600 },
                    "metadata": { "type": "string" }
                },
                "required": ["name", "lease_id"]
            }
        }),
    ]
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

async fn call_tool(name: &str, args: &Value, client: &McpClient) -> Result<Value, String> {
    match name {
        "election_create" => {
            client
                .send_json(reqwest::Method::POST, "/elections", None, false)
                .await
        }
        "election_campaign" => {
            let eid = urlencoding::encode(required_str(args, "election_id")?).into_owned();
            let candidate_id = required_str(args, "candidate_id")?;
            let mut payload = json!({ "candidate_id": candidate_id });
            if let Some(ttl) = args.get("ttl_seconds").and_then(Value::as_u64) {
                payload["ttl_seconds"] = json!(ttl);
            }
            if let Some(meta) = args.get("metadata").and_then(Value::as_str) {
                payload["metadata"] = json!(meta);
            }
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/elections/{eid}/campaign"),
                    Some(payload),
                    false,
                )
                .await
        }
        "election_renew" => {
            let eid = urlencoding::encode(required_str(args, "election_id")?).into_owned();
            let leader_token = required_str(args, "leader_token")?;
            let mut payload = json!({ "leader_token": leader_token });
            if let Some(ttl) = args.get("ttl_seconds").and_then(Value::as_u64) {
                payload["ttl_seconds"] = json!(ttl);
            }
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/elections/{eid}/renew"),
                    Some(payload),
                    false,
                )
                .await
        }
        "election_resign" => {
            let eid = urlencoding::encode(required_str(args, "election_id")?).into_owned();
            let leader_token = required_str(args, "leader_token")?;
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/elections/{eid}/resign"),
                    Some(json!({ "leader_token": leader_token })),
                    false,
                )
                .await
        }
        "election_status" => {
            let eid = urlencoding::encode(required_str(args, "election_id")?).into_owned();
            client
                .send_json(
                    reqwest::Method::GET,
                    &format!("/elections/{eid}"),
                    None,
                    false,
                )
                .await
        }
        "lock_acquire" => {
            let lock_name = urlencoding::encode(required_str(args, "name")?).into_owned();
            let mut payload = json!({});
            if let Some(ttl) = args.get("ttl_seconds").and_then(Value::as_u64) {
                payload["ttl_seconds"] = json!(ttl);
            }
            if let Some(meta) = args.get("metadata").and_then(Value::as_str) {
                payload["metadata"] = json!(meta);
            }
            if let Some(mh) = args.get("max_holders").and_then(Value::as_u64) {
                payload["max_holders"] = json!(mh);
            }
            if let Some(delay) = args.get("lock_delay_seconds").and_then(Value::as_u64) {
                payload["lock_delay_seconds"] = json!(delay);
            }
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/locks/{lock_name}/acquire"),
                    Some(payload),
                    true,
                )
                .await
        }
        "lock_renew" => {
            let lock_name = urlencoding::encode(required_str(args, "name")?).into_owned();
            let lease_id = required_str(args, "lease_id")?;
            let mut payload = json!({ "lease_id": lease_id });
            if let Some(ttl) = args.get("ttl_seconds").and_then(Value::as_u64) {
                payload["ttl_seconds"] = json!(ttl);
            }
            if let Some(meta) = args.get("metadata").and_then(Value::as_str) {
                payload["metadata"] = json!(meta);
            }
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/locks/{lock_name}/renew"),
                    Some(payload),
                    true,
                )
                .await
        }
        "lock_release" => {
            let lock_name = urlencoding::encode(required_str(args, "name")?).into_owned();
            let lease_id = required_str(args, "lease_id")?;
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/locks/{lock_name}/release"),
                    Some(json!({ "lease_id": lease_id })),
                    true,
                )
                .await
        }
        "lock_status" => {
            let lock_name = urlencoding::encode(required_str(args, "name")?).into_owned();
            client
                .send_json(
                    reqwest::Method::GET,
                    &format!("/locks/{lock_name}"),
                    None,
                    true,
                )
                .await
        }
        "lock_list" => {
            let path = match args.get("prefix").and_then(Value::as_str) {
                Some(prefix) if !prefix.is_empty() => {
                    format!("/locks?prefix={}", urlencoding::encode(prefix))
                }
                _ => "/locks".to_string(),
            };
            client
                .send_json(reqwest::Method::GET, &path, None, true)
                .await
        }
        "lock_claim_any" => {
            let names = args
                .get("names")
                .and_then(Value::as_array)
                .ok_or_else(|| "missing required array argument 'names'".to_string())?;
            let mut payload = json!({ "names": names });
            if let Some(ttl) = args.get("ttl_seconds").and_then(Value::as_u64) {
                payload["ttl_seconds"] = json!(ttl);
            }
            if let Some(meta) = args.get("metadata").and_then(Value::as_str) {
                payload["metadata"] = json!(meta);
            }
            client
                .send_json(
                    reqwest::Method::POST,
                    "/locks/claim-any",
                    Some(payload),
                    true,
                )
                .await
        }
        "lock_handoff" => {
            let lock_name = urlencoding::encode(required_str(args, "name")?).into_owned();
            let lease_id = required_str(args, "lease_id")?;
            let mut payload = json!({ "lease_id": lease_id });
            if let Some(to_user) = args.get("to_user").and_then(Value::as_str) {
                payload["to_user"] = json!(to_user);
            }
            if let Some(ttl) = args.get("ttl_seconds").and_then(Value::as_u64) {
                payload["ttl_seconds"] = json!(ttl);
            }
            if let Some(meta) = args.get("metadata").and_then(Value::as_str) {
                payload["metadata"] = json!(meta);
            }
            client
                .send_json(
                    reqwest::Method::POST,
                    &format!("/locks/{lock_name}/handoff"),
                    Some(payload),
                    true,
                )
                .await
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

pub async fn handle_rpc_line(line: &str, client: &McpClient) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let req: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Some(rpc_err(Value::Null, -32700, "Parse error")),
    };
    let id = req.get("id").cloned();
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        return id.map(|req_id| rpc_err(req_id, -32600, "Invalid Request"));
    };

    // Notifications (no id) never return a JSON-RPC response.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let req_id = id.unwrap_or(Value::Null);
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let negotiated = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26"))
                .unwrap_or(PROTOCOL_VERSION);
            Some(rpc_ok(
                req_id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "octostore",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ))
        }
        "ping" => Some(rpc_ok(req_id, json!({}))),
        "tools/list" => Some(rpc_ok(req_id, json!({ "tools": mcp_tools_manifest() }))),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_err(req_id, -32602, "Missing tool name"));
            };
            let tool_args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(tool_name, &tool_args, client).await {
                Ok(value) => Some(rpc_ok(
                    req_id,
                    json!({
                        "content": [{ "type": "text", "text": value.to_string() }],
                        "isError": false
                    }),
                )),
                Err(err) => Some(rpc_ok(
                    req_id,
                    json!({
                        "content": [{ "type": "text", "text": err }],
                        "isError": true
                    }),
                )),
            }
        }
        _ => Some(rpc_err(req_id, -32601, "Method not found")),
    }
}

pub async fn run_mcp(args: McpArgs) -> i32 {
    let server = match resolve_server(args.server.as_deref(), false)
        .and_then(|s| validate_server(&s, true, args.allow_insecure_http))
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("octostore-mcp: {e}");
            return EXIT_USAGE;
        }
    };
    let token = read_token().ok();
    let client = match McpClient::new(server, token) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("octostore-mcp: {e}");
            return EXIT_SOFTWARE;
        }
    };

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(response) = handle_rpc_line(&line, &client).await {
            if let Ok(mut serialized) = serde_json::to_string(&response) {
                serialized.push('\n');
                if stdout.write_all(serialized.as_bytes()).await.is_err() {
                    break;
                }
                if stdout.flush().await.is_err() {
                    break;
                }
            }
        }
    }
    EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::AppState,
        auth::AuthService,
        config::Config,
        elections::{
            campaign, create_election, election_status, renew_leadership, resign_leadership,
        },
        locks::{
            acquire_lock, claim_any_lock, get_lock_status, handoff_lock, list_locks, release_lock,
            renew_lock, LockHandlers,
        },
        metrics::Metrics,
        rate_limit::{PublicElectionRateLimiter, PublicElectionWatchLimiter},
        sessions::SessionStore,
        store::{DbConn, LockStore},
        webhooks::WebhookStore,
    };
    use axum::{
        routing::{get, post},
        Router,
    };
    use std::sync::{Arc, Mutex};

    async fn spawn_mcp_test_server() -> (String, tokio::task::JoinHandle<()>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("mcp-test.db");
        let db: DbConn = Arc::new(Mutex::new(rusqlite::Connection::open(&db_path).unwrap()));
        let config = Config {
            bind_addr: "127.0.0.1:0".to_string(),
            database_url: db_path.to_string_lossy().to_string(),
            github_client_id: None,
            github_client_secret: None,
            github_redirect_uri: "http://127.0.0.1:3000/auth/github/callback".to_string(),
            oauth_api_base_url: None,
            oauth_dashboard_url: None,
            admin_key: None,
            admin_username: None,
            static_tokens: Some("agent-a:tok-a,agent-b:tok-b".to_string()),
            static_tokens_file: None,
            local_registration_enabled: false,
            public_elections_enabled: true,
            max_public_elections: 1_000,
            public_election_requests_per_minute: 600,
            public_election_watch_streams_global: 100,
            public_election_watch_streams_per_client: 8,
            public_election_watch_max_seconds: 300,
        };
        let auth_service = AuthService::new(config.clone(), db.clone()).unwrap();
        auth_service.seed_static_tokens().unwrap();
        let lock_store = LockStore::new(db.clone(), 0).unwrap();
        let session_store = SessionStore::new(db.clone()).unwrap();
        let webhook_store = WebhookStore::new(db).unwrap();
        let state = AppState {
            lock_handlers: LockHandlers::new(lock_store),
            auth_service,
            config,
            metrics: Metrics::new(),
            public_election_rate_limiter: PublicElectionRateLimiter::new(600),
            public_election_watch_limiter: PublicElectionWatchLimiter::new(100, 8),
            session_store,
            webhook_store,
            shutdown_rx: tokio::sync::watch::channel(false).1,
        };
        let router = Router::new()
            .route("/elections", post(create_election))
            .route("/elections/:id", get(election_status))
            .route("/elections/:id/campaign", post(campaign))
            .route("/elections/:id/renew", post(renew_leadership))
            .route("/elections/:id/resign", post(resign_leadership))
            .route("/locks/claim-any", post(claim_any_lock))
            .route("/locks/:name/acquire", post(acquire_lock))
            .route("/locks/:name/renew", post(renew_lock))
            .route("/locks/:name/handoff", post(handoff_lock))
            .route("/locks/:name/release", post(release_lock))
            .route("/locks/:name", get(get_lock_status))
            .route("/locks", get(list_locks))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (server, handle, dir)
    }

    fn parse_tool_result(resp: &Value) -> Value {
        assert_eq!(
            resp["result"]["isError"], false,
            "unexpected tool error: {resp}"
        );
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[tokio::test]
    async fn mcp_protocol_handshake_manifest_and_errors() {
        let client = McpClient::new("http://127.0.0.1:1".to_string(), None).unwrap();

        let init = handle_rpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            &client,
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "octostore");

        let ping = handle_rpc_line(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#, &client)
            .await
            .unwrap();
        assert_eq!(ping["id"], 2);
        assert!(ping["result"].is_object());

        let list = handle_rpc_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#, &client)
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 12);

        let unknown = handle_rpc_line(r#"{"jsonrpc":"2.0","id":4,"method":"nope"}"#, &client)
            .await
            .unwrap();
        assert_eq!(unknown["error"]["code"], -32601);

        let parse_err = handle_rpc_line("not json", &client).await.unwrap();
        assert_eq!(parse_err["error"]["code"], -32700);

        // Notifications return None.
        assert!(handle_rpc_line(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &client
        )
        .await
        .is_none());
    }

    #[tokio::test]
    async fn mcp_live_tools_cover_elections_semaphores_claim_any_and_handoff() {
        let (server, handle, _dir) = spawn_mcp_test_server().await;
        let client = McpClient::new(server, Some("tok-a".to_string())).unwrap();

        // Election lifecycle
        let created = parse_tool_result(
            &handle_rpc_line(
                r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"election_create","arguments":{}}}"#,
                &client,
            )
            .await
            .unwrap(),
        );
        let eid = created["election_id"].as_str().unwrap();

        let camped = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 11, "method": "tools/call",
                    "params": { "name": "election_campaign", "arguments": { "election_id": eid, "candidate_id": "mcp-1", "ttl_seconds": 15 } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(camped["status"], "leader");
        let leader_token = camped["leader_token"].as_str().unwrap();

        let estatus = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 12, "method": "tools/call",
                    "params": { "name": "election_status", "arguments": { "election_id": eid } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(estatus["status"], "leader");

        let resigned = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 13, "method": "tools/call",
                    "params": { "name": "election_resign", "arguments": { "election_id": eid, "leader_token": leader_token } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(resigned["status"], "vacant");

        // Counting semaphore (max_holders = 2)
        let slot1 = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 20, "method": "tools/call",
                    "params": { "name": "lock_acquire", "arguments": { "name": "pool/gpu", "ttl_seconds": 30, "max_holders": 2 } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(slot1["status"], "acquired");
        assert_eq!(slot1["max_holders"], 2);
        assert_eq!(slot1["active_holders"], 1);

        let slot2 = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 21, "method": "tools/call",
                    "params": { "name": "lock_acquire", "arguments": { "name": "pool/gpu", "ttl_seconds": 30, "max_holders": 2 } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(slot2["status"], "acquired");
        assert_eq!(slot2["active_holders"], 2);

        // Claim-any + handoff + release
        let claimed = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 30, "method": "tools/call",
                    "params": { "name": "lock_claim_any", "arguments": { "names": ["shard-1", "shard-2"], "ttl_seconds": 30, "metadata": "step-1" } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(claimed["status"], "claimed");
        assert_eq!(claimed["name"], "shard-1");
        let lease_id = claimed["lease_id"].as_str().unwrap();

        let handed = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 31, "method": "tools/call",
                    "params": { "name": "lock_handoff", "arguments": { "name": "shard-1", "lease_id": lease_id, "to_user": "agent-b", "metadata": "step-2" } }
                })
                .to_string(),
                &client,
            )
            .await
            .unwrap(),
        );
        assert_eq!(handed["name"], "shard-1");
        assert_eq!(handed["metadata"], "step-2");

        let client_b = McpClient::new(client.server.clone(), Some("tok-b".to_string())).unwrap();
        let released = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 32, "method": "tools/call",
                    "params": { "name": "lock_release", "arguments": { "name": "shard-1", "lease_id": handed["lease_id"].as_str().unwrap() } }
                })
                .to_string(),
                &client_b,
            )
            .await
            .unwrap(),
        );
        assert_eq!(released, Value::Null);

        let after_release = parse_tool_result(
            &handle_rpc_line(
                &json!({
                    "jsonrpc": "2.0", "id": 33, "method": "tools/call",
                    "params": { "name": "lock_status", "arguments": { "name": "shard-1" } }
                })
                .to_string(),
                &client_b,
            )
            .await
            .unwrap(),
        );
        assert_eq!(after_release["status"], "free");

        handle.abort();
        let _ = handle.await;
    }
}
