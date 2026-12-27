//! Reads the text in the screenshots with the built-in Tesseract.

use crate::{App, data_dir};
use anyhow::{Context, Result, ensure};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use tesseract_rs::{TessPageSegMode, TesseractAPI, embedded_languages, get_embedded_tessdata};

/// Tesseract loads several languages only from files. Others can be added to this directory.
fn language_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("tessdata"))
}

fn unpack_languages() -> Result<()> {
    let dir = language_dir()?;
    std::fs::create_dir_all(&dir)?;
    for lang in embedded_languages() {
        let data = get_embedded_tessdata(lang).unwrap();
        let file = dir.join(format!("{lang}.traineddata"));
        if !file.metadata().is_ok_and(|m| m.len() == data.len() as u64) {
            std::fs::write(file, data)?;
        }
    }
    Ok(())
}

pub fn check_languages(langs: &str) -> Result<()> {
    let dir = language_dir()?;
    for lang in langs.split('+') {
        ensure!(
            dir.join(format!("{lang}.traineddata")).is_file(),
            "Unknown language {lang:?}. Included are {}. For others, put their .traineddata file into {}",
            embedded_languages().join(", "),
            dir.display()
        );
    }
    Ok(())
}

/// Works through screenshots without text, including those left over from an earlier run.
pub fn run(app: &App) {
    if let Err(e) = unpack_languages().context("Cannot unpack the language data") {
        app.report("ocr", Some(e));
    }
    loop {
        let wait = match next(app) {
            Ok(true) => 0,
            Ok(false) => 2,
            Err(e) => {
                app.report("ocr", Some(e));
                30
            }
        };
        std::thread::sleep(Duration::from_secs(wait));
    }
}

fn next(app: &App) -> Result<bool> {
    let job = app
        .with_db(|db| Ok((db.next_without_text()?, db.settings()?.ocr_langs)))
        .transpose()?;
    let Some((Some((id, image)), langs)) = job else {
        return Ok(false);
    };
    let mut child = Command::new("/proc/self/exe")
        .args(["ocr", &langs])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = child.stdin.take().unwrap().write_all(&image);
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "Text recognition failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    written?;
    app.with_db(|db| db.set_text(id, String::from_utf8_lossy(&output.stdout).trim()))
        .transpose()?;
    app.report("ocr", None);
    Ok(true)
}

/// `work-history ocr <languages>`: WebP in, text out. In a process of its own, so that a crash in
/// Tesseract does not end the recording and lock the history.
pub fn child(langs: &str) -> Result<()> {
    check_languages(langs)?;
    let mut webp = vec![];
    std::io::stdin().read_to_end(&mut webp)?;
    let image = webp::Decoder::new(&webp)
        .decode()
        .context("Broken screenshot")?;
    let tesseract = TesseractAPI::new();
    tesseract.init(language_dir()?, langs)?;
    tesseract.set_page_seg_mode(TessPageSegMode::PSM_AUTO)?;
    let (width, height) = (image.width() as i32, image.height() as i32);
    let channels = if image.is_alpha() { 4 } else { 3 };
    tesseract.set_image(&image, width, height, channels, width * channels)?;
    print!("{}", tesseract.get_utf8_text()?);
    Ok(())
}
