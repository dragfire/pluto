//! An MCP server over HTTP for tests, in threads of the test, that does what a
//! test tells it to. A connection carries one request.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    /// With names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let header = self.headers.iter().find(|(key, _)| key == name);
        header.map(|(_, value)| value.as_str())
    }

    pub fn message(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// The method of the JSON-RPC message.
    pub fn rpc(&self) -> Option<String> {
        self.message()["method"].as_str().map(str::to_string)
    }
}

/// The connection of one request, for the answer.
pub struct Wire {
    stream: TcpStream,
    stopped: Arc<AtomicBool>,
    hung_up: Arc<AtomicUsize>,
    stays_open: bool,
}

impl Wire {
    /// The response will not say that the connection ends, and it stays open
    /// until the client closes it or sends more, which gets no answer.
    pub fn keep_open(&mut self) {
        self.stays_open = true;
    }

    /// From now on [`Self::send`] fails if the client takes nothing for this long.
    pub fn give_up_after(&mut self, stall: Duration) {
        self.stream
            .set_write_timeout(Some(stall))
            .expect("a limit for writing");
    }

    /// A whole response.
    pub fn respond(&mut self, status: u16, headers: &[(&str, &str)], body: &str) {
        let length = body.len().to_string();
        let mut all = vec![("Content-Length", length.as_str())];
        all.extend_from_slice(headers);
        self.begin(status, &all);
        self.send(body.as_bytes());
    }

    /// The head of a response whose body ends with the connection.
    pub fn begin(&mut self, status: u16, headers: &[(&str, &str)]) {
        let mut head = format!("HTTP/1.1 {status} Test\r\n");
        if !self.stays_open {
            head.push_str("Connection: close\r\n");
        }
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        self.send(head.as_bytes());
    }

    pub fn begin_events(&mut self) {
        self.begin(200, &[("Content-Type", "text/event-stream")]);
    }

    pub fn event(&mut self, message: &Value) -> bool {
        self.send(format!("data: {message}\n\n").as_bytes())
    }

    /// Whether the client still takes it.
    pub fn send(&mut self, bytes: &[u8]) -> bool {
        self.stream.write_all(bytes).is_ok()
    }

    /// Sends `bytes` again and again, until the client hangs up.
    pub fn repeat(&mut self, bytes: &[u8], pause: Duration) {
        while !self.stopped.load(Ordering::Acquire) {
            if !self.send(bytes) {
                self.hung_up.fetch_add(1, Ordering::AcqRel);
                return;
            }
            std::thread::sleep(pause);
        }
    }

    /// Says nothing more, until the client hangs up.
    pub fn hold(&mut self) {
        while self.read_more() {}
        if !self.stopped.load(Ordering::Acquire) {
            self.hung_up.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Waits for the client to send something. `false` if it hung up instead,
    /// or the server ends.
    fn read_more(&mut self) -> bool {
        let timeout = Some(Duration::from_millis(20));
        if self.stream.set_read_timeout(timeout).is_err() {
            return false;
        }
        let mut ignored = [0; 1024];
        while !self.stopped.load(Ordering::Acquire) {
            match self.stream.read(&mut ignored) {
                Ok(0) => return false,
                Ok(_) => return true,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return false,
            }
        }
        false
    }
}

/// How the server answers when a test does not say something else.
#[derive(Debug, Clone, Copy, Default)]
pub struct Server {
    /// Gives out a session id.
    pub session: bool,
    /// Answers with a stream of events, not with JSON.
    pub streamed: bool,
}

pub const SESSION: &str = "session-1";

impl Server {
    pub fn reply(&self, request: &HttpRequest, wire: &mut Wire) {
        match request.method.as_str() {
            "DELETE" => return wire.respond(200, &[], ""),
            "POST" => {}
            _ => return wire.respond(405, &[], ""),
        }
        let message = request.message();
        let (Some(method), false) = (message["method"].as_str(), message["id"].is_null()) else {
            return wire.respond(202, &[], "");
        };
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "test", "version": "1" },
            }),
            "tools/list" => json!({
                "tools": [{ "name": "t", "inputSchema": { "type": "object" } }],
            }),
            "tools/call" => {
                json!({ "content": [{ "type": "text", "text": "called over HTTP" }] })
            }
            _ => json!({}),
        };
        let answer = json!({ "jsonrpc": "2.0", "id": message["id"], "result": result });
        let mut headers = Vec::new();
        if self.session && method == "initialize" {
            headers.push(("Mcp-Session-Id", SESSION));
        }
        self.answer(&answer, &headers, wire);
    }

    pub fn answer(&self, answer: &Value, headers: &[(&str, &str)], wire: &mut Wire) {
        let kind = if self.streamed {
            "text/event-stream"
        } else {
            "application/json"
        };
        let mut headers = headers.to_vec();
        headers.push(("Content-Type", kind));
        if self.streamed {
            wire.begin(200, &headers);
            wire.event(answer);
        } else {
            wire.respond(200, &headers, &answer.to_string());
        }
    }
}

type Requests = Arc<Mutex<Vec<HttpRequest>>>;
type Connections = Arc<Mutex<Vec<TcpStream>>>;
type Handler = dyn Fn(&HttpRequest, &mut Wire) + Send + Sync;

/// What the threads of one server share.
#[derive(Clone)]
struct Shared {
    handler: Arc<Handler>,
    requests: Requests,
    connections: Connections,
    hung_up: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
}

/// The thread that takes new connections, and owns the port.
struct Accepting {
    closing: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

/// A server on a port of its own, until it is dropped.
pub struct HttpFixture {
    address: SocketAddr,
    shared: Shared,
    accepting: Option<Accepting>,
}

impl HttpFixture {
    pub fn start(handler: impl Fn(&HttpRequest, &mut Wire) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port for the server");
        let address = listener.local_addr().expect("the port of the server");
        let shared = Shared {
            handler: Arc::new(handler),
            requests: Requests::default(),
            connections: Connections::default(),
            hung_up: Arc::default(),
            stopped: Arc::default(),
        };
        let accepting = Some(accept(listener, shared.clone()));
        Self {
            address,
            shared,
            accepting,
        }
    }

    /// Closes the port, so that connections are refused.
    pub fn go_away(&mut self) {
        let Some(accepting) = self.accepting.take() else {
            return;
        };
        accepting.closing.store(true, Ordering::Release);
        // Wakes the thread that waits for a connection.
        if TcpStream::connect(self.address).is_ok() {
            accepting.thread.join().ok();
        }
    }

    /// Takes connections on the same port again.
    pub fn come_back(&mut self) {
        let listener = TcpListener::bind(self.address).expect("the port of the server");
        self.accepting = Some(accept(listener, self.shared.clone()));
    }

    pub fn serving(server: Server) -> Self {
        Self::start(move |request, wire| server.reply(request, wire))
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.address)
    }

    /// The entry of `config.toml` for this server.
    pub fn entry(&self, key: &str, extra: &str) -> String {
        entry(key, &self.url(), extra)
    }

    pub fn requests(&self) -> Vec<HttpRequest> {
        locked(&self.shared.requests).clone()
    }

    /// The requests whose message has this method.
    pub fn received(&self, rpc: &str) -> Vec<HttpRequest> {
        let mut requests = self.requests();
        requests.retain(|request| request.rpc().as_deref() == Some(rpc));
        requests
    }

    /// The requests with this HTTP method.
    pub fn with_method(&self, method: &str) -> Vec<HttpRequest> {
        let mut requests = self.requests();
        requests.retain(|request| request.method == method);
        requests
    }

    /// How often the client closed a connection on which the server was still
    /// busy.
    pub fn hung_up(&self) -> usize {
        self.shared.hung_up.load(Ordering::Acquire)
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        for connection in locked(&self.shared.connections).drain(..) {
            connection.shutdown(Shutdown::Both).ok();
        }
        self.go_away();
    }
}

fn accept(listener: TcpListener, shared: Shared) -> Accepting {
    let closing = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&closing);
    let thread = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if seen.load(Ordering::Acquire) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let Ok(kept) = stream.try_clone() else {
                continue;
            };
            locked(&shared.connections).push(kept);
            let shared = shared.clone();
            let wire = Wire {
                stream,
                stopped: Arc::clone(&shared.stopped),
                hung_up: Arc::clone(&shared.hung_up),
                stays_open: false,
            };
            std::thread::spawn(move || serve(wire, &shared));
        }
    });
    Accepting { closing, thread }
}

fn serve(mut wire: Wire, shared: &Shared) {
    let Some(request) = read_request(&mut wire.stream) else {
        return;
    };
    locked(&shared.requests).push(request.clone());
    (shared.handler)(&request, &mut wire);
    if wire.stays_open {
        wire.read_more();
    }
    // The kept handle would hold the connection open.
    wire.stream.shutdown(Shutdown::Write).ok();
}

pub fn entry(key: &str, url: &str, extra: &str) -> String {
    format!("[mcp.servers.{key}]\ntransport = \"http\"\nurl = \"{url}\"\n{extra}\n")
}

fn locked<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let (head, mut body) = loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let body = bytes.split_off(end + 4);
            break (String::from_utf8(bytes).ok()?, body);
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
    };
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: Vec<_> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    while body.len() < length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(HttpRequest {
        method,
        path,
        headers,
        body: String::from_utf8(body).ok()?,
    })
}
