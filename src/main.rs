//! Records screenshots while you work, into an encrypted database that an agent can search over
//! MCP for as long as you allow it.

mod control;
mod db;
mod gallery;
mod mcp;
mod ocr;
mod recorder;
mod screencast;
mod tray;
mod update;
mod window;

use anyhow::{Context, Result, ensure};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use chrono::{DateTime, Local};
use db::Db;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

/// For how many minutes the recording can be paused, `None` until somebody resumes it
pub const PAUSES: [(&str, Option<u32>); 6] = [
    ("For 5 minutes", Some(5)),
    ("For 15 minutes", Some(15)),
    ("For 30 minutes", Some(30)),
    ("For 1 hour", Some(60)),
    ("For 4 hours", Some(240)),
    ("Until I resume it", None),
];

/// Asks the server for agents to listen where `App::is_exposed` now says, and to tell how that went.
type Move = oneshot::Sender<Result<()>>;

pub struct App {
    port: u16,
    moves: mpsc::Sender<Move>,
    /// Directory with everything that is stored
    data: PathBuf,
    // ponytail: one connection behind one lock, plenty for a single user. Add a read-only
    // connection if searches ever hold up recording.
    db: Mutex<Option<Db>>,
    /// Until then nothing is recorded, but the history stays unlocked. Unix time, `i64::MAX` for a
    /// pause without an end.
    paused_until: AtomicI64,
    /// Unix time, so that time spent suspended counts too.
    mcp_until: AtomicI64,
    /// The user looks at old screenshots until then. Without this, they would be recorded again
    /// and every search would find itself.
    viewing_until: AtomicI64,
    problems: Mutex<BTreeMap<String, String>>,
    updates: update::Updates,
}

impl App {
    fn new(port: u16, data: PathBuf, moves: mpsc::Sender<Move>) -> Self {
        App {
            port,
            moves,
            data,
            db: Mutex::default(),
            paused_until: AtomicI64::default(),
            mcp_until: AtomicI64::default(),
            viewing_until: AtomicI64::default(),
            problems: Mutex::default(),
            updates: update::Updates::default(),
        }
    }

    fn db_path(&self) -> PathBuf {
        self.data.join("history.db")
    }

    /// `None` while locked.
    pub fn with_db<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Option<Result<T>> {
        self.db.lock().unwrap().as_ref().map(f)
    }

    /// The only way the MCP tools reach the data.
    pub fn with_db_for_agent<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        ensure!(
            self.mcp_until.load(Relaxed) > now(),
            "Access to the work history is switched off. Ask the user to open Work History from the \
             application menu, enter the password and allow access for some minutes, then try again."
        );
        self.with_db(f).context("The work history is locked")?
    }

    pub fn mcp_off(&self) {
        self.mcp_until.store(0, Relaxed);
    }

    /// This has to be readable before the password is entered, so it is not one of the settings.
    fn exposed(&self) -> PathBuf {
        self.data.join("expose-agents")
    }

    /// Whether agents on other computers can connect
    pub fn is_exposed(&self) -> bool {
        self.exposed().exists()
    }

    /// Not for async code, because it waits for the server.
    pub fn expose(&self, on: bool) -> Result<()> {
        if on == self.is_exposed() {
            return Ok(());
        }
        if on {
            std::fs::write(self.exposed(), "")?;
        } else {
            std::fs::remove_file(self.exposed())?;
        }
        let (reply, moved) = oneshot::channel();
        self.moves.blocking_send(reply)?;
        moved.blocking_recv()?
    }

    /// Forgets the key, which also stops the recording.
    pub fn lock(&self) {
        self.mcp_off();
        let mut db = self.db.lock().unwrap();
        *db = None;
        // Entering the password starts the recording.
        self.resume();
    }

    /// Does nothing while locked.
    pub fn pause(&self, minutes: Option<u32>) {
        let until = minutes.map_or(i64::MAX, |minutes| now() + minutes as i64 * 60);
        self.with_db(|_| {
            self.paused_until.store(until, Relaxed);
            Ok(())
        });
    }

    pub fn resume(&self) {
        self.paused_until.store(0, Relaxed);
    }

    /// Until when, if there is a pause
    pub fn paused_until(&self) -> Option<i64> {
        Some(self.paused_until.load(Relaxed)).filter(|until| *until > now())
    }

    /// Shows a problem in the window and log until the same part reports `None`.
    pub fn report(&self, part: &str, problem: Option<anyhow::Error>) {
        let mut problems = self.problems.lock().unwrap();
        let text = problem.map(|e| {
            // D-Bus errors repeat themselves in their own cause.
            let mut causes: Vec<_> = e.chain().map(|c| c.to_string()).collect();
            causes.dedup();
            causes.join(": ")
        });
        match text {
            Some(p) if problems.get(part) != Some(&p) => {
                eprintln!("{part}: {p}");
                problems.insert(part.into(), p);
            }
            Some(_) => {}
            None => {
                problems.remove(part);
            }
        }
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// What the window and the tray icon say during a pause
pub fn pause_text(until: i64) -> String {
    // `i64::MAX` is beyond every calendar.
    match DateTime::from_timestamp(until, 0) {
        Some(end) => format!("Paused until {}", end.with_timezone(&Local).format("%H:%M")),
        None => "Recording is paused".into(),
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_hex() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the kernel has randomness");
    hex(&bytes)
}

fn data_dir() -> Result<PathBuf> {
    Ok(std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".local/share")))
        .context("No home directory")?
        .join("work-history"))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => run(),
        ["open"] => window::open(),
        ["--version"] => {
            println!("{}", update::VERSION);
            Ok(())
        }
        // Used internally
        ["ocr", langs] => ocr::child(langs),
        ["frame", node] => screencast::child(node.parse()?),
        _ => anyhow::bail!("Usage: work-history [open | --version]"),
    }
}

/// The window is a process of its own, so that a crash in a graphics driver does not lock the
/// history. The activation token lets it come to the front.
fn show_window(activation_token: Option<String>) {
    let mut command = std::process::Command::new("/proc/self/exe");
    command.arg("open");
    if let Some(token) = activation_token {
        command.env("XDG_ACTIVATION_TOKEN", token);
    }
    std::thread::spawn(move || {
        let ended = command.status();
        if !ended.as_ref().is_ok_and(|status| status.success()) {
            eprintln!("The window failed: {ended:?}");
        }
    });
}

/// The recorder, which runs as a user service.
#[tokio::main]
async fn run() -> Result<()> {
    let port: u16 = std::env::var("WORK_HISTORY_PORT").map_or(Ok(4774), |p| p.parse())?;
    let data = data_dir()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    let (sender, moves) = mpsc::channel(1);
    let app = Arc::new(App::new(port, data, sender));

    // Also makes sure that there is only one recorder.
    let agents = listen(&app).await?;
    let windows = control::listen()?;

    let (runtime, a) = (tokio::runtime::Handle::current(), app.clone());
    std::thread::spawn(move || runtime.block_on(recorder::run(&a)));
    let a = app.clone();
    std::thread::spawn(move || ocr::run(&a));
    let a = app.clone();
    std::thread::spawn(move || control::serve(&a, windows));
    let a = app.clone();
    std::thread::spawn(move || update::run(&a));
    tokio::spawn(tray::run(app.clone()));

    // Every start is locked, and nothing is recorded until the password is entered.
    show_window(None);
    serve_agents(app, agents, moves).await
}

// ---- HTTP, only for agents ----

type Refusal = (StatusCode, &'static str);

async fn listen(app: &App) -> Result<TcpListener> {
    let address = match app.is_exposed() {
        true => Ipv4Addr::UNSPECIFIED,
        false => Ipv4Addr::LOCALHOST,
    };
    let port = app.port;
    TcpListener::bind((address, port)).await.with_context(|| {
        format!("Cannot listen on port {port}, set WORK_HISTORY_PORT to use another")
    })
}

async fn serve_agents(
    app: Arc<App>,
    mut listener: TcpListener,
    mut moves: mpsc::Receiver<Move>,
) -> Result<()> {
    loop {
        let reply = tokio::select! {
            ended = axum::serve(listener, router(app.clone())).into_future() => return Ok(ended?),
            Some(reply) = moves.recv() => reply,
        };
        // The server is dropped by now. That frees the port, and ends every connection after the
        // request that is running on it.
        let (moved, result) = match listen(&app).await {
            Ok(moved) => (moved, Ok(())),
            Err(e) => {
                let _ = std::fs::remove_file(app.exposed());
                (listen(&app).await?, Err(e))
            }
        };
        listener = moved;
        let _ = reply.send(result);
    }
}

fn router(app: Arc<App>) -> Router {
    let mcp_app = app.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(mcp::Mcp(mcp_app.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .disable_allowed_hosts(), // `no_websites` checks that
    );
    Router::new()
        .route_service("/mcp", mcp)
        .route_layer(from_fn_with_state(app.clone(), require_token))
        .layer(from_fn_with_state(app, no_websites))
}

/// Keeps websites out: `Host` stops DNS rebinding, `Origin` stops cross-site requests. Agents on
/// other computers may know this one by any name. Then `Origin` has to do, which browsers send with
/// every POST, and nothing else is answered.
async fn no_websites(
    State(app): State<Arc<App>>,
    req: Request,
    next: Next,
) -> Result<Response, Refusal> {
    let allowed = {
        let port = app.port.to_string();
        let ours = |host: &str| {
            host.strip_suffix(&port)
                .is_some_and(|h| h == "127.0.0.1:" || h == "localhost:")
        };
        let value = |name| req.headers().get(name).map(|v| v.to_str().unwrap_or("?"));
        (app.is_exposed() || value(header::HOST).is_some_and(ours))
            && value(header::ORIGIN).is_none_or(|o| o.strip_prefix("http://").is_some_and(ours))
    };
    if allowed {
        Ok(next.run(req).await)
    } else {
        Err((StatusCode::FORBIDDEN, "Wrong Host or Origin header"))
    }
}

async fn require_token(
    State(app): State<Arc<App>>,
    req: Request,
    next: Next,
) -> Result<Response, Refusal> {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    // The token is inside the encrypted database. While that is locked agents may still connect
    // and list the tools, so they don't need a restart later, but every call is refused.
    let ok = match app.with_db(|db| db.settings()) {
        Some(Ok(settings)) => given.is_some_and(|t| same(t, &settings.mcp_token)),
        Some(Err(_)) => false,
        None => given.is_some(),
    };
    if !ok {
        return Err((StatusCode::UNAUTHORIZED, "Wrong or missing bearer token"));
    }
    Ok(next.run(req).await)
}

/// Comparison that takes equally long wherever the first difference is.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[test]
fn pause_text_says_when_it_ends() {
    let end = Local::now().date_naive().and_hms_opt(14, 5, 59).unwrap();
    let end = end.and_local_timezone(Local).unwrap().timestamp();
    assert_eq!(pause_text(end), "Paused until 14:05");
    assert_eq!(pause_text(i64::MAX), "Recording is paused");
}

#[tokio::test]
async fn other_computers_only_when_exposed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let data = std::env::temp_dir().join(format!("work-history-test-{}", random_hex()));
    std::fs::create_dir(&data).unwrap();
    let any = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = any.local_addr().unwrap().port();
    drop(any);
    let (sender, moves) = mpsc::channel(1);
    let app = Arc::new(App::new(port, data.clone(), sender));
    let agents = listen(&app).await.unwrap();
    tokio::spawn(serve_agents(app.clone(), agents, moves));

    // 127.0.0.2 also leads here, but a server on 127.0.0.1 does not hear it, just like the address
    // in the network.
    let ask = async |to: &str, headers: &str| {
        let mut stream = tokio::net::TcpStream::connect((to, port)).await.ok()?;
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        let request = format!(
            "POST /mcp HTTP/1.1\r\n{headers}\r\nConnection: close\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        Some(reply[9..12].parse::<u16>().unwrap())
    };
    let expose = async |on| {
        let app = app.clone();
        tokio::task::spawn_blocking(move || app.expose(on))
            .await
            .unwrap()
    };
    let local = format!("Host: localhost:{port}\r\nAuthorization: Bearer x");
    let named = "Host: desktop.lan\r\nAuthorization: Bearer x";
    let website = format!("{named}\r\nOrigin: http://desktop.lan:{port}");

    for _ in 0..2 {
        assert_eq!(ask("127.0.0.1", &local).await, Some(200));
        assert_eq!(ask("127.0.0.1", named).await, Some(403));
        assert_eq!(ask("127.0.0.2", named).await, None);
        expose(true).await.unwrap();
        assert_eq!(ask("127.0.0.1", &local).await, Some(200));
        assert_eq!(ask("127.0.0.2", named).await, Some(200));
        assert_eq!(ask("127.0.0.2", "Host: desktop.lan").await, Some(401));
        assert_eq!(ask("127.0.0.2", &website).await, Some(403));
        expose(false).await.unwrap();
    }

    // Somebody else has the port in the network: it stays as it was.
    let _other = TcpListener::bind(("127.0.0.2", port)).await.unwrap();
    assert!(expose(true).await.is_err() && !app.is_exposed());
    assert_eq!(ask("127.0.0.1", &local).await, Some(200));
    std::fs::remove_dir_all(data).unwrap();
}
