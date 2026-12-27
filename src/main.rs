//! Records screenshots while you work, into an encrypted database that an agent can search over
//! MCP for as long as you allow it.

mod db;
mod mcp;
mod ocr;
mod recorder;
mod screencast;

use anyhow::{Context, Result, ensure};
use axum::extract::{Json, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, middleware};
use db::{Db, Settings};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// How long the web UI stays signed in.
const SESSION_SECS: i64 = 3600;
const MAX_MCP_MINUTES: i64 = 24 * 60;

pub struct App {
    url: String,
    db_path: PathBuf,
    // ponytail: one connection behind one lock, plenty for a single user. Add a read-only
    // connection if searches ever hold up recording.
    db: Mutex<Option<Db>>,
    /// Unix time, so that time spent suspended counts too.
    mcp_until: AtomicI64,
    /// Session id to expiry.
    sessions: Mutex<HashMap<String, i64>>,
    problems: Mutex<BTreeMap<&'static str, String>>,
}

impl App {
    /// `None` while locked.
    pub fn with_db<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Option<Result<T>> {
        self.db.lock().unwrap().as_ref().map(f)
    }

    /// The only way the MCP tools reach the data.
    pub fn with_db_for_agent<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        ensure!(
            self.mcp_until.load(Relaxed) > now(),
            "Access to the work history is switched off. Ask the user to open {}, enter the password \
             and allow access for some minutes, then try again.",
            self.url
        );
        self.with_db(f).context("The work history is locked")?
    }

    /// Shows a problem in the UI and log until the same part reports `None`.
    pub fn report(&self, part: &'static str, problem: Option<anyhow::Error>) {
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
                problems.insert(part, p);
            }
            Some(_) => {}
            None => {
                problems.remove(part);
            }
        }
    }

    fn signed_in(&self, headers: &HeaderMap) -> bool {
        let cookies = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok());
        let sessions = self.sessions.lock().unwrap();
        cookies
            .flat_map(|c| c.split(';'))
            .filter_map(|c| c.trim().strip_prefix("work_history="))
            .any(|id| sessions.get(id).is_some_and(|expiry| *expiry > now()))
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

pub fn random_hex() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the kernel has randomness");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn data_dir() -> Result<PathBuf> {
    Ok(std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".local/share")))
        .context("No home directory")?
        .join("work-history"))
}

fn open_browser(url: &str) {
    // In its own scope, or the browser would die with this service.
    let args = ["--user", "--scope", "--collect", "--quiet", "xdg-open", url];
    if let Err(e) = std::process::Command::new("systemd-run").args(args).spawn() {
        eprintln!("Cannot open a browser, please visit {url}: {e}");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let port: u16 = std::env::var("WORK_HISTORY_PORT").map_or(Ok(4774), |p| p.parse())?;
    let url = format!("http://127.0.0.1:{port}/");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["open"] => {
            open_browser(&url);
            return Ok(());
        }
        // Used internally
        ["ocr", langs] => return ocr::child(langs),
        ["frame", node] => return screencast::child(node.parse()?),
        _ => anyhow::bail!("Usage: work-history [open]"),
    }

    let data = data_dir()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    let app = Arc::new(App {
        url: url.clone(),
        db_path: data.join("history.db"),
        db: Mutex::default(),
        mcp_until: AtomicI64::default(),
        sessions: Mutex::default(),
        problems: Mutex::default(),
    });

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| {
            format!("Cannot listen on port {port}, set WORK_HISTORY_PORT to use another")
        })?;
    eprintln!("Listening on {url}");

    let (runtime, a) = (tokio::runtime::Handle::current(), app.clone());
    std::thread::spawn(move || runtime.block_on(recorder::run(&a)));
    let a = app.clone();
    std::thread::spawn(move || ocr::run(&a));

    // Every start is locked, and nothing is recorded until the password is entered.
    open_browser(&url);
    Ok(axum::serve(listener, router(app)).await?)
}

// ---- HTTP ----

struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

type Reply = Result<Json<Value>, Failure>;

fn router(app: Arc<App>) -> Router {
    let mcp_app = app.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(mcp::Mcp(mcp_app.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true),
    );
    let signed_in = Router::new()
        .route("/api/settings", post(save_settings))
        .route("/api/mcp/off", post(mcp_off))
        .route("/api/lock", post(lock))
        .route_layer(from_fn_with_state(app.clone(), require_session));
    let agent = Router::new()
        .route_service("/mcp", mcp)
        .route_layer(from_fn_with_state(app.clone(), require_token));
    Router::new()
        .route("/", get(|| async { Html(include_str!("ui.html")) }))
        .route("/api/state", get(state))
        .route("/api/init", post(init))
        .route("/api/unlock", post(unlock))
        .merge(signed_in)
        .merge(agent)
        .layer(middleware::map_response(async |mut r: Response| {
            let csp = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                       connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
            r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, csp.parse().unwrap());
            r.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            r
        }))
        .layer(from_fn_with_state(app.clone(), local_only))
        .with_state(app)
}

/// Keeps other websites out: `Host` stops DNS rebinding, `Origin` stops cross-site requests
/// (SameSite cookies don't, other ports on localhost count as the same site).
async fn local_only(
    State(app): State<Arc<App>>,
    req: Request,
    next: Next,
) -> Result<Response, Failure> {
    let allowed = {
        let port = app.url.rsplit(':').next().unwrap().trim_end_matches('/');
        let ours = |host: &str| {
            host.strip_suffix(port)
                .is_some_and(|h| h == "127.0.0.1:" || h == "localhost:")
        };
        let value = |name| req.headers().get(name).map(|v| v.to_str().unwrap_or("?"));
        value(header::HOST).is_some_and(ours)
            && value(header::ORIGIN).is_none_or(|o| o.strip_prefix("http://").is_some_and(ours))
    };
    if allowed {
        Ok(next.run(req).await)
    } else {
        Err(Failure(
            StatusCode::FORBIDDEN,
            "Only reachable from this computer".into(),
        ))
    }
}

async fn require_session(
    State(app): State<Arc<App>>,
    req: Request,
    next: Next,
) -> Result<Response, Failure> {
    if !app.signed_in(req.headers()) {
        return Err(Failure(
            StatusCode::UNAUTHORIZED,
            "Please enter the password".into(),
        ));
    }
    Ok(next.run(req).await)
}

async fn require_token(
    State(app): State<Arc<App>>,
    req: Request,
    next: Next,
) -> Result<Response, Failure> {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "));
    // The token is inside the encrypted database. While that is locked agents may still connect
    // and list the tools, so they don't need a restart later, but every call is refused.
    let ok = match app.with_db(|db| db.settings()).transpose()? {
        Some(settings) => given.is_some_and(|t| same(t, &settings.mcp_token)),
        None => given.is_some(),
    };
    if !ok {
        return Err(Failure(
            StatusCode::UNAUTHORIZED,
            "Wrong or missing bearer token".into(),
        ));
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

#[derive(Deserialize)]
struct Password {
    password: String,
    /// Also lets agents in for this long; 0 changes nothing.
    #[serde(default)]
    mcp_minutes: i64,
}

async fn init(
    State(app): State<Arc<App>>,
    Json(body): Json<Password>,
) -> Result<Response, Failure> {
    sign_in(&app, body, true)
}

async fn unlock(
    State(app): State<Arc<App>>,
    Json(body): Json<Password>,
) -> Result<Response, Failure> {
    sign_in(&app, body, false)
}

fn sign_in(app: &App, body: Password, create: bool) -> Result<Response, Failure> {
    if !(0..=MAX_MCP_MINUTES).contains(&body.mcp_minutes) {
        return Err(Failure(
            StatusCode::BAD_REQUEST,
            format!("Minutes must be 0 to {MAX_MCP_MINUTES}"),
        ));
    }
    {
        // Opening derives the key from the password, which is slow on purpose. Doing that under the
        // lock allows only one guess at a time.
        let mut db = app.db.lock().unwrap();
        let open = if create { Db::create } else { Db::open };
        *db = Some(tokio::task::block_in_place(|| {
            open(&app.db_path, &body.password)
        })?);
    }
    if body.mcp_minutes > 0 {
        app.mcp_until.store(now() + body.mcp_minutes * 60, Relaxed);
    }
    let id = random_hex();
    let mut sessions = app.sessions.lock().unwrap();
    sessions.retain(|_, expiry| *expiry > now());
    sessions.insert(id.clone(), now() + SESSION_SECS);
    let cookie =
        format!("work_history={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_SECS}");
    Ok(([(header::SET_COOKIE, cookie)], Json(json!({}))).into_response())
}

async fn state(State(app): State<Arc<App>>, headers: HeaderMap) -> Reply {
    let details = app.signed_in(&headers).then(|| {
        app.with_db(|db| {
            Ok(json!({
                "settings": db.settings()?,
                "stats": db.stats()?,
                "mcp_seconds_left": (app.mcp_until.load(Relaxed) - now()).max(0),
                "mcp_url": format!("{}mcp", app.url),
                "problems": *app.problems.lock().unwrap(),
            }))
        })
    });
    Ok(Json(json!({
        "initialized": db::exists(&app.db_path),
        "unlocked": app.db.lock().unwrap().is_some(),
        "details": details.flatten().transpose()?,
    })))
}

async fn save_settings(State(app): State<Arc<App>>, Json(settings): Json<Settings>) -> Reply {
    settings.validate()?;
    ocr::check_languages(&settings.ocr_langs)?;
    app.with_db(|db| db.save_settings(&settings))
        .context("Locked")??;
    Ok(Json(json!({})))
}

async fn mcp_off(State(app): State<Arc<App>>) -> Reply {
    app.mcp_until.store(0, Relaxed);
    Ok(Json(json!({})))
}

/// Forgets the key, which also stops the recording.
async fn lock(State(app): State<Arc<App>>) -> Reply {
    app.mcp_until.store(0, Relaxed);
    app.sessions.lock().unwrap().clear();
    *app.db.lock().unwrap() = None;
    Ok(Json(json!({})))
}
