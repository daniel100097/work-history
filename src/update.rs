//! Updates from the releases on GitHub.
//!
//! A new version is found by itself but installed only on request: the restart forgets the key, so
//! nothing would be recorded until the user happens to notice that the password is needed again.

use crate::{App, hex};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/daniel100097/work-history/releases/latest";
const MAX_DOWNLOAD: u64 = 1 << 30;

/// What the window and the tray show. The text is a version or an error.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Unknown,
    Checking,
    UpToDate,
    Available(String),
    Installing(String),
    Failed(String),
}

#[derive(Default)]
pub struct Updates(Mutex<Status>);

impl Updates {
    pub fn status(&self) -> Status {
        self.0.lock().unwrap().clone()
    }
}

/// Where to read what a version brings.
pub fn release_page(version: &str) -> String {
    format!("{}/releases/tag/v{version}", env!("CARGO_PKG_REPOSITORY"))
}

/// This has to be readable before the password is entered, so it is not one of the settings.
fn switched_off(app: &App) -> PathBuf {
    app.data.join("no-update-check")
}

pub fn is_automatic(app: &App) -> bool {
    !switched_off(app).exists()
}

pub fn set_automatic(app: &Arc<App>, on: bool) -> Result<()> {
    if on == is_automatic(app) {
        return Ok(());
    }
    if on {
        std::fs::remove_file(switched_off(app))?;
        check(app);
    } else {
        std::fs::write(switched_off(app), "")?;
    }
    Ok(())
}

fn download_dir(app: &App) -> PathBuf {
    app.data.join("update")
}

/// Looks for a new version now and then, for as long as the recorder runs.
pub fn run(app: &Arc<App>) {
    let _ = std::fs::remove_dir_all(download_dir(app)); // the update that led to this start
    loop {
        if is_automatic(app)
            && let Some(running) = check(app)
        {
            let _ = running.join();
        }
        // Right after the login there is often no network yet.
        let failed = matches!(app.updates.status(), Status::Failed(_));
        std::thread::sleep(Duration::from_secs(if failed { 300 } else { 86400 }));
    }
}

pub fn check(app: &Arc<App>) -> Option<JoinHandle<()>> {
    start(app, Status::Checking, |_| {
        let version = latest().context("Cannot look for updates")?.version;
        Ok(if is_newer(&version, VERSION) {
            Status::Available(version)
        } else {
            Status::UpToDate
        })
    })
}

pub fn install(app: &Arc<App>) {
    let Status::Available(version) = app.updates.status() else {
        return;
    };
    start(app, Status::Installing(version), |app| {
        let installed = latest().and_then(|release| install_release(&release, &download_dir(app)));
        installed.context("The update failed")?;
        // The installer restarts the recorder, so this is reached only if it did not do that.
        Ok(Status::Failed(
            "The new version starts with the next login".into(),
        ))
    });
}

/// Runs one thing at a time in the background.
fn start(
    app: &Arc<App>,
    during: Status,
    work: impl FnOnce(&App) -> Result<Status> + Send + 'static,
) -> Option<JoinHandle<()>> {
    let mut status = app.updates.0.lock().unwrap();
    if matches!(*status, Status::Checking | Status::Installing(_)) {
        return None;
    }
    *status = during;
    let app = app.clone();
    Some(std::thread::spawn(move || {
        let result = work(&app).unwrap_or_else(|e| {
            eprintln!("{e:#}");
            Status::Failed(format!("{e:#}"))
        });
        *app.updates.0.lock().unwrap() = result;
    }))
}

// ---- GitHub ----

struct Release {
    version: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>`
    digest: String,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .user_agent("work-history") // GitHub refuses requests without one
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(Duration::from_secs(1800)))
        .tls_config(
            TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into()
}

fn latest() -> Result<Release> {
    #[derive(Deserialize)]
    struct Reply {
        tag_name: String,
        assets: Vec<Asset>,
    }
    let reply: Reply = agent().get(LATEST).call()?.body_mut().read_json()?;
    let version = reply.tag_name.trim_start_matches('v').to_string();
    ensure!(numbers(&version).is_some(), "Unknown version {version:?}");
    Ok(Release {
        version,
        assets: reply.assets,
    })
}

/// `major.minor.patch`. GitHub never calls a pre-release the latest one.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let parts: Option<Vec<u64>> = version.split('.').map(|n| n.parse().ok()).collect();
    parts?.try_into().ok()
}

fn is_newer(version: &str, than: &str) -> bool {
    numbers(version) > numbers(than)
}

/// Downloads the package and has its own `install.sh` do the rest, as with a manual update. That
/// way a new version can also change the service and the menu entry.
fn install_release(release: &Release, dir: &Path) -> Result<()> {
    let name = format!("work-history-{}", std::env::consts::ARCH);
    let file = format!("{name}.tar.gz");
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == file)
        .with_context(|| format!("Version {} has no {file}", release.version))?;
    let archive = agent()
        .get(&asset.browser_download_url)
        .call()?
        .into_body()
        .into_with_config()
        .limit(MAX_DOWNLOAD)
        .read_to_vec()?;
    ensure!(
        asset.digest == format!("sha256:{}", hex(&Sha256::digest(&archive))),
        "The download is damaged"
    );

    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir(dir)?;
    let mut tar = Command::new("tar")
        .args(["xz", "-C"])
        .arg(dir)
        .stdin(Stdio::piped())
        .spawn()?;
    tar.stdin.take().unwrap().write_all(&archive)?;
    ensure!(tar.wait()?.success(), "Cannot unpack the download");

    // For example, it may have been built for a newer glibc than the one here.
    let package = dir.join(name);
    let test = Command::new(package.join("work-history"))
        .arg("--version")
        .output()?;
    ensure!(
        test.status.success() && String::from_utf8_lossy(&test.stdout).trim() == release.version,
        "Version {} does not run on this computer. {}",
        release.version,
        String::from_utf8_lossy(&test.stderr).trim()
    );

    // As a unit of its own, because the restart ends everything that belongs to this service.
    let installer = Command::new("systemd-run")
        .args(["--user", "--wait", "--collect", "--quiet"])
        .arg("--unit=work-history-update")
        .arg(package.join("install.sh"))
        .status()?;
    ensure!(
        installer.success(),
        "The installer stopped, see: journalctl --user -u work-history-update"
    );
    Ok(())
}

#[test]
fn only_a_higher_version_is_newer() {
    assert!(is_newer("0.10.0", "0.9.12"));
    assert!(is_newer("1.0.0", "0.99.99"));
    assert!(!is_newer("0.2.0", "0.2.0"));
    assert!(!is_newer("0.1.9", "0.2.0"));
    // Never offered, whatever they mean
    for odd in ["", "nightly", "1.2", "1.2.3.4", "9.0.0-rc1"] {
        assert!(!is_newer(odd, VERSION));
    }
    assert!(numbers(VERSION).is_some());
}
