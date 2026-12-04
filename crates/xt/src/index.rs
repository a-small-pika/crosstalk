//! The search index: every word, every declared name and every path, in
//! trunk, in each worktree's own changes, and in the shared notes.
//!
//! It is keyed by Git's content IDs, so a file is indexed once however many
//! wires hold it, and it is brought up to date from Git itself: only content
//! that was never seen before is read. Nothing here is a source of truth;
//! deleting `index.db` just means the next search rebuilds it.
//!
//! Built for the query, not for the build. A search starts no other program:
//! whether the index is current is decided from the dates of Git's own ref
//! files, the words are looked up in a full-text index, and the lines shown
//! come from a compressed copy of each file kept beside it. When the words
//! find nothing, the same copies are searched for the text exactly as typed,
//! on every core at once, so "nothing found" means what it says.

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::checkpoint;
use crate::git::{self, git};
use crate::notes::NOTES_REF;
use crate::procs::fold;
use crate::repo::Repo;
use crate::slots;
use crate::symbols;

/// Up to this size, any text is indexed.
const ALWAYS_TEXT: usize = 512 * 1024;
/// Up to this size, text is indexed if it reads like something written by
/// hand: source files do grow past a megabyte, and so do encoded blobs and
/// minified bundles, which would only bloat the index.
const MAX_TEXT: usize = 8 * 1024 * 1024;

/// What became of a file's content, as stored in `blobs.state`.
const BINARY: i64 = 0;
const INDEXED: i64 = 1;
const LFS: i64 = 2;
/// Text, but left out for its size. These are the ones a search could miss.
const LARGE: i64 = 3;

/// Changes when the tables do, or how text is cut into words; an index made
/// by another version is rebuilt.
const SCHEMA: i64 = 4;

/// The index file, named after its layout. An older `xt` that is still
/// running (an MCP server, say) keeps using its own file; with one shared
/// name the two would each throw away and rebuild what the other made.
fn db_path(repo: &Repo) -> PathBuf {
    repo.state.join(format!("search-{SCHEMA}.db"))
}

fn open(repo: &Repo) -> Result<Connection> {
    std::fs::create_dir_all(&repo.state)?;
    let fresh = !db_path(repo).exists();
    let conn = Connection::open(db_path(repo)).context("opening the search index")?;
    if fresh {
        // The file an earlier layout used is of no use to this one.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(repo.state.join(format!("index.db{suffix}")));
        }
        // Older layouts' files, once no older `xt` (an MCP server still
        // running, say) has used them for a day.
        for old in 1..SCHEMA {
            let file = repo.state.join(format!("search-{old}.db"));
            let idle = std::fs::metadata(&file)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(86_400));
            if idle {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(repo.state.join(format!("search-{old}.db{suffix}")));
                }
            }
        }
    }
    conn.busy_timeout(Duration::from_secs(60))?;
    // The whole file is mapped, so a read is a memory access, not a call.
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA mmap_size = 2147483648; PRAGMA cache_size = -65536;",
    )?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != SCHEMA {
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             DROP TABLE IF EXISTS fts;
             DROP TABLE IF EXISTS symbols;
             DROP TABLE IF EXISTS blobs;
             DROP TABLE IF EXISTS scopes;
             DROP TABLE IF EXISTS files;
             DROP TABLE IF EXISTS texts;
             DROP TABLE IF EXISTS meta;
             PRAGMA user_version = {SCHEMA};
             COMMIT;"
        ))?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS blobs(id INTEGER PRIMARY KEY, oid TEXT UNIQUE NOT NULL, state INTEGER NOT NULL, size INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS blobs_large ON blobs(oid) WHERE state = 3;
         CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(body, content = '', contentless_delete = 1);
         CREATE TABLE IF NOT EXISTS texts(blob INTEGER PRIMARY KEY, body BLOB NOT NULL);
         CREATE TABLE IF NOT EXISTS symbols(blob INTEGER NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, line INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS symbols_name ON symbols(name COLLATE NOCASE);
         CREATE INDEX IF NOT EXISTS symbols_blob ON symbols(blob);
         CREATE TABLE IF NOT EXISTS scopes(name TEXT PRIMARY KEY, key TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS files(scope TEXT NOT NULL, path TEXT NOT NULL, oid TEXT NOT NULL, PRIMARY KEY(scope, path));
         CREATE INDEX IF NOT EXISTS files_oid ON files(oid);
         CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    Ok(conn)
}

// ---------------------------------------------------------------- freshness

/// A value that changes whenever anything the index is built from may have
/// changed, worked out from file dates alone: Git's ref files, each
/// worktree's `HEAD`, and Crosstalk's own records. `None` when the
/// repository keeps its refs some other way, and Git has to be asked.
///
/// Checking this costs a few file-system calls. Asking Git the same thing
/// for every worktree cost over a second per search in a repository with
/// seventeen of them.
fn fingerprint(repo: &Repo) -> Option<String> {
    if repo.common.join("reftable").exists() {
        return None;
    }
    let mut seen: Vec<String> = vec![format!("schema {SCHEMA} xt {}", env!("CARGO_PKG_VERSION"))];
    let stamp = |path: &Path| -> String {
        match std::fs::metadata(path) {
            Ok(m) => {
                let when = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
                format!("{} {} {when}", path.display(), m.len())
            }
            Err(_) => format!("{} -", path.display()),
        }
    };
    seen.push(stamp(&repo.common.join("packed-refs")));
    seen.push(stamp(&repo.common.join("HEAD")));
    seen.push(stamp(&repo.state.join("config.json")));
    // Every loose ref that matters: branches and Crosstalk's own.
    fn walk(dir: &Path, seen: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                walk(&entry.path(), seen);
            } else {
                let when = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
                seen.push(format!("{} {} {when}", entry.path().display(), meta.len()));
            }
        }
    }
    walk(&repo.common.join("refs").join("heads"), &mut seen);
    walk(&repo.common.join("refs").join("crosstalk"), &mut seen);
    walk(&repo.state.join("wires"), &mut seen);
    if let Ok(entries) = std::fs::read_dir(repo.common.join("worktrees")) {
        for entry in entries.flatten() {
            seen.push(stamp(&entry.path().join("HEAD")));
            seen.push(stamp(&entry.path().join("gitdir")));
        }
    }
    seen.sort();
    // FNV-1a over everything: a change anywhere changes the value.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for line in &seen {
        for byte in line.bytes().chain(std::iter::once(b'\n')) {
            hash = (hash ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Some(format!("{hash:016x}-{}", seen.len()))
}

fn meta_get(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).ok()
}

fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute("INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)", params![key, value])?;
    Ok(())
}

// ------------------------------------------------------------------- scopes

/// A place files are searched in.
struct Scope {
    /// `trunk`, `notes`, or `wire:<name>`.
    name: String,
    /// Changes when the scope's content does.
    key: String,
    kind: Kind,
}

enum Kind {
    /// Every file of a commit.
    Whole(String),
    /// Only the files that differ from trunk.
    Changes { trunk: String, head: String },
}

fn scopes(repo: &Repo) -> Result<Vec<Scope>> {
    let trunk = repo.trunk_commit()?;
    let mut out = vec![Scope { name: "trunk".into(), key: trunk.clone(), kind: Kind::Whole(trunk.clone()) }];
    if let Some(commit) = git::ref_commit(&repo.main, NOTES_REF) {
        out.push(Scope { name: "notes".into(), key: commit.clone(), kind: Kind::Whole(commit) });
    }
    let records: Vec<(String, String)> = repo.records().into_iter().map(|r| (fold(&r.path), r.name)).collect();
    let main = fold(&repo.main);
    let xt = fold(&repo.cfg.xt_dir);
    // One Git process answers for every checkpoint, and only if there is one.
    let mut reader: Option<git::Reader> = None;
    let mut wires: Vec<(String, String)> = Vec::new();
    for w in git::worktrees(&repo.main)? {
        let path = fold(&w.path);
        if path == main || crate::procs::within(&path, &xt) || w.head.is_empty() {
            continue;
        }
        let name = records
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| w.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        // A checkpoint taken on top of the current commit holds the wire's
        // uncommitted work too, so search sees it.
        let mut head = w.head.clone();
        if let Some(keep) = git::ref_commit(&repo.main, &checkpoint::ref_for(&name)) {
            if reader.is_none() {
                reader = Some(git::Reader::open(&repo.main)?);
            }
            if let Some((_, kind, body)) = reader.as_mut().expect("just opened").get(&keep)? {
                let text = String::from_utf8_lossy(&body);
                let parent = text.lines().take_while(|l| !l.is_empty()).find_map(|l| l.strip_prefix("parent "));
                if kind == "commit" && parent == Some(w.head.as_str()) {
                    head = keep;
                }
            }
        }
        wires.push((name, head));
    }
    // Diff each wire from its merge-base with trunk, so a wire's scope holds
    // only what that wire changed—not stale copies of files trunk moved on.
    let wire_scopes: Vec<Scope> = wires
        .into_par_iter()
        .map(|(name, head)| {
            let base = if head == trunk {
                trunk.clone()
            } else {
                git(&repo.main, ["merge-base", &trunk, &head]).unwrap_or_else(|_| trunk.clone())
            };
            Scope {
                name: format!("wire:{name}"),
                key: format!("{base}..{head}"),
                kind: Kind::Changes { trunk: base, head },
            }
        })
        .collect();
    out.extend(wire_scopes);
    Ok(out)
}

/// `(path, oid)` for every file of a commit.
fn tree_files(repo: &Repo, commit: &str) -> Result<Vec<(String, String)>> {
    let listing = git(&repo.main, ["ls-tree", "-r", "-z", commit])?;
    Ok(listing
        .split('\0')
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let mut parts = meta.split_whitespace();
            let (_mode, kind, oid) = (parts.next()?, parts.next()?, parts.next()?);
            (kind == "blob").then(|| (path.to_string(), oid.to_string()))
        })
        .collect())
}

/// `(path, new oid)` for each file added or changed, and the paths removed.
type Changes = (Vec<(String, String)>, Vec<String>);

/// `(path, new oid)` for each file added or changed between two commits, and
/// the paths removed.
fn changed_files(repo: &Repo, from: &str, to: &str) -> Result<Changes> {
    let out = git(&repo.main, ["diff-tree", "-r", "--no-renames", "-z", from, to])?;
    let mut fields = out.split('\0');
    let (mut changed, mut removed) = (Vec::new(), Vec::new());
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let parts: Vec<&str> = meta.trim_start_matches(':').split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        match parts[4] {
            "D" => removed.push(path.to_string()),
            _ if parts[1] != "160000" => changed.push((path.to_string(), parts[3].to_string())),
            _ => {}
        }
    }
    Ok((changed, removed))
}

/// Feed every listed object to `each`, through one `git cat-file` process.
fn read_blobs(cwd: &Path, oids: &[String], each: &mut dyn FnMut(&str, Vec<u8>) -> Result<()>) -> Result<()> {
    if oids.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    // Buffered: everything is asked for at once, so Git need not answer
    // object by object.
    let mut child = git::raw(cwd)
        .args(["cat-file", "--batch", "--buffer"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start git cat-file")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let list = oids.join("\n") + "\n";
    // Written from a thread: git answers while it is still being asked.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(list.as_bytes());
    });
    let mut out = BufReader::with_capacity(1 << 20, child.stdout.take().expect("piped stdout"));
    let mut header = String::new();
    let mut result = Ok(());
    loop {
        header.clear();
        if out.read_line(&mut header)? == 0 {
            break;
        }
        let mut parts = header.split_whitespace();
        let (oid, kind) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if kind == "missing" || kind.is_empty() {
            continue;
        }
        let size: usize = parts.next().and_then(|s| s.parse().ok()).context("unexpected git cat-file output")?;
        let mut buf = vec![0u8; size];
        out.read_exact(&mut buf)?;
        let mut newline = [0u8; 1];
        out.read_exact(&mut newline)?;
        result = each(oid, buf);
        if result.is_err() {
            let _ = child.kill();
            break;
        }
    }
    let _ = writer.join();
    let _ = child.wait();
    crate::trace::git_call(&["cat-file".into(), "--batch".into(), format!("({} objects)", oids.len()).into()], started);
    result
}

// ------------------------------------------------------------------- words

/// `LoadTextureAtlas` becomes `Load Texture Atlas`, and `HTTPServer` becomes
/// `HTTP Server`, so each word is findable. Underscores and punctuation
/// already separate words for the tokenizer.
fn split_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    let mut prev = ' ';
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let next_lower = chars.peek().is_some_and(|n| n.is_lowercase());
        if c.is_uppercase() && (prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower)) {
            out.push(' ');
        }
        out.push(c);
        prev = c;
    }
    out
}

/// Short lines with spaces in them: source and prose, not an encoded blob or
/// a minified bundle.
fn reads_like_writing(bytes: &[u8]) -> bool {
    let (mut lines, mut blanks, mut longest, mut run) = (1usize, 0usize, 0usize, 0usize);
    for &b in bytes {
        match b {
            b'\n' => {
                lines += 1;
                longest = longest.max(run);
                run = 0;
            }
            b' ' | b'\t' => {
                blanks += 1;
                run += 1;
            }
            _ => run += 1,
        }
    }
    longest = longest.max(run);
    bytes.len() / lines <= 200 && longest <= 20_000 && blanks * 20 >= bytes.len()
}

fn classify(bytes: &[u8]) -> i64 {
    if bytes.is_empty() || bytes[..bytes.len().min(8000)].contains(&0) {
        BINARY
    } else if bytes.starts_with(b"version https://git-lfs") {
        LFS
    } else if bytes.len() <= ALWAYS_TEXT || (bytes.len() <= MAX_TEXT && reads_like_writing(bytes)) {
        INDEXED
    } else {
        LARGE
    }
}

// ------------------------------------------------------------------ building

#[derive(Default, Serialize)]
pub struct Updated {
    /// Files read and indexed in this run.
    pub indexed: usize,
    /// Files seen in this run but not indexed: binary, Git LFS, or too large.
    pub skipped: usize,
    pub scopes_changed: usize,
    /// Old content dropped because no place holds it any more.
    pub pruned: usize,
    pub ms: u64,
}

/// One file's content, made ready for the index on a worker thread.
struct Prepared {
    oid: String,
    state: i64,
    size: usize,
    /// The text with joined words split, for the full-text index.
    words: String,
    symbols: Vec<symbols::Symbol>,
    /// The text itself, compressed, for showing lines and exact search.
    packed: Vec<u8>,
}

fn prepare(oid: String, path: &str, bytes: Vec<u8>) -> Prepared {
    let state = classify(&bytes);
    let mut ready = Prepared { oid, state, size: bytes.len(), words: String::new(), symbols: Vec::new(), packed: Vec::new() };
    if state == INDEXED {
        let body = String::from_utf8_lossy(&bytes);
        ready.words = split_words(&body);
        ready.symbols = symbols::extract(path, &body);
        // Level 12: measured 8% smaller than level 3 for one more second of
        // building on 30,000 files; reading back costs the same at any level.
        ready.packed = zstd::bulk::compress(body.as_bytes(), 12).unwrap_or_default();
        ready.size = body.len();
    }
    ready
}

/// Read, prepare and store content the index has not seen. Reading is done
/// by several Git processes, preparing by every core, storing by this
/// thread: the database takes one writer.
fn ingest(repo: &Repo, conn: &Connection, missing: Vec<(String, String)>, report: &mut Updated) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }
    let many = missing.len() > 2000;
    if many {
        eprintln!("crosstalk: indexing {} files for search (once)", missing.len());
        conn.execute_batch("PRAGMA synchronous = OFF;")?;
    }
    let paths: HashMap<&str, &str> = missing.iter().map(|(o, p)| (o.as_str(), p.as_str())).collect();
    let oids: Vec<String> = missing.iter().map(|(o, _)| o.clone()).collect();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let readers = (cores / 4).clamp(1, 6).min(oids.len().div_ceil(500).max(1));
    let (raw_tx, raw_rx) = std::sync::mpsc::sync_channel::<(String, Vec<u8>)>(256);
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<Prepared>(256);
    let reader_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
    let main = repo.main.as_path();
    let paths = &paths;
    let res = std::thread::scope(|s| -> Result<()> {
        for part in oids.chunks(oids.len().div_ceil(readers)) {
            let tx = raw_tx.clone();
            let err_slot = &reader_err;
            s.spawn(move || {
                let r = read_blobs(main, part, &mut |oid, bytes| {
                    tx.send((oid.to_string(), bytes)).map_err(|_| anyhow::anyhow!("the index stopped reading"))
                });
                if let Err(e) = r {
                    let mut guard = err_slot.lock().unwrap_or_else(|p| p.into_inner());
                    if guard.is_none() {
                        *guard = Some(e);
                    }
                }
            });
        }
        drop(raw_tx);
        s.spawn(move || {
            raw_rx.into_iter().par_bridge().for_each_with(done_tx, |tx, (oid, bytes)| {
                let path = paths.get(oid.as_str()).copied().unwrap_or("");
                let _ = tx.send(prepare(oid, path, bytes));
            });
        });

        conn.execute_batch("BEGIN")?;
        let written = (|| -> Result<()> {
            let mut add_blob = conn.prepare("INSERT OR IGNORE INTO blobs(oid, state, size) VALUES(?1, ?2, ?3)")?;
            let mut add_words = conn.prepare("INSERT INTO fts(rowid, body) VALUES(?1, ?2)")?;
            let mut add_text = conn.prepare("INSERT OR REPLACE INTO texts(blob, body) VALUES(?1, ?2)")?;
            let mut add_symbol = conn.prepare("INSERT INTO symbols(blob, name, kind, line) VALUES(?1, ?2, ?3, ?4)")?;
            let mut done = 0usize;
            for ready in done_rx {
                if add_blob.execute(params![ready.oid, ready.state, ready.size as i64])? == 0 {
                    continue;
                }
                let id = conn.last_insert_rowid();
                if ready.state == INDEXED {
                    add_words.execute(params![id, ready.words])?;
                    add_text.execute(params![id, ready.packed])?;
                    for sym in &ready.symbols {
                        add_symbol.execute(params![id, sym.name, sym.kind, sym.line])?;
                    }
                    report.indexed += 1;
                } else {
                    report.skipped += 1;
                }
                done += 1;
                if done.is_multiple_of(5000) {
                    conn.execute_batch("COMMIT; BEGIN")?;
                }
            }
            Ok(())
        })();
        match written {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        Ok(())
    });
    if many {
        if res.is_ok() {
            // One segment instead of many: every later search reads less.
            let _t = crate::trace::span("merge the full-text index");
            let _ = conn.execute_batch("INSERT INTO fts(fts) VALUES('optimize');");
        }
        let _ = conn.execute_batch("PRAGMA synchronous = NORMAL;");
    }
    res?;
    if let Some(err) = reader_err.into_inner().unwrap_or(None) {
        return Err(err);
    }
    Ok(())
}

/// Drop content that no place holds any more, once enough has piled up to
/// matter. Without this the index would keep every version of every file
/// ever seen.
fn prune(conn: &Connection, report: &mut Updated) -> Result<()> {
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))?;
    let dead: i64 = conn.query_row(
        "SELECT COUNT(*) FROM blobs b WHERE NOT EXISTS (SELECT 1 FROM files f WHERE f.oid = b.oid)",
        [],
        |r| r.get(0),
    )?;
    if dead < 500 || dead * 10 < total {
        return Ok(());
    }
    conn.execute_batch(
        "BEGIN;
         CREATE TEMP TABLE dead AS SELECT b.id AS id FROM blobs b WHERE NOT EXISTS (SELECT 1 FROM files f WHERE f.oid = b.oid);
         DELETE FROM fts WHERE rowid IN (SELECT id FROM dead);
         DELETE FROM texts WHERE blob IN (SELECT id FROM dead);
         DELETE FROM symbols WHERE blob IN (SELECT id FROM dead);
         DELETE FROM blobs WHERE id IN (SELECT id FROM dead);
         DROP TABLE dead;
         COMMIT;",
    )?;
    report.pruned = dead as usize;
    Ok(())
}

fn update_with(repo: &Repo, conn: &Connection, check_fingerprint: bool) -> Result<Updated> {
    let started = Instant::now();
    let _one_at_a_time = slots::acquire_named(repo, "index", "xt", "bringing the search index up to date")?;
    let mark = fingerprint(repo);
    if check_fingerprint && mark.is_some() && mark == meta_get(conn, "fingerprint") {
        return Ok(Updated::default());
    }
    let mut report = Updated::default();

    let known: HashMap<String, String> = conn
        .prepare("SELECT name, key FROM scopes")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let wanted = scopes(repo)?;
    let stale: Vec<&Scope> = wanted.iter().filter(|s| known.get(&s.name) != Some(&s.key)).collect();

    // What each changed place now holds, asked of Git for all of them at once.
    enum Listing {
        Replace(Vec<(String, String)>),
        Patch(Vec<(String, String)>, Vec<String>),
    }
    let listings: Vec<Result<Listing>> = stale
        .par_iter()
        .map(|scope| match &scope.kind {
            Kind::Whole(commit) => {
                // From a known commit only the difference is applied; fall back
                // to full tree listing if the old commit is gone (no extra Git call).
                match known.get(&scope.name) {
                    Some(old) => match changed_files(repo, old, commit) {
                        Ok((changed, removed)) => Ok(Listing::Patch(changed, removed)),
                        Err(_) => tree_files(repo, commit).map(Listing::Replace),
                    },
                    None => tree_files(repo, commit).map(Listing::Replace),
                }
            }
            Kind::Changes { trunk, head } => {
                if trunk == head {
                    Ok(Listing::Replace(Vec::new()))
                } else {
                    changed_files(repo, trunk, head).map(|(changed, _)| Listing::Replace(changed))
                }
            }
        })
        .collect();

    conn.execute_batch("BEGIN")?;
    {
        let mut insert = conn.prepare("INSERT OR REPLACE INTO files(scope, path, oid) VALUES(?1, ?2, ?3)")?;
        for (scope, listing) in stale.iter().zip(listings) {
            report.scopes_changed += 1;
            match listing? {
                Listing::Replace(files) => {
                    conn.execute("DELETE FROM files WHERE scope = ?1", params![scope.name])?;
                    for (path, oid) in files {
                        insert.execute(params![scope.name, path, oid])?;
                    }
                }
                Listing::Patch(changed, removed) => {
                    for path in removed {
                        conn.execute("DELETE FROM files WHERE scope = ?1 AND path = ?2", params![scope.name, path])?;
                    }
                    for (path, oid) in changed {
                        insert.execute(params![scope.name, path, oid])?;
                    }
                }
            }
        }
        // Scopes whose worktree is gone.
        for name in known.keys().filter(|n| !wanted.iter().any(|s| &s.name == *n)) {
            conn.execute("DELETE FROM files WHERE scope = ?1", params![name])?;
            conn.execute("DELETE FROM scopes WHERE name = ?1", params![name])?;
            report.scopes_changed += 1;
        }
    }
    conn.execute_batch("COMMIT")?;

    // Always ingest any unresolved blobs (including leftovers from an earlier
    // interrupted run), and only mark scopes & fingerprint current afterwards.
    let missing: Vec<(String, String)> = conn
        .prepare(
            "SELECT f.oid, MIN(f.path) FROM files f LEFT JOIN blobs b ON b.oid = f.oid
             WHERE b.oid IS NULL GROUP BY f.oid",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !missing.is_empty() {
        ingest(repo, conn, missing, &mut report)?;
    }
    if !stale.is_empty() {
        conn.execute_batch("BEGIN")?;
        for scope in &stale {
            conn.execute("INSERT OR REPLACE INTO scopes(name, key) VALUES(?1, ?2)", params![scope.name, scope.key])?;
        }
        conn.execute_batch("COMMIT")?;
    }
    if report.scopes_changed > 0 {
        prune(conn, &mut report)?;
    }
    if let Some(mark) = mark {
        meta_set(conn, "fingerprint", &mark)?;
    }
    report.ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

/// Bring the index up to date with trunk, every worktree and the notes.
pub fn update(repo: &Repo) -> Result<Updated> {
    let conn = open(repo)?;
    update_with(repo, &conn, false)
}

/// Bring the index up to date, but only if something it is built from may
/// have changed. The usual answer is "nothing has", found without starting
/// Git.
fn refresh(repo: &Repo, conn: &Connection) -> Result<()> {
    let _t = crate::trace::span("is the index current");
    let mark = fingerprint(repo);
    if mark.is_some() && mark == meta_get(conn, "fingerprint") {
        return Ok(());
    }
    update_with(repo, conn, true)?;
    Ok(())
}

#[derive(Serialize)]
pub struct Stats {
    pub files_indexed: u64,
    pub skipped_binary: u64,
    pub skipped_lfs: u64,
    /// Text files left out for their size: the ones a search could miss.
    pub skipped_large: u64,
    pub symbols: u64,
    pub scopes: Vec<(String, u64)>,
    pub bytes_on_disk: u64,
}

pub fn stats(repo: &Repo) -> Result<Stats> {
    let conn = open(repo)?;
    let count = |sql: &str| -> Result<u64> { Ok(conn.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64) };
    let scopes = conn
        .prepare("SELECT scope, COUNT(*) FROM files GROUP BY scope ORDER BY scope")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Stats {
        files_indexed: count(&format!("SELECT COUNT(*) FROM blobs WHERE state = {INDEXED}"))?,
        skipped_binary: count(&format!("SELECT COUNT(*) FROM blobs WHERE state = {BINARY}"))?,
        skipped_lfs: count(&format!("SELECT COUNT(*) FROM blobs WHERE state = {LFS}"))?,
        skipped_large: count(&format!("SELECT COUNT(*) FROM blobs WHERE state = {LARGE}"))?,
        symbols: count("SELECT COUNT(*) FROM symbols")?,
        scopes,
        bytes_on_disk: std::fs::metadata(db_path(repo)).map(|m| m.len()).unwrap_or(0),
    })
}

/// A text file that is not in the index because of its size.
#[derive(Serialize)]
pub struct Unsearched {
    pub place: String,
    pub path: String,
    pub bytes: u64,
}

/// Every text file left out of the index for its size, largest first.
pub fn unsearched(repo: &Repo) -> Result<Vec<Unsearched>> {
    let conn = open(repo)?;
    let rows = conn
        .prepare(&format!(
            "SELECT f.scope, f.path, b.size FROM blobs b JOIN files f ON f.oid = b.oid
             WHERE b.state = {LARGE} ORDER BY b.size DESC, f.path, f.scope"
        ))?
        .query_map([], |r| {
            Ok(Unsearched { place: place_label(&r.get::<_, String>(0)?), path: r.get(1)?, bytes: r.get::<_, i64>(2)? as u64 })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Throw the index away; the next search or `xt index` builds it again.
pub fn reset(repo: &Repo) -> Result<()> {
    let _one_at_a_time = slots::acquire_named(repo, "index", "xt", "bringing the search index up to date")?;
    let file = db_path(repo);
    for suffix in ["", "-wal", "-shm"] {
        let mut name = file.clone().into_os_string();
        name.push(suffix);
        let _ = std::fs::remove_file(name);
    }
    Ok(())
}

// ---------------------------------------------------------------- searching

#[derive(Serialize)]
pub struct Hit {
    /// `trunk`, `notes`, or `wire <name>`.
    pub place: String,
    pub path: String,
    /// `text`, `file`, or the kind of declaration: `fn`, `struct`, `heading`, ...
    pub kind: String,
    pub line: u32,
    pub text: String,
}

pub struct Query<'a> {
    pub text: &'a str,
    /// `text`, `symbols`, `files`, or `all`.
    pub what: &'a str,
    /// `all`, `trunk`, `wires`, `notes`, or one wire's name.
    pub place: &'a str,
    pub limit: usize,
    /// Look for the text exactly as typed, not word by word.
    pub exact: bool,
}

fn place_label(scope: &str) -> String {
    match scope.strip_prefix("wire:") {
        Some(name) => format!("wire {name}"),
        None => scope.to_string(),
    }
}

/// The SQL that narrows `files f` to a place, and the value for its
/// parameter, which is numbered `n`.
fn place_filter(place: &str, n: usize) -> (String, Option<String>) {
    match place {
        "" | "all" => ("1 = 1".into(), None),
        "trunk" | "notes" => (format!("f.scope = ?{n}"), Some(place.to_string())),
        "wires" => ("f.scope LIKE 'wire:%'".into(), None),
        name => (format!("f.scope = ?{n}"), Some(format!("wire:{}", name.trim_start_matches("wire:")))),
    }
}

#[derive(Serialize)]
pub struct Found {
    pub hits: Vec<Hit>,
    /// Text files in the places searched that are not in the index because of
    /// their size, so a search cannot see inside them.
    pub not_searched: usize,
    /// True when the words matched nothing and the hits come from looking
    /// for the text exactly as typed in every indexed file.
    pub scanned: bool,
}

/// The words of a query, as the tokenizer will see them.
fn words(text: &str) -> Vec<Vec<String>> {
    text.split_whitespace()
        .map(|word| {
            split_words(word)
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(|w| w.to_lowercase())
                .collect::<Vec<_>>()
        })
        .filter(|parts: &Vec<String>| !parts.is_empty())
        .collect()
}

/// A full-text query: every word must appear; `load_atlas` and `LoadAtlas`
/// are looked for as the words `load atlas` side by side; a single word also
/// matches as the start of a longer one.
fn match_expression(text: &str) -> Option<String> {
    let parts: Vec<String> = words(text)
        .into_iter()
        .map(|w| if w.len() == 1 { format!("\"{}\"*", w[0]) } else { format!("\"{}\"", w.join(" ")) })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// A full-text query that every file containing `needle` exactly must match,
/// or `None` when no such query exists. A word inside the needle is a whole
/// word wherever the needle occurs; one at its end may be the start of a
/// longer word; one at its start may be the end of a longer word, which the
/// index cannot look up, so it is left out.
fn must_contain(needle: &str) -> Option<String> {
    let split = split_words(needle);
    let mut terms: Vec<String> = Vec::new();
    let chars: Vec<(usize, char)> = split.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].1.is_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i].1.is_alphanumeric() {
            i += 1;
        }
        let mut word: String = chars[start..i].iter().map(|(_, c)| *c).collect::<String>().to_lowercase();
        let (at_start, at_end) = (start == 0, i == chars.len());
        // `xHTTPS` ends in capitals: in `xHTTPServer` the text is cut before
        // its last letter (`HTTP Server`), so only `http` is sure.
        if at_end && i - start >= 2 && chars[i - 1].1.is_uppercase() && chars[i - 2].1.is_uppercase() {
            word.pop();
        }
        match (at_start, at_end) {
            (false, false) => terms.push(format!("\"{word}\"")),
            (false, true) => terms.push(format!("\"{word}\"*")),
            _ => {}
        }
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Where `needle` (lower-case ASCII, or exact bytes) next occurs in `hay` at
/// or after `from`, ignoring ASCII letter case.
fn find_folded(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    // Look for the needle's least common byte and check around it: the
    // fewer places that byte turns up, the less there is to check.
    let pick = (0..needle.len()).min_by_key(|&i| commonness(needle[i])).unwrap_or(0);
    let (lower, upper) = (needle[pick].to_ascii_lowercase(), needle[pick].to_ascii_uppercase());
    let last_start = hay.len() - needle.len();
    let mut at = from + pick;
    while at <= last_start + pick {
        let step = memchr::memchr2(lower, upper, &hay[at..=last_start + pick])?;
        let start = at + step - pick;
        if hay[start..start + needle.len()].eq_ignore_ascii_case(needle) {
            return Some(start);
        }
        at += step + 1;
    }
    None
}

/// How often a byte turns up in source code and prose, roughly: higher is
/// more common. Only the order matters.
fn commonness(byte: u8) -> u8 {
    const BY_RARITY: &[u8] = b"zqjxkvbwypgfmucdlhrsnioate";
    match byte.to_ascii_lowercase() {
        b' ' | b'\n' | b'\t' => 250,
        b'_' | b'(' | b')' | b'.' | b',' | b';' | b'=' | b'"' | b'/' | b':' | b'-' => 240,
        c @ b'a'..=b'z' => 20 + 8 * BY_RARITY.iter().position(|&l| l == c).unwrap_or(0) as u8,
        b'0'..=b'9' => 60,
        _ => 10,
    }
}

/// How a line is recognised as a match.
enum Want<'a> {
    /// Every word, in any order, ignoring case.
    Words(&'a [String]),
    /// The text itself; case matters only if it has a capital letter.
    Literal { needle: &'a str, exact_case: bool },
}

/// A line as shown in results: all of it when short, otherwise the part
/// around the match at byte `at`.
fn excerpt(line: &[u8], at: usize) -> String {
    const SHOWN: usize = 160;
    let whole = String::from_utf8_lossy(line);
    let trimmed = whole.trim();
    if trimmed.chars().count() <= SHOWN {
        return trimmed.to_string();
    }
    // Start a little before the match, on a character boundary.
    let mut from = at.saturating_sub(40).min(line.len());
    while from > 0 && (line[from] & 0xC0) == 0x80 {
        from -= 1;
    }
    let tail = String::from_utf8_lossy(&line[from..]);
    let part: String = tail.chars().take(SHOWN).collect();
    match from {
        0 => part.trim_start().to_string(),
        _ => format!("...{part}"),
    }
}

/// Up to `max` lines of `text` that match, as `(line number, line)`.
fn matching_lines(hay: &[u8], want: &Want, max: usize) -> Vec<(u32, String)> {
    let (anchor, exact_case): (&[u8], bool) = match want {
        // The longest word is the rarest: fewest lines to look at twice.
        Want::Words(list) => match list.iter().max_by_key(|w| w.len()) {
            Some(w) => (w.as_bytes(), false),
            None => return Vec::new(),
        },
        Want::Literal { needle, exact_case } => (needle.as_bytes(), *exact_case),
    };
    if anchor.is_empty() {
        return Vec::new();
    }
    let sensitive = memchr::memmem::Finder::new(anchor);
    let mut out = Vec::new();
    let (mut line_no, mut counted_to, mut at) = (1u32, 0usize, 0usize);
    while out.len() < max {
        let found = if exact_case { sensitive.find(&hay[at..]).map(|p| at + p) } else { find_folded(hay, anchor, at) };
        let Some(pos) = found else { break };
        let start = memchr::memrchr(b'\n', &hay[..pos]).map(|p| p + 1).unwrap_or(0);
        let end = memchr::memchr(b'\n', &hay[pos..]).map(|p| pos + p).unwrap_or(hay.len());
        let line = &hay[start..end];
        let all = match want {
            Want::Words(list) => list.iter().all(|w| find_folded(line, w.as_bytes(), 0).is_some()),
            Want::Literal { .. } => true,
        };
        if all {
            line_no += memchr::memchr_iter(b'\n', &hay[counted_to..start]).count() as u32;
            counted_to = start;
            out.push((line_no, excerpt(line, pos - start)));
        }
        at = end + 1;
        if at >= hay.len() {
            break;
        }
    }
    out
}

fn unpack(packed: &[u8], size: usize) -> Option<Vec<u8>> {
    zstd::bulk::decompress(packed, size.max(1)).ok()
}

/// The lines found in each file: its content id, and `(line number, text)` for each.
type FileHits = Vec<(i64, Vec<(u32, String)>)>;

/// Look for `needle` exactly as typed in every indexed file, on every core.
/// Returns `(content id, matching lines)` for up to `cap` files.
fn scan_everything(
    repo: &Repo,
    needle: &str,
    exact_case: bool,
    only: Option<&HashSet<i64>>,
    cap: usize,
) -> Result<FileHits> {
    let _t = crate::trace::span("scan every indexed file");
    let want = Want::Literal { needle, exact_case };
    // Fast path when scoped to a small set of blobs (e.g., one wire or notes).
    if let Some(set) = only.filter(|s| s.len() <= 2000) {
        if set.is_empty() {
            return Ok(Vec::new());
        }
        let conn = open_reader(repo)?;
        let mut unzip = zstd::bulk::Decompressor::new().context("decompressor")?;
        let mut text = Vec::<u8>::new();
        let mut stmt = conn.prepare_cached("SELECT t.body, b.size FROM texts t JOIN blobs b ON b.id = t.blob WHERE t.blob = ?1")?;
        let mut ids: Vec<i64> = set.iter().copied().collect();
        ids.sort_unstable();
        let mut out = Vec::new();
        for id in ids {
            if out.len() >= cap {
                break;
            }
            let Ok((packed, size)) = stmt.query_row([id], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))) else {
                continue;
            };
            text.clear();
            text.reserve(size as usize + 1);
            if unzip.decompress_to_buffer(&packed, &mut text).is_err() {
                continue;
            }
            let lines = matching_lines(&text, &want, 3);
            if !lines.is_empty() {
                out.push((id, lines));
            }
        }
        return Ok(out);
    }
    let conn = open_reader(repo)?;
    let last: i64 = conn.query_row("SELECT COALESCE(MAX(blob), 0) FROM texts", [], |r| r.get(0))?;
    drop(conn);
    if last == 0 {
        return Ok(Vec::new());
    }
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16) as i64;
    let slices = cores * 4;
    let step = (last / slices).max(1);
    let found = AtomicUsize::new(0);
    let parts: Vec<Result<FileHits>> = (0..=last / step)
        .into_par_iter()
        // A connection per thread: readers do not wait for each other.
        // Each thread also keeps one decompressor and one buffer for all its files.
        .map_init(
            || (open_reader(repo), zstd::bulk::Decompressor::new(), Vec::<u8>::new()),
            |(conn, unzip, text), slice| -> Result<FileHits> {
            let mut out = Vec::new();
            if found.load(Ordering::Relaxed) >= cap {
                return Ok(out);
            }
            let (Ok(conn), Ok(unzip)) = (conn, unzip) else { bail!("could not open the search index") };
            let mut rows = conn.prepare_cached(
                "SELECT t.blob, t.body, b.size FROM texts t JOIN blobs b ON b.id = t.blob WHERE t.blob >= ?1 AND t.blob < ?2",
            )?;
            let mut rows = rows.query(params![slice * step, (slice + 1) * step])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                if only.is_some_and(|set| !set.contains(&id)) {
                    continue;
                }
                let packed = row.get_ref(1)?.as_blob()?;
                let size = row.get::<_, i64>(2)? as usize;
                text.clear();
                text.reserve(size + 1);
                if unzip.decompress_to_buffer(packed, text).is_err() {
                    continue;
                }
                let lines = matching_lines(text, &want, 3);
                if !lines.is_empty() {
                    out.push((id, lines));
                    if found.fetch_add(1, Ordering::Relaxed) + 1 >= cap {
                        break;
                    }
                }
            }
            Ok(out)
            },
        )
        .collect();
    let mut all = Vec::new();
    for part in parts {
        all.extend(part?);
    }
    Ok(all)
}

/// True when the query is only words: letters, digits, underscores, spaces.
fn only_words(text: &str) -> bool {
    text.chars().all(|c| c.is_alphanumeric() || c == '_' || c.is_whitespace())
}

/// A connection for reading only: no table is created or checked.
fn open_reader(repo: &Repo) -> Result<Connection> {
    let conn = Connection::open(db_path(repo)).context("opening the search index")?;
    conn.busy_timeout(Duration::from_secs(60))?;
    conn.execute_batch("PRAGMA mmap_size = 2147483648; PRAGMA cache_size = -65536;")?;
    Ok(conn)
}

type Args = Vec<Box<dyn rusqlite::ToSql + Send>>;

/// `first`, followed by the place filter's value when it has one.
fn bind(filter_arg: &Option<String>, first: Args) -> Args {
    let mut all = first;
    if let Some(arg) = filter_arg {
        all.push(Box::new(arg.clone()));
    }
    all
}

/// Exclusive upper bound for an ASCII `COLLATE NOCASE` prefix range scan on
/// `symbols_name`. Returns `None` if `needle` is empty, non-ASCII, or ends on
/// `0x7f` (in which case callers fall back to `LIKE ... ESCAPE`).
fn ascii_prefix_upper(needle: &str) -> Option<(String, String)> {
    if needle.is_empty() || !needle.is_ascii() {
        return None;
    }
    let lower = needle.to_ascii_lowercase();
    let mut upper = lower.as_bytes().to_vec();
    let last = upper.last_mut()?;
    if *last == b'@' || *last >= 0x7e {
        return None;
    }
    *last += 1;
    Some((lower, String::from_utf8(upper).ok()?))
}

/// Declared names: the exact name, then names that start with the text, then
/// names that contain it. The first two use the B-tree index on `symbols(name
/// COLLATE NOCASE)`; the last reads them all and runs only if there is room.
fn find_names(conn: &Connection, needle: &str, place: &str, limit: usize) -> Result<Vec<Hit>> {
    let _t = crate::trace::span("  declared names");
    let mut seen: HashSet<(String, String, u32)> = HashSet::new();
    let mut hits = Vec::new();
    let mut collect = |sql: &str, params: Args| -> Result<bool> {
        if seen.len() >= limit {
            return Ok(true);
        }
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)? as u32, r.get::<_, String>(4)?))
        })?;
        for row in rows {
            let (scope, path, kind, line, name) = row?;
            if seen.len() < limit && seen.insert((scope.clone(), path.clone(), line)) {
                hits.push(Hit { place: place_label(&scope), path, kind, line, text: name });
            }
        }
        Ok(seen.len() >= limit)
    };
    // 1. Exact match (uses `symbols_name` index).
    let mut full = {
        let (filter, arg) = place_filter(place, 2);
        let sql = format!(
            "SELECT f.scope, f.path, s.kind, s.line, s.name FROM symbols s
             JOIN blobs b ON b.id = s.blob JOIN files f ON f.oid = b.oid
             WHERE s.name = ?1 COLLATE NOCASE AND {filter}
             ORDER BY LENGTH(s.name), f.scope, f.path LIMIT {limit}"
        );
        collect(&sql, bind(&arg, vec![Box::new(needle.to_string())]))?
    };
    // 2. Prefix match (uses `symbols_name` index for ASCII prefixes).
    if !full {
        full = if let Some((lo, hi)) = ascii_prefix_upper(needle) {
            let (filter, arg) = place_filter(place, 3);
            let sql = format!(
                "SELECT f.scope, f.path, s.kind, s.line, s.name FROM symbols s
                 JOIN blobs b ON b.id = s.blob JOIN files f ON f.oid = b.oid
                 WHERE s.name >= ?1 COLLATE NOCASE AND s.name < ?2 COLLATE NOCASE AND {filter}
                 ORDER BY LENGTH(s.name), f.scope, f.path LIMIT {limit}"
            );
            collect(&sql, bind(&arg, vec![Box::new(lo), Box::new(hi)]))?
        } else {
            let (filter, arg) = place_filter(place, 2);
            let escaped = needle.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            let sql = format!(
                "SELECT f.scope, f.path, s.kind, s.line, s.name FROM symbols s
                 JOIN blobs b ON b.id = s.blob JOIN files f ON f.oid = b.oid
                 WHERE s.name LIKE ?1 ESCAPE '\\' AND {filter}
                 ORDER BY LENGTH(s.name), f.scope, f.path LIMIT {limit}"
            );
            collect(&sql, bind(&arg, vec![Box::new(format!("{escaped}%"))]))?
        };
    }
    // 3. Substring fallback.
    if !full {
        let (filter, arg) = place_filter(place, 2);
        let escaped = needle.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let sql = format!(
            "SELECT f.scope, f.path, s.kind, s.line, s.name FROM symbols s
             JOIN blobs b ON b.id = s.blob JOIN files f ON f.oid = b.oid
             WHERE s.name LIKE ?1 ESCAPE '\\' AND {filter}
             ORDER BY LENGTH(s.name), f.scope, f.path LIMIT {limit}"
        );
        let _ = collect(&sql, bind(&arg, vec![Box::new(format!("%{escaped}%"))]))?;
    }
    Ok(hits)
}

/// Paths: every word of the query somewhere in the path.
fn find_paths(conn: &Connection, needle: &str, place: &str, room: usize) -> Result<Vec<Hit>> {
    let _t = crate::trace::span("  paths");
    let parts: Vec<String> = needle.split_whitespace().map(|w| w.replace('\\', "/").to_lowercase()).collect();
    let (filter, arg) = place_filter(place, parts.len() + 1);
    let clauses: Vec<String> = (1..=parts.len()).map(|i| format!("f.path LIKE ?{i} ESCAPE '\\'")).collect();
    let sql = format!("SELECT f.scope, f.path FROM files f WHERE {} AND {filter} LIMIT 5000", clauses.join(" AND "));
    let patterns: Args =
        parts.iter().map(|p| Box::new(format!("%{}%", p.replace('%', "\\%").replace('_', "\\_"))) as Box<dyn rusqlite::ToSql + Send>).collect();
    let mut stmt = conn.prepare(&sql)?;
    let mut found: Vec<(String, String)> = stmt
        .query_map(rusqlite::params_from_iter(bind(&arg, patterns)), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // A match in the file's own name beats one in a folder's; then the
    // shorter path, which is the less buried one.
    let in_name = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
        parts.iter().all(|p| name.contains(p.rsplit('/').next().unwrap_or(p)))
    };
    found.sort_by_key(|(scope, path)| (!in_name(path), path.len(), scope != "trunk", path.clone()));
    Ok(found
        .into_iter()
        .take(room)
        .map(|(scope, path)| Hit { place: place_label(&scope), path, kind: "file".into(), line: 0, text: String::new() })
        .collect())
}

/// Text by way of the full-text index: it says which files, and the lines
/// come from the stored text. Returns the hits and how many files matched.
fn find_text(conn: &Connection, expression: String, want: &Want, literal: bool, place: &str, limit: usize) -> Result<(Vec<Hit>, usize)> {
    let _t = crate::trace::span("  words and lines");
    let (filter, arg) = place_filter(place, 2);
    // A literal search may reject candidates, so it asks for more.
    let ask = if literal { (limit * 20).min(2000) } else { limit };
    let sql = format!(
        "SELECT f.scope, f.path, b.id, b.size FROM fts
         JOIN blobs b ON b.id = fts.rowid JOIN files f ON f.oid = b.oid
         WHERE fts MATCH ?1 AND {filter} ORDER BY rank LIMIT {ask}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let candidates: Vec<(String, String, i64, i64)> = stmt
        .query_map(rusqlite::params_from_iter(bind(&arg, vec![Box::new(expression)])), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut body = conn.prepare_cached("SELECT body FROM texts WHERE blob = ?1")?;
    let mut lines_of: HashMap<i64, Vec<(u32, String)>> = HashMap::new();
    let (mut hits, mut files) = (Vec::new(), 0usize);
    for (scope, path, id, size) in candidates {
        if files >= limit {
            break;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = lines_of.entry(id) {
            let lines = body
                .query_row([id], |r| Ok(unpack(r.get_ref(0)?.as_blob()?, size as usize)))
                .ok()
                .flatten()
                .map(|text| matching_lines(&text, want, 3))
                .unwrap_or_default();
            slot.insert(lines);
        }
        let lines = &lines_of[&id];
        if lines.is_empty() {
            if literal {
                continue; // the words are there, the exact text is not
            }
            // The words are in the file, but not all on one line.
            hits.push(Hit { place: place_label(&scope), path, kind: "text".into(), line: 0, text: String::new() });
        } else {
            for (line, text) in lines {
                hits.push(Hit { place: place_label(&scope), path: path.clone(), kind: "text".into(), line: *line, text: text.clone() });
            }
        }
        files += 1;
    }
    Ok((hits, files))
}

pub fn search(repo: &Repo, q: &Query) -> Result<Found> {
    let needle = q.text.trim();
    if needle.is_empty() {
        bail!("give something to search for");
    }
    // Fast path: when the index exists with the right schema and matching
    // fingerprint, open read-only with no WAL/DDL work.
    let conn = {
        let _t = crate::trace::span("open the index");
        let fast = db_path(repo).is_file().then(|| open_reader(repo).ok()).flatten().filter(|c| {
            let ver = c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).ok();
            let mark = fingerprint(repo);
            ver == Some(SCHEMA) && mark.is_some() && mark == meta_get(c, "fingerprint")
        });
        match fast {
            Some(c) => c,
            None => {
                let c = open(repo)?;
                refresh(repo, &c)?;
                c
            }
        }
    };
    let _t = crate::trace::span("search");
    let limit = q.limit.clamp(1, 200);

    let not_searched = {
        let (filter, arg) = place_filter(q.place, 1);
        let sql = format!("SELECT COUNT(*) FROM files f JOIN blobs b ON b.oid = f.oid WHERE b.state = {LARGE} AND {filter}");
        let count: i64 = conn.query_row(&sql, rusqlite::params_from_iter(bind(&arg, Vec::new())), |r| r.get(0))?;
        count as usize
    };

    let literal = q.exact || !only_words(needle);
    let exact_case = needle.chars().any(|c| c.is_uppercase());
    let needles: Vec<String> = words(needle).into_iter().flatten().collect();
    let folded = needle.to_lowercase();
    let want = match literal {
        true => Want::Literal { needle: if exact_case { needle } else { &folded }, exact_case },
        false => Want::Words(&needles),
    };
    let wants_text = matches!(q.what, "all" | "text");

    // Names, paths and text are separate questions to the index: each is
    // asked on its own thread and connection, so the search takes as long as
    // the slowest of them, not all three added up.
    let (names, paths, text) = std::thread::scope(|s| {
        let names = s.spawn(|| -> Result<Vec<Hit>> {
            match matches!(q.what, "all" | "symbols") {
                true => find_names(&open_reader(repo)?, needle, q.place, limit),
                false => Ok(Vec::new()),
            }
        });
        let paths = s.spawn(|| -> Result<Vec<Hit>> {
            match q.what {
                "files" => find_paths(&open_reader(repo)?, needle, q.place, limit),
                "all" => find_paths(&open_reader(repo)?, needle, q.place, limit.min(5)),
                _ => Ok(Vec::new()),
            }
        });
        let expression = if literal { must_contain(needle) } else { match_expression(needle) };
        let text = match (wants_text, expression) {
            (true, Some(expression)) => find_text(&conn, expression, &want, literal, q.place, limit),
            _ => Ok((Vec::new(), 0)),
        };
        (names.join(), paths.join(), text)
    });
    // Declared names first: a definition is usually what was wanted.
    let mut hits = names.map_err(|_| anyhow::anyhow!("the search for names failed"))??;
    hits.extend(paths.map_err(|_| anyhow::anyhow!("the search for paths failed"))??);
    let (text_hits, mut text_files) = text?;
    let nothing_yet = hits.is_empty() && text_hits.is_empty();
    hits.extend(text_hits);

    // Nothing by words: look for the text itself everywhere. Also the only
    // way to find a fragment of a word, which no index of whole words can.
    let mut scanned = false;
    if wants_text && text_files == 0 && (literal || nothing_yet) {
        scanned = true;
        // Which content belongs to the places asked for.
        let only: Option<HashSet<i64>> = match place_filter(q.place, 1) {
            (_, None) if matches!(q.place, "" | "all") => None,
            (filter, arg) => {
                let sql = format!("SELECT DISTINCT b.id FROM files f JOIN blobs b ON b.oid = f.oid WHERE b.state = {INDEXED} AND {filter}");
                let mut stmt = conn.prepare(&sql)?;
                let ids: HashSet<i64> =
                    stmt.query_map(rusqlite::params_from_iter(bind(&arg, Vec::new())), |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                Some(ids)
            }
        };
        let scan_for = if exact_case { needle } else { &folded };
        let mut matches = scan_everything(repo, scan_for, exact_case, only.as_ref(), limit * 4)?;
        matches.sort_by_key(|(id, _)| *id);
        let (filter, arg) = place_filter(q.place, 2);
        let sql = format!(
            "SELECT f.scope, f.path FROM blobs b JOIN files f ON f.oid = b.oid WHERE b.id = ?1 AND {filter} ORDER BY f.scope != 'trunk', f.scope, f.path"
        );
        let mut stmt = conn.prepare(&sql)?;
        'files: for (id, lines) in matches {
            let places: Vec<(String, String)> = stmt
                .query_map(rusqlite::params_from_iter(bind(&arg, vec![Box::new(id)])), |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (scope, path) in places {
                if text_files >= limit {
                    break 'files;
                }
                for (line, text) in &lines {
                    hits.push(Hit { place: place_label(&scope), path: path.clone(), kind: "text".into(), line: *line, text: text.clone() });
                }
                text_files += 1;
            }
        }
    }
    Ok(Found { hits, not_searched, scanned })
}

/// Hits grouped by place, for people and for agents. Files the search could
/// not see inside are always mentioned, so "nothing found" is not read as
/// "does not exist". `how_to_list` says how the reader can list those files.
pub fn render(found: &Found, how_to_list: &str) -> String {
    let hits = &found.hits;
    let caveat = match found.not_searched {
        0 => String::new(),
        n => format!("Not searched: {n} large text file(s) that are not in the index. {how_to_list}\n"),
    };
    if hits.is_empty() {
        return format!("Nothing found.\n{caveat}");
    }
    let mut places: Vec<&str> = hits.iter().map(|h| h.place.as_str()).collect();
    places.sort_by_key(|p| (*p != "trunk", *p == "notes", p.to_string()));
    places.dedup();
    let mut out = String::new();
    for place in places {
        out.push_str(&format!("{place}\n"));
        for h in hits.iter().filter(|h| h.place == place) {
            match h.kind.as_str() {
                "file" => out.push_str(&format!("  {}  [file]\n", h.path)),
                "text" => match h.line {
                    0 => out.push_str(&format!("  {}\n", h.path)),
                    n => out.push_str(&format!("  {}:{}  {}\n", h.path, n, h.text)),
                },
                kind => out.push_str(&format!("  {}:{}  [{}] {}\n", h.path, h.line, kind, h.text)),
            }
        }
    }
    if found.scanned {
        out.push_str("No whole word matched; these lines contain the text as typed.\n");
    }
    out.push_str(&caveat);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_joined_words() {
        assert_eq!(
            split_words("LoadTextureAtlas HTTPServer JSONValue v2Beta load_atlas"),
            "Load Texture Atlas HTTP Server JSON Value v2 Beta load_atlas"
        );
    }

    #[test]
    fn ascii_prefix_bounds_stay_monotonic_under_nocase() {
        assert_eq!(ascii_prefix_upper("Foo"), Some(("foo".into(), "fop".into())));
        assert_eq!(ascii_prefix_upper("foo_"), Some(("foo_".into(), "foo`".into())));
        assert_eq!(ascii_prefix_upper("foo@"), None);
        assert_eq!(ascii_prefix_upper(""), None);
    }

    #[test]
    fn builds_match_expressions() {
        assert_eq!(match_expression("atlas").as_deref(), Some("\"atlas\"*"));
        assert_eq!(match_expression("load_atlas Now").as_deref(), Some("\"load atlas\" \"now\"*"));
        assert_eq!(match_expression("LoadAtlas").as_deref(), Some("\"load atlas\""));
        assert_eq!(match_expression("  ::  "), None);
    }

    #[test]
    fn exact_text_is_narrowed_only_by_words_it_must_contain() {
        // Inside the text: whole words. At its end: the start of a word. At
        // its start: possibly the end of a longer word, so not usable.
        assert_eq!(must_contain("foo::bar(").as_deref(), Some("\"bar\""));
        assert_eq!(must_contain("::load_atlas(x").as_deref(), Some("\"load\" \"atlas\" \"x\"*"));
        assert_eq!(must_contain("a.b.c").as_deref(), Some("\"b\" \"c\"*"));
        assert_eq!(must_contain("fn loadAtlas").as_deref(), Some("\"load\" \"atlas\"*"));
        assert_eq!(must_contain("atl"), None);
        // The text may cut a run of capitals before its last letter.
        assert_eq!(must_contain("xHTTPS").as_deref(), Some("\"http\"*"));
        assert_eq!(must_contain("xHTTPServer").as_deref(), Some("\"http\" \"server\"*"));
    }

    #[test]
    fn finds_lines_by_words_and_by_exact_text() {
        let text: &[u8] = b"fn load_texture_atlas() {\n    // the Quokka heuristic\n}\nlet x = LoadAtlas::new(a->b);\n";
        let both = ["atlas".to_string(), "load".to_string()];
        let lines = matching_lines(text, &Want::Words(&both), 3);
        assert_eq!(lines.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 4]);
        let quokka = matching_lines(text, &Want::Literal { needle: "quokka", exact_case: false }, 3);
        assert_eq!(quokka, [(2, "// the Quokka heuristic".to_string())]);
        assert!(matching_lines(text, &Want::Literal { needle: "quokka", exact_case: true }, 3).is_empty());
        let arrow = matching_lines(text, &Want::Literal { needle: "a->b", exact_case: false }, 3);
        assert_eq!(arrow[0].0, 4);
        assert_eq!(find_folded(b"xxLoAd", b"load", 0), Some(2));
        assert_eq!(find_folded(b"lo", b"load", 0), None);
    }

    #[test]
    fn large_source_is_indexed_and_large_blobs_are_not() {
        let source = "    let total = left + right; // sum\n".repeat(40_000);
        assert!(source.len() > ALWAYS_TEXT * 2);
        assert_eq!(classify(source.as_bytes()), INDEXED);
        // Wrapped base64: short lines, but nothing between the letters.
        let encoded = format!("{}\n", "QUJD".repeat(19)).repeat(20_000);
        assert_eq!(classify(encoded.as_bytes()), LARGE);
        // A minified bundle: one enormous line.
        let minified = "var a=1;function b(){return a}".repeat(40_000);
        assert_eq!(classify(minified.as_bytes()), LARGE);
        // The same content under the smaller limit is always indexed.
        assert_eq!(classify(&encoded.as_bytes()[..1000]), INDEXED);
        assert_eq!(classify("x = 1\n".repeat(2_000_000).as_bytes()), LARGE);
        assert_eq!(classify(b"\x89PNG\0\0"), BINARY);
        assert_eq!(classify(b"version https://git-lfs.github.com/spec/v1\n"), LFS);
    }
}
