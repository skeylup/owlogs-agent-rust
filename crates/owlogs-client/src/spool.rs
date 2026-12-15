//! On-disk spool: batches the server could not take are kept in one file,
//! one JSON array of rows per line, and read back when sending works again.
//! The file is capped so that a long outage cannot fill the disk.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use owlogs_protocol::LogRecord;

/// Largest spool file; batches beyond it are dropped.
pub const MAX_SPOOL_BYTES: u64 = 10 * 1024 * 1024;
const FILE_NAME: &str = "owlogs-client.spool.ndjson";

#[derive(Debug, Clone)]
pub struct Spool {
    path: PathBuf,
}

impl Spool {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(FILE_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one batch; fails when the spool is full or not writable.
    pub fn append(&self, rows: &[LogRecord]) -> io::Result<()> {
        let mut line = serde_json::to_vec(rows).map_err(io::Error::other)?;
        line.push(b'\n');
        let size = fs::metadata(&self.path).map_or(0, |meta| meta.len());
        if size + line.len() as u64 > MAX_SPOOL_BYTES {
            return Err(io::Error::other("spool full"));
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(&line)
    }

    /// Takes whole batches, oldest first, up to `room` rows; the rest stays.
    pub fn take(&self, room: usize) -> io::Result<Vec<LogRecord>> {
        if room == 0 || !self.path.exists() {
            return Ok(Vec::new());
        }
        let content = fs::read_to_string(&self.path)?;
        let mut rows = Vec::new();
        let mut kept = String::new();

        for line in content.lines().filter(|line| !line.trim().is_empty()) {
            if !kept.is_empty() {
                kept.push_str(line);
                kept.push('\n');
                continue;
            }
            // An unreadable line (a write cut short) is skipped, not kept forever.
            let Ok(batch) = serde_json::from_str::<Vec<LogRecord>>(line) else {
                continue;
            };
            if rows.len() + batch.len() > room {
                kept.push_str(line);
                kept.push('\n');
                continue;
            }
            rows.extend(batch);
        }

        if kept.is_empty() {
            fs::remove_file(&self.path)?;
        } else {
            let partial = self.path.with_extension("tmp");
            fs::write(&partial, kept)?;
            fs::rename(&partial, &self.path)?;
        }

        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(message: &str) -> LogRecord {
        LogRecord {
            message: message.to_owned(),
            ..LogRecord::default()
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("owlogs-spool-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn batches_come_back_oldest_first_within_the_room() {
        let dir = temp_dir("room");
        let spool = Spool::new(&dir);
        spool.append(&[row("a"), row("b")]).unwrap();
        spool.append(&[row("c"), row("d")]).unwrap();

        let first: Vec<String> = spool
            .take(3)
            .unwrap()
            .into_iter()
            .map(|r| r.message)
            .collect();
        assert_eq!(first, ["a", "b"]);
        let rest: Vec<String> = spool
            .take(10)
            .unwrap()
            .into_iter()
            .map(|r| r.message)
            .collect();
        assert_eq!(rest, ["c", "d"]);
        assert!(!spool.path().exists());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_full_spool_refuses_more() {
        let dir = temp_dir("full");
        let spool = Spool::new(&dir);
        let big = LogRecord {
            message: "x".repeat(MAX_SPOOL_BYTES as usize),
            ..LogRecord::default()
        };

        assert!(spool.append(&[big]).is_err());
        assert!(spool.take(10).unwrap().is_empty());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_broken_line_is_skipped() {
        let dir = temp_dir("broken");
        let spool = Spool::new(&dir);
        spool.append(&[row("a")]).unwrap();
        OpenOptions::new()
            .append(true)
            .open(spool.path())
            .unwrap()
            .write_all(b"[{\"message\":\"cut\n")
            .unwrap();
        spool.append(&[row("b")]).unwrap();

        let rows: Vec<String> = spool
            .take(10)
            .unwrap()
            .into_iter()
            .map(|r| r.message)
            .collect();
        assert_eq!(rows, ["a", "b"]);

        fs::remove_dir_all(dir).ok();
    }
}
