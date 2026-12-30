// Loopback proxy between maki's Gemini requests and Antigravity.
//
// maki posts `/models/<id>:streamGenerateContent` with the bearer token, user
// agent, and project as headers. The proxy adds tool call ids, wraps the body
// in the Cloud Code Assist envelope, and strips the `response` wrapper from
// each streamed chunk.

use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tiny_http::{Header, Method, Response, Server};

const HOST: &str = "127.0.0.1";
const PORT: u16 = 51123;
const API_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse";
const MODEL_PREFIX: &str = "/models/";
const STREAM_SUFFIX: &str = ":streamGenerateContent";
const XHIGH_SUFFIX: &str = "-xhigh";
const XHIGH_THINKING_LEVEL: i64 = 100;
const STREAM_TIMEOUT_S: u64 = 600;
const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

// maki's google codec caps thinkingLevel at high, while Antigravity sends the
// proto enum value 100 for -xhigh models.
fn apply_xhigh(model: &str, request: &mut Value) {
    if !model.ends_with(XHIGH_SUFFIX) {
        return;
    }
    if let Some(level) = request
        .get_mut("generationConfig")
        .and_then(|c| c.get_mut("thinkingConfig"))
        .filter(|c| c.is_object())
        .and_then(|c| c.get_mut("thinkingLevel"))
    {
        *level = json!(XHIGH_THINKING_LEVEL);
    }
}

// Claude and GPT require ids on function calls and responses, which the Gemini
// format leaves out. An id comes from the call's position, so earlier turns
// stay byte-identical and keep their cache.
fn add_call_ids(contents: &mut [Value]) {
    let mut open_calls: Vec<(String, String)> = Vec::new();
    for (turn, content) in contents.iter_mut().enumerate() {
        let Some(parts) = content.get_mut("parts").and_then(|p| p.as_array_mut()) else {
            continue;
        };
        for (index, part) in parts.iter_mut().enumerate() {
            if let Some(call) = part.get_mut("functionCall") {
                let id = format!("call_{}_{}", turn, index);
                call.as_object_mut()
                    .unwrap()
                    .insert("id".into(), json!(id.clone()));
                if let Some(name) = call.get("name").and_then(|n| n.as_str()) {
                    open_calls.push((id, name.to_owned()));
                }
            } else if let Some(response) = part.get_mut("functionResponse") {
                let Some(name) = response
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if let Some(pos) = open_calls.iter().position(|(_, open)| *open == name) {
                    let (id, _) = open_calls.remove(pos);
                    response
                        .as_object_mut()
                        .unwrap()
                        .insert("id".into(), json!(id));
                }
            }
        }
    }
}

// Strips the `response` wrapper from one SSE line, passing everything else
// through unchanged.
fn unwrap(line: &[u8]) -> Vec<u8> {
    let Some(rest) = line.strip_prefix(b"data:") else {
        return line.to_vec();
    };
    let Ok(value) = serde_json::from_str::<Value>(std::str::from_utf8(rest).unwrap_or("\u{fffd}"))
    else {
        return line.to_vec();
    };
    let mut out = b"data: ".to_vec();
    out.extend(serde_json::to_vec(value.get("response").unwrap_or(&value)).unwrap());
    out.push(b'\n');
    out
}

fn error_body(message: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({ "error": { "message": message } })).unwrap()
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn respond_json(request: tiny_http::Request, status: u16, body: Vec<u8>) {
    let response = Response::from_data(body)
        .with_status_code(status)
        .with_header(header("content-type", JSON));
    let _ = request.respond(response);
}

fn request_header(request: &tiny_http::Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().to_owned())
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// A request id in the shape the official client sends:
// `agent/{conversation}/{millis}/{trajectory}/{step}`. The conversation and
// trajectory parts are stable for one conversation, because an id that changes
// on every request defeats the provider's prompt cache. The proxy sees no
// session id, so a conversation is identified by its model and first user
// turn: the same thing every turn of one conversation sends, and something
// two conversations rarely share.
fn request_id(model: &str, request: &Value) -> String {
    let first_turn = request
        .get("contents")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .map(|turn| turn.get("parts").unwrap_or(turn).to_string())
        .unwrap_or_default();
    let conversation = seeded_uuid(&format!("antigravity:conversation:{model}:{first_turn}"));
    let trajectory = seeded_uuid(&format!("antigravity:trajectory:{model}:{first_turn}:agent"));
    let steps = request
        .get("contents")
        .and_then(|c| c.as_array())
        .map_or(0, Vec::len)
        .saturating_mul(2)
        .saturating_sub(1)
        .max(1);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("agent/{conversation}/{millis}/{trajectory}/{steps}")
}

// A UUID-shaped id derived from a seed, the same bytes for the same seed
// across runs. FNV-1a is enough here: the id has to be stable and spread out,
// not secret. Set like a version 5 (SHA-1 namespaced) id, as the official
// client's are.
fn seeded_uuid(seed: &str) -> String {
    const PRIME: u64 = 0x100000001b3;
    let mut h = [0xcbf29ce484222325u64; 2];
    for (i, byte) in seed.bytes().enumerate() {
        h[i % 2] ^= u64::from(byte);
        h[i % 2] = h[i % 2].wrapping_mul(PRIME);
    }
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&h[0].to_be_bytes());
    bytes[8..].copy_from_slice(&h[1].to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].concat(),
        hex[4..6].concat(),
        hex[6..8].concat(),
        hex[8..10].concat(),
        hex[10..16].concat()
    )
}

fn handle(mut request: tiny_http::Request, client: &ureq::Agent) {
    if *request.method() != Method::Post {
        respond_json(request, 405, error_body("method not allowed"));
        return;
    }
    let path = request.url().split('?').next().unwrap_or("").to_owned();
    let Some(model) = path
        .strip_prefix(MODEL_PREFIX)
        .and_then(|rest| rest.strip_suffix(STREAM_SUFFIX))
        .map(percent_decode)
    else {
        respond_json(
            request,
            404,
            error_body(&format!("unsupported path {path}")),
        );
        return;
    };

    let mut raw = Vec::new();
    let length = request.body_length().unwrap_or(0);
    let _ = request
        .as_reader()
        .take(length as u64)
        .read_to_end(&mut raw);
    let Ok(mut body) = serde_json::from_slice::<Value>(&raw) else {
        respond_json(request, 400, error_body("request body is not JSON"));
        return;
    };

    apply_xhigh(&model, &mut body);
    if let Some(contents) = body.get_mut("contents").and_then(|c| c.as_array_mut()) {
        add_call_ids(contents);
    }

    let envelope = json!({
        "project": request_header(&request, "x-antigravity-project"),
        "model": model,
        "request": body,
        "userAgent": "antigravity",
        // No `requestType` on chat: the official client omits it, and sending
        // `agent` is answered with a 429 that is not a real rate limit.
        "requestId": request_id(&model, &body),
    });

    let api_url = std::env::var("ANTIGRAVITY_API_URL").unwrap_or_else(|_| API_URL.to_owned());
    let mut upstream_req = client
        .post(&api_url)
        .header(
            "authorization",
            request_header(&request, "authorization").unwrap_or_default(),
        )
        .header("content-type", JSON)
        .header(
            "user-agent",
            request_header(&request, "user-agent").unwrap_or_default(),
        );
    if let Some(track) = request_header(&request, "x-aicode-account-track") {
        upstream_req = upstream_req.header("x-aicode-account-track", track);
    }
    let upstream = upstream_req.send(serde_json::to_vec(&envelope).unwrap());

    let upstream = match upstream {
        Ok(response) => response,
        Err(err) => {
            respond_json(
                request,
                502,
                error_body(&format!("Antigravity unreachable: {err}")),
            );
            return;
        }
    };

    let status = upstream.status().as_u16();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(upstream.into_body().into_reader());
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(unwrap(line.as_bytes())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let stream = ChannelReader {
        rx,
        buffer: Vec::new(),
    };
    let response = Response::new(
        status.into(),
        vec![header("content-type", SSE)],
        stream,
        None,
        None,
    );
    let _ = request.respond(response);
}

// Presents an mpsc receiver as a blocking Read so tiny_http can stream the
// relayed SSE body straight through.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buffer: Vec<u8>,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.buffer.is_empty() {
            match self.rx.recv() {
                Ok(chunk) => self.buffer = chunk,
                Err(_) => return Ok(0),
            }
        }
        let len = self.buffer.len().min(out.len());
        out[..len].copy_from_slice(&self.buffer[..len]);
        self.buffer.drain(..len);
        Ok(len)
    }
}

fn main() {
    let client = ureq::Agent::config_builder()
        // The official clients send no `Accept` header, and ureq would add
        // `*/*` on its own. An empty value is how it is told not to.
        .accept("")
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(STREAM_TIMEOUT_S)))
        .build()
        .new_agent();
    // The port is fixed in normal use, and the plugin names it in `base_url`.
    // An override exists so a second copy can be exercised beside a live one.
    let port = std::env::var("ANTIGRAVITY_PROXY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(PORT);
    let server = match Server::http((HOST, port)) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("cannot listen on {HOST}:{port}: {err}");
            std::process::exit(1);
        }
    };
    for request in server.incoming_requests() {
        handle(request, &client);
    }
}
