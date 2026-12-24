use super::{needs_data, read_jsonl, Session};
use crate::adapters::{open_sqlite_readonly_busy, MAX_JSONL_LINE_BYTES, UUID_RE};
use crate::model::RawSession;
use anyhow::{ensure, Result};
use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

// DSH's event-row schema (v2/v3). The views resolve fork boundaries, including
// events physically stored in other segments. Keep both reads on one snapshot.
pub(super) fn parse(path: &Path) -> Result<Vec<RawSession>> {
    let mut conn = open_sqlite_readonly_busy(path)?;
    let tx = conn.transaction()?;
    let mut heads = tx.prepare(
        "SELECT session_id, header, head_segment_id, event_count
         FROM session_heads ORDER BY session_id",
    )?;
    let mut events = tx.prepare(
        "SELECT seq, type, time, codec, data FROM session_events
         WHERE session_id = ?1 ORDER BY seq",
    )?;
    let mut result = Vec::new();
    let mut sessions = heads.query([])?;
    while let Some(head) = sessions.next()? {
        let id = head.get_ref(0)?.as_str()?;
        let header: Value = serde_json::from_str(head.get_ref(1)?.as_str()?)?;
        ensure!(header["id"] == id, "DSH SQLite header ID mismatch");
        let mut session = Session::new(&header)?;
        let mut rows = events.query([id])?;
        let mut count = 0;
        let mut cold_count = None;
        while let Some(row) = rows.next()? {
            ensure!(row.get::<_, usize>(0)? == count, "DSH SQLite event gap");
            let codec = row.get::<_, i64>(3)?;
            count += 1;
            // Cold storage is all-or-nothing for an unshared root segment.
            if codec == 254 {
                if count == 1 {
                    let (archived, n) = read_cold(&tx, path, head.get(2)?)?;
                    ensure!(
                        archived.id == id
                            && archived.start == session.start
                            && archived.subagent == session.subagent,
                        "DSH cold archive header mismatch"
                    );
                    session = archived;
                    cold_count = Some(n);
                }
                ensure!(cold_count.is_some(), "mixed cold and inline DSH events");
                continue;
            }
            ensure!(
                cold_count.is_none() && matches!(codec, 0 | 1),
                "unreadable DSH SQLite event (codec {codec})"
            );
            let kind = row.get_ref(1)?.as_str()?;
            let time = row.get::<_, i64>(2)? as f64 / 1000.0;
            let data = if !needs_data(kind) {
                Value::Null
            } else if codec == 0 {
                let text = row.get_ref(4)?.as_str()?;
                ensure!(text.len() <= MAX_JSONL_LINE_BYTES, "oversized DSH event");
                serde_json::from_str(text)?
            } else {
                let blob = row.get_ref(4)?.as_blob()?;
                serde_json::from_slice(&zstd::bulk::decompress(blob, MAX_JSONL_LINE_BYTES)?)?
            };
            session.event(kind, Some(time), &data)?;
        }
        ensure!(
            count == head.get::<_, usize>(3)? && cold_count.unwrap_or(count) == count,
            "DSH SQLite event count mismatch"
        );
        if let Some(raw) = session.finish(path, 10) {
            result.push(raw);
        }
    }
    Ok(result)
}

fn read_cold(db: &Connection, path: &Path, segment: i64) -> Result<(Session, usize)> {
    let (uuid, checksum, bytes): (String, String, u64) = db.query_row(
        "SELECT archive, sha256, bytes FROM cold_segments WHERE segment_id = ?1",
        [segment],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    // DSH stores a UUID, never a path. Do not follow sidecar symlinks.
    ensure!(
        uuid.len() == 36 && UUID_RE.is_match(&uuid),
        "invalid DSH archive UUID"
    );
    let mut name = path.as_os_str().to_owned();
    name.push(".cold");
    let directory = PathBuf::from(name);
    ensure!(
        fs::symlink_metadata(&directory)?.is_dir(),
        "invalid DSH archive directory"
    );
    let archive = directory.join(format!("{uuid}.jsonl.zst"));
    let meta = fs::symlink_metadata(&archive)?;
    ensure!(
        meta.is_file() && meta.len() == bytes && bytes <= 257 * 1024 * 1024,
        "invalid DSH cold archive file or size"
    );
    let mut body = Vec::with_capacity(bytes as usize + 1);
    File::open(archive)?
        .take(bytes + 1)
        .read_to_end(&mut body)?;
    ensure!(
        body.len() as u64 == bytes && hex::encode(Sha256::digest(&body)) == checksum,
        "DSH cold archive checksum mismatch"
    );
    let decoder =
        crate::adapters::zstd_reader(body.as_slice(), 28, crate::adapters::MAX_JSONL_BYTES)?;
    read_jsonl(decoder, true)
}
