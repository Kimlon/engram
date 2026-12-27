//! Lossless grouping of common single-token OR queries. The authoritative
//! scorer is FTS5. Only reuse a score for rows with equal document length
//! and identical BM25 weighted counts for *each* phrase of the query.
use anyhow::Result;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

// The build samples a bounded vocabulary. Other words, phrases, scoped
// queries and older databases remain on the native path. Store no plaintext.
// Limit the temporary column matrix to about 31 MiB.
pub(crate) const MAX_SIZE: usize = 250_000;

const WORDS: usize = 128;
// Keep even the length column below the inline cell limit of a 16 KiB
// page and invalidate at most 1024 rows per change. The triggers below
// use the same shift; tests exercise both sides of a block boundary.
const BLOCK: usize = 1 << 10;
const TERMS: usize = 12;
pub(crate) const MIN_SIZE: usize = 1536;
pub(super) const BM25: &str = "-bm25(sessions_fts, 10.0, 8.0, 5.0, 6.0, 4.0, 1.5)";
// Twice the corresponding SQLite column weights. All possible sums before
// saturation are exactly representable as doubles. Saturation means unknown.
const SCALES: [u8; 6] = [20, 16, 10, 12, 8, 3];

pub(crate) struct Lexicon {
    entries: Vec<String>,
    heads: Box<[u8]>,
    next: Vec<u8>,
}
// A small collision chain avoids hashing every repeated word. Always
// compare the actual bytes before using a slot.
fn slot(word: &str) -> usize {
    let w = word.as_bytes();
    let len = w.len();
    let h = u32::from(w[0])
        | (u32::from(w[len >> 1]) << 8)
        | (u32::from(w[len - 1]) << 16)
        | ((len as u32) << 24);
    (h.wrapping_mul(0x9e3779b1) >> 20) as usize
}
pub(crate) struct Row {
    len: u16,
    freqs: [u8; WORDS],
}
// Only this subset of unicode61 consists entirely of unchanged token
// characters. An unfamiliar character in any column sends the entire
// document to SQLite. This also handles non-ASCII case and accent folds.
fn simple(c: char) -> bool {
    c.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fa5}').contains(&c)
}
fn pieces(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
}
impl Lexicon {
    pub(crate) fn select<'a>(sample: impl Iterator<Item = &'a str>) -> Self {
        let mut counts = HashMap::<&str, usize>::new();
        for word in sample.flat_map(pieces).take(16384) {
            if word.len() <= 64 && word.chars().all(|c| simple(c) && !c.is_ascii_uppercase()) {
                *counts.entry(word).or_default() += 1;
            }
        }
        let mut words = counts
            .into_iter()
            .filter(|(_, n)| *n > 1)
            .collect::<Vec<_>>();
        words.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let mut s = Self {
            heads: vec![255; 4096].into_boxed_slice(),
            entries: Vec::new(),
            next: Vec::new(),
        };
        for (word, _) in words.into_iter().take(WORDS) {
            let i = s.entries.len() as u8;
            s.entries.push(word.to_owned());
            s.next.push(std::mem::replace(&mut s.heads[slot(word)], i));
        }
        s
    }
    fn find(&self, w: &str) -> Option<usize> {
        let mut i = self.heads[slot(w)];
        while i != 255 {
            let at = i as usize;
            if self.entries[at] == w {
                return Some(at);
            }
            i = self.next[at];
        }
        None
    }
    // Identify ASCII separators and validate unicode61's unchanged subset
    // in the same pass. Interior NULs, uppercase and unknown folds force
    // native scoring for the whole FTS row.
    fn count(&self, text: &str) -> Option<(u16, [u8; WORDS])> {
        let mut n = 0u16;
        let mut counts = [0u8; WORDS];
        let mut word = |tok: &str| -> Option<()> {
            if tok.len() > 128 {
                return None;
            }
            if !tok.is_empty() {
                n = n.checked_add(1)?;
                if let Some(slot) = self.find(tok) {
                    counts[slot] = counts[slot].saturating_add(1);
                }
            }
            Some(())
        };
        let mut start = 0;
        for (k, c) in text.char_indices() {
            if c.is_ascii() && !c.is_ascii_alphanumeric() {
                if c == '\0' {
                    return None;
                }
                word(&text[start..k])?;
                start = k + 1;
            } else if !simple(c) || c.is_ascii_uppercase() {
                return None;
            }
        }
        word(&text[start..])?;
        Some((n, counts))
    }
    pub(crate) fn rows(
        &self,
        values: &[String],
        cols: impl Iterator<Item = [usize; 6]>,
    ) -> Vec<Row> {
        let parse = |text: &String| self.count(text);
        use rayon::prelude::*;
        let pieces: Vec<_> = if values.len() >= 32 {
            values.par_iter().map(parse).collect()
        } else {
            values.iter().map(parse).collect()
        };
        cols.map(|col| {
            let mut out = Row {
                len: 0,
                freqs: [0; WORDS],
            };
            for (slot, w) in col.into_iter().zip(SCALES) {
                let Some((n, counts)) = &pieces[slot] else {
                    out.len = 0;
                    break;
                };
                let Some(len) = out.len.checked_add(*n) else {
                    out.len = 0;
                    break;
                };
                out.len = len;
                for (dst, c) in out.freqs.iter_mut().zip(counts) {
                    *dst = dst.saturating_add(c.saturating_mul(w));
                }
            }
            out
        })
        .collect()
    }
    pub(crate) fn save(&self, db: &Connection, rows: &[Row]) -> Result<()> {
        let n_valid = rows.iter().filter(|r| r.len > 0).count();
        if n_valid < MIN_SIZE || n_valid < rows.len() / 2 {
            return Ok(());
        }
        // FTS5 writes a row in its document-size table for each posting
        // row, including replacements by an older client. Observe these
        // changes with triggers. Never write to the shadow tables here.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS search_freq_v1 (
                block INTEGER NOT NULL, word BLOB NOT NULL, data BLOB NOT NULL,
                PRIMARY KEY(block,word)) WITHOUT ROWID;
             DELETE FROM search_freq_v1;
             CREATE TRIGGER IF NOT EXISTS engram_freq_i AFTER INSERT ON sessions_fts_docsize WHEN NEW.id>0 BEGIN
              DELETE FROM search_freq_v1 WHERE block=((NEW.id-1)>>10);
             END;
             CREATE TRIGGER IF NOT EXISTS engram_freq_d AFTER DELETE ON sessions_fts_docsize WHEN OLD.id>0 BEGIN
              DELETE FROM search_freq_v1 WHERE block=((OLD.id-1)>>10);
             END;
             CREATE TRIGGER IF NOT EXISTS engram_freq_u AFTER UPDATE ON sessions_fts_docsize BEGIN
              DELETE FROM search_freq_v1 WHERE block IN (((OLD.id-1)>>10),((NEW.id-1)>>10));
             END;"
        )?;
        self.write(db, 0, rows)
    }

    fn write(&self, db: &Connection, first: usize, rows: &[Row]) -> Result<()> {
        let mut save = db.prepare("INSERT INTO search_freq_v1 VALUES(?1,?2,?3)")?;
        let mut buf = Vec::with_capacity(BLOCK * 2 + 32);
        let mut packed = Vec::with_capacity(BLOCK + 32);
        for (offset, batch) in rows.chunks(BLOCK).enumerate() {
            let key = first + offset;
            let mut write = |word: &str, data: &mut Vec<u8>| -> Result<()> {
                let hash = digest(key, word, data);
                pack(data, &mut packed);
                let out = if packed.is_empty() {
                    &mut *data
                } else {
                    &mut packed
                };
                out.extend_from_slice(&hash);
                save.execute(params![
                    key,
                    Sha256::digest(word.as_bytes()).as_slice(),
                    out.as_slice()
                ])?;
                data.clear();
                Ok(())
            };
            for r in batch {
                buf.extend_from_slice(&r.len.to_le_bytes())
            }
            write("", &mut buf)?;
            for (k, word) in self.entries.iter().enumerate() {
                buf.extend(batch.iter().map(|r| r.freqs[k]));
                write(word, &mut buf)?;
            }
        }

        Ok(())
    }
}
// Store a constant or sparse column as its first value followed by
// (index, exception) pairs. Use the shorter form only, so that dense
// columns need neither a format byte nor a decode pass.
fn pack(data: &[u8], packed: &mut Vec<u8>) {
    packed.clear();
    packed.push(data[0]);
    for (i, &v) in data.iter().enumerate() {
        if v != data[0] {
            if packed.len() + 3 >= data.len() {
                packed.clear();
                return;
            }
            packed.extend_from_slice(&(i as u16).to_le_bytes());
            packed.push(v);
        }
    }
}

fn column(
    stmt: &mut rusqlite::Statement<'_>,
    block: usize,
    word: &str,
    size: usize,
) -> Result<Option<Vec<u8>>> {
    let mut rows = stmt.query(params![block, Sha256::digest(word.as_bytes()).as_slice()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let bytes = row.get_ref(0)?.as_blob()?;
    anyhow::ensure!(
        bytes.len() >= 33 && bytes.len() <= size + 32,
        "invalid column"
    );
    let (data, hash) = bytes.split_at(bytes.len() - 32);
    let out = if data.len() == size {
        data.to_vec()
    } else {
        let (pairs, tail) = data[1..].as_chunks::<3>();
        anyhow::ensure!(tail.is_empty(), "invalid column alignment");
        let mut out = vec![data[0]; size];
        for &[lo, hi, v] in pairs {
            let i = usize::from(u16::from_le_bytes([lo, hi]));
            anyhow::ensure!(i < size, "invalid frequency index");
            out[i] = v;
        }
        out
    };
    // Bind the exact decoded length and all values to the word and range.
    anyhow::ensure!(
        digest(block, word, &out) == hash,
        "invalid frequency digest"
    );
    Ok(Some(out))
}
fn digest(key: usize, word: &str, bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update((key as u64).to_le_bytes());
    h.update((word.len() as u64).to_le_bytes());
    h.update(word.as_bytes());
    h.update(bytes);
    h.finalize().into()
}
// Only accept the disjunction emitted by build_fts_or_query. Reject
// escaping, column filters, wildcards and multi-token quoted phrases.
fn terms(q: &str) -> Option<Vec<&str>> {
    let words: Vec<_> = q
        .split(" OR ")
        .map(|s| s.strip_prefix('"')?.strip_suffix('"'))
        .collect::<Option<_>>()?;
    if words.len() > TERMS
        || words.iter().any(|w| {
            w.is_empty() || w.len() > 64 || w.chars().any(|c| !simple(c) || c.is_ascii_uppercase())
        })
    {
        None
    } else {
        Some(words)
    }
}

#[derive(Default)]
pub(super) struct Postings {
    present: HashMap<String, Vec<u8>>,
}
impl Postings {
    pub(super) fn extend(&mut self, other: Self) {
        self.present.extend(other.present);
    }
    pub(super) fn miss(&mut self, q: &str) {
        if let Some(words) = terms(q) {
            for word in words {
                self.present.insert(word.to_owned(), Vec::new());
            }
        }
    }
    pub(super) fn apply(&self, words: &[String], mut vote: impl FnMut(i64)) -> bool {
        if words.iter().any(|w| !self.present.contains_key(w)) {
            return false;
        }
        for w in words {
            for (at, &v) in self.present[w].iter().enumerate() {
                if v != 0 {
                    vote((at + 1) as i64);
                }
            }
        }
        true
    }
}

fn available(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*)=4 FROM sqlite_schema
         WHERE (name='search_freq_v1' AND type='table') OR
            (name IN ('engram_freq_i','engram_freq_d','engram_freq_u')
             AND type='trigger' AND tbl_name='sessions_fts_docsize')",
        [],
        |r| r.get::<_, bool>(0),
    )
}

/// Recompute small invalidated ranges from the token stream actually stored
/// by FTS5. A partial or oversized range stays on the native query path.
/// We don't retain old column data across a delete or replacement.
pub(super) fn repair(db: &Connection, changed: &[i64]) -> Result<()> {
    if !available(db)? || !crate::db::fts_compatible(db)? {
        return Ok(());
    }
    let max: Option<usize> = db.query_row(
        "SELECT CASE WHEN (SELECT min(doc_id) FROM sessions)=1 AND
             (SELECT count(*) FROM sessions)=(SELECT max(doc_id) FROM sessions)
            THEN (SELECT max(doc_id) FROM sessions) END",
        [],
        |row| row.get(0),
    )?;
    let Some(n) = max.filter(|n| (MIN_SIZE..=MAX_SIZE).contains(n)) else {
        return Ok(());
    };
    let mut keys = Vec::new();
    for &id in changed {
        if (1..=n as i64).contains(&id) {
            keys.push((id as usize - 1) / BLOCK);
        }
    }
    keys.dedup();
    if keys.is_empty() || keys.len() > 16 {
        return Ok(());
    }
    let mut stmt = db.prepare(
        "SELECT rowid,title_tok,tags_tok,prompts_tok,conclusions_tok,artifacts_tok,body_tok
         FROM sessions_fts WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid",
    )?;
    let mut budget = 32 * 1024 * 1024usize;
    let mut values = Vec::<String>::with_capacity(BLOCK * 6);
    let mut read = |start: usize, end: usize, out: &mut Vec<String>| -> Result<bool> {
        out.resize_with((end - start + 1) * 6, String::new);
        let mut bytes = 0usize;
        let mut rows = stmt.query(params![start, end])?;
        for id in start..=end {
            let Some(row) = rows.next()? else {
                return Ok(false);
            };
            if row.get::<_, usize>(0)? != id {
                return Ok(false);
            }
            for i in 1..=6 {
                let Ok(text) = row.get_ref(i)?.as_str() else {
                    return Ok(false);
                };
                bytes += text.len();
                if bytes > 6 * 1024 * 1024 || text.len() > budget {
                    return Ok(false);
                }
                budget -= text.len();
                let slot = &mut out[(id - start) * 6 + i - 1];
                slot.clear();
                slot.push_str(text);
            }
        }
        Ok(true)
    };
    // Sample the beginning of the archive, as on an initial build.
    if !read(1, 32, &mut values)? {
        return Ok(());
    }
    let lex = Lexicon::select(values.iter().map(String::as_str));
    let mut keys = keys.into_iter();
    let mut load = |buffer: &mut Vec<String>| -> Result<Option<usize>> {
        for key in keys.by_ref() {
            if read(key * BLOCK + 1, n.min((key + 1) * BLOCK), buffer)? {
                return Ok(Some(key));
            }
        }
        Ok(None)
    };
    // Read the following block on the SQLite thread while workers count
    // the previous one. Both buffers are covered by the same byte budget.
    let mut next = Vec::new();
    let mut current = load(&mut values)?;
    while let Some(key) = current {
        let mut rows = Vec::new();
        current = rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                rows = lex.rows(
                    &values,
                    (0..values.len() / 6).map(|i| std::array::from_fn(|j| i * 6 + j)),
                );
            });
            load(&mut next)
        })?;
        if rows.iter().filter(|r| r.len > 0).count() * 2 >= rows.len() {
            db.execute("DELETE FROM search_freq_v1 WHERE block=?1", [key])?;
            lex.write(db, key, &rows)?;
        }
        std::mem::swap(&mut values, &mut next);
    }
    Ok(())
}

pub(super) fn grouped(
    hits: &mut Postings,
    conn: &Connection,
    max: i64,
    q: &str,
    mask: Option<&[u8]>,
    score: &str,
) -> Result<Option<Vec<(i64, f64)>>> {
    if max < MIN_SIZE as i64 || max > MAX_SIZE as i64 {
        return Ok(None);
    }
    let Some(terms) = terms(q) else {
        return Ok(None);
    };
    let ok = available(conn)?;
    if !ok
        || !conn
            .prepare("SELECT 1 FROM sessions_fts WHERE sessions_fts MATCH ?1 LIMIT 1 OFFSET 191")?
            .exists([q])?
    {
        return Ok(None);
    }
    let mut stmt = conn.prepare("SELECT data FROM search_freq_v1 WHERE block=?1 AND word=?2")?;
    let voting = mask.is_none();
    let mut known: Vec<Vec<u8>> = terms.iter().map(|_| Vec::new()).collect();
    let mut unknown = Vec::new();
    let mut absent = std::collections::HashSet::new();
    let mut repr = HashMap::<(u16, [u8; TERMS]), i64>::new();
    let mut alias = Vec::new();
    let mut included = vec![0u8; max as usize];
    let mut high = 0;
    let mut uncovered = 0;
    // A missing length block means every row in that range must be
    // scored natively. Missing words require a separate MATCH probe before
    // accepting the remaining frequency groups.
    for (block, flags) in included.chunks_mut(BLOCK).enumerate() {
        let Some(lens) = column(&mut stmt, block, "", flags.len() * 2)? else {
            for (k, f) in flags.iter_mut().enumerate() {
                let at = block * BLOCK + k;
                if mask.is_none_or(|m| m.get(at) == Some(&1)) {
                    *f = 1;
                    high = at as i64 + 1;
                }
            }
            uncovered += flags.len();
            continue;
        };
        let mut weights = vec![[0u8; TERMS]; flags.len()];
        for (j, word) in terms.iter().enumerate() {
            if absent.contains(word) {
                continue;
            }
            if let Some(freq) = column(&mut stmt, block, word, flags.len())? {
                if voting {
                    known[j].extend_from_slice(&freq);
                }
                for (data, val) in weights.iter_mut().zip(freq) {
                    data[j] = val;
                }
            } else {
                absent.insert(*word);
                unknown.push(*word);
            }
        }
        for (k, ((f, w), len)) in flags
            .iter_mut()
            .zip(weights)
            .zip(lens.as_chunks::<2>().0)
            .enumerate()
        {
            let id = block * BLOCK + k + 1;
            if mask.is_some_and(|m| m.get(id - 1) != Some(&1)) {
                continue;
            }
            let id = id as i64;
            let len = u16::from_le_bytes(*len);
            if len == 0 || w.contains(&255) {
                *f = 1;
                high = id;
                uncovered += 1;
                continue;
            }
            if w == [0; TERMS] {
                continue;
            }
            let parent = *repr.entry((len, w)).or_insert(id);
            if parent == id {
                *f = 1;
                high = id;
            }
            alias.push((id, parent));
        }
    }
    if alias.len() < 192 || repr.len() * 2 >= alias.len() || uncovered * 2 > max as usize {
        return Ok(None);
    }
    if !unknown.is_empty() {
        let text = unknown
            .iter()
            .map(|word| format!("\"{word}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        // A rare identifier often accompanies a frequent word (e.g. a
        // class name plus its components). Score its own rows natively.
        // If the exception is a representative, don't reuse its score.
        let mut stmt = conn.prepare(
            "SELECT rowid FROM sessions_fts WHERE sessions_fts MATCH ?1
             AND rowid BETWEEN 1 AND ?2 LIMIT 65",
        )?;
        let mut rows = stmt.query(params![text, max])?;
        let mut rare = 0;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            let at = id as usize - 1;
            if rare == 64 || included[at] != 0 || mask.is_some_and(|m| m.get(at) != Some(&1)) {
                return Ok(None);
            }
            high = high.max(id);
            included[at] = 2;
            rare += 1;
        }
        if rare > 0 {
            alias.retain(|(id, _)| included[*id as usize - 1] != 2);
            for flag in &mut included {
                *flag = (*flag).min(1);
            }
            // The combined probe doesn't identify the matching word. A
            // concept involving one of these columns still uses MATCH.
            absent.clear();
        }
    }
    // All phrase IDFs and the average length are common to the MATCH.
    // Use SQLite's own score for a representative of every equal tuple,
    // for *all* negative chunk IDs and for any unverified positive row.
    let mut scores = vec![None; max as usize + 1];
    let mut out = Vec::with_capacity(alias.len() + uncovered);
    let mut query = conn.prepare(&format!(
        "SELECT rowid, CASE WHEN rowid>0 THEN rowid ELSE coalesce(
            (SELECT s.doc_id FROM session_chunks c JOIN sessions s ON s.doc_id=c.doc_id
             WHERE c.chunk_id=-sessions_fts.rowid),0)
            END,{score}
         FROM sessions_fts WHERE sessions_fts MATCH ?1
            AND rowid<=?3 AND (rowid<=0 OR substr(?2,rowid,1)=x'01')"
    ))?;
    let mut rows = query.query(params![q, included, high])?;
    while let Some(row) = rows.next()? {
        let rowid = row.get::<_, i64>(0)?;
        let id = row.get::<_, i64>(1)?;
        let score = row.get::<_, f64>(2)?.max(0.0);
        if rowid > 0 {
            scores[id as usize] = Some(score);
        }
        if id > 0 {
            out.push((id, score));
        }
    }
    for (id, repr) in alias {
        if id != repr {
            let Some(score) = scores[repr as usize] else {
                return Ok(None);
            };
            out.push((id, score));
        }
    }
    // Only complete columns can answer positive concept membership.
    // A saturated column or an unrecognized row needs the native scan.
    if voting && uncovered == 0 {
        for (&word, values) in terms.iter().zip(known) {
            if values.len() == max as usize || absent.contains(word) {
                hits.present.insert(word.to_owned(), values);
            }
        }
    }
    Ok(Some(out))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    const SCORE: &str = BM25;

    fn indexed() -> Result<(tempfile::TempDir, Database, i64)> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path())?;
        let tx = db.conn.unchecked_transaction()?;
        let values = vec![
            "sqlite search search 数据库".to_owned(),
            "sqlite sqlite 接口".to_owned(),
            "index-v1.3 端口 auth".to_owned(),
            "auth search".to_owned(),
            "unrelated python".to_owned(),
            "".to_owned(),
            "auth login postgres".to_owned(),
            "auth ".repeat(500),
            "AUTḢ 版本 K".to_owned(),
            "auth other ".repeat(250),
        ];
        let lex = Lexicon::select(values[..7].iter().cycle().take(80).map(String::as_str));
        let n = (BLOCK * 2 + 510) as i64;
        let indices: Vec<[usize; 6]> = (1..=n)
            .map(|id| {
                let mut cols = [0, 1, 2, 3, 4, 5];
                cols.rotate_left((id % 6) as usize);
                if id % 11 == 3 {
                    cols[3] = 6;
                }
                if id % 173 == 7 {
                    cols[0] = 7;
                }
                if id == 180 {
                    // Same length and saturated field as 174, a different
                    // native term frequency. It must not share its score.
                    cols = [9, 1, 2, 3, 4, 5];
                } else if id == 174 {
                    cols = [7, 1, 2, 3, 4, 5];
                }
                if id % 233 == 6 {
                    cols[2] = 8;
                }
                cols
            })
            .collect();
        let mut insert = tx.prepare("INSERT INTO sessions_fts VALUES (?1,?2,?3,?4,?5,?6)")?;
        for cols in &indices {
            insert.execute(cols.map(|i| &values[i]))?;
        }
        drop(insert);
        tx.execute_batch("INSERT INTO sessions SELECT 1,'sid','id','codex','title','user','/wk',0,
            1,0,0,0,'file','raw.md','[]','[]','[]','[]','[]','[]','[]','hash';
            INSERT INTO session_chunks VALUES (1,1,'assistant',0,10,20);
            INSERT INTO sessions_fts(rowid,body_tok) VALUES (-1,'auth sqlite'),(-9,'missing auth');")?;
        let rows = lex.rows(&values, indices.into_iter());
        lex.save(&tx, &rows)?;
        tx.commit()?;
        Ok((dir, db, n))
    }

    fn compare(conn: &Connection, n: i64, q: &str, mask: Option<&[u8]>) -> Result<()> {
        let mut expected = Vec::new();
        let mut query = conn.prepare(&format!(
            "SELECT rowid, {SCORE} FROM sessions_fts WHERE sessions_fts MATCH ?1"
        ))?;
        let mut rows = query.query([q])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            if id < -1 || (id > 0 && mask.is_some_and(|m| m.get(id as usize - 1) != Some(&1))) {
                continue;
            }
            expected.push((id.max(1), row.get::<_, f64>(1)?.max(0.).to_bits()));
        }
        // Require the fast path, even when agreement by fallback would be easy.
        let grouped = grouped(&mut Postings::default(), conn, n, q, mask, SCORE)?
            .expect("expected a useful set of equal frequencies");
        let mut got = grouped
            .into_iter()
            .map(|(id, score)| (id, score.to_bits()))
            .collect::<Vec<_>>();
        got.sort_unstable();
        expected.sort_unstable();
        assert_eq!(expected.len(), got.len(), "{q}");
        for (a, b) in expected.into_iter().zip(got) {
            assert_eq!(a, b, "{q}");
        }
        Ok(())
    }

    #[test]
    fn rebuilding_partial_and_edited_blocks_uses_canonical_tokens() -> Result<()> {
        let (_dir, db, n) = indexed()?;
        let tx = db.conn.unchecked_transaction()?;
        tx.execute(
            "WITH RECURSIVE seq(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM seq WHERE i<?1)
             INSERT INTO sessions SELECT i, 'new-'||i, 'sid-'||i, 'codex', 'topic', 'user',
             '/wk',0,1,0,0,0,'file','raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM seq",
            [n],
        )?;
        let blocks = || {
            tx.query_row(
                "SELECT count(DISTINCT block) FROM search_freq_v1",
                [],
                |r| r.get::<_, usize>(0),
            )
        };
        let query = "\"auth\" OR \"sqlite\"";
        tx.execute_batch(
            "UPDATE sessions_fts SET body_tok='sqlite sqlite auth' WHERE rowid IN (10,1024,1025,2049);"
        )?;
        assert_eq!(blocks()?, 0);
        repair(&tx, &[10, 1024, 1025, 2049])?;
        assert_eq!(blocks()?, 3);
        compare(&tx, n, query, None)?;
        // A missing or opaque intermediate row invalidates that range,
        // without preventing a later, complete range from being repaired.
        tx.execute_batch(
            "DELETE FROM sessions_fts WHERE rowid=1300;
             UPDATE sessions_fts SET body_tok='sqlite sqlite' WHERE rowid IN (22,2512);",
        )?;
        repair(&tx, &[22, 1300, 2512])?;
        assert_eq!(blocks()?, 2);
        compare(&tx, n, query, None)?;
        tx.execute_batch("INSERT INTO sessions_fts(rowid,title_tok) VALUES(1300,'sqlite');")?;
        repair(&tx, &[1300])?;
        assert_eq!(blocks()?, 2);
        compare(&tx, n, query, None)?;
        tx.execute_batch(
            "UPDATE sessions_fts SET tags_tok='',prompts_tok='',conclusions_tok='',artifacts_tok='',body_tok='auth' WHERE rowid=1300;"
        )?;
        repair(&tx, &[1300])?;
        assert_eq!(blocks()?, 3);
        compare(&tx, n, query, None)?;
        tx.rollback()?;
        compare(&db.conn, n, query, None)
    }

    #[test]
    fn one_pass_counts_reject_unsupported_input_without_partial_results() {
        let lex = Lexicon::select(["a b 一 龥", "a b 一 龥"].into_iter());
        for byte in 0..128u8 {
            let text = format!("a{}b", char::from(byte));
            let count = lex.count(&text);
            if byte == 0 || byte.is_ascii_uppercase() {
                assert!(count.is_none());
            } else {
                let (n, freq) = count.unwrap();
                assert_eq!(n, if byte.is_ascii_alphanumeric() { 1 } else { 2 });
                assert_eq!(
                    freq[lex.find("b").unwrap()],
                    u8::from(!byte.is_ascii_alphanumeric())
                );
            }
        }
        assert_eq!(lex.count("一 龥 / a-b  ").unwrap().0, 4);
        assert!(lex.count("a α").is_none());
        assert!(lex.count("a \u{9fa6}").is_none());
        assert!(lex.count("b \u{4dff}").is_none());
        assert!(lex.count(&"a".repeat(129)).is_none());
        assert_eq!(lex.count(&"a".repeat(128)).unwrap().0, 1);
        assert!(lex.count(&"a ".repeat(65536)).is_none());
        let (n, freq) = lex.count(&"a ".repeat(65535)).unwrap();
        assert_eq!(n, 65535);
        assert_eq!(freq[lex.find("a").unwrap()], 255);
    }

    #[test]
    fn exact_native_bm25_per_phrase_column_chunk_and_mask() -> Result<()> {
        let (_dir, db, n) = indexed()?;
        let conn = &db.conn;
        let mask = (1..=n).map(|i| u8::from(i % 3 != 1)).collect::<Vec<_>>();
        for q in [
            "\"sqlite\"",
            "\"auth\" OR \"search\" OR \"sqlite\" OR \"数据库\"",
            "\"auth\" OR \"auth\" OR \"端口\" OR \"absent\" OR \"v1\"",
            "\"search\" OR \"auth\" OR \"sqlite\" OR \"python\" OR \"数据库\" OR \"v1\" OR \"index\" OR \"端口\" OR \"接口\"",
        ] {
            compare(conn, n, q, None)?;
            compare(conn, n, q, Some(&mask))?;
        }
        for q in [
            "\"SELECT\"",
            "\"index-v1\"",
            "\"red blue\"",
            "body_tok: (\"sqlite\")",
            "\"أ\"",
            "\"K\"",
        ] {
            assert!(terms(q).is_none(), "{q}");
            assert!(
                grouped(&mut Postings::default(), conn, n, q, None, SCORE)?.is_none(),
                "{q}"
            );
        }
        Ok(())
    }

    #[test]
    fn changed_fts_rows_and_damaged_columns_never_reuse_scores() -> Result<()> {
        let (_dir, db, n) = indexed()?;
        let conn = &db.conn;
        let q = "\"auth\" OR \"sqlite\"";
        let blocks = || {
            conn.query_row(
                "SELECT count(DISTINCT block) FROM search_freq_v1",
                [],
                |r| r.get::<_, usize>(0),
            )
        };
        assert_eq!(blocks()?, 3);
        // An insertion past the previous high water mark can still
        // intersect the last (partially filled) block.
        conn.execute_batch("SAVEPOINT append;")?;
        conn.execute(
            "INSERT INTO sessions_fts(rowid,title_tok) VALUES (?1,'auth login')",
            [n + 1],
        )?;
        assert_eq!(blocks()?, 2);
        compare(conn, n + 1, q, None)?;
        conn.execute_batch("ROLLBACK TO append;RELEASE append;")?;
        assert_eq!(blocks()?, 3);
        conn.execute_batch(
            "SAVEPOINT edit;
            UPDATE sessions_fts SET title_tok='other other' WHERE rowid=2;",
        )?;
        assert_eq!(blocks()?, 2);
        compare(conn, n, q, None)?;
        conn.execute_batch("ROLLBACK TO edit;RELEASE edit;")?;
        assert_eq!(blocks()?, 3);
        conn.execute_batch("DELETE FROM sessions_fts WHERE rowid=1029;")?;
        assert_eq!(blocks()?, 2);
        compare(conn, n, q, None)?;
        conn.execute_batch(
            "INSERT OR REPLACE INTO sessions_fts(rowid,body_tok) VALUES(2506,'auth auth');",
        )?;
        assert_eq!(blocks()?, 1);
        assert!(grouped(&mut Postings::default(), conn, n, q, None, SCORE)?.is_none());
        conn.execute_batch("UPDATE search_freq_v1 SET data=zeroblob(length(data));")?;
        assert!(grouped(&mut Postings::default(), conn, n, q, None, SCORE)
            .ok()
            .flatten()
            .is_none());
        conn.execute_batch("DROP TRIGGER engram_freq_d;")?;
        assert!(grouped(&mut Postings::default(), conn, n, q, None, SCORE)?.is_none());
        Ok(())
    }

    #[test]
    fn complete_columns_keep_positive_votes_and_native_unknown_terms() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE VIRTUAL TABLE sessions_fts USING fts5(
                title_tok,tags_tok,prompts_tok,conclusions_tok,artifacts_tok,body_tok,
                tokenize = 'unicode61 remove_diacritics 2');
             CREATE TABLE sessions(doc_id INTEGER PRIMARY KEY);
             CREATE TABLE session_chunks(chunk_id INTEGER PRIMARY KEY,doc_id INTEGER);",
        )?;
        let n = 2 * BLOCK + 1;
        let symbols: String = (1u8..128)
            .filter(|c| !c.is_ascii_alphanumeric())
            .map(char::from)
            .collect();
        let values = vec![
            "auth login 一 龥".into(),
            "user sqlite".into(),
            "login auth auth".into(),
            format!("login{symbols}sqlite"),
            "unknown login".into(),
            String::new(),
            format!("a{}b", symbols.replace(' ', "")),
        ];
        // The sample deliberately misses a term appearing in later rows.
        let lex = Lexicon::select(values[..4].iter().cycle().take(64).map(String::as_str));
        let indices: Vec<[usize; 6]> = (1..=n)
            .map(|i| [i % 4, 6, 5, 5, 5, if i % 11 == 6 { 4 } else { 5 }])
            .collect();
        let mut insert = db.prepare("INSERT INTO sessions_fts VALUES(?1,?2,?3,?4,?5,?6)")?;
        for col in &indices {
            insert.execute(col.map(|j| &values[j]))?;
        }
        let rows = lex.rows(&values, indices.into_iter());
        lex.save(&db, &rows)?;
        let n = n as i64;
        let query = "\"auth\" OR \"login\" OR \"sqlite\" OR \"一\" OR \"龥\" OR \"absent\"";
        compare(&db, n, query, None)?;
        let mut hits = Postings::default();
        grouped(&mut hits, &db, n, query, None, SCORE)?.expect("use complete coverage");
        hits.miss("\"anothermiss\"");
        for word in [
            "auth",
            "login",
            "sqlite",
            "一",
            "龥",
            "absent",
            "anothermiss",
        ] {
            let expected = db
                .prepare(
                    "SELECT rowid FROM sessions_fts WHERE sessions_fts MATCH ?1 ORDER BY rowid",
                )?
                .query_map([word], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut got = Vec::new();
            assert!(hits.apply(&[word.into()], |id| got.push(id)), "{word}");
            assert_eq!(expected, got, "{word}");
        }
        assert!(!hits.apply(&["auth".into(), "unknown".into()], |_| panic!(
            "partial vote"
        )));
        let rare = "\"auth\" OR \"unknown\"";
        assert!(grouped(&mut Postings::default(), &db, n, rare, None, SCORE)?.is_none());
        // Removing a real posting column must not convert its matches to misses.
        db.execute(
            "DELETE FROM search_freq_v1 WHERE block=1 AND word=?1",
            [Sha256::digest(b"login").as_slice()],
        )?;
        assert!(grouped(&mut Postings::default(), &db, n, query, None, SCORE)?.is_none());
        Ok(())
    }

    #[test]
    fn rare_identifiers_keep_native_scores_without_polluting_common_aliases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path())?;
        let n = 2512_i64;
        let conn = &db.conn;
        let query = "\"auth\" OR \"sqlite\" OR \"symbol877\" OR \"missing\"";
        conn.execute(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<?1)
             INSERT INTO sessions SELECT i, 'new-'||i, 'sid-'||i, 'codex', 'topic', 'user',
             '/wk',0,1,0,0,0,'file','raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM seq",
            [n],
        )?;
        conn.execute_batch(
            "INSERT INTO sessions_fts SELECT 'auth sqlite note','','','','','' FROM sessions;",
        )?;
        let values = vec![String::from("auth sqlite note"), String::new()];
        let lex = Lexicon::select(std::iter::repeat_n(values[0].as_str(), 16));
        let rows = lex.rows(&values, (0..n).map(|_| [0, 1, 1, 1, 1, 1]));
        lex.save(conn, &rows)?;
        let mask = vec![1; n as usize];
        // Keep the term out of the selected vocabulary. The document
        // length and counts of the other words can still match a peer.
        for count in [1, 64, 65] {
            conn.execute(
                "UPDATE sessions_fts SET title_tok='auth sqlite symbol877'
                WHERE rowid BETWEEN 2300 AND ?1",
                [2299 + count],
            )?;
            repair(conn, &[2300])?;
            if count == 65 {
                assert!(grouped(&mut Postings::default(), conn, n, query, None, SCORE)?.is_none());
            } else {
                compare(conn, n, query, None)?;
                let mut hits = Postings::default();
                grouped(&mut hits, conn, n, query, None, SCORE)?.expect("common groups");
                assert!(!hits.apply(&["symbol877".into()], |_| panic!("unknown coverage")));
                let mut count = 0;
                assert!(hits.apply(&["auth".into()], |_| count += 1));
                assert_eq!(count, n);
                compare(conn, n, query, Some(&mask))?;
            }
        }
        // With a representative in the native set, never propagate its extra score.
        conn.execute_batch(
            "UPDATE sessions_fts SET title_tok='auth sqlite note' WHERE rowid >= 2300;
            UPDATE sessions_fts SET title_tok='auth sqlite symbol877' WHERE rowid=1;",
        )?;
        repair(conn, &[1, 2300])?;
        assert!(grouped(&mut Postings::default(), conn, n, query, None, SCORE)?.is_none());
        Ok(())
    }

    #[test]
    fn corrupt_sparse_or_dense_columns_never_supply_postings() -> Result<()> {
        let (_dir, db, n) = indexed()?;
        let auth = Sha256::digest(b"auth");
        let sql = "UPDATE search_freq_v1 SET data=?1 WHERE block=0 AND word=?2";
        let original: Vec<u8> = db.conn.query_row(
            "SELECT data FROM search_freq_v1 WHERE block=0 AND word=?1",
            [auth.as_slice()],
            |r| r.get(0),
        )?;
        let q = "\"auth\" OR \"sqlite\"";
        let mut wrong_checksum = original.clone();
        *wrong_checksum.last_mut().unwrap() ^= 1;
        for bytes in [
            Vec::new(),
            vec![0; 32],
            vec![0; 34],
            vec![255; 36],
            vec![0; BLOCK + 33],
            wrong_checksum,
        ] {
            assert_eq!(db.conn.execute(sql, params![bytes, auth.as_slice()])?, 1);
            let mut hits = Postings::default();
            assert!(grouped(&mut hits, &db.conn, n, q, None, SCORE)
                .ok()
                .flatten()
                .is_none());
            assert!(hits.present.is_empty());
        }
        db.conn.execute(sql, params![original, auth.as_slice()])?;
        compare(&db.conn, n, q, None)?;
        db.conn.execute_batch("DROP TRIGGER engram_freq_i")?;
        assert!(grouped(&mut Postings::default(), &db.conn, n, q, None, SCORE)?.is_none());
        Ok(())
    }
}
