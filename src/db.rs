//! The encrypted SQLite (SQLCipher) store. All SQL lives here.

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

/// Input further apart than this counts as two separate activity periods.
const ACTIVITY_GAP_SECS: i64 = 120;

const SCHEMA: &str = "
BEGIN;
CREATE TABLE IF NOT EXISTS settings(id INTEGER PRIMARY KEY CHECK (id = 1), json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS activity(id INTEGER PRIMARY KEY, started INTEGER NOT NULL, ended INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS activity_ended ON activity(ended);
CREATE TABLE IF NOT EXISTS shots(
    id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, screen TEXT NOT NULL,
    ocr_done INTEGER NOT NULL DEFAULT 0, image BLOB NOT NULL);
CREATE INDEX IF NOT EXISTS shots_ts ON shots(ts);
CREATE INDEX IF NOT EXISTS shots_pending ON shots(id) WHERE ocr_done = 0;
CREATE VIRTUAL TABLE IF NOT EXISTS ocr USING fts5(text);
CREATE TRIGGER IF NOT EXISTS shots_deleted AFTER DELETE ON shots BEGIN
    DELETE FROM ocr WHERE rowid = old.id;
END;
COMMIT;";

#[derive(Serialize, Deserialize, Clone)]
pub struct Settings {
    pub mcp_token: String,
    /// Minimum time between two screenshots of the same screen.
    pub interval_secs: i64,
    /// Tesseract language list, e.g. `eng+deu`.
    pub ocr_langs: String,
    /// Delete everything older than this; 0 keeps it forever.
    pub keep_days: i64,
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        let token_ok = |c: char| c.is_ascii_alphanumeric() || "-_.~".contains(c);
        ensure!(
            self.mcp_token.len() >= 16 && self.mcp_token.chars().all(token_ok),
            "The token needs at least 16 characters from A-Z a-z 0-9 - _ . ~"
        );
        ensure!(
            (5..=3600).contains(&self.interval_secs),
            "The interval must be 5 to 3600 seconds"
        );
        ensure!(
            (0..=36500).contains(&self.keep_days),
            "Days to keep must be 0 to 36500"
        );
        // Becomes a file name, so it must not lead out of the directory.
        ensure!(
            self.ocr_langs
                .starts_with(|c: char| c.is_ascii_alphabetic())
                && self
                    .ocr_langs
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+_/".contains(c)),
            "OCR languages must look like eng or eng+deu"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Stats {
    pub screenshots: i64,
    /// Local time
    pub last_screenshot: Option<String>,
    pub waiting_for_ocr: i64,
    /// Size of the database
    pub bytes: i64,
    /// The part of it that deleted screenshots left behind. The file does not shrink, new ones go there.
    pub unused_bytes: i64,
    /// On how many days something was recorded
    pub days: i64,
}

/// A search result
#[derive(Serialize, Deserialize)]
pub struct Shot {
    pub id: i64,
    /// Local time
    pub time: String,
    pub screen: String,
    /// An excerpt, or `None` while the text is not recognised yet
    pub text: Option<String>,
}

pub struct Db(Connection);

/// A zero-byte file is a creation that never finished, not a database.
pub fn exists(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.len() > 0)
}

impl Db {
    pub fn create(path: &Path, password: &str) -> Result<Db> {
        ensure!(!exists(path), "A password is already set");
        ensure!(
            password.chars().count() >= 8,
            "The password needs at least 8 characters"
        );
        let db = Self::connect(path, password)?;
        db.save_settings(&Settings {
            mcp_token: crate::random_hex(),
            interval_secs: 30,
            ocr_langs: "eng".into(),
            keep_days: 0,
        })?;
        Ok(db)
    }

    pub fn open(path: &Path, password: &str) -> Result<Db> {
        ensure!(exists(path), "No password has been set yet");
        Self::connect(path, password)
    }

    fn connect(path: &Path, password: &str) -> Result<Db> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "cipher_log_level", "NONE")?; // a wrong password is no error for the log
        conn.pragma_update(None, "key", password)?;
        // Plain SQLite silently ignores `PRAGMA key` and would write cleartext.
        conn.query_row("PRAGMA cipher_version", [], |r| r.get::<_, String>(0))
            .context("This build has no SQLCipher, refusing to store anything unencrypted")?;
        match conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())) {
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
                bail!("Wrong password")
            }
            r => r?,
        }
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Db(conn))
    }

    pub fn settings(&self) -> Result<Settings> {
        let json: String = self
            .0
            .query_row("SELECT json FROM settings", [], |r| r.get(0))?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        s.validate()?;
        self.0.execute(
            "INSERT OR REPLACE INTO settings(id, json) VALUES (1, ?1)",
            [serde_json::to_string(s)?],
        )?;
        Ok(())
    }

    /// Extends the current activity period to `ts`, or starts a new one.
    pub fn touch_activity(&self, ts: i64) -> Result<()> {
        let extended = self.0.execute(
            "UPDATE activity SET ended = max(ended, ?1)
             WHERE id = (SELECT max(id) FROM activity) AND abs(ended - ?1) <= ?2",
            [ts, ACTIVITY_GAP_SECS],
        )?;
        if extended == 0 {
            self.0
                .execute("INSERT INTO activity(started, ended) VALUES (?1, ?1)", [ts])?;
        }
        Ok(())
    }

    pub fn add_shot(&self, ts: i64, screen: &str, image: &[u8]) -> Result<()> {
        self.0.execute(
            "INSERT INTO shots(ts, screen, image) VALUES (?1, ?2, ?3)",
            params![ts, screen, image],
        )?;
        Ok(())
    }

    pub fn delete_before(&self, ts: i64) -> Result<()> {
        self.0.execute("DELETE FROM shots WHERE ts < ?1", [ts])?;
        self.0
            .execute("DELETE FROM activity WHERE ended < ?1", [ts])?;
        Ok(())
    }

    /// The oldest screenshot that has no text yet.
    pub fn next_without_text(&self) -> Result<Option<(i64, Vec<u8>)>> {
        Ok(self
            .0
            .query_row(
                "SELECT id, image FROM shots WHERE ocr_done = 0 ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_text(&self, id: i64, text: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        if tx.execute(
            "UPDATE shots SET ocr_done = 1 WHERE id = ?1 AND ocr_done = 0",
            [id],
        )? == 1
        {
            tx.execute(
                "INSERT INTO ocr(rowid, text) VALUES (?1, ?2)",
                params![id, text],
            )?;
        }
        Ok(tx.commit()?)
    }

    pub fn stats(&self) -> Result<Stats> {
        Ok(self.0.query_row(
            "SELECT count(*), datetime(max(ts), 'unixepoch', 'localtime'),
                    (SELECT count(*) FROM shots WHERE ocr_done = 0),
                    (SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()),
                    (SELECT freelist_count * page_size FROM pragma_freelist_count(), pragma_page_size()),
                    (SELECT count(DISTINCT date(started, 'unixepoch', 'localtime')) FROM activity)
             FROM shots",
            [],
            |r| {
                Ok(Stats {
                    screenshots: r.get(0)?,
                    last_screenshot: r.get(1)?,
                    waiting_for_ocr: r.get(2)?,
                    bytes: r.get(3)?,
                    unused_bytes: r.get(4)?,
                    days: r.get(5)?,
                })
            },
        )?)
    }

    /// Turns local `YYYY-MM-DD[ HH:MM[:SS]]` bounds into unix times. A bare date as `to` includes
    /// that whole day.
    fn range(&self, from: Option<&str>, to: Option<&str>) -> Result<(i64, i64)> {
        let parse = |s: &str, shift: &str| -> Result<i64> {
            let looks_like_date =
                s.len() >= 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-';
            looks_like_date
                .then(|| {
                    self.0
                        .query_row("SELECT unixepoch(?1, ?2, 'utc')", [s, shift], |r| r.get(0))
                })
                .transpose()?
                .flatten()
                .with_context(|| format!("Bad time {s:?}, use YYYY-MM-DD or YYYY-MM-DD HH:MM"))
        };
        Ok((
            from.map_or(Ok(0), |s| parse(s, "+0 days"))?,
            to.map_or(Ok(i64::MAX), |s| {
                parse(s, if s.len() == 10 { "+1 days" } else { "+0 days" })
            })?,
        ))
    }

    pub fn timeline(&self, from: Option<&str>, to: Option<&str>) -> Result<Vec<Value>> {
        let (from, to) = self.range(from, to)?;
        self.rows(
            "SELECT datetime(started, 'unixepoch', 'localtime'), datetime(ended, 'unixepoch', 'localtime'),
                    (ended - started + 59) / 60,
                    (SELECT count(*) FROM shots WHERE ts BETWEEN started AND ended + ?3)
             FROM activity WHERE ended >= ?1 AND started < ?2 ORDER BY started",
            params![from, to, ACTIVITY_GAP_SECS],
            |r| {
                Ok(json!({
                    "start": r.get::<_, String>(0)?,
                    "end": r.get::<_, String>(1)?,
                    "minutes": r.get::<_, i64>(2)?,
                    "screenshots": r.get::<_, i64>(3)?,
                }))
            },
        )
    }

    /// Screenshots newest first, optionally only those whose text has every word of `query`.
    pub fn search(
        &self,
        query: Option<&str>,
        from: Option<&str>,
        to: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Shot>> {
        let (from, to) = self.range(from, to)?;
        // Quoting each word keeps FTS5 from reading user text as query syntax.
        let words: Vec<_> = query
            .unwrap_or_default()
            .split_whitespace()
            .map(|w| format!("\"{}\"*", w.replace('"', "\"\"")))
            .collect();
        let row = |r: &Row| {
            Ok(Shot {
                id: r.get(0)?,
                time: r.get(1)?,
                screen: r.get(2)?,
                text: r.get(3)?,
            })
        };
        if words.is_empty() {
            self.rows(
                "SELECT s.id, datetime(s.ts, 'unixepoch', 'localtime'), s.screen, substr(o.text, 1, 200)
                 FROM shots s LEFT JOIN ocr o ON o.rowid = s.id
                 WHERE s.ts >= ?1 AND s.ts < ?2 ORDER BY s.ts DESC, s.id DESC LIMIT ?3 OFFSET ?4",
                params![from, to, limit, offset],
                row,
            )
        } else {
            self.rows(
                "SELECT s.id, datetime(s.ts, 'unixepoch', 'localtime'), s.screen,
                        snippet(ocr, 0, '[', ']', '…', 32)
                 FROM ocr JOIN shots s ON s.id = ocr.rowid
                 WHERE ocr MATCH ?5 AND s.ts >= ?1 AND s.ts < ?2
                 ORDER BY s.ts DESC, s.id DESC LIMIT ?3 OFFSET ?4",
                params![from, to, limit, offset, words.join(" ")],
                row,
            )
        }
    }

    /// Time and screen name, recognised text, WebP image.
    pub fn shot(&self, id: i64) -> Result<(String, String, Vec<u8>)> {
        self.0
            .query_row(
                "SELECT datetime(s.ts, 'unixepoch', 'localtime') || ' on ' || s.screen,
                        coalesce(o.text, '(text not recognised yet)'), s.image
                 FROM shots s LEFT JOIN ocr o ON o.rowid = s.id WHERE s.id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .with_context(|| format!("There is no screenshot {id}"))
    }

    fn rows<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        f: impl FnMut(&Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        Ok(self
            .0
            .prepare(sql)?
            .query_map(params, f)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("work-history-test-{}", crate::random_hex()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("t.db");
        assert!(Db::create(&path, "short").is_err());

        let password = "it's a \"pass\" wörd";
        let db = Db::create(&path, password).unwrap();
        let ts = |s: &str| db.range(Some(s), None).unwrap().0;
        let (morning, evening) = (ts("2026-03-01 09:00"), ts("2026-03-01 18:00"));
        for t in [morning, morning + 60, morning + 100, evening] {
            db.touch_activity(t).unwrap();
        }
        db.add_shot(morning, "DP-1", b"PLAINTEXT-MARKER").unwrap();
        db.add_shot(evening, "DP-2", b"img2").unwrap();
        let (id, image) = db.next_without_text().unwrap().unwrap();
        assert_eq!(image, b"PLAINTEXT-MARKER");
        db.set_text(id, "error in foo-bar.rs: quarterly invoice")
            .unwrap();

        // Input 120 s apart merges, a longer break splits.
        let timeline = db.timeline(Some("2026-03-01"), Some("2026-03-01")).unwrap();
        assert_eq!(timeline.len(), 2);
        assert_eq!(timeline[0]["minutes"], 2);
        assert!(db.timeline(Some("2026-03-02"), None).unwrap().is_empty());
        assert!(db.timeline(Some("yesterday"), None).is_err());

        let hits = |q, from, to| db.search(q, from, to, 10, 0).unwrap().len();
        assert_eq!(hits(None, None, None), 2);
        assert_eq!(hits(Some("invoi foo-bar.rs"), None, None), 1);
        assert_eq!(hits(Some("invoice missing"), None, None), 0);
        assert_eq!(hits(Some("\" OR * NEAR( -"), None, None), 0); // no syntax error
        assert_eq!(hits(None, Some("2026-03-01 12:00"), Some("2026-03-01")), 1);

        // Deleting makes room inside the file, but not a smaller file.
        db.add_shot(morning, "DP-1", &[7; 1_000_000]).unwrap();
        db.touch_activity(evening + 86400).unwrap();
        let before = db.stats().unwrap();
        assert_eq!((before.screenshots, before.days), (3, 2));
        assert!(before.bytes > 1_000_000 && before.unused_bytes < 100_000);
        db.delete_before(evening).unwrap();
        let after = db.stats().unwrap();
        assert!(after.bytes == before.bytes && after.unused_bytes > 900_000);
        assert_eq!(hits(Some("invoice"), None, None), 0);
        assert_eq!(hits(None, None, None), 1);

        drop(db);
        assert!(Db::create(&path, "another password").is_err());
        assert_eq!(
            Db::open(&path, "wrong password").err().unwrap().to_string(),
            "Wrong password"
        );
        assert_eq!(
            Db::open(&path, password)
                .unwrap()
                .settings()
                .unwrap()
                .interval_secs,
            30
        );
        for f in std::fs::read_dir(&dir).unwrap() {
            let bytes = std::fs::read(f.unwrap().path()).unwrap();
            for secret in [
                &b"SQLite format 3"[..],
                b"PLAINTEXT-MARKER",
                b"invoice",
                b"mcp_token",
            ] {
                assert!(!bytes.windows(secret.len()).any(|w| w == secret));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
