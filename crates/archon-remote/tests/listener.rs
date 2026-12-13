//! The remote listener on a real loopback port, driven by a raw HTTP/1.1
//! client and a WebSocket client, with a fake archond behind it.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archon_core::error::ArchonError;
use archon_core::id::QueueItemId;
use archon_core::protocol::graph::TaskEdgeKind;
use archon_core::protocol::{
    Change, ChangeSubject, DeviceRole, EnqueueNotice, MIN_WEB_PROTOCOL_VERSION, PROTOCOL_VERSION,
    QueueStateKind, Reply, Request, ServerFrame, TaskEdge, TaskGraph, WelcomeDevice,
    client_feature, feature,
};
use archon_core::remote::{RemoteChange, RemoteConfig};
use archon_remote::{Backend, ChangeSubscription, FeedSubscription, Remote};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

type Socket = tokio_tungstenite::WebSocketStream<TcpStream>;

/// Answers `ok` to everything and remembers what it was asked.
#[derive(Default)]
struct FakeArchond {
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl Backend for FakeArchond {
    async fn handle(&self, device: &WelcomeDevice, request: Request) -> Result<Reply, ArchonError> {
        assert!(
            archon_remote::allow::allowed(device.role, &request),
            "{request:?}"
        );
        assert!(
            device.id.starts_with("dev_"),
            "the listener names the device"
        );
        let name = archon_remote::allow::command_name(&request);
        self.asked.lock().unwrap().push(name);
        match request {
            Request::TaskGraph { .. } => Ok(Reply::TaskGraph(Box::new(onto_graph()))),
            Request::Enqueue(request) => Ok(advised_enqueue(request)),
            _ => Ok(Reply::Ok),
        }
    }

    fn features(&self) -> Vec<&'static str> {
        vec![feature::CHANGES, feature::ENQUEUE_ADVICE]
    }

    async fn feed(&self, subscription: FeedSubscription, frames: mpsc::Sender<ServerFrame>) {
        let subscribed = ServerFrame::Reply {
            id: subscription.request,
            result: Ok(Reply::Subscribed {
                id: subscription.id,
                last_seq: 0,
            }),
        };
        let _ = frames.send(subscribed).await;
    }

    /// Opens, then ends at once, as a lagging or refused stream does; after
    /// [`STREAMED_AFTER`] it first sends [`two_changes`].
    async fn changes(&self, subscription: ChangeSubscription, frames: mpsc::Sender<ServerFrame>) {
        let subscribed = ServerFrame::Reply {
            id: subscription.request,
            result: Ok(Reply::Subscribed {
                id: subscription.id,
                last_seq: 0,
            }),
        };
        let _ = frames.send(subscribed).await;
        if subscription.after != Some(STREAMED_AFTER) {
            return;
        }
        for change in two_changes() {
            let frame = ServerFrame::Change {
                sub: subscription.id,
                change,
            };
            let _ = frames.send(frame).await;
        }
    }
}

/// The cursor after which [`FakeArchond`] streams [`two_changes`].
const STREAMED_AFTER: u64 = 41;

fn two_changes() -> [Change; 2] {
    let at = archon_core::now();
    let item = |seq| Change {
        seq,
        at,
        subject: ChangeSubject::Item {
            item: QueueItemId::new(),
            state: QueueStateKind::Queued,
            stage: None,
            waiting_reason: None,
        },
    };
    [item(STREAMED_AFTER + 1), item(STREAMED_AFTER + 2)]
}

fn onto_graph() -> TaskGraph {
    let edge = |kind| TaskEdge {
        from: QueueItemId::new(),
        to: QueueItemId::new(),
        kind,
        satisfied: true,
    };
    TaskGraph {
        nodes: Vec::new(),
        edges: vec![edge(TaskEdgeKind::DependsOn), edge(TaskEdgeKind::Onto)],
        initiatives: Vec::new(),
        as_of: 1,
        truncated: false,
    }
}

fn advised_enqueue(request: archon_core::protocol::EnqueueRequest) -> Reply {
    let at = archon_core::now();
    let item = serde_json::from_value(serde_json::json!({
        "id": QueueItemId::new(), "pipeline": "direct", "title": request.title,
        "brief": request.brief, "priority": request.priority, "dependencies": [], "tags": [],
        "model_plan": {}, "state": {"state": "queued"}, "created_at": at, "updated_at": at,
        "budget_usd": request.budget_usd,
    }))
    .unwrap();
    Reply::EnqueueAdvised {
        item,
        notices: vec![EnqueueNotice::DirectRisk],
        budgets_off: request.budget_usd.is_some(),
    }
}

struct Listener {
    dir: tempfile::TempDir,
    remote: Remote,
    backend: Arc<FakeArchond>,
    port: u16,
    /// The origin the app is opened at; loopback unless mounted.
    opened_at: Option<String>,
}

/// The origin the Aether listener that mounts archond is reached at.
const AETHER: &str = "https://box.ts.net";

impl Listener {
    async fn start() -> Self {
        Self::start_with(RemoteConfig::default(), None).await
    }

    /// Served under `/archon` by an Aether listener at [`AETHER`].
    async fn mounted() -> Self {
        let config = RemoteConfig {
            mounted_at: Some("/archon".into()),
            trusted_origins: vec![AETHER.into()],
            ..RemoteConfig::default()
        };
        Self::start_with(config, Some(AETHER.into())).await
    }

    async fn start_with(config: RemoteConfig, opened_at: Option<String>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = RemoteConfig {
            address: "127.0.0.1:0".into(),
            ..config
        };
        let remote = Remote::open(config, dir.path(), "9.9.9").unwrap();
        let backend = Arc::new(FakeArchond::default());
        remote.attach(backend.clone());
        let view = remote.configure(enable(true)).await.unwrap();
        let listening = view.listening.expect("the listener opened");
        let port = listening.rsplit_once(':').unwrap().1.parse().unwrap();
        Self {
            dir,
            remote,
            backend,
            port,
            opened_at,
        }
    }

    fn origin(&self) -> String {
        self.opened_at
            .clone()
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", self.port))
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// POST a claim from the app's own origin.
    async fn claim(&self, code: &str) -> Response {
        let body = serde_json::json!({"code": code, "device_name": "Test phone"}).to_string();
        let origin = self.origin();
        let headers = [
            ("Origin", origin.as_str()),
            ("Content-Type", "application/json"),
            ("Sec-Fetch-Site", "same-origin"),
        ];
        self.request("POST", "/api/pair/claim", &headers, &body)
            .await
    }

    /// Pair an operator device and return its `archon_device=…` cookie.
    async fn pair(&self) -> String {
        self.pair_as(DeviceRole::Operator).await
    }

    async fn pair_as(&self, role: DeviceRole) -> String {
        let code = self.remote.pair(role).unwrap().code;
        let response = self.claim(&code).await;
        assert_eq!(response.status, 200, "{}", response.body);
        let set = response.header("set-cookie").expect("a credential is set");
        assert!(
            set.contains("HttpOnly") && set.contains("SameSite=Strict"),
            "{set}"
        );
        set.split(';').next().unwrap().to_owned()
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Response {
        let host = self.host();
        let mut all = vec![("Host", host.as_str())];
        all.extend_from_slice(headers);
        raw(self.port, method, path, &all, body).await
    }

    async fn socket(&self, cookie: &str) -> Socket {
        self.socket_declaring(cookie, &[]).await
    }

    /// A welcomed socket whose hello declared `features`.
    async fn socket_declaring(&self, cookie: &str, features: &[&str]) -> Socket {
        let mut socket = self.upgrade(cookie).await;
        let mut greeting = hello(PROTOCOL_VERSION);
        greeting["features"] = serde_json::json!(features);
        let welcome = exchange(&mut socket, greeting).await;
        assert_eq!(welcome["result"]["Ok"]["reply"], "welcome", "{welcome}");
        socket
    }

    /// An upgraded socket that has not said hello yet.
    async fn upgrade(&self, cookie: &str) -> Socket {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let mut request = format!("ws://{}/ws", self.host())
            .into_client_request()
            .unwrap();
        let headers = request.headers_mut();
        headers.insert("Origin", self.origin().parse().unwrap());
        headers.insert("Cookie", cookie.parse().unwrap());
        headers.insert("Sec-WebSocket-Protocol", "archon".parse().unwrap());
        let (socket, _) = tokio_tungstenite::client_async(request, stream)
            .await
            .expect("the upgrade is accepted");
        socket
    }
}

fn hello(protocol_version: u32) -> serde_json::Value {
    serde_json::json!({
        "req": 1, "cmd": "hello", "protocol_version": protocol_version,
        "client": "archon-web", "client_version": "test",
    })
}

fn enable(on: bool) -> RemoteChange {
    RemoteChange {
        enabled: Some(on),
        ..RemoteChange::default()
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP/1.1 request on its own connection, read to the end.
async fn raw(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut bytes))
        .await
        .expect("the response arrives")
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("a complete response");
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Response {
        status,
        headers,
        body: body.to_owned(),
    }
}

async fn exchange(socket: &mut Socket, frame: serde_json::Value) -> serde_json::Value {
    socket.send(Message::text(frame.to_string())).await.unwrap();
    next_frame(socket).await
}

async fn next_frame(socket: &mut Socket) -> serde_json::Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("a frame arrives")
            .expect("the socket is open")
            .unwrap();
        if let Message::Text(text) = message {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

/// The close code the server ends the session with.
async fn close_code(socket: &mut Socket) -> u16 {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("the session closes")
            .expect("a close frame comes first")
            .unwrap();
        if let Message::Close(frame) = message {
            return frame.map(|f| u16::from(f.code)).unwrap_or(0);
        }
    }
}

/// The whole policy, pinned: no looser than 1.4.12's, which sent `base-uri 'none'`.
const PINNED_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    img-src 'self' data:; font-src 'self'; manifest-src 'self'; worker-src 'self'; \
    connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[tokio::test]
async fn the_app_csp_is_pinned_direct_and_mounted() {
    let direct = Listener::start().await;
    let page = direct.request("GET", "/", &[], "").await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.header("content-security-policy"), Some(PINNED_CSP));
    let mounted = Listener::mounted().await;
    for path in ["/", "/pair"] {
        let page = mounted
            .request("GET", path, &[("Origin", AETHER)], "")
            .await;
        assert_eq!(page.status, 200, "{path}: {}", page.body);
        assert_eq!(
            page.header("content-security-policy"),
            Some(PINNED_CSP),
            "{path}"
        );
    }
}

#[tokio::test]
async fn health_and_the_app_are_served_with_security_headers_to_known_hosts_only() {
    let listener = Listener::start().await;
    let health = listener.request("GET", "/api/health", &[], "").await;
    assert_eq!(health.status, 200, "{}", health.body);
    assert!(health.body.contains("\"status\":\"ok\""), "{}", health.body);
    let csp = health.header("content-security-policy").unwrap_or_default();
    assert!(
        csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"),
        "{csp}"
    );
    assert!(csp.contains("script-src 'self'"), "{csp}");
    assert_eq!(health.header("x-frame-options"), Some("DENY"));
    let app = listener.request("GET", "/", &[], "").await;
    assert_eq!(app.status, 200);
    assert!(
        app.header("content-type")
            .unwrap_or_default()
            .starts_with("text/html")
    );
    let missing_file = listener.request("GET", "/missing.js", &[], "").await;
    assert_eq!(missing_file.status, 404, "{}", missing_file.body);
    let rebound = raw(
        listener.port,
        "GET",
        "/api/health",
        &[("Host", "evil.example")],
        "",
    )
    .await;
    assert_eq!(rebound.status, 403, "a DNS-rebound Host is refused");
    let missing = listener.request("GET", "/api/nothing", &[], "").await;
    assert_eq!(missing.status, 404);
    let traversal = listener.request("GET", "/../remote.json", &[], "").await;
    assert_eq!(traversal.status, 400);
}

#[tokio::test]
async fn a_code_pairs_one_device_once_and_cross_site_claims_are_refused() {
    let listener = Listener::start().await;
    let closed = listener.claim("ABCD-EFGH").await;
    assert!(
        closed.status >= 400,
        "no pairing is open: {}",
        closed.status
    );
    let code = listener.remote.pair(DeviceRole::Operator).unwrap().code;
    let cross = listener
        .request(
            "POST",
            "/api/pair/claim",
            &[
                ("Origin", "https://evil.example"),
                ("Content-Type", "application/json"),
            ],
            &serde_json::json!({"code": code, "device_name": "x"}).to_string(),
        )
        .await;
    assert_eq!(cross.status, 403, "{}", cross.body);
    let origin = listener.origin();
    let form = listener
        .request(
            "POST",
            "/api/pair/claim",
            &[("Origin", origin.as_str()), ("Content-Type", "text/plain")],
            "code=x",
        )
        .await;
    assert_eq!(form.status, 415, "a simple cross-site form body is refused");
    let paired = listener.claim(&code.to_lowercase()).await;
    assert_eq!(paired.status, 200, "{}", paired.body);
    assert!(
        paired.body.contains("\"name\":\"Test phone\""),
        "{}",
        paired.body
    );
    let again = listener.claim(&code).await;
    assert!(again.status >= 400, "a code works once");
    assert!(!again.body.contains(&code), "the code is never echoed");
    assert_eq!(listener.remote.view().devices.len(), 1);
}

#[tokio::test]
async fn guesses_are_rate_limited_and_the_store_is_private() {
    let listener = Listener::start().await;
    let code = listener.remote.pair(DeviceRole::Operator).unwrap().code;
    let wrong = if code.starts_with('Z') {
        "YYYY-YYYY"
    } else {
        "ZZZZ-ZZZZ"
    };
    for _ in 0..3 {
        let refused = listener.claim(wrong).await;
        assert_eq!(refused.status, 403, "{}", refused.body);
    }
    let limited = listener.claim(&code).await;
    assert_eq!(limited.status, 429, "{}", limited.body);
    assert!(limited.header("retry-after").is_some());
    listener.remote.configure(enable(true)).await.unwrap();
    let path = listener.dir.path().join("remote.json");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn a_session_needs_the_cookie_and_a_forged_one_is_cleared() {
    let listener = Listener::start().await;
    let anonymous = listener.request("GET", "/api/session", &[], "").await;
    assert_eq!(anonymous.status, 401);
    let cookie = listener.pair().await;
    let session = listener
        .request("GET", "/api/session", &[("Cookie", &cookie)], "")
        .await;
    assert_eq!(session.status, 200, "{}", session.body);
    assert!(session.body.contains("Test phone"), "{}", session.body);
    let (id, _) = cookie.split_once('.').unwrap();
    let forged = format!("{id}.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    let refused = listener
        .request("GET", "/api/session", &[("Cookie", &forged)], "")
        .await;
    assert_eq!(refused.status, 401);
    let cleared = refused.header("set-cookie").unwrap_or_default();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    let stored = std::fs::read_to_string(listener.dir.path().join("remote.json")).unwrap();
    assert!(
        !stored.contains(cookie.split_once('.').unwrap().1),
        "only a hash is stored"
    );
}

#[tokio::test]
async fn the_web_app_accepts_23_through_30_and_reports_the_range_on_refusal() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    for (version, features) in [
        (23, serde_json::json!([])),
        (24, serde_json::json!(["changes", "enqueue_advice"])),
        (25, serde_json::json!(["changes", "enqueue_advice"])),
        (26, serde_json::json!(["changes", "enqueue_advice"])),
        (27, serde_json::json!(["changes", "enqueue_advice"])),
        (28, serde_json::json!(["changes", "enqueue_advice"])),
        (29, serde_json::json!(["changes", "enqueue_advice"])),
        (30, serde_json::json!(["changes", "enqueue_advice"])),
    ] {
        let mut socket = listener.upgrade(&cookie).await;
        let welcome = exchange(&mut socket, hello(version)).await;
        let data = &welcome["result"]["Ok"]["data"];
        assert_eq!(data["protocol_version"], version, "{welcome}");
        assert_eq!(data["min_protocol_version"], MIN_WEB_PROTOCOL_VERSION);
        assert_eq!(data["features"], features, "{welcome}");
        let named = data.get("device").is_some();
        assert_eq!(
            named,
            version >= 24,
            "only 24 and later know devices: {welcome}"
        );
    }
    let mut socket = listener.upgrade(&cookie).await;
    let refusal = exchange(&mut socket, hello(PROTOCOL_VERSION + 1)).await;
    let error = &refusal["result"]["Err"];
    assert_eq!(error["code"], "incompatible", "{refusal}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("accepts 23 to 30"), "{message}");
    assert_eq!(close_code(&mut socket).await, 1008);
}

#[tokio::test]
async fn the_socket_carries_allowed_requests_and_refuses_the_rest() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let mut socket = listener.socket(&cookie).await;
    let listed = exchange(
        &mut socket,
        serde_json::json!({"req": 2, "cmd": "repo_list"}),
    )
    .await;
    assert_eq!(listed["id"], 2);
    assert_eq!(listed["result"]["Ok"]["reply"], "ok", "{listed}");
    let refused = exchange(
        &mut socket,
        serde_json::json!({"req": 3, "cmd": "shutdown"}),
    )
    .await;
    assert_eq!(refused["id"], 3);
    assert_eq!(refused["result"]["Err"]["code"], "forbidden", "{refused}");
    let message = refused["result"]["Err"]["message"].as_str().unwrap();
    assert!(message.contains("host administration"), "{message}");
    let merge =
        serde_json::json!({"req": 4, "cmd": "merge_item", "item": "qi_01M621D9ZBJPTMDTV26KKQNBE1"});
    assert_eq!(outcome(&mut socket, merge).await, "ok");
    let feed = exchange(
        &mut socket,
        serde_json::json!({"req": 5, "cmd": "subscribe_feed", "after": null, "verbose": false}),
    )
    .await;
    assert_eq!(feed["result"]["Ok"]["reply"], "subscribed", "{feed}");
    assert_eq!(
        *listener.backend.asked.lock().unwrap(),
        ["repo_list", "merge_item"]
    );
    assert_eq!(listener.remote.view().devices[0].sessions, 1);
}

#[tokio::test]
async fn an_upgrade_needs_the_cookie_the_origin_and_the_subprotocol() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let origin = listener.origin();
    let upgrade = |cookie: &'static str, origin: String, protocol: &'static str| {
        vec![
            ("Connection", "Upgrade".to_owned()),
            ("Upgrade", "websocket".to_owned()),
            ("Sec-WebSocket-Version", "13".to_owned()),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==".to_owned()),
            ("Sec-WebSocket-Protocol", protocol.to_owned()),
            ("Origin", origin),
            ("Cookie", cookie.to_owned()),
        ]
    };
    let cookie: &'static str = Box::leak(cookie.into_boxed_str());
    for (headers, status) in [
        (
            upgrade("archon_device=dev_x.y", origin.clone(), "archon"),
            401,
        ),
        (
            upgrade(cookie, "https://evil.example".into(), "archon"),
            403,
        ),
        (upgrade(cookie, origin.clone(), "chat"), 400),
    ] {
        let borrowed: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let response = listener.request("GET", "/ws", &borrowed, "").await;
        assert_eq!(response.status, status, "{headers:?}: {}", response.body);
    }
}

#[tokio::test]
async fn revoking_a_device_closes_its_session_at_once_and_disabling_closes_all() {
    let listener = Listener::start().await;
    let (phone, tablet) = (listener.pair().await, listener.pair().await);
    let mut phone_socket = listener.socket(&phone).await;
    let mut tablet_socket = listener.socket(&tablet).await;
    let phone_id = phone
        .trim_start_matches("archon_device=")
        .split_once('.')
        .unwrap()
        .0;
    let view = listener.remote.revoke(phone_id).unwrap();
    assert_eq!(view.devices.len(), 1);
    assert_eq!(close_code(&mut phone_socket).await, 4401);
    let session = listener
        .request("GET", "/api/session", &[("Cookie", &phone)], "")
        .await;
    assert_eq!(session.status, 401, "a revoked credential is refused");
    listener.remote.configure(enable(false)).await.unwrap();
    assert_eq!(close_code(&mut tablet_socket).await, 4403);
    let refused = TcpStream::connect(("127.0.0.1", listener.port)).await;
    assert!(refused.is_err(), "the port is closed once disabled");
    assert!(
        listener.remote.pair(DeviceRole::Operator).is_err(),
        "no pairing while off"
    );
}

#[tokio::test]
async fn withdrawing_an_allowed_origin_closes_open_sessions() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let origins = |add: &[&str], remove: &[&str]| RemoteChange {
        add_origins: add.iter().map(|o| (*o).to_owned()).collect(),
        remove_origins: remove.iter().map(|o| (*o).to_owned()).collect(),
        ..RemoteChange::default()
    };
    let change = origins(&["https://phone.example"], &["https://never.example"]);
    listener.remote.configure(change).await.unwrap();
    let mut socket = listener.socket(&cookie).await;
    let change = origins(&[], &["https://never.example"]);
    listener.remote.configure(change).await.unwrap();
    let alive = exchange(
        &mut socket,
        serde_json::json!({"req": 2, "cmd": "repo_list"}),
    )
    .await;
    assert!(
        alive["result"]["Ok"].is_object(),
        "nothing allowed was withdrawn: {alive}"
    );
    let view = listener
        .remote
        .configure(origins(&[], &["https://phone.example"]))
        .await
        .unwrap();
    assert!(view.public_origins.is_empty());
    assert_eq!(close_code(&mut socket).await, 4002);
}

/// Input the server never read must not reset the socket: a reset drops a
/// close frame still queued in the kernel, and the device never sees the code.
#[tokio::test]
async fn a_session_closed_with_unread_input_ends_without_a_reset() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let mut socket = listener.socket(&cookie).await;
    socket
        .send(Message::Ping(Default::default()))
        .await
        .unwrap();
    let id = cookie
        .trim_start_matches("archon_device=")
        .split_once('.')
        .unwrap()
        .0;
    listener.remote.revoke(id).unwrap();
    assert_eq!(close_code(&mut socket).await, 4401);
    let after = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("the server ends the connection");
    assert!(after.is_none(), "the close handshake completes: {after:?}");
}

#[tokio::test]
async fn a_revoke_lands_while_the_device_floods_requests_it_does_not_read() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let mut socket = listener.socket(&cookie).await;
    for req in 2..1_000 {
        let frame = serde_json::json!({"req": req, "cmd": "repo_list"});
        socket.send(Message::text(frame.to_string())).await.unwrap();
    }
    let id = cookie
        .trim_start_matches("archon_device=")
        .split_once('.')
        .unwrap()
        .0;
    listener.remote.revoke(id).unwrap();
    assert_eq!(close_code(&mut socket).await, 4401);
    assert!(listener.remote.view().devices.is_empty());
}

/// What the device's own socket answers to `frame`: `ok` or an error code.
async fn outcome(socket: &mut Socket, frame: serde_json::Value) -> String {
    let answer = exchange(socket, frame).await;
    match answer["result"].get("Ok") {
        Some(ok) => ok["reply"].as_str().unwrap().to_owned(),
        None => answer["result"]["Err"]["code"].as_str().unwrap().to_owned(),
    }
}

#[tokio::test]
async fn enqueue_advice_negotiates_without_changing_device_authority() {
    let listener = Listener::start().await;
    let operator = listener.pair().await;
    let observer = listener.pair_as(DeviceRole::Observer).await;
    for (cookie, version, declares_advice, expected) in [
        (&operator, 23, false, "item_budgets_off"),
        (&operator, 24, false, "item_budgets_off"),
        (&operator, 24, true, "enqueue_advised"),
        (&operator, 25, true, "enqueue_advised"),
        (&operator, 26, true, "enqueue_advised"),
        (&observer, 26, true, "forbidden"),
    ] {
        let mut socket = listener.upgrade(cookie).await;
        let mut greeting = hello(version);
        if declares_advice {
            greeting["features"] = serde_json::json!([client_feature::ENQUEUE_ADVICE]);
        }
        let welcome = exchange(&mut socket, greeting).await;
        assert_eq!(welcome["result"]["Ok"]["data"]["protocol_version"], version);
        let frame = serde_json::json!({
            "req": 2, "cmd": "enqueue", "title": "Update storage", "brief": "Migrate records",
            "budget_usd": 3.0,
        });
        assert_eq!(outcome(&mut socket, frame).await, expected);
    }
    assert_eq!(*listener.backend.asked.lock().unwrap(), ["enqueue"; 5]);
}

#[tokio::test]
async fn an_observer_reads_and_is_refused_every_change() {
    let listener = Listener::start().await;
    let cookie = listener.pair_as(DeviceRole::Observer).await;
    let session = listener
        .request("GET", "/api/session", &[("Cookie", cookie.as_str())], "")
        .await;
    assert!(
        session.body.contains("\"role\":\"observer\""),
        "{}",
        session.body
    );
    let mut socket = listener.upgrade(&cookie).await;
    let welcome = exchange(&mut socket, hello(PROTOCOL_VERSION)).await;
    let device = &welcome["result"]["Ok"]["data"]["device"];
    assert_eq!(device["role"], "observer", "{welcome}");
    assert_eq!(device["name"], "Test phone", "{welcome}");
    let read = serde_json::json!({"req": 2, "cmd": "repo_list"});
    assert_eq!(outcome(&mut socket, read).await, "ok");
    let changes = [
        serde_json::json!({"cmd": "say", "text": "hi"}),
        serde_json::json!({"cmd": "cancel_item", "item": "qi_01M621D9ZBJPTMDTV26KKQNBE1"}),
        serde_json::json!({"cmd": "pause", "scope": "global"}),
        serde_json::json!({"cmd": "answer", "question": "q_01M621D9ZBJPTMDTV26KKQNBE1", "text": "yes"}),
    ];
    for (n, mut change) in changes.into_iter().enumerate() {
        change["req"] = serde_json::json!(10 + n);
        let answer = exchange(&mut socket, change.clone()).await;
        let error = &answer["result"]["Err"];
        assert_eq!(error["code"], "forbidden", "{change}: {answer}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("This is an observer device: it can only read."),
            "{message}"
        );
    }
    assert_eq!(*listener.backend.asked.lock().unwrap(), ["repo_list"]);
    assert_eq!(listener.remote.view().devices[0].role, DeviceRole::Observer);
}

#[tokio::test]
async fn an_operator_device_sends_what_the_operator_does_from_the_tui() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let mut socket = listener.socket(&cookie).await;
    let requests = [
        serde_json::json!({"cmd": "pause", "scope": "global", "hard": true}),
        serde_json::json!({"cmd": "resume", "scope": "global", "hard": true}),
        serde_json::json!({"cmd": "set_directive", "text": "docs only", "expires_in_hours": null}),
        serde_json::json!({"cmd": "clear_directive", "directive": null}),
        serde_json::json!({"cmd": "operator_command", "text": "/archon pause --hard"}),
    ];
    for (n, mut request) in requests.into_iter().enumerate() {
        request["req"] = serde_json::json!(10 + n);
        assert_eq!(outcome(&mut socket, request).await, "ok");
    }
    assert_eq!(
        *listener.backend.asked.lock().unwrap(),
        [
            "pause",
            "resume",
            "set_directive",
            "clear_directive",
            "operator_command"
        ]
    );
}

#[tokio::test]
async fn mounted_the_cookie_is_scoped_to_the_mount_and_only_trusted_origins_are_accepted() {
    let listener = Listener::mounted().await;
    let urls = listener.remote.pair(DeviceRole::Operator).unwrap().urls;
    assert_eq!(urls, [format!("{AETHER}/archon/pair")]);
    let view = listener.remote.view();
    assert_eq!(view.mounted_at.as_deref(), Some("/archon"));
    assert_eq!(view.trusted_origins, [AETHER]);
    let code = listener.remote.pair(DeviceRole::Operator).unwrap().code;
    let body = serde_json::json!({"code": code, "device_name": "Phone"}).to_string();
    let loopback = format!("http://127.0.0.1:{}", listener.port);
    for refused in [loopback.as_str(), "https://evil.example"] {
        let headers = [("Origin", refused), ("Content-Type", "application/json")];
        let claim = listener
            .request("POST", "/api/pair/claim", &headers, &body)
            .await;
        assert_eq!(claim.status, 403, "{refused}: {}", claim.body);
        assert!(claim.body.contains("forbidden_origin"), "{}", claim.body);
    }
    let claim = listener.claim(&code).await;
    assert_eq!(claim.status, 200, "{}", claim.body);
    let set = claim.header("set-cookie").unwrap();
    assert!(
        set.contains("; Path=/archon;") && set.contains("Secure"),
        "{set}"
    );
    let cookie = set.split(';').next().unwrap().to_owned();
    let welcome_socket = listener.socket(&cookie).await;
    drop(welcome_socket);
    let public = raw(
        listener.port,
        "GET",
        "/api/health",
        &[("Host", "box.ts.net")],
        "",
    )
    .await;
    assert_eq!(public.status, 403, "the mount names this listener as Host");
    let forget_headers = [
        ("Origin", AETHER),
        ("Content-Type", "application/json"),
        ("Cookie", cookie.as_str()),
    ];
    let forgot = listener
        .request("POST", "/api/session/forget", &forget_headers, "{}")
        .await;
    assert_eq!(forgot.status, 200, "{}", forgot.body);
    let cleared = forgot.header("set-cookie").unwrap();
    assert!(
        cleared.contains("Path=/archon;") && cleared.contains("Max-Age=0"),
        "{cleared}"
    );
}

#[tokio::test]
async fn mounted_the_app_is_served_with_relative_urls_and_its_pair_page() {
    let listener = Listener::mounted().await;
    let headers = [("Origin", AETHER)];
    for path in ["/", "/pair"] {
        let page = listener.request("GET", path, &headers, "").await;
        assert_eq!(page.status, 200, "{path}: {}", page.body);
        assert!(!page.body.contains("<base"), "{}", page.body);
        assert!(
            page.body.contains("src=\"src/main.js\""),
            "assets are relative to the mount: {}",
            page.body
        );
        assert!(!page.body.contains("=\"/src/"), "{}", page.body);
    }
    let script = listener
        .request("GET", "/src/core/base.js", &headers, "")
        .await;
    assert_eq!(script.status, 200, "{}", script.body);
    assert!(script.body.contains("appBase"), "{}", script.body);
    let worker = listener.request("GET", "/sw.js", &headers, "").await;
    assert_eq!(worker.status, 200);
    assert!(worker.body.contains("${BASE}/api/"), "{}", worker.body);
}

#[tokio::test]
async fn mounted_an_upgrade_from_loopback_is_refused() {
    let listener = Listener::mounted().await;
    let cookie = listener.pair().await;
    let stream = TcpStream::connect(("127.0.0.1", listener.port))
        .await
        .unwrap();
    let mut request = format!("ws://{}/ws", listener.host())
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    let loopback = format!("http://127.0.0.1:{}", listener.port);
    headers.insert("Origin", loopback.parse().unwrap());
    headers.insert("Cookie", cookie.parse().unwrap());
    headers.insert("Sec-WebSocket-Protocol", "archon".parse().unwrap());
    let refused = tokio_tungstenite::client_async(request, stream).await;
    let Err(tokio_tungstenite::tungstenite::Error::Http(response)) = refused else {
        panic!("a loopback origin is refused while mounted: {refused:?}");
    };
    assert_eq!(response.status(), 403);
}

/// A change stream that ended gives its slot back, so a client that must
/// resubscribe (after a lag or a resync) always can; ids are never reused.
#[tokio::test]
async fn an_ended_change_subscription_frees_its_slot() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let mut socket = listener.socket(&cookie).await;
    let mut ids = Vec::new();
    for req in 2..10 {
        let frame = serde_json::json!({"req": req, "cmd": "subscribe_changes", "after": 0});
        let opened = exchange(&mut socket, frame).await;
        assert_eq!(opened["id"], req, "{opened}");
        assert_eq!(opened["result"]["Ok"]["reply"], "subscribed", "{opened}");
        ids.push(
            opened["result"]["Ok"]["data"]["id"]
                .as_u64()
                .expect("an id"),
        );
    }
    assert_eq!(
        ids,
        (1..=8).collect::<Vec<u64>>(),
        "fresh ids, past the limit of 4"
    );
}

/// A web tab of the last release, which declares no feature, is sent no
/// onto edge; this release's app is sent it. Both get the same changes.
#[tokio::test]
async fn a_session_sends_later_variants_only_to_a_hello_that_declares_them() {
    let listener = Listener::start().await;
    let cookie = listener.pair().await;
    let mut old = listener.socket(&cookie).await;
    let mut new = listener
        .socket_declaring(&cookie, &client_feature::ALL)
        .await;
    let subscribe =
        serde_json::json!({"req": 2, "cmd": "subscribe_changes", "after": STREAMED_AFTER});
    let opened = exchange(&mut old, subscribe.clone()).await;
    assert_eq!(opened["result"]["Ok"]["reply"], "subscribed", "{opened}");
    exchange(&mut new, subscribe).await;
    for seq in [STREAMED_AFTER + 1, STREAMED_AFTER + 2] {
        let (was, now) = (next_frame(&mut old).await, next_frame(&mut new).await);
        assert_eq!(was["frame"], "change", "{was}");
        assert_eq!(was["change"]["seq"], seq, "gapless: {was}");
        assert_eq!(
            (&was["change"]["seq"], &was["change"]["subject"]),
            (&now["change"]["seq"], &now["change"]["subject"]),
            "one stream for every client"
        );
    }
    let read = serde_json::json!({"req": 3, "cmd": "task_graph"});
    let kinds = |reply: &serde_json::Value| -> Vec<String> {
        let edges = reply["result"]["Ok"]["data"]["edges"]
            .as_array()
            .unwrap_or_else(|| panic!("edges: {reply}"));
        edges
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        kinds(&exchange(&mut old, read.clone()).await),
        ["depends_on"]
    );
    assert_eq!(
        kinds(&exchange(&mut new, read).await),
        ["depends_on", "onto"]
    );
}

#[tokio::test]
async fn mounted_all_embedded_files_load_on_concurrent_connections() {
    let listener = Listener::mounted().await;
    let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/assets.rs"));
    assert!(files.iter().any(|(route, _)| *route == "/index.html"));
    let host = listener.host();
    let statuses = tokio::time::timeout(Duration::from_secs(5), async {
        let sockets = futures_util::future::join_all(
            files
                .iter()
                .map(|_| TcpStream::connect(("127.0.0.1", listener.port))),
        )
        .await;
        let mut sockets: Vec<_> = sockets.into_iter().collect::<std::io::Result<_>>().unwrap();
        futures_util::future::join_all(sockets.iter_mut().zip(files).map(|(socket, (path, _))| {
            // Use the path and Host Aether forwards after stripping /archon.
            let head = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
            async move {
                socket.write_all(head.as_bytes()).await?;
                let mut status = [0; 12];
                socket.read_exact(&mut status).await?;
                Ok::<_, std::io::Error>(status)
            }
        }))
        .await
    })
    .await
    .expect("the asset burst completes");
    listener.remote.shutdown().await;

    let ok = statuses
        .iter()
        .filter(|status| matches!(status, Ok(line) if line == b"HTTP/1.1 200"))
        .count();
    let busy = statuses
        .iter()
        .filter(|status| matches!(status, Ok(line) if line == b"HTTP/1.1 503"))
        .count();
    assert_eq!(
        ok,
        files.len(),
        "{ok} HTTP 200, {busy} HTTP 503, {} other",
        files.len() - ok - busy
    );
}

#[tokio::test]
async fn a_connection_beyond_the_cap_is_answered_503_and_a_freed_slot_serves_again() {
    let config = RemoteConfig {
        max_connections: Some(2),
        ..RemoteConfig::default()
    };
    let listener = Listener::start_with(config, None).await;
    let host = listener.host();
    let held = [
        TcpStream::connect(("127.0.0.1", listener.port))
            .await
            .unwrap(),
        TcpStream::connect(("127.0.0.1", listener.port))
            .await
            .unwrap(),
    ];
    // The accept loop takes both slots before it reads the next connection.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let page = raw(listener.port, "GET", "/", &[("Host", host.as_str())], "").await;
    assert_eq!(page.status, 503, "{}", page.body);
    assert!(
        page.body.contains("Can\u{2019}t connect to Archon"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains("http-equiv=\"refresh\""),
        "the page retries without script: {}",
        page.body
    );
    let csp = page.header("content-security-policy").unwrap_or_default();
    assert!(csp.contains("default-src 'none'"), "{csp}");
    let api = raw(
        listener.port,
        "GET",
        "/api/health",
        &[("Host", host.as_str())],
        "",
    )
    .await;
    assert_eq!(api.status, 503, "{}", api.body);
    assert!(api.body.contains("\"code\":\"busy\""), "{}", api.body);
    drop(held);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let health = listener.request("GET", "/api/health", &[], "").await;
    assert_eq!(
        health.status, 200,
        "a freed slot serves again: {}",
        health.body
    );
}

#[tokio::test]
async fn an_idle_keep_alive_connection_gives_its_slot_back() {
    let config = RemoteConfig {
        max_connections: Some(1),
        ..RemoteConfig::default()
    };
    let listener = Listener::start_with(config, None).await;
    let mut idle = TcpStream::connect(("127.0.0.1", listener.port))
        .await
        .unwrap();
    let head = format!(
        "GET /api/health HTTP/1.1\r\nHost: {}\r\n\r\n",
        listener.host()
    );
    idle.write_all(head.as_bytes()).await.unwrap();
    let mut first = [0u8; 12];
    idle.read_exact(&mut first).await.unwrap();
    assert_eq!(
        &first, b"HTTP/1.1 200",
        "the kept-alive connection was served"
    );
    // Idle past the 3 s head timeout, the server closes it and frees the only slot.
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), idle.read_to_end(&mut rest))
        .await
        .expect("the server closes an idle keep-alive connection")
        .unwrap();
    let health = listener.request("GET", "/api/health", &[], "").await;
    assert_eq!(health.status, 200, "{}", health.body);
}

/// Mirrors of the listener's refusal limits and the busy page's backoff.
const MAX_REFUSALS: usize = 64;
const REFUSAL_HEAD_TIMEOUT: Duration = Duration::from_secs(2);
const REFUSAL_LIFETIME: Duration = Duration::from_secs(4);
const BUSY_BASES: [u64; 6] = [2, 4, 8, 16, 20, 20];

/// A connection that keeps its slot by requesting again before the idle
/// timeout; dropping it ends the task and frees the slot.
struct Held(tokio::task::JoinHandle<()>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn hold_slot(port: u16, host: String) -> Held {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let head = format!("GET /api/health HTTP/1.1\r\nHost: {host}\r\n\r\n");
    Held(tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            stream.write_all(head.as_bytes()).await.unwrap();
            let read = stream.read(&mut buf).await.unwrap();
            assert!(read > 0, "the held connection stays open");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }))
}

/// A one-slot listener whose only slot is held.
async fn saturated() -> (Listener, Held) {
    let config = RemoteConfig {
        max_connections: Some(1),
        ..RemoteConfig::default()
    };
    let listener = Listener::start_with(config, None).await;
    let held = hold_slot(listener.port, listener.host()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    (listener, held)
}

async fn open_idle(port: u16, count: usize) -> Vec<TcpStream> {
    let mut streams = Vec::with_capacity(count);
    for _ in 0..count {
        streams.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    streams
}

/// Everything the server sends until it closes, or `None` if it has not
/// closed within `within`. A reset counts as closed.
async fn read_until_closed(stream: &mut TcpStream, within: Duration) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    match tokio::time::timeout(within, stream.read_to_end(&mut bytes)).await {
        Ok(_) => Some(bytes),
        Err(_) => None,
    }
}

async fn status_of_new_connection(listener: &Listener) -> u16 {
    let host = listener.host();
    raw(listener.port, "GET", "/", &[("Host", host.as_str())], "")
        .await
        .status
}

#[tokio::test]
async fn refusals_beyond_the_ceiling_are_dropped_unanswered() {
    let (listener, _held) = saturated().await;
    let _refusals = open_idle(listener.port, MAX_REFUSALS).await;
    let mut extra = TcpStream::connect(("127.0.0.1", listener.port))
        .await
        .unwrap();
    let head = format!("GET / HTTP/1.1\r\nHost: {}\r\n\r\n", listener.host());
    let _ = extra.write_all(head.as_bytes()).await;
    let bytes = read_until_closed(&mut extra, Duration::from_millis(1500))
        .await
        .expect("a connection past the ceiling is closed at once");
    assert!(
        bytes.is_empty(),
        "dropped without a 503: {}",
        String::from_utf8_lossy(&bytes)
    );
}

#[tokio::test]
async fn an_idle_refused_connection_is_closed_after_the_head_timeout() {
    let (listener, _held) = saturated().await;
    let mut idle = TcpStream::connect(("127.0.0.1", listener.port))
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    let closed = read_until_closed(&mut idle, REFUSAL_HEAD_TIMEOUT + Duration::from_secs(2)).await;
    let elapsed = started.elapsed();
    assert!(closed.is_some(), "the server closes an idle refusal");
    assert!(
        elapsed >= REFUSAL_HEAD_TIMEOUT - Duration::from_millis(500),
        "not closed before its head timeout: {elapsed:?}"
    );
    assert!(elapsed < REFUSAL_LIFETIME, "closed in time: {elapsed:?}");
}

/// A refusal whose body never comes, and one whose head never ends, both
/// close and give their permits back. The lifetime itself, for an answer the
/// client never reads, is pinned by the listener's own unit test.
#[tokio::test]
async fn a_stalled_or_trickled_refusal_is_closed_and_gives_its_permit_back() {
    let (listener, _held) = saturated().await;
    let host = listener.host();
    let mut unread = TcpStream::connect(("127.0.0.1", listener.port))
        .await
        .unwrap();
    let promised = format!("POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 100\r\n\r\n");
    unread.write_all(promised.as_bytes()).await.unwrap();
    let mut trickle = TcpStream::connect(("127.0.0.1", listener.port))
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    while started.elapsed() < REFUSAL_LIFETIME + Duration::from_millis(500) {
        if trickle.write_all(b"X").await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let stalled = read_until_closed(&mut unread, Duration::from_millis(500)).await;
    assert!(stalled.is_some(), "the unread refusal was closed");
    let trickled = read_until_closed(&mut trickle, Duration::from_millis(500)).await;
    assert!(trickled.is_some(), "the trickled refusal was closed");
    assert_eq!(
        status_of_new_connection(&listener).await,
        503,
        "the permits came back"
    );
}

#[tokio::test]
async fn refusals_recover_after_the_idle_ones_expire_and_a_freed_slot_serves() {
    let (listener, held) = saturated().await;
    let idle = open_idle(listener.port, MAX_REFUSALS).await;
    tokio::time::sleep(REFUSAL_LIFETIME + Duration::from_millis(500)).await;
    assert_eq!(
        status_of_new_connection(&listener).await,
        503,
        "a refusal is answered again once the idle ones expired"
    );
    drop((idle, held));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(status_of_new_connection(&listener).await, 200);
}

/// The wait and the next URL from a page that refreshes itself.
fn refresh_of(page: &Response) -> Option<(u64, String)> {
    let marker = "http-equiv=\"refresh\" content=\"";
    let rest = &page.body[page.body.find(marker)? + marker.len()..];
    let (wait, rest) = rest.split_once("; url=")?;
    let url = rest.split_once('"')?.0;
    Some((wait.parse().unwrap(), url.to_owned()))
}

async fn busy_page_at(listener: &Listener, path: &str) -> Response {
    let host = listener.host();
    let page = raw(listener.port, "GET", path, &[("Host", host.as_str())], "").await;
    assert_eq!(page.status, 503, "{}", page.body);
    page
}

#[tokio::test]
async fn the_busy_page_backs_off_with_jitter_and_stops_at_its_cap() {
    let (listener, held) = saturated().await;
    let mut path = "/".to_owned();
    for (attempt, base) in BUSY_BASES.iter().enumerate() {
        let page = busy_page_at(&listener, &path).await;
        let (wait, next) = refresh_of(&page).expect("the page still retries");
        assert!(
            (*base..=base + base / 2).contains(&wait),
            "attempt {attempt}: {wait}s outside {base}s plus up to half"
        );
        assert_eq!(page.header("retry-after"), Some(wait.to_string().as_str()));
        assert_eq!(next, format!("./?busy={}", attempt + 1));
        path = format!("/{}", next.trim_start_matches("./"));
    }
    let last = busy_page_at(&listener, &path).await;
    assert!(refresh_of(&last).is_none(), "{}", last.body);
    assert!(!last.body.contains("http-equiv"), "{}", last.body);
    assert!(
        last.body.contains("<a href=\".\">Try again</a>"),
        "{}",
        last.body
    );
    let csp = last.header("content-security-policy").unwrap_or_default();
    assert!(!csp.contains("unsafe-inline"), "{csp}");
    drop(held);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(status_of_new_connection(&listener).await, 200);
    let counted = listener.request("GET", "/?busy=6", &[], "").await;
    assert_eq!(counted.status, 200, "the counter does not break the app");
}

#[tokio::test]
async fn the_busy_counter_is_read_defensively_and_the_wait_is_jittered() {
    let (listener, _held) = saturated().await;
    for hostile in [
        "/?busy=abc",
        "/?busy=-1",
        "/?busy=",
        "/?x=1&busy=99999999999999",
    ] {
        let page = busy_page_at(&listener, hostile).await;
        let next = refresh_of(&page).map(|(_, url)| url);
        let capped = next.is_none();
        let first = next.as_deref() == Some("./?busy=1");
        assert!(first || capped, "{hostile}: {}", page.body);
        assert!(!page.body.contains("abc"), "nothing user-given is echoed");
    }
    let mut waits = std::collections::BTreeSet::new();
    for _ in 0..24 {
        let page = busy_page_at(&listener, "/").await;
        waits.insert(refresh_of(&page).unwrap().0);
    }
    assert!(waits.len() > 1, "the first wait is jittered: {waits:?}");
    assert!(waits.iter().all(|w| (2..=3).contains(w)), "{waits:?}");
}
