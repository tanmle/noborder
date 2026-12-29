//! The MCP server AI agents on this machine connect to. It listens on the
//! loopback address only, and wants a token that is shown in Settings.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use base64::Engine;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use noborder_core::{parse_key_combo, screenshot_size, AgentAction, AgentPoint, AgentReply, MouseBtn, PeerId};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::coordinator::Coordinator;

const MAX_BODY: usize = 4 * 1024 * 1024;
/// Newest first: what we answer when a client asks for one we don't know.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Controls the computers connected through NoBorder. Start with list_machines. \
Take a screenshot before acting, and again after anything that changes the screen. Positions are pixels \
on the screenshot of that display. If a person starts using a machine, actions there fail for a while: \
wait, then take a new screenshot. Never try to work around a refusal.";

/// Runs until dropped.
pub struct McpServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl McpServer {
    pub async fn start(coord: &Arc<Coordinator>, port: u16) -> std::io::Result<Self> {
        let listener = match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => listener,
            Err(_) => TcpListener::bind(("127.0.0.1", 0)).await?,
        };
        let addr = listener.local_addr()?;
        let coord = Arc::downgrade(coord);
        let task = tokio::spawn(async move {
            // Dropped along with this task, which closes every connection.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                };
                while connections.try_join_next().is_some() {}
                let coord = coord.clone();
                connections.spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let coord = coord.clone();
                        async move { Ok::<_, Infallible>(respond(coord, request).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Ok(Self { addr, task })
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Reply = Response<Full<Bytes>>;

fn plain(status: StatusCode, text: &str) -> Reply {
    let mut reply = Response::new(Full::from(text.to_string()));
    *reply.status_mut() = status;
    reply
}

async fn respond(coord: Weak<Coordinator>, request: Request<Incoming>) -> Reply {
    let Some(coord) = coord.upgrade() else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "NoBorder is closing");
    };
    if let Err((status, why)) = check_caller(request.headers(), &coord.agent_token) {
        return plain(status, why);
    }
    if request.uri().path() != "/mcp" {
        return plain(StatusCode::NOT_FOUND, "The MCP endpoint is /mcp");
    }
    if request.method() != Method::POST {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "Use POST");
    }
    let Ok(body) = Limited::new(request.into_body(), MAX_BODY).collect().await else {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let answer = match serde_json::from_slice::<Value>(&body.to_bytes()) {
        Ok(message) => answer(&coord, message).await,
        Err(_) => Some(rpc_error(Value::Null, -32700, "Not valid JSON")),
    };
    let Some(answer) = answer else {
        return plain(StatusCode::ACCEPTED, "");
    };
    let mut reply = Response::new(Full::from(answer.to_string()));
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    reply
}

/// Any web page can send requests to this port, so a browser is never let in,
/// not even one that was tricked into thinking this is another site.
fn check_caller(headers: &HeaderMap, token: &str) -> Result<(), (StatusCode, &'static str)> {
    let text = |name| headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    let host = text(HOST).unwrap_or("").rsplit_once(':').map_or("", |(host, _)| host);
    if headers.contains_key(ORIGIN) || !matches!(host, "127.0.0.1" | "localhost") {
        return Err((StatusCode::FORBIDDEN, "Only local agents may connect"));
    }
    let given = text(AUTHORIZATION).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    // Takes the same time wherever the first difference is.
    let differs = given.bytes().zip(token.bytes()).fold(0, |acc, (a, b)| acc | (a ^ b));
    if given.len() != token.len() || token.is_empty() || differs != 0 {
        return Err((StatusCode::UNAUTHORIZED, "Wrong token. Copy the command from NoBorder's settings"));
    }
    Ok(())
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// `None` for notifications, which get no answer.
async fn answer(coord: &Arc<Coordinator>, message: Value) -> Option<Value> {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned();
    let (Some(method), Some(id)) = (method, id.clone()) else {
        let is_message = message.is_object() && (method.is_some() || message.get("result").is_some());
        return (!is_message).then(|| rpc_error(id.unwrap_or(Value::Null), -32600, "Not a JSON-RPC request"));
    };
    let params = message.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "noborder", "title": "NoBorder", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            // Failures go to the agent as text, so that it can react to them.
            match call_tool(coord, name, args).await {
                Ok(content) => json!({ "content": content }),
                Err(why) => json!({ "content": [{ "type": "text", "text": why }], "isError": true }),
            }
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tools() -> Value {
    let machine = json!({ "type": "string", "description": "Name or id from list_machines" });
    let display = json!({ "type": "integer", "minimum": 1, "default": 1, "description": "Display number from list_machines" });
    let pixel = |what: &str| json!({ "type": "number", "description": format!("{what}, in screenshot pixels") });
    let tool = |name: &str, description: &str, read_only: bool, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "annotations": { "readOnlyHint": read_only, "openWorldHint": false },
            "inputSchema": { "type": "object", "properties": properties, "required": required },
        })
    };
    json!([
        tool("list_machines", "Lists this computer and the ones connected to it, with their displays and whether agents may use them.", true, json!({}), &[]),
        tool("screenshot", "Shows what is on a display.", true,
            json!({ "machine": machine, "display": display }), &["machine"]),
        tool("move_pointer", "Moves the mouse pointer without clicking.", false,
            json!({ "machine": machine, "display": display, "x": pixel("Left to right"), "y": pixel("Top to bottom") }), &["machine", "x", "y"]),
        tool("click", "Clicks at a position.", false,
            json!({
                "machine": machine, "display": display, "x": pixel("Left to right"), "y": pixel("Top to bottom"),
                "button": { "type": "string", "enum": ["left", "right", "middle", "back", "forward"], "default": "left" },
                "count": { "type": "integer", "minimum": 1, "maximum": 3, "default": 1, "description": "2 for a double click" },
            }), &["machine", "x", "y"]),
        tool("drag", "Drags with the left button from one position to another on the same display.", false,
            json!({
                "machine": machine, "display": display,
                "from_x": pixel("Start, left to right"), "from_y": pixel("Start, top to bottom"),
                "to_x": pixel("End, left to right"), "to_y": pixel("End, top to bottom"),
            }), &["machine", "from_x", "from_y", "to_x", "to_y"]),
        tool("scroll", "Scrolls at a position, in mouse wheel steps.", false,
            json!({
                "machine": machine, "display": display, "x": pixel("Left to right"), "y": pixel("Top to bottom"),
                "down": { "type": "number", "default": 0, "description": "Steps down; negative scrolls up" },
                "right": { "type": "number", "default": 0, "description": "Steps right; negative scrolls left" },
            }), &["machine", "x", "y"]),
        tool("type_text", "Types text where the keyboard focus is, in any language. Line breaks press Enter.", false,
            json!({ "machine": machine, "text": { "type": "string" } }), &["machine", "text"]),
        tool("press_keys", "Presses a key or a shortcut.", false,
            json!({
                "machine": machine,
                "keys": { "type": "string", "description": "Such as Enter, ctrl+shift+t or cmd+space, as named on that machine" },
            }), &["machine", "keys"]),
        tool("read_clipboard", "Reads the text on a machine's clipboard.", true,
            json!({ "machine": machine }), &["machine"]),
        tool("write_clipboard", "Puts text on a machine's clipboard.", false,
            json!({ "machine": machine, "text": { "type": "string" } }), &["machine", "text"]),
        tool("send_file", "Copies a file from this computer to the Downloads/NoBorder folder of another one.", false,
            json!({ "machine": machine, "path": { "type": "string", "description": "Absolute path on this computer" } }), &["machine", "path"]),
    ])
}

fn first() -> u32 {
    1
}

#[derive(Deserialize)]
struct Target {
    machine: String,
    #[serde(default = "first")]
    display: u32,
}

#[derive(Deserialize)]
struct Position {
    x: f32,
    y: f32,
    #[serde(default)]
    button: Button,
    #[serde(default = "first")]
    count: u32,
    #[serde(default)]
    down: f32,
    #[serde(default)]
    right: f32,
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Button {
    #[default]
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Deserialize)]
struct DragPath {
    from_x: f32,
    from_y: f32,
    to_x: f32,
    to_y: f32,
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

#[derive(Deserialize)]
struct Keys {
    keys: String,
}

#[derive(Deserialize)]
struct FilePath {
    path: PathBuf,
}

fn read<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|e| format!("Wrong arguments: {e}"))
}

async fn call_tool(coord: &Arc<Coordinator>, name: &str, args: Value) -> Result<Value, String> {
    let text = |text: String| Ok(json!([{ "type": "text", "text": text }]));
    if name == "list_machines" {
        return text(describe_machines(coord));
    }
    if !tools().as_array().is_some_and(|tools| tools.iter().any(|t| t["name"] == name)) {
        return Err(format!("There is no tool called '{name}'"));
    }
    let target: Target = read(&args)?;
    let peer = find_machine(coord, &target.machine)?;
    let display = target.display.checked_sub(1).ok_or("Displays are counted from 1")?;
    let point = |x, y| AgentPoint { display, x, y };

    let action = match name {
        "screenshot" => AgentAction::Screenshot { display },
        "move_pointer" => {
            let p: Position = read(&args)?;
            AgentAction::MovePointer { to: point(p.x, p.y) }
        }
        "click" => {
            let p: Position = read(&args)?;
            let button = match p.button {
                Button::Left => MouseBtn::Left,
                Button::Right => MouseBtn::Right,
                Button::Middle => MouseBtn::Middle,
                Button::Back => MouseBtn::Back,
                Button::Forward => MouseBtn::Forward,
            };
            AgentAction::Click { at: point(p.x, p.y), button, count: p.count.clamp(1, 3) as u8 }
        }
        "drag" => {
            let p: DragPath = read(&args)?;
            AgentAction::Drag { from: point(p.from_x, p.from_y), to: point(p.to_x, p.to_y) }
        }
        "scroll" => {
            let p: Position = read(&args)?;
            AgentAction::Scroll { at: point(p.x, p.y), dx: p.right, dy: p.down }
        }
        "type_text" => AgentAction::TypeText { text: read::<Text>(&args)?.text },
        "press_keys" => AgentAction::PressKeys { keys: parse_key_combo(&read::<Keys>(&args)?.keys)? },
        "read_clipboard" => AgentAction::ReadClipboard,
        "write_clipboard" => AgentAction::WriteClipboard { text: read::<Text>(&args)?.text },
        _ => {
            let FilePath { path } = read(&args)?;
            if peer == coord.self_id {
                return Err("That file is already on this computer".into());
            }
            coord.check_agent_ready(peer)?;
            coord.send_file(peer, path).await.map_err(|e| e.to_string())?;
            return text("Sent to Downloads/NoBorder".into());
        }
    };
    match coord.ask_as_agent(peer, action).await? {
        AgentReply::Done => text("Done".into()),
        AgentReply::Clipboard { text: Some(copied) } => text(copied),
        AgentReply::Clipboard { text: None } => text("(There is no text on the clipboard)".into()),
        AgentReply::Screenshot { png, width, height } => Ok(json!([
            { "type": "image", "mimeType": "image/png", "data": base64::engine::general_purpose::STANDARD.encode(png) },
            { "type": "text", "text": format!("{width}x{height} pixels") },
        ])),
    }
}

fn describe_machines(coord: &Coordinator) -> String {
    let machines: Vec<Value> = coord
        .machines()
        .into_iter()
        .map(|node| {
            let ready = coord.check_agent_ready(node.peer_id);
            let displays: Vec<Value> = node
                .displays
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let (width, height) = screenshot_size(d);
                    json!({ "display": i + 1, "primary": d.is_primary, "screenshot_width": width, "screenshot_height": height })
                })
                .collect();
            json!({
                "name": coord.name_of(node.peer_id),
                "id": node.peer_id.0,
                "os": node.os,
                "this_computer": node.peer_id == coord.self_id,
                "usable_by_agents": ready.is_ok(),
                "why_not": ready.err(),
                "displays": displays,
            })
        })
        .collect();
    serde_json::to_string_pretty(&machines).unwrap_or_default()
}

fn find_machine(coord: &Coordinator, wanted: &str) -> Result<PeerId, String> {
    let matching: Vec<PeerId> = coord
        .machines()
        .iter()
        .map(|node| node.peer_id)
        .filter(|id| id.0.to_string() == wanted || coord.name_of(*id).eq_ignore_ascii_case(wanted.trim()))
        .collect();
    match matching[..] {
        [one] => Ok(one),
        [] => Err(format!("No connected machine is called '{wanted}'. Use list_machines")),
        _ => Err(format!("Several machines are called '{wanted}'. Use the id from list_machines")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_programs_with_the_token_get_in() {
        let check = |host: &str, origin: Option<&str>, auth: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(HOST, host.parse().unwrap());
            if let Some(origin) = origin {
                headers.insert(ORIGIN, origin.parse().unwrap());
            }
            if let Some(auth) = auth {
                headers.insert(AUTHORIZATION, auth.parse().unwrap());
            }
            check_caller(&headers, "secret").map_err(|(status, _)| status.as_u16())
        };
        assert_eq!(check("127.0.0.1:29484", None, Some("Bearer secret")), Ok(()));
        assert_eq!(check("localhost:29484", None, Some("Bearer secret")), Ok(()));
        for wrong in [None, Some("Bearer secre"), Some("Bearer secret2"), Some("Bearer Secret"), Some("secret")] {
            assert_eq!(check("127.0.0.1:29484", None, wrong), Err(401));
        }
        // A web page, directly or through DNS rebinding.
        assert_eq!(check("127.0.0.1:29484", Some("https://evil.example"), Some("Bearer secret")), Err(403));
        assert_eq!(check("evil.example:29484", None, Some("Bearer secret")), Err(403));
    }
}
