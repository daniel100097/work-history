//! How the window talks to the recorder: a line of JSON for every request and reply, over a Unix
//! socket that only this user can reach.

use crate::db::{self, Db, Settings, Shot, Stats};
use crate::{App, now, ocr, update};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Shutdown, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a window that stays open is signed in.
const SIGN_IN_SECS: i64 = 3600;
pub const MAX_MCP_MINUTES: i64 = 24 * 60;
/// How many screenshots one `Shots` returns at most
pub const PAGE: u32 = 200;

#[derive(Serialize, Deserialize, Clone)]
pub enum Request {
    State {
        /// The user is looking at old screenshots right now.
        viewing: bool,
    },
    Create {
        password: String,
    },
    Unlock {
        password: String,
        /// Also lets agents in for this long; 0 changes nothing.
        mcp_minutes: i64,
    },
    SaveSettings(Settings),
    McpOff,
    /// Whether agents on other computers can connect
    Expose(bool),
    /// For this many minutes, or until `Resume`
    Pause(Option<u32>),
    Resume,
    Lock,
    CheckForUpdate,
    CheckAutomatically(bool),
    InstallUpdate,
    /// The newest screenshots, answered with `Vec<Shot>`
    Shots {
        words: String,
        /// `YYYY-MM-DD`
        day: Option<String>,
        /// How many to skip
        offset: u32,
    },
    /// One screenshot by its id, answered with `Picture`
    Shot(i64),
    Delete(Vec<i64>),
    /// Everything that `Shots` finds
    DeleteFound {
        words: String,
        day: Option<String>,
    },
    DeleteLast {
        seconds: i64,
    },
    /// Gives the space that deleted screenshots left behind back to the disk
    Compact,
}

/// The answer to the requests that do not say otherwise.
#[derive(Serialize, Deserialize)]
pub struct State {
    pub initialized: bool,
    pub unlocked: bool,
    /// As in `App`, `None` without a pause
    pub paused_until: Option<i64>,
    /// Only for a window in which the password was entered.
    pub details: Option<Details>,
    pub update: update::Status,
    pub check_automatically: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Details {
    pub settings: Settings,
    pub stats: Stats,
    /// On the disk with the history; `None` if that is unknown
    pub free_bytes: Option<u64>,
    pub mcp_seconds_left: i64,
    pub mcp_url: String,
    pub exposed: bool,
    pub problems: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
pub struct Picture {
    pub text: String,
    /// WebP in base64
    image: String,
}

impl Picture {
    pub fn webp(&self) -> Result<Vec<u8>> {
        Ok(BASE64.decode(&self.image)?)
    }
}

type Reply<T> = Result<T, String>;

fn socket_path() -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(dir).join("work-history.sock"))
}

// ---- The recorder's side ----

pub fn listen() -> Result<UnixListener> {
    let path = socket_path()?;
    let _ = std::fs::remove_file(&path); // from the last run
    UnixListener::bind(&path).with_context(|| format!("Cannot listen on {}", path.display()))
}

pub fn serve(app: &Arc<App>, listener: UnixListener) {
    let mut current: Option<UnixStream> = None;
    for stream in listener.incoming() {
        let Ok((stream, copy)) = stream.and_then(|s| Ok((s.try_clone()?, s))) else {
            std::thread::sleep(Duration::from_secs(1)); // probably too many open files
            continue;
        };
        // There is one window. Opening another closes the one that may be hidden somewhere.
        if let Some(old) = current.replace(copy) {
            let _ = old.shutdown(Shutdown::Both);
        }
        let app = app.clone();
        // Ends with an error when the window is closed.
        std::thread::spawn(move || answer(&app, &stream));
    }
}

/// Whoever has entered the password on a connection stays signed in on that connection only.
fn answer(app: &Arc<App>, mut stream: &UnixStream) -> Result<()> {
    let mut signed_in_until = 0;
    for line in BufReader::new(stream).lines() {
        let reply = match serde_json::from_str(&line?)? {
            Request::Shots { words, day, offset } => {
                line_of(history(app, &mut signed_in_until, |db| {
                    db.search(Some(&words), day.as_deref(), day.as_deref(), PAGE, offset)
                }))
            }
            Request::Shot(id) => line_of(history(app, &mut signed_in_until, |db| {
                let (_, text, image) = db.shot(id)?;
                let image = BASE64.encode(image);
                Ok(Picture { text, image })
            })),
            request => line_of(handle(app, request, &mut signed_in_until)),
        }?;
        stream.write_all(reply.as_bytes())?;
    }
    Ok(())
}

fn line_of<T: Serialize>(result: Result<T>) -> Result<String> {
    let reply: Reply<T> = result.map_err(|e| format!("{e:#}"));
    Ok(serde_json::to_string(&reply)? + "\n")
}

/// Reads or deletes what was recorded. While somebody does that, they stay signed in.
fn history<T>(
    app: &App,
    signed_in_until: &mut i64,
    read: impl FnOnce(&Db) -> Result<T>,
) -> Result<T> {
    ensure!(*signed_in_until > now(), "Please enter the password");
    *signed_in_until = now() + SIGN_IN_SECS;
    app.with_db(read).context("Locked")?
}

fn handle(app: &Arc<App>, request: Request, signed_in_until: &mut i64) -> Result<State> {
    match request {
        // The window asks every second.
        Request::State { viewing } => {
            let until = if viewing { now() + 3 } else { 0 };
            app.viewing_until.store(until, Relaxed);
        }
        Request::Create { password } => {
            open(app, Db::create, &password)?;
            *signed_in_until = now() + SIGN_IN_SECS;
        }
        Request::Unlock {
            password,
            mcp_minutes,
        } => {
            ensure!(
                (0..=MAX_MCP_MINUTES).contains(&mcp_minutes),
                "Minutes must be 0 to {MAX_MCP_MINUTES}"
            );
            open(app, Db::open, &password)?;
            *signed_in_until = now() + SIGN_IN_SECS;
            if mcp_minutes > 0 {
                app.mcp_until.store(now() + mcp_minutes * 60, Relaxed);
            }
        }
        Request::SaveSettings(settings) => {
            ensure!(*signed_in_until > now(), "Please enter the password");
            settings.validate()?;
            ocr::check_languages(&settings.ocr_langs)?;
            app.with_db(|db| db.save_settings(&settings))
                .context("Locked")??;
        }
        Request::Expose(on) => {
            ensure!(*signed_in_until > now(), "Please enter the password");
            app.expose(on)?;
        }
        // Taking access away needs no password.
        Request::McpOff => app.mcp_off(),
        // Neither does this, resuming only continues what the password has started.
        Request::Pause(minutes) => app.pause(minutes),
        Request::Resume => app.resume(),
        Request::Lock => {
            app.lock();
            *signed_in_until = 0;
        }
        Request::CheckForUpdate => {
            update::check(app);
        }
        Request::CheckAutomatically(on) => update::set_automatic(app, on)?,
        Request::InstallUpdate => update::install(app),
        Request::Delete(ids) => history(app, signed_in_until, |db| db.delete(&ids))?,
        Request::DeleteFound { words, day } => history(app, signed_in_until, |db| {
            db.delete_found(&words, day.as_deref())
        })?,
        Request::DeleteLast { seconds } => history(app, signed_in_until, |db| {
            db.delete_between(now().saturating_sub(seconds), i64::MAX)
        })?,
        Request::Compact => history(app, signed_in_until, |db| {
            let stats = db.stats()?;
            let needed = 2 * (stats.bytes - stats.unused_bytes) as u64;
            ensure!(
                free_bytes(app).is_none_or(|free| free > needed),
                "That needs more free space on the disk for a moment"
            );
            db.compact()
        })?,
        Request::Shots { .. } | Request::Shot(_) => unreachable!("answered above"),
    }
    state(app, *signed_in_until > now())
}

fn open(app: &App, open: fn(&std::path::Path, &str) -> Result<Db>, password: &str) -> Result<()> {
    // Opening derives the key from the password, which is slow on purpose. Doing that under the
    // lock allows only one guess at a time.
    let mut db = app.db.lock().unwrap();
    *db = Some(open(&app.db_path(), password)?);
    Ok(())
}

fn free_bytes(app: &App) -> Option<u64> {
    let disk = rustix::fs::statvfs(&app.data).ok()?;
    Some(disk.f_bavail * disk.f_frsize)
}

/// Of this computer in its network. Connecting a UDP socket only picks a route, it sends nothing.
fn lan_address() -> Option<String> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

fn state(app: &App, signed_in: bool) -> Result<State> {
    let details = signed_in.then(|| {
        let exposed = app.is_exposed();
        let address = exposed.then(lan_address).flatten();
        let address = address.unwrap_or("127.0.0.1".into());
        app.with_db(|db| {
            Ok(Details {
                settings: db.settings()?,
                stats: db.stats()?,
                free_bytes: free_bytes(app),
                mcp_seconds_left: (app.mcp_until.load(Relaxed) - now()).max(0),
                mcp_url: format!("http://{address}:{}/mcp", app.port),
                exposed,
                problems: app.problems.lock().unwrap().clone(),
            })
        })
    });
    Ok(State {
        initialized: db::exists(&app.db_path()),
        unlocked: app.db.lock().unwrap().is_some(),
        paused_until: app.paused_until(),
        details: details.flatten().transpose()?,
        update: app.updates.status(),
        check_automatically: update::is_automatic(app),
    })
}

// ---- The window's side ----

pub struct Client(Mutex<BufReader<UnixStream>>);

impl Client {
    pub fn connect() -> Result<Client> {
        Ok(Self::new(UnixStream::connect(socket_path()?)?))
    }

    fn new(stream: UnixStream) -> Client {
        Client(Mutex::new(BufReader::new(stream)))
    }

    /// The outer error means that the connection is gone: the recorder has ended, or a newer
    /// window has taken over.
    pub fn call(&self, request: &Request) -> Result<Reply<State>> {
        self.ask(request)
    }

    pub fn shots(&self, words: String, day: Option<String>, offset: u32) -> Result<Vec<Shot>> {
        self.ask(&Request::Shots { words, day, offset })?
            .map_err(anyhow::Error::msg)
    }

    pub fn shot(&self, id: i64) -> Result<Picture> {
        self.ask(&Request::Shot(id))?.map_err(anyhow::Error::msg)
    }

    fn ask<T: DeserializeOwned>(&self, request: &Request) -> Result<Reply<T>> {
        let mut stream = self.0.lock().unwrap();
        let line = serde_json::to_string(request)? + "\n";
        stream.get_mut().write_all(line.as_bytes())?;
        let mut reply = String::new();
        stream.read_line(&mut reply)?;
        Ok(serde_json::from_str(&reply)?)
    }
}

#[test]
fn password_counts_for_one_window_only() {
    let data = std::env::temp_dir().join(format!("work-history-test-{}", crate::random_hex()));
    std::fs::create_dir(&data).unwrap();
    let app = Arc::new(App::new(
        4774,
        data.clone(),
        tokio::sync::mpsc::channel(1).0,
    ));
    update::set_automatic(&app, false).unwrap(); // no network in tests
    let window = || {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let app = app.clone();
        std::thread::spawn(move || answer(&app, &theirs));
        Client::new(ours)
    };
    let unlock = |password: &str, mcp_minutes| Request::Unlock {
        password: password.into(),
        mcp_minutes,
    };
    const LOOK: Request = Request::State { viewing: false };
    let agents_get_in = || app.with_db_for_agent(|_| Ok(())).is_ok();

    let first = window();
    let state = first.call(&LOOK).unwrap().unwrap();
    assert!(!state.initialized && !state.unlocked && state.details.is_none());
    let password = "correct\nhorse \"wörd\"";
    let create = Request::Create {
        password: password.into(),
    };
    let details = first.call(&create).unwrap().unwrap().details.unwrap();
    assert_eq!(details.mcp_url, "http://127.0.0.1:4774/mcp");
    assert!(first.call(&create).unwrap().is_err()); // never replaces a history

    // Everything that gives access needs the password in this window too.
    let second = window();
    let state = second.call(&LOOK).unwrap().unwrap();
    assert!(state.unlocked && state.details.is_none());
    for request in [
        Request::SaveSettings(details.settings),
        unlock("wrong password", 5),
        unlock(password, MAX_MCP_MINUTES + 1),
        Request::Delete(vec![1]),
        Request::DeleteLast { seconds: i64::MAX },
        Request::DeleteFound {
            words: String::new(),
            day: None,
        },
        Request::Compact,
        Request::Expose(true),
    ] {
        assert!(second.call(&request).unwrap().is_err());
    }
    assert!(!agents_get_in());
    app.with_db(|db| db.add_shot(now(), "DP-1", b"image"))
        .unwrap()
        .unwrap();
    assert!(second.shots(String::new(), None, 0).is_err() && second.shot(1).is_err());
    let shots = first.shots(String::new(), None, 0).unwrap();
    let picture = first.shot(shots[0].id).unwrap();
    assert_eq!(picture.webp().unwrap(), b"image");
    let state = second.call(&unlock(password, 5)).unwrap().unwrap();
    assert!((290..=300).contains(&state.details.unwrap().mcp_seconds_left));
    assert!(agents_get_in());

    // A pause takes nothing away from agents, and signing in does not end it.
    let paused = |request| window().call(&request).unwrap().unwrap().paused_until;
    assert_eq!(paused(Request::Pause(None)), Some(i64::MAX));
    assert!(agents_get_in());
    assert_eq!(paused(unlock(password, 0)), Some(i64::MAX));
    assert_eq!(paused(Request::Resume), None);
    // It can also end by itself.
    let left = paused(Request::Pause(Some(15))).unwrap() - now();
    assert!((890..=900).contains(&left));
    app.paused_until.store(now(), Relaxed);
    assert_eq!(paused(LOOK), None);
    assert!(paused(Request::Pause(None)).is_some());

    let state = second.call(&Request::Lock).unwrap().unwrap();
    assert!(!state.unlocked && state.details.is_none() && !agents_get_in());
    // The password always starts the recording.
    assert!(state.paused_until.is_none() && paused(Request::Pause(None)).is_none());
    assert!(app.with_db(|_| Ok(())).is_none());
    assert!(second.shots(String::new(), None, 0).is_err() && first.shot(1).is_err());
    std::fs::remove_dir_all(data).unwrap();
}
