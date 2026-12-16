//! On-disk spool: batches the server could not take are kept in one file,
//! one JSON array of rows per line, and read back when sending works again.
//! The file is capped so that a long outage cannot fill the disk.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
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

    /// Appends one batch, or its newest rows when the spool cannot hold them
    /// all, and returns how many were left out; fails when no row fits or the
    /// file is not writable.
    pub fn append(&self, rows: &[LogRecord]) -> io::Result<usize> {
        let size = fs::metadata(&self.path).map_or(0, |meta| meta.len());
        // The brackets and the newlines around the line.
        let mut room = MAX_SPOOL_BYTES.saturating_sub(size + 3);
        let mut newest = Vec::new();
        for row in rows.iter().rev() {
            let json = serde_json::to_vec(row).map_err(io::Error::other)?;
            let Some(left) = room.checked_sub(json.len() as u64 + 1) else {
                break;
            };
            room = left;
            newest.push(json);
        }
        if newest.is_empty() && !rows.is_empty() {
            return Err(io::Error::other("spool full"));
        }
        let left_out = rows.len() - newest.len();
        newest.reverse();
        let mut line = vec![b'['];
        line.extend(newest.join(&b','));
        line.extend_from_slice(b"]\n");
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        // After a write cut short, start a new line so this batch stays readable.
        let mut last = *b"\n";
        if size > 0 {
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
        }
        if last != *b"\n" {
            line.insert(0, b'\n');
        }
        file.write_all(&line)?;
        Ok(left_out)
    }

    /// Takes whole batches, oldest first, up to `room` rows; the rest stays. A
    /// first batch larger than `room` is taken in parts, else it would stay
    /// there and hold back all the others.
    pub fn take(&self, room: usize) -> io::Result<Vec<LogRecord>> {
        if room == 0 || !self.path.exists() {
            return Ok(Vec::new());
        }
        // A cut may fall inside a character: only that line is unreadable.
        let bytes = fs::read(&self.path)?;
        let content = String::from_utf8_lossy(&bytes);
        let mut rows = Vec::new();
        let mut kept = String::new();

        for line in content.lines().filter(|line| !line.trim().is_empty()) {
            if !kept.is_empty() {
                kept.push_str(line);
                kept.push('\n');
                continue;
            }
            // An unreadable line (a write cut short) is skipped, not kept forever.
            let Ok(mut batch) = serde_json::from_str::<Vec<LogRecord>>(line) else {
                continue;
            };
            if rows.is_empty() && batch.len() > room {
                let rest = batch.split_off(room);
                kept.push_str(&serde_json::to_string(&rest).map_err(io::Error::other)?);
                kept.push('\n');
                rows = batch;
                continue;
            }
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

    fn messages(rows: Vec<LogRecord>) -> Vec<String> {
        rows.into_iter().map(|row| row.message).collect()
    }

    #[test]
    fn a_batch_larger_than_the_room_is_taken_in_parts() {
        let dir = temp_dir("parts");
        let spool = Spool::new(&dir);
        spool.append(&[row("a"), row("b"), row("c")]).unwrap();
        spool.append(&[row("d")]).unwrap();

        assert_eq!(messages(spool.take(2).unwrap()), ["a", "b"]);
        assert_eq!(messages(spool.take(2).unwrap()), ["c", "d"]);
        assert!(!spool.path().exists());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_batch_too_large_for_the_spool_keeps_its_newest_rows() {
        let dir = temp_dir("newest");
        let spool = Spool::new(&dir);
        let half = "x".repeat(MAX_SPOOL_BYTES as usize / 2);

        let left_out = spool.append(&[row(&half), row(&half), row("last")]);

        assert_eq!(left_out.unwrap(), 1);
        assert!(fs::metadata(spool.path()).unwrap().len() <= MAX_SPOOL_BYTES);
        assert_eq!(messages(spool.take(10).unwrap()), [half.as_str(), "last"]);

        fs::remove_dir_all(dir).ok();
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

    #[test]
    fn a_write_cut_short_loses_only_its_own_batch() {
        let dir = temp_dir("cut");
        let spool = Spool::new(&dir);
        spool.append(&[row("a")]).unwrap();
        // Cut in the middle of a character, before the end of the line.
        OpenOptions::new()
            .append(true)
            .open(spool.path())
            .unwrap()
            .write_all(b"[{\"message\":\"caf\xc3")
            .unwrap();
        spool.append(&[row("b")]).unwrap();

        let rows: Vec<String> = spool
            .take(10)
            .unwrap()
            .into_iter()
            .map(|r| r.message)
            .collect();
        assert_eq!(rows, ["a", "b"]);
        assert!(!spool.path().exists());

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn nothing_is_taken_without_room_or_file() {
        let dir = temp_dir("none");
        let spool = Spool::new(&dir);
        assert!(spool.take(10).unwrap().is_empty());
        spool.append(&[row("a")]).unwrap();
        assert!(spool.take(0).unwrap().is_empty());
        assert!(spool.path().exists());

        fs::remove_dir_all(dir).ok();
    }
}
