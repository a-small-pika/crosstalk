//! A compile cache for Rust shared by every wire: what one wire compiled,
//! another gets without compiling it again, and on a volume with block
//! sharing it costs no further disk.
//!
//! Cargo runs every compile through `RUSTC_WRAPPER`, which xt sets to itself
//! when the cache is on. Cargo still decides what needs building, from its own
//! records in each wire; this decides, for each compile Cargo asks for,
//! whether its outputs already exist:
//!
//! - **The key** is what the compile reads: the compiler, its arguments with
//!   the wire's own folder taken out, the content of every crate it depends on
//!   (`--extern`) and of the native libraries it links, and, from the
//!   dependency list rustc writes (`.d`), the content of every source file and
//!   the value of every environment variable it read. Cargo gives the same
//!   crate the same arguments in every wire: its metadata hash does not
//!   depend on where the workspace is.
//! - **Outputs that do not depend on the wire.** Compiles run here get
//!   `--remap-path-prefix <wire>=.` and, where Windows links, `/PDBALTPATH`,
//!   so paths of the wire are not written into what they make. After a
//!   compile the outputs are searched for the wire's folder all the same: a
//!   crate that puts `env!("CARGO_MANIFEST_DIR")` into its program would read
//!   another wire's files if shared, so such outputs are kept for their own
//!   wire only.
//! - **Storage.** Outputs are stored as clones of the wire's files and
//!   restored as clones, on the volume the wires are on: a hit takes no disk
//!   until the wire that made the files is removed.
//!
//! Anything not understood is passed to rustc untouched. A failure of the
//! cache itself never fails a build: it compiles instead.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

/// Changing what goes into keys starts a new cache.
const VERSION: &str = "xt-rust-cache-1";
const ROOT: &str = "{{XT_ROOT}}";
const ROOT_ESC: &str = "{{XT_ROOT_ESC}}";
const ROOT_FWD: &str = "{{XT_ROOT_FWD}}";

/// Whether this process was started by Cargo as `RUSTC_WRAPPER`: its first
/// argument is the compiler. No `xt` command is called `rustc`.
pub fn is_wrapper_call(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|a| {
        let stem = Path::new(a).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        stem == "rustc" || stem == "clippy-driver"
    })
}

/// The cache folder for a repository.
pub fn folder(repo: &crate::repo::Repo) -> PathBuf {
    repo.cfg.xt_dir.join("cache").join("rust")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A short key: the first 128 bits of a SHA-256.
fn key_of(h: Sha256) -> String {
    hex(&h.finalize()[..16])
}

/// Replace every spelling of `needle` in `hay`, whatever the letter case.
fn replace_ci(hay: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return hay.to_string();
    }
    let lower = hay.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(hay.len());
    let mut at = 0;
    while let Some(found) = lower[at..].find(&needle) {
        let start = at + found;
        out.push_str(&hay[at..start]);
        out.push_str(with);
        at = start + needle.len();
    }
    out.push_str(&hay[at..]);
    out
}

/// The wire's folder in the spellings rustc and Cargo write it.
#[derive(Clone)]
struct Root {
    plain: String,
}

impl Root {
    fn escaped(&self) -> String {
        self.plain.replace('\\', "\\\\")
    }

    fn forward(&self) -> String {
        self.plain.replace('\\', "/")
    }

    /// Take the wire out of a text, so that it reads the same in every wire.
    fn normalize(&self, text: &str) -> String {
        let t = replace_ci(text, &self.escaped(), ROOT_ESC);
        let t = replace_ci(&t, &self.plain, ROOT);
        replace_ci(&t, &self.forward(), ROOT_FWD)
    }

    /// Put this wire into a text that [`Root::normalize`] made.
    fn denormalize(&self, text: &str) -> String {
        text.replace(ROOT_ESC, &self.escaped()).replace(ROOT_FWD, &self.forward()).replace(ROOT, &self.plain)
    }
}

/// One compile, as far as the cache needs to understand it.
struct Compile {
    rustc: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    out_dir: PathBuf,
    crate_name: String,
    extra: String,
    /// It links: a program, a test, a dynamic library or a procedural macro.
    links: bool,
    /// It makes a program: a binary, a test or a build script. See
    /// [`keeps_programs`].
    program: bool,
    incremental: bool,
    /// Where `-C incremental` keeps its state.
    incremental_dir: Option<PathBuf>,
    externs: Vec<PathBuf>,
    /// `-L` folders that may hold native libraries, and the `-l` names.
    native_dirs: Vec<PathBuf>,
    native_libs: Vec<String>,
    target: Option<String>,
}

/// The value of an option given as `--name value` or `--name=value`, or for
/// a one-letter option also `-Cvalue`.
fn value_of<'a>(args: &'a [String], i: usize, name: &str) -> Option<(&'a str, usize)> {
    let a = &args[i];
    if a == name {
        return args.get(i + 1).map(|v| (v.as_str(), 2));
    }
    let rest = a.strip_prefix(name)?;
    match name.len() == 2 {
        true => Some((rest.strip_prefix('=').unwrap_or(rest), 1)),
        false => rest.strip_prefix('=').map(|v| (v, 1)),
    }
}

/// Options whose value is the next argument, which is then not an input.
const TAKES_VALUE: [&str; 17] = [
    "--cfg", "--check-cfg", "--cap-lints", "--error-format", "--json", "--color", "--sysroot", "-W", "-A", "-D", "-F",
    "--warn", "--allow", "--deny", "--forbid", "--force-warn", "--remap-path-prefix",
];

/// Read a compile from rustc's arguments, or `None` when it is not one the
/// cache handles: a probe (`-vV`, `--print`), input from stdin, an output
/// kind other than dependency list, metadata and code.
fn parse(rustc: PathBuf, args: Vec<String>) -> Option<Compile> {
    let mut c = Compile {
        rustc,
        cwd: std::env::current_dir().ok()?,
        out_dir: PathBuf::new(),
        crate_name: String::new(),
        extra: String::new(),
        links: false,
        program: false,
        incremental: false,
        incremental_dir: None,
        externs: Vec::new(),
        native_dirs: Vec::new(),
        native_libs: Vec::new(),
        target: None,
        args: Vec::new(),
    };
    let abs = |p: &str| {
        let pb = PathBuf::from(p);
        if pb.is_absolute() { pb } else { c.cwd.join(pb) }
    };
    let mut inputs = 0;
    let mut emits_depinfo = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-" || a.starts_with("--print") || a == "-vV" || a == "-V" || a == "--version" || a.starts_with("@") {
            return None;
        }
        if let Some((v, n)) = value_of(&args, i, "--crate-name") {
            c.crate_name = v.to_string();
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "--out-dir") {
            c.out_dir = abs(v);
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "--crate-type") {
            if v.split(',').any(|t| matches!(t, "bin" | "dylib" | "cdylib" | "proc-macro")) {
                c.links = true;
            }
            if v.split(',').any(|t| t == "bin") {
                c.program = true;
            }
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "--emit") {
            for item in v.split(',') {
                let kind = item.split('=').next().unwrap_or("");
                match kind {
                    "dep-info" => emits_depinfo = true,
                    "metadata" | "link" => {}
                    // An output named by hand, or one Cargo does not ask for.
                    _ => return None,
                }
                if kind != "dep-info" && item.contains('=') {
                    return None;
                }
            }
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "--extern") {
            if let Some((_, path)) = v.split_once('=') {
                c.externs.push(abs(path));
            }
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "-L") {
            let (kind, dir) = v.split_once('=').unwrap_or(("all", v));
            if matches!(kind, "native" | "all" | "framework") {
                c.native_dirs.push(abs(dir));
            }
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "-l") {
            let name = v.rsplit('=').next().unwrap_or(v);
            c.native_libs.push(name.split(':').next().unwrap_or(name).to_string());
            i += n;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "--target") {
            c.target = Some(v.to_string());
            i += n;
            continue;
        }
        if a == "--test" {
            c.links = true;
            c.program = true;
        }
        // An output file named by hand.
        if a == "-o" || a.starts_with("-o") && a.len() > 2 && !a.starts_with("-o=") {
            return None;
        }
        if TAKES_VALUE.contains(&a) {
            i += 2;
            continue;
        }
        if let Some((v, n)) = value_of(&args, i, "-C") {
            if let Some(extra) = v.strip_prefix("extra-filename=") {
                c.extra = extra.to_string();
            }
            if let Some(dir) = v.strip_prefix("incremental=") {
                c.incremental = true;
                c.incremental_dir = Some(PathBuf::from(dir));
            }
            i += n;
            continue;
        }
        if !a.starts_with('-') && (a.ends_with(".rs") || Path::new(a).extension().is_some()) {
            inputs += 1;
        }
        i += 1;
    }
    // `-C extra-filename` is left out for a program whose name is its own.
    if inputs != 1 || c.crate_name.is_empty() || c.out_dir.as_os_str().is_empty() || !emits_depinfo {
        return None;
    }
    c.args = args;
    Some(c)
}

/// The folder of the wire a compile writes into: the nearest folder above
/// its output that holds a `.git`.
fn root_of(out_dir: &Path) -> Option<(PathBuf, Root)> {
    let dir = std::path::absolute(out_dir).ok()?;
    let found = dir.ancestors().find(|d| d.join(".git").exists())?.to_path_buf();
    // As the arguments spell it, since that is what rustc writes.
    let given = out_dir.to_string_lossy();
    let plain = given.get(..found.as_os_str().len()).filter(|p| p.eq_ignore_ascii_case(&found.to_string_lossy()));
    let plain = plain.map(String::from).unwrap_or_else(|| found.to_string_lossy().into_owned());
    Some((found, Root { plain: plain.trim_end_matches(['\\', '/']).to_string() }))
}

/// What the cache keeps for itself: content hashes of files by path, size
/// and times; what each compiler says it is; how often it helped.
struct Book {
    db: rusqlite::Connection,
    pending_files: std::cell::RefCell<Vec<PendingFile>>,
}

/// A file's hash waiting to be written: path, size, modified and changed times, hash.
type PendingFile = (String, i64, i64, i64, String);

const BOOK_VERSION: i64 = 1;

impl Book {
    fn open(dir: &Path) -> Result<Book> {
        fs::create_dir_all(dir)?;
        let db = rusqlite::Connection::open(dir.join("book.db"))?;
        db.busy_timeout(std::time::Duration::from_secs(20))?;
        let ver: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap_or(0);
        if ver < BOOK_VERSION {
            db.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
                 CREATE TABLE IF NOT EXISTS files (path TEXT PRIMARY KEY, size INTEGER, mtime INTEGER, ctime INTEGER, hash TEXT);
                 CREATE TABLE IF NOT EXISTS compilers (path TEXT PRIMARY KEY, size INTEGER, mtime INTEGER, info TEXT);
                 CREATE TABLE IF NOT EXISTS days (day TEXT PRIMARY KEY, hits INTEGER DEFAULT 0, misses INTEGER DEFAULT 0,
                     shared INTEGER DEFAULT 0, own INTEGER DEFAULT 0, saved_ms INTEGER DEFAULT 0, compile_ms INTEGER DEFAULT 0);
                 CREATE TABLE IF NOT EXISTS owners (key TEXT PRIMARY KEY, root TEXT);
                 CREATE INDEX IF NOT EXISTS owners_root ON owners (root);
                 PRAGMA user_version = 1;",
            )?;
        } else {
            db.execute_batch("PRAGMA synchronous=NORMAL;")?;
        }
        Ok(Book { db, pending_files: std::cell::RefCell::new(Vec::new()) })
    }

    /// Flush queued file-hash updates in one SQLite transaction to avoid
    /// per-file write-lock contention under `cargo -j N`.
    fn flush(&self) {
        let rows = std::mem::take(&mut *self.pending_files.borrow_mut());
        if rows.is_empty() {
            return;
        }
        if self.db.execute_batch("BEGIN IMMEDIATE").is_ok() {
            if let Ok(mut stmt) = self
                .db
                .prepare("INSERT OR REPLACE INTO files (path, size, mtime, ctime, hash) VALUES (?1, ?2, ?3, ?4, ?5)")
            {
                for (key, size, mtime, ctime, hash) in rows {
                    let _ = stmt.execute(rusqlite::params![key, size, mtime, ctime, hash]);
                }
            }
            let _ = self.db.execute_batch("COMMIT");
        }
    }

    /// Note that kept compile `key` serves only the folder `root`.
    fn own(&self, key: &str, root: &Path) {
        let _ = self.db.execute(
            "INSERT OR REPLACE INTO owners (key, root) VALUES (?1, ?2)",
            rusqlite::params![key, crate::procs::fold(root)],
        );
    }

    fn stamp(meta: &fs::Metadata) -> (i64, i64, i64) {
        let t = |t: std::io::Result<SystemTime>| {
            t.ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i64).unwrap_or(0)
        };
        (meta.len() as i64, t(meta.modified()), t(meta.created()))
    }

    /// The content hash of a file, read again only when it has changed.
    fn hash(&self, path: &Path) -> Option<String> {
        let meta = fs::metadata(path).ok().filter(|m| m.is_file())?;
        let (size, mtime, ctime) = Book::stamp(&meta);
        let key = path.to_string_lossy().to_lowercase();
        let known: Option<String> = self
            .db
            .query_row(
                "SELECT hash FROM files WHERE path = ?1 AND size = ?2 AND mtime = ?3 AND ctime = ?4",
                rusqlite::params![key, size, mtime, ctime],
                |r| r.get(0),
            )
            .ok();
        if known.is_some() {
            return known;
        }
        let hash = hash_file(path)?;
        self.remember(&key, size, mtime, ctime, &hash);
        Some(hash)
    }

    fn remember(&self, key: &str, size: i64, mtime: i64, ctime: i64, hash: &str) {
        self.pending_files.borrow_mut().push((key.to_string(), size, mtime, ctime, hash.to_string()));
    }

    /// Record a file whose content is known, as after a restore.
    fn known(&self, path: &Path, hash: &str) {
        if let Ok(meta) = fs::metadata(path) {
            let (size, mtime, ctime) = Book::stamp(&meta);
            self.remember(&path.to_string_lossy().to_lowercase(), size, mtime, ctime, hash);
        }
    }

    /// `rustc -vV` of a compiler, asked once per compiler file.
    fn compiler(&self, rustc: &Path) -> Option<String> {
        let found = crate::slots::on_path(&rustc.to_string_lossy()).unwrap_or_else(|| rustc.to_path_buf());
        let meta = fs::metadata(&found).ok()?;
        let (size, mtime, _) = Book::stamp(&meta);
        let key = found.to_string_lossy().to_lowercase();
        if let Ok(info) = self.db.query_row(
            "SELECT info FROM compilers WHERE path = ?1 AND size = ?2 AND mtime = ?3",
            rusqlite::params![key, size, mtime],
            |r| r.get::<_, String>(0),
        ) {
            return Some(info);
        }
        let out = crate::procs::command(&found).arg("-vV").output().ok().filter(|o| o.status.success())?;
        let info = String::from_utf8_lossy(&out.stdout).into_owned();
        let _ = self.db.execute(
            "INSERT OR REPLACE INTO compilers (path, size, mtime, info) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![key, size, mtime, info],
        );
        Some(info)
    }

    fn count(&self, column: &str, ms: u64) {
        let day = crate::repo::ymd(crate::repo::now_unix());
        let ms_column = if column == "hits" { "saved_ms" } else { "compile_ms" };
        let sql = format!(
            "INSERT INTO days (day, {column}, {ms_column}) VALUES (?1, 1, ?2)
             ON CONFLICT(day) DO UPDATE SET {column} = {column} + 1, {ms_column} = {ms_column} + ?2"
        );
        let _ = self.db.execute(&sql, rusqlite::params![day, ms as i64]);
    }

    fn count_store(&self, shared: bool) {
        let day = crate::repo::ymd(crate::repo::now_unix());
        let column = if shared { "shared" } else { "own" };
        let sql = format!(
            "INSERT INTO days (day, {column}) VALUES (?1, 1) ON CONFLICT(day) DO UPDATE SET {column} = {column} + 1"
        );
        let _ = self.db.execute(&sql, rusqlite::params![day]);
    }
}

fn hash_file(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buffer[..n]);
    }
    Some(hex(&h.finalize()))
}

/// Arguments that change how messages look, not what is made.
fn shapes_messages_only(arg: &str) -> bool {
    arg.starts_with("--diagnostic-width")
}

/// The key of everything a compile reads that is known before it runs.
fn first_key(book: &Book, compiler_info: &str, c: &Compile, root: &Root) -> Option<String> {
    let mut h = Sha256::new();
    h.update(VERSION);
    h.update(compiler_info);
    h.update(root.normalize(&c.cwd.to_string_lossy()));
    let mut skip_next = false;
    for (i, a) in c.args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if shapes_messages_only(a) {
            skip_next = a == "--diagnostic-width";
            continue;
        }
        // Where incremental state goes is the wire's; whether there is any is not.
        if (a.starts_with("incremental=") && i > 0 && c.args[i - 1] == "-C") || a.starts_with("-Cincremental=") {
            h.update("incremental");
            continue;
        }
        h.update(root.normalize(a));
        h.update([0]);
    }
    for e in &c.externs {
        h.update(book.hash(e)?);
    }
    if c.links {
        for name in &c.native_libs {
            for dir in &c.native_dirs {
                for file in [format!("{name}.lib"), format!("lib{name}.a"), format!("lib{name}.lib")] {
                    if let Some(found) = book.hash(&dir.join(&file)) {
                        h.update(file);
                        h.update(found);
                    }
                }
            }
        }
        for var in ["LIB", "LIBPATH", "VCToolsVersion", "WindowsSDKVersion"] {
            h.update(var);
            h.update(std::env::var(var).unwrap_or_default());
        }
    }
    for var in ["RUSTC_BOOTSTRAP", "SOURCE_DATE_EPOCH"] {
        h.update(var);
        h.update(std::env::var(var).unwrap_or_default());
    }
    Some(key_of(h))
}

/// Whether the incremental folder holds state for this crate already.
fn has_state(c: &Compile) -> bool {
    let Some(dir) = &c.incremental_dir else { return false };
    let prefix = format!("{}-", c.crate_name);
    fs::read_dir(dir).is_ok_and(|list| list.flatten().any(|e| e.file_name().to_string_lossy().starts_with(&prefix)))
}

/// The key for outputs kept for one wire only.
fn wire_key(first: &str, root: &Path) -> String {
    let mut h = Sha256::new();
    h.update(first);
    h.update(root.to_string_lossy().to_lowercase());
    key_of(h)
}

/// One stored compile, as the index of its first key lists it.
#[derive(Serialize, Deserialize)]
struct Entry {
    /// Where its outputs are: `o/<key>`.
    key: String,
    /// Each source file it read, with the wire taken out of its path, and
    /// its content hash.
    files: Vec<(String, String)>,
    /// Each environment variable it read, and the value it had.
    env: Vec<(String, Option<String>)>,
}

#[derive(Serialize, Deserialize)]
struct Output {
    name: String,
    hash: String,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    outputs: Vec<Output>,
    stdout: String,
    stderr: String,
    compile_ms: u64,
    crate_name: String,
    /// Kept for its own wire only, and why: the variables it read whose
    /// value is inside the wire, or that it bundles native libraries built
    /// there.
    #[serde(default)]
    own_because: Vec<String>,
    /// For a compile kept for one folder only, that folder: once it is gone,
    /// so is any use for the compile. Empty when it could not be told, in an
    /// entry kept before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

/// Unescape a single rustc `# env-dep:` value in one pass so `\\net` becomes
/// `\net` rather than `\<LF>et`.
fn unescape_env_dep(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('0') => out.push('\0'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// What rustc's dependency list (`.d`) says the compile read.
fn read_depinfo(text: &str) -> (Vec<String>, Vec<(String, Option<String>)>) {
    let mut files = Vec::new();
    let mut env = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# env-dep:") {
            match rest.split_once('=') {
                Some((name, value)) => env.push((name.to_string(), Some(unescape_env_dep(value)))),
                None => env.push((rest.to_string(), None)),
            }
            continue;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        // Each file read is listed on its own as `path:`.
        if let Some(path) = line.strip_suffix(':') {
            files.push(path.replace("\\ ", " "));
        }
    }
    files.sort();
    files.dedup();
    (files, env)
}

/// A file named in a stored entry, in this wire.
fn local(root: &Root, cwd: &Path, stored: &str) -> PathBuf {
    let p = PathBuf::from(root.denormalize(stored));
    if p.is_absolute() {
        p
    } else {
        cwd.join(p)
    }
}

/// The value an environment variable has now, as entries record it.
fn env_now(root: &Root, name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| root.normalize(&v))
}

/// Find a stored compile whose files and environment match this one.
fn find(book: &Book, dir: &Path, c: &Compile, root: &Root, firsts: &[String]) -> Option<(String, Stored)> {
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    for first in firsts {
        let index = dir.join("m").join(&first[..2]).join(first);
        let Ok(list) = fs::read_dir(&index) else { continue };
        for item in list.flatten() {
            let Some(entry) = fs::read(item.path()).ok().and_then(|b| serde_json::from_slice::<Entry>(&b).ok()) else {
                let _ = fs::remove_file(item.path());
                continue;
            };
            if !entry.env.iter().all(|(name, value)| env_now(root, name) == *value) {
                continue;
            }
            let fits = entry.files.iter().all(|(path, hash)| {
                let now = seen.entry(path.clone()).or_insert_with(|| book.hash(&local(root, &c.cwd, path)));
                now.as_deref() == Some(hash.as_str())
            });
            if !fits {
                continue;
            }
            let outputs = dir.join("o").join(&entry.key);
            match fs::read(outputs.join("meta.json")).ok().and_then(|b| serde_json::from_slice::<Stored>(&b).ok()) {
                Some(stored) => return Some((entry.key, stored)),
                // Its outputs were removed: the index is stale.
                None => {
                    let _ = fs::remove_file(item.path());
                }
            }
        }
    }
    None
}

/// Put a stored compile's outputs into the wire, as clones, with the times of
/// now, and say what the compile said.
fn restore(
    book: &Book,
    dir: &Path,
    cloner: &crate::fsclone::Cloner,
    key: &str,
    stored: &Stored,
    c: &Compile,
    root: &Root,
) -> Result<()> {
    let from = dir.join("o").join(key);
    let now = SystemTime::now();
    for out in &stored.outputs {
        let (src, dest) = (from.join(&out.name), c.out_dir.join(&out.name));
        if out.name.ends_with(".d") {
            let text = fs::read_to_string(&src)?;
            fs::write(&dest, root.denormalize(&text))?;
        } else {
            if dest.exists() {
                fs::remove_file(&dest).with_context(|| format!("replacing {}", dest.display()))?;
            }
            cloner.clone_file(&src, &dest)?;
            // Cargo goes by times: what was just made must look new.
            fs::OpenOptions::new().write(true).open(&dest)?.set_modified(now)?;
            book.known(&dest, &out.hash);
        }
    }
    let _ = fs::write(from.join("used"), b"");
    std::io::stdout().write_all(root.denormalize(&stored.stdout).as_bytes())?;
    std::io::stderr().write_all(root.denormalize(&stored.stderr).as_bytes())?;
    Ok(())
}

/// Deduplicated byte patterns for `root` as it can appear inside compiled outputs.
fn wire_patterns(root: &Root) -> Vec<Vec<u8>> {
    let mut forms: Vec<Vec<u8>> = [
        root.plain.clone(),
        root.plain.to_lowercase(),
        root.escaped(),
        root.escaped().to_lowercase(),
        root.forward(),
        root.forward().to_lowercase(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .map(String::into_bytes)
    .collect();
    forms.sort();
    forms.dedup();
    forms
}

/// Stream a compiled output once to compute its SHA-256 hash and (unless
/// `scan` is false) check whether it embeds any wire-path pattern.
fn scan_and_hash(path: &Path, finders: &[memchr::memmem::Finder], max_pat: usize, scan: bool) -> Option<(String, bool)> {
    let mut f = fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut overlap: Vec<u8> = Vec::new();
    let mut named = false;
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        h.update(chunk);
        if scan && !named && !finders.is_empty() {
            if overlap.is_empty() {
                named = finders.iter().any(|finder| finder.find(chunk).is_some());
            } else {
                let tail_take = (max_pat.saturating_sub(1)).min(chunk.len());
                overlap.extend_from_slice(&chunk[..tail_take]);
                named = finders.iter().any(|finder| finder.find(&overlap).is_some() || finder.find(chunk).is_some());
            }
            if !named && max_pat > 1 {
                let keep = (max_pat - 1).min(chunk.len());
                overlap.clear();
                overlap.extend_from_slice(&chunk[chunk.len() - keep..]);
            }
        }
    }
    Some((hex(&h.finalize()), named))
}

/// The files this compile made in its output folder.
fn outputs_of(c: &Compile, since: SystemTime) -> Vec<PathBuf> {
    let starts = [format!("lib{}{}.", c.crate_name, c.extra), format!("{}{}.", c.crate_name, c.extra)];
    let Ok(dir) = fs::read_dir(&c.out_dir) else { return Vec::new() };
    let mut out: Vec<PathBuf> = dir
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            starts.iter().any(|s| name.starts_with(s.as_str()))
        })
        .filter(|e| {
            e.metadata()
                .ok()
                .is_some_and(|m| m.is_file() && m.modified().is_ok_and(|t| t + std::time::Duration::from_secs(2) >= since))
        })
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Keep what a compile made, under its keys.
#[allow(clippy::too_many_arguments)]
fn store(
    book: &Book,
    dir: &Path,
    cloner: &crate::fsclone::Cloner,
    c: &Compile,
    root: &Root,
    first: &str,
    said: (&[u8], &[u8]),
    since: SystemTime,
    ms: u64,
) -> Result<()> {
    let outputs = outputs_of(c, since);
    let Some(depinfo) = outputs.iter().find(|p| p.extension().is_some_and(|e| e == "d")) else {
        bail!("no dependency list was written");
    };
    let text = fs::read_to_string(depinfo)?;
    let (read, env) = read_depinfo(&text);
    let mut files = Vec::new();
    for f in read {
        let path = if Path::new(&f).is_absolute() { PathBuf::from(&f) } else { c.cwd.join(&f) };
        let hash = book.hash(&path).with_context(|| format!("{} could not be read", path.display()))?;
        files.push((root.normalize(&f), hash));
    }
    let env: Vec<(String, Option<String>)> = env.into_iter().map(|(n, v)| (n, v.map(|v| root.normalize(&v)))).collect();
    // Hash and scan each output in a single streaming pass.
    let forms = wire_patterns(root);
    let max_pat = forms.iter().map(Vec::len).max().unwrap_or(0);
    let finders: Vec<memchr::memmem::Finder> = forms.iter().map(memchr::memmem::Finder::new).collect();
    let mut own = false;
    let mut hashed_outputs: Vec<(&PathBuf, String)> = Vec::with_capacity(outputs.len());
    for p in &outputs {
        let ext = p.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        if ext == "d" {
            hashed_outputs.push((p, String::new()));
            continue;
        }
        let scan = !matches!(ext.as_str(), "pdb" | "exp");
        let (hash, named) = scan_and_hash(p, &finders, max_pat, scan)
            .with_context(|| format!("{} could not be read", p.display()))?;
        own |= named;
        book.known(p, &hash);
        hashed_outputs.push((p, hash));
    }
    let mut own_because: Vec<String> = Vec::new();
    if own {
        own_because = env
            .iter()
            .filter(|(_, v)| v.as_deref().is_some_and(|v| v.contains(ROOT) || v.contains(ROOT_ESC) || v.contains(ROOT_FWD)))
            .map(|(n, _)| n.clone())
            .collect();
        if !c.native_libs.is_empty() {
            own_because.push("native libraries built in the wire".to_string());
        }
    }
    let first = if own { wire_key(first, &PathBuf::from(&root.plain)) } else { first.to_string() };
    let mut h = Sha256::new();
    h.update(&first);
    h.update(serde_json::to_vec(&files)?);
    h.update(serde_json::to_vec(&env)?);
    let key = key_of(h);
    let place = dir.join("o").join(&key);
    if place.join("meta.json").is_file() {
        // Made by another wire at the same moment: same inputs, same result.
        return Ok(());
    }
    let tmp = dir.join("o").join(format!("{key}.tmp{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let mut stored = Stored {
        outputs: Vec::new(),
        stdout: root.normalize(&String::from_utf8_lossy(said.0)),
        stderr: root.normalize(&String::from_utf8_lossy(said.1)),
        compile_ms: ms,
        crate_name: c.crate_name.clone(),
        own_because,
        owner: own.then(|| root.plain.clone()),
    };
    let filled = (|| -> Result<()> {
        for (p, hash) in hashed_outputs {
            let name = p.file_name().context("an output has no name")?.to_string_lossy().into_owned();
            if name.ends_with(".d") {
                fs::write(tmp.join(&name), root.normalize(&fs::read_to_string(p)?))?;
                stored.outputs.push(Output { name, hash: String::new() });
            } else {
                cloner.clone_file(p, &tmp.join(&name))?;
                stored.outputs.push(Output { name, hash });
            }
        }
        fs::write(tmp.join("meta.json"), serde_json::to_vec(&stored)?)?;
        Ok(())
    })();
    if let Err(e) = filled {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if fs::rename(&tmp, &place).is_err() {
        let _ = fs::remove_dir_all(&tmp);
        return Ok(());
    }
    let index = dir.join("m").join(&first[..2]).join(&first);
    if own {
        book.own(&key, Path::new(&root.plain));
    }
    let entry_bytes = serde_json::to_vec(&Entry { key: key.clone(), files, env })?;
    let entry_path = index.join(format!("{key}.json"));
    // Retry once if `tidy_index` removed the empty folder concurrently.
    if crate::repo::atomic_write(&entry_path, &entry_bytes).is_err() {
        crate::repo::atomic_write(&entry_path, &entry_bytes)?;
    }
    book.count_store(!own);
    Ok(())
}

/// Run the compiler, passing its output on as it comes, and keep a copy.
fn run_and_keep(rustc: &Path, args: &[String]) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    use std::process::Stdio;
    let mut child = crate::procs::command(rustc)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run {}", rustc.display()))?;
    let mut out = child.stdout.take().context("no stdout")?;
    let mut err = child.stderr.take().context("no stderr")?;
    let outs = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut o = std::io::stdout();
            let _ = o.write_all(&buf[..n]);
            let _ = o.flush();
            kept.extend_from_slice(&buf[..n]);
        }
        kept
    });
    // Cargo reads rustc's messages line by line to start dependent compiles
    // early, so each line goes on at once.
    let mut kept = Vec::new();
    let mut line = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = err.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            line.push(b);
            if b == b'\n' {
                let mut e = std::io::stderr();
                let _ = e.write_all(&line);
                let _ = e.flush();
                kept.append(&mut line);
            }
        }
    }
    if !line.is_empty() {
        let _ = std::io::stderr().write_all(&line);
        kept.append(&mut line);
    }
    let status = child.wait()?;
    let said = outs.join().unwrap_or_default();
    Ok((status.code().unwrap_or(1), said, kept))
}

fn pass_through(rustc: &OsString, args: &[OsString]) -> i32 {
    match crate::procs::command(rustc).args(args).status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("xt: could not run {}: {e}", Path::new(rustc).display());
            1
        }
    }
}

/// Everything a compile is run with here beside what Cargo gave: the wire's
/// folder kept out of what it makes.
fn with_our_arguments(c: &Compile, root: &Root, host: &str) -> Vec<String> {
    let mut args = c.args.clone();
    args.push(format!("--remap-path-prefix={}=.", root.plain));
    let target = c.target.as_deref().unwrap_or(host);
    if c.links && target.contains("msvc") {
        // Only the debug file's name, not its path, goes into the program.
        args.push("-Clink-arg=/PDBALTPATH:%_PDB%".to_string());
    }
    args
}

/// `xt` as `RUSTC_WRAPPER`: `xt <rustc> <args>`. Returns the exit code.
pub fn wrap(argv: &[OsString]) -> i32 {
    let rustc = argv[1].clone();
    let rest: Vec<OsString> = argv[2..].to_vec();
    if std::env::var_os("XT_RUST_CACHE_OFF").is_some()
        || Path::new(&rustc).file_stem().is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("clippy-driver"))
    {
        return pass_through(&rustc, &rest);
    }
    let Some(args) = rest.iter().map(|a| a.to_str().map(String::from)).collect::<Option<Vec<String>>>() else {
        return pass_through(&rustc, &rest);
    };
    let debug = std::env::var_os("XT_RUST_CACHE_DEBUG").is_some();
    let Some(c) = parse(PathBuf::from(&rustc), args) else {
        if debug {
            eprintln!("xt rust cache: not a compile it handles: {:?}", rest);
        }
        return pass_through(&rustc, &rest);
    };
    // A fault in the cache must never fail a build: compile instead.
    std::panic::set_hook(Box::new(|_| {}));
    match std::panic::catch_unwind(|| cached(&c)) {
        Ok(Ok(code)) => code,
        Ok(Err(e)) => {
            if debug {
                eprintln!("xt rust cache: {} compiled without it: {e:#}", c.crate_name);
            }
            pass_through(&rustc, &rest)
        }
        Err(_) => pass_through(&rustc, &rest),
    }
}

/// Where the cache is for a compile in `root`: the variable xt sets, else the
/// repository's own folder. `None` when it is on another volume than the
/// wire, where nothing could be shared.
fn cache_dir(root: &Path) -> Option<(PathBuf, crate::fsclone::Cloner)> {
    let dir = match std::env::var_os("XT_RUST_CACHE") {
        Some(d) => PathBuf::from(d),
        None => folder(&crate::repo::Repo::discover(root).ok().filter(|r| r.initialised)?),
    };
    fs::create_dir_all(&dir).ok()?;
    let (a, b) = (crate::fsclone::volume_info(&dir).ok()?, crate::fsclone::volume_info(root).ok()?);
    if a.serial != b.serial || a.root != b.root {
        return None;
    }
    let cloner = crate::fsclone::Cloner {
        share: a.supports_clone && b.supports_clone,
        cluster: b.cluster,
        min_share: std::env::var("XT_MIN_SHARE").ok().and_then(|v| v.parse().ok()).unwrap_or(b.cluster),
        hard: false,
    };
    Some((dir, cloner))
}

fn cached(c: &Compile) -> Result<i32> {
    let (root_path, root) = root_of(&c.out_dir).context("not inside a worktree")?;
    let (dir, cloner) = cache_dir(&root_path).context("no cache on this volume")?;
    if c.program && !keeps_programs() && (!c.links || c.target.is_some()) {
        // Skip opening SQLite for uncached programs when host info is not needed.
        let args = with_our_arguments(c, &root, "");
        let status = crate::procs::command(&c.rustc)
            .args(&args)
            .status()
            .with_context(|| format!("could not run {}", c.rustc.display()))?;
        return Ok(status.code().unwrap_or(1));
    }
    let book = Book::open(&dir)?;
    let info = book.compiler(&c.rustc).context("the compiler did not say what it is")?;
    let host = info.lines().find_map(|l| l.strip_prefix("host: ")).unwrap_or("").to_string();
    if c.program && !keeps_programs() {
        // Compiled with the same arguments as everything else, so that its
        // incremental state stays valid whichever way it went before.
        let args = with_our_arguments(c, &root, &host);
        let status = crate::procs::command(&c.rustc).args(&args).status().with_context(|| format!("could not run {}", c.rustc.display()))?;
        return Ok(status.code().unwrap_or(1));
    }
    let first = first_key(&book, &info, c, &root).context("an input could not be read")?;
    let firsts = [first.clone(), wire_key(&first, &PathBuf::from(&root.plain))];
    // A folder that keeps its incremental state (a warm build folder, the
    // gate lane) compiles a crate for real until it has state for it: a hit
    // writes none, and the next edit would then compile that crate in full.
    let wants_state = std::env::var_os("XT_KEEP_INCREMENTAL").is_some() && c.incremental && !has_state(c);
    if let Some((key, stored)) = (!wants_state).then(|| find(&book, &dir, c, &root, &firsts)).flatten() {
        if restore(&book, &dir, &cloner, &key, &stored, c, &root).is_ok() {
            book.flush();
            book.count("hits", stored.compile_ms);
            log(&dir, &format!("hit  {} {}", c.crate_name, key));
            return Ok(0);
        }
    }
    let args = with_our_arguments(c, &root, &host);
    let since = SystemTime::now();
    let began = Instant::now();
    let (code, stdout, stderr) = run_and_keep(&c.rustc, &args)?;
    let ms = began.elapsed().as_millis() as u64;
    if code == 0 {
        match store(&book, &dir, &cloner, c, &root, &first, (&stdout, &stderr), since, ms) {
            Ok(()) => log(&dir, &format!("miss {} {} ms", c.crate_name, ms)),
            Err(e) => log(&dir, &format!("miss {} {} ms, not kept: {e:#}", c.crate_name, ms)),
        }
    }
    book.flush();
    book.count("misses", ms);
    Ok(code)
}

/// Whether programs (binaries, tests, build scripts) are kept too. They are
/// not by default: a program is served again only when everything it links
/// is the same, which in one large repository happened for 16 of 788 kept,
/// while they took 15.8 GB of the cache's 27.5 GB by file size. Every edit
/// to a library a program links makes a new one. `XT_RUST_CACHE_PROGRAMS=1`
/// keeps them.
fn keeps_programs() -> bool {
    std::env::var_os("XT_RUST_CACHE_PROGRAMS").is_some()
}

/// Whether a kept output is a program: what [`keeps_programs`] leaves out.
fn is_program_output(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    match Path::new(&lower).extension().map(|e| e.to_string_lossy().into_owned()) {
        Some(ext) => ext == "exe",
        // Elsewhere a program has no extension.
        None => !cfg!(windows),
    }
}

/// One line per compile in `log.txt`, while `XT_TRACE` is set.
fn log(dir: &Path, line: &str) {
    if std::env::var_os("XT_TRACE").is_none() {
        return;
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join("log.txt")) {
        let _ = writeln!(f, "{} {line}", crate::repo::stamp(crate::repo::now_unix()));
    }
}

/// How the cache stands, for `xt cache` and `xt doctor`.
#[derive(Serialize, Default)]
pub struct Report {
    pub folder: PathBuf,
    pub entries: u64,
    pub files: u64,
    pub bytes: u64,
    /// The last seven days.
    pub hits: u64,
    pub misses: u64,
    pub shared: u64,
    pub own: u64,
    pub saved_ms: u64,
    pub compile_ms: u64,
    /// Crates kept for their own wire only, with why, and how long each took
    /// to compile.
    pub own_crates: Vec<(String, Vec<String>, u64)>,
}

pub fn report(repo: &crate::repo::Repo) -> Report {
    let dir = folder(repo);
    let mut r = Report { folder: dir.clone(), ..Report::default() };
    if let Ok(list) = fs::read_dir(dir.join("o")) {
        for e in list.flatten() {
            r.entries += 1;
            let (files, bytes) = crate::fsclone::measure(&e.path());
            r.files += files;
            r.bytes += bytes;
            let Some(stored) = fs::read(e.path().join("meta.json")).ok().and_then(|b| serde_json::from_slice::<Stored>(&b).ok())
            else {
                continue;
            };
            if stored.own_because.is_empty() {
                continue;
            }
            match r.own_crates.iter_mut().find(|(n, _, _)| *n == stored.crate_name) {
                Some((_, why, ms)) => {
                    for w in stored.own_because {
                        if !why.contains(&w) {
                            why.push(w);
                        }
                    }
                    *ms = (*ms).max(stored.compile_ms);
                }
                None => r.own_crates.push((stored.crate_name, stored.own_because, stored.compile_ms)),
            }
        }
    }
    r.own_crates.sort_by_key(|e| std::cmp::Reverse(e.2));
    if dir.join("book.db").is_file() {
        if let Ok(book) = Book::open(&dir) {
            let since = crate::repo::ymd(crate::repo::now_unix().saturating_sub(7 * 86_400));
            let _ = book.db.query_row(
                "SELECT COALESCE(SUM(hits),0), COALESCE(SUM(misses),0), COALESCE(SUM(shared),0), COALESCE(SUM(own),0),
                        COALESCE(SUM(saved_ms),0), COALESCE(SUM(compile_ms),0) FROM days WHERE day >= ?1",
                [since],
                |row| {
                    r.hits = row.get::<_, i64>(0)? as u64;
                    r.misses = row.get::<_, i64>(1)? as u64;
                    r.shared = row.get::<_, i64>(2)? as u64;
                    r.own = row.get::<_, i64>(3)? as u64;
                    r.saved_ms = row.get::<_, i64>(4)? as u64;
                    r.compile_ms = row.get::<_, i64>(5)? as u64;
                    Ok(())
                },
            );
        }
    }
    r
}

pub fn describe(r: &Report) -> String {
    use crate::repo::human;
    let mut out = format!(
        "Rust compile cache at {}: {} compile(s) kept, {} file(s), {} by file size.\n",
        r.folder.display(),
        r.entries,
        r.files,
        human(r.bytes)
    );
    let total = r.hits + r.misses;
    if total == 0 {
        out.push_str("No compile has gone through it in the last 7 days.\n");
    } else {
        out.push_str(&format!(
            "Last 7 days: {} of {} compile(s) came from the cache ({}%), saving about {} of compiling; {} compiled, taking {}.\n",
            r.hits,
            total,
            r.hits * 100 / total,
            crate::checks::ago(r.saved_ms / 1000),
            r.misses,
            crate::checks::ago(r.compile_ms / 1000),
        ));
        out.push_str(&format!(
            "Of what was kept, {} can serve every wire and {} only the wire that made it (its outputs name that wire).\n",
            r.shared, r.own
        ));
    }
    if !r.own_crates.is_empty() {
        out.push_str("Kept for one wire only, slowest first, because what they make names the wire:\n");
        for (name, why, ms) in &r.own_crates {
            out.push_str(&format!("  {name} ({} s to compile): {}\n", ms / 1000, why.join(", ")));
        }
        out.push_str(
            "A crate that puts `env!(\"CARGO_MANIFEST_DIR\")` or `env!(\"OUT_DIR\")` into what it runs would read another wire's \
             files if shared. It is shared once it finds those files at run time instead.\n",
        );
    }
    out
}

/// Remove kept compiles nobody has used for `days`. Returns how many, and
/// their size by file size.
pub fn evict(repo: &crate::repo::Repo, days: u64) -> (usize, u64) {
    let dir = folder(repo);
    let Ok(list) = fs::read_dir(dir.join("o")) else { return (0, 0) };
    let mut removed = (0, 0);
    let limit = std::time::Duration::from_secs(days * 86_400);
    for e in list.flatten() {
        let path = e.path();
        // Half-written by a compile that died: check the directory's own mtime,
        // because an in-progress store writes `meta.json` last.
        let stale_tmp = path.to_string_lossy().contains(".tmp");
        let last = if stale_tmp {
            fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
        } else {
            fs::metadata(path.join("used"))
                .or_else(|_| fs::metadata(path.join("meta.json")))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
        };
        let old = match last {
            Some(age) if stale_tmp => age > std::time::Duration::from_secs(3600),
            Some(age) => age > limit,
            None => false,
        };
        if old {
            let bytes = crate::fsclone::measure(&path).1;
            if fs::remove_dir_all(&path).is_ok() {
                removed.0 += 1;
                removed.1 += bytes;
            }
        }
    }
    removed
}

/// One kept compile, as clean-up sees it.
pub struct Kept {
    pub path: PathBuf,
    /// When a build last took it, or when it was kept.
    pub last: SystemTime,
}

fn last_use(entry: &Path) -> SystemTime {
    fs::metadata(entry.join("used"))
        .or_else(|_| fs::metadata(entry.join("meta.json")))
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Every kept compile, least recently used first.
pub fn kept(repo: &crate::repo::Repo) -> Vec<Kept> {
    let Ok(list) = fs::read_dir(folder(repo).join("o")) else { return Vec::new() };
    let mut out: Vec<Kept> = list
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.to_string_lossy().contains(".tmp"))
        .map(|path| Kept { last: last_use(&path), path })
        .collect();
    out.sort_by_key(|k| k.last);
    out
}

/// Remove one kept compile. Returns its size by file size, or `None` when it
/// could not be removed. A build taking it at this moment compiles instead.
pub fn remove(entry: &Path) -> Option<u64> {
    let bytes = crate::fsclone::measure(entry).1;
    fs::remove_dir_all(entry).ok().map(|_| bytes)
}

/// Remove the compiles kept for the folder `root` alone, as when the wire
/// there is removed: nothing else can use them. Returns how many, and their
/// size by file size.
pub fn forget_owner(repo: &crate::repo::Repo, root: &Path) -> (usize, u64) {
    let dir = folder(repo);
    if !dir.join("book.db").is_file() {
        return (0, 0);
    }
    let Ok(book) = Book::open(&dir) else { return (0, 0) };
    let keys: Vec<String> = book
        .db
        .prepare("SELECT key FROM owners WHERE root = ?1")
        .and_then(|mut s| s.query_map([crate::procs::fold(root)], |r| r.get::<_, String>(0))?.collect())
        .unwrap_or_default();
    let mut out = (0, 0);
    for key in keys {
        let entry = dir.join("o").join(&key);
        if !entry.exists() {
            let _ = book.db.execute("DELETE FROM owners WHERE key = ?1", [&key]);
        } else if let Some(bytes) = remove(&entry) {
            let _ = book.db.execute("DELETE FROM owners WHERE key = ?1", [&key]);
            out.0 += 1;
            out.1 += bytes;
        }
    }
    out
}

/// The folder a compile kept before owners were recorded was kept for: the
/// wire, build slot or gate lane whose path its outputs name, found by
/// reading them, smallest first. `None` when none is named.
fn owner_from_outputs(repo: &crate::repo::Repo, entry: &Path, stored: &Stored) -> Option<PathBuf> {
    let mut files: Vec<(u64, PathBuf)> = stored
        .outputs
        .iter()
        .filter(|o| !o.name.ends_with(".d"))
        .map(|o| entry.join(&o.name))
        .filter_map(|p| fs::metadata(&p).ok().map(|m| (m.len(), p)))
        .collect();
    files.sort();
    // The places a wire can be: one folder below the wires' root, or a
    // build slot's or gate lane's folder, two below Crosstalk's own.
    let places = [(repo.cfg.wires_root.clone(), 1usize), (repo.cfg.xt_dir.clone(), 2usize)];
    for (_, file) in files {
        let Ok(bytes) = fs::read(&file) else { continue };
        for (place, depth) in &places {
            let plain = place.to_string_lossy().trim_end_matches(['\\', '/']).to_string();
            let forms = [plain.clone(), plain.to_lowercase(), plain.replace('\\', "/"), plain.replace('\\', "/").to_lowercase(), plain.replace('\\', "\\\\")];
            for form in forms {
                let Some(at) = memchr::memmem::find(&bytes, form.as_bytes()) else { continue };
                let rest = &bytes[at + form.len()..];
                let mut parts: Vec<String> = Vec::new();
                let mut i = 0;
                while parts.len() < *depth {
                    while i < rest.len() && matches!(rest[i], b'\\' | b'/') {
                        i += 1;
                    }
                    let start = i;
                    while i < rest.len() && (rest[i].is_ascii_alphanumeric() || matches!(rest[i], b'.' | b'_' | b'-' | b'+')) {
                        i += 1;
                    }
                    if start == i {
                        break;
                    }
                    parts.push(String::from_utf8_lossy(&rest[start..i]).into_owned());
                }
                if parts.len() == *depth {
                    return Some(parts.iter().fold(place.clone(), |p, part| p.join(part)));
                }
            }
        }
    }
    None
}

/// How many versions of the same output are kept.
const VERSIONS: usize = 2;
/// An older version used within this long stays.
const IN_USE: std::time::Duration = std::time::Duration::from_secs(3600);

/// What [`orphans`] removed.
#[derive(Default, Debug)]
pub struct Trimmed {
    /// Compiles no build will be given.
    pub unusable: usize,
    /// Older compiles of an output that newer ones replaced.
    pub superseded: usize,
    /// Their size by file size.
    pub bytes: u64,
}

/// What makes two kept compiles versions of the same thing: the folder they
/// were kept for, if only one, and the name of their first output. Cargo
/// names an output by crate and shape (profile, target, features,
/// dependencies), not by its source, so each edit of a crate is kept under
/// the same name.
fn version_of(stored: &Stored) -> Option<(String, String)> {
    let first = stored.outputs.iter().map(|o| o.name.as_str()).filter(|n| !n.ends_with(".d")).min()?;
    Some((stored.owner.clone().unwrap_or_default(), first.to_string()))
}

/// Remove compiles no build will be given: those kept for one folder alone
/// whose folder is gone, such as a removed wire's, and programs kept before
/// programs were left out. A compile kept before owners were recorded has its
/// outputs read once to find its folder, which is then written down.
///
/// Also remove older versions of the same output: all but the newest
/// [`VERSIONS`] by last use, once one has not been used for an hour. Each
/// edit of a workspace crate is kept as a new version, and an older one is
/// asked for again only when a folder goes back to that exact source.
pub fn orphans(repo: &crate::repo::Repo) -> Trimmed {
    let dir = folder(repo);
    if !dir.join("o").is_dir() {
        return Trimmed::default();
    }
    let book = Book::open(&dir).ok();
    let mut out = Trimmed::default();
    let mut versions: std::collections::HashMap<(String, String), Vec<(SystemTime, PathBuf)>> = Default::default();
    for k in kept(repo) {
        let meta = k.path.join("meta.json");
        let Some(mut stored) = fs::read(&meta).ok().and_then(|b| serde_json::from_slice::<Stored>(&b).ok()) else { continue };
        // Programs kept before they were left out.
        if !keeps_programs() && stored.outputs.iter().any(|o| is_program_output(&o.name)) {
            if let Some(bytes) = remove(&k.path) {
                out.unusable += 1;
                out.bytes += bytes;
            }
            continue;
        }
        if stored.owner.is_none() {
            if stored.own_because.is_empty() {
                if let Some(v) = version_of(&stored) {
                    versions.entry(v).or_default().push((k.last, k.path));
                }
                continue;
            }
            let found = owner_from_outputs(repo, &k.path, &stored);
            stored.owner = Some(found.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
            if let (Some(book), Some(found), Some(key)) = (&book, &found, k.path.file_name()) {
                book.own(&key.to_string_lossy(), found);
            }
            // Written back with the time it had, which says when it was last used.
            if let Ok(text) = serde_json::to_vec(&stored) {
                let when = fs::metadata(&meta).and_then(|m| m.modified()).ok();
                if crate::repo::atomic_write(&meta, &text).is_ok() {
                    if let (Some(when), Ok(f)) = (when, fs::OpenOptions::new().write(true).open(&meta)) {
                        let _ = f.set_modified(when);
                    }
                }
            }
        }
        let Some(owner) = stored.owner.as_deref().filter(|o| !o.is_empty()) else {
            if let Some(v) = version_of(&stored) {
                versions.entry(v).or_default().push((k.last, k.path));
            }
            continue;
        };
        // The gate lane is taken down after each plug and made again at the
        // same path, and build slots' folders stay: Crosstalk's own folders
        // count as there.
        let own_folder = crate::procs::within(&crate::procs::fold(Path::new(owner)), &crate::procs::fold(&repo.cfg.xt_dir));
        if own_folder || Path::new(owner).join(".git").exists() {
            if let Some(v) = version_of(&stored) {
                versions.entry(v).or_default().push((k.last, k.path));
            }
            continue;
        }
        if let Some(bytes) = remove(&k.path) {
            out.unusable += 1;
            out.bytes += bytes;
        }
    }
    let now = SystemTime::now();
    for (_, mut list) in versions {
        // Newest first.
        list.sort_by_key(|e| std::cmp::Reverse(e.0));
        for (last, path) in list.into_iter().skip(VERSIONS) {
            let idle = now.duration_since(last).map(|d| d > IN_USE).unwrap_or(false);
            if idle {
                if let Some(bytes) = remove(&path) {
                    out.superseded += 1;
                    out.bytes += bytes;
                }
            }
        }
    }
    if let Some(book) = book {
        let gone: Vec<String> = book
            .db
            .prepare("SELECT key FROM owners")
            .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(0))?.collect())
            .unwrap_or_default();
        for key in gone.iter().filter(|k| !dir.join("o").join(k).exists()) {
            let _ = book.db.execute("DELETE FROM owners WHERE key = ?1", [key]);
        }
    }
    tidy_index(repo);
    out
}

/// Remove index entries whose compile is gone, and index folders left empty.
pub fn tidy_index(repo: &crate::repo::Repo) {
    let dir = folder(repo);
    let Ok(shards) = fs::read_dir(dir.join("m")) else { return };
    for shard in shards.flatten() {
        let Ok(firsts) = fs::read_dir(shard.path()) else { continue };
        for first in firsts.flatten() {
            let Ok(items) = fs::read_dir(first.path()) else { continue };
            for item in items.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                let Some(key) = name.strip_suffix(".json") else { continue };
                if !dir.join("o").join(key).join("meta.json").is_file() {
                    let _ = fs::remove_file(item.path());
                }
            }
            // Only an empty folder goes: a compile being kept writes into it.
            let _ = fs::remove_dir(first.path());
        }
        let _ = fs::remove_dir(shard.path());
    }
}

/// The first line of the Cargo settings xt writes, by which it knows its own.
const MARK: &str = "# Written by Crosstalk (`xt init --rust-cache on`)";

/// Where Cargo settings make every compile under the wires (and under
/// Crosstalk's own folder: the gate lane, the trunk checks) go through the
/// cache: Cargo reads `.cargo/config.toml` in every folder above the one it
/// runs in, so whatever agent or shell runs `cargo` in a wire uses it.
fn config_files(repo: &crate::repo::Repo) -> Vec<PathBuf> {
    let mut out = vec![repo.cfg.wires_root.join(".cargo").join("config.toml")];
    let own = repo.cfg.xt_dir.join(".cargo").join("config.toml");
    if !out.contains(&own) {
        out.push(own);
    }
    out
}

/// Write those settings, naming this program, or with `on` false take them
/// away. A settings file xt did not write is left alone and named.
pub fn install(repo: &crate::repo::Repo, on: bool) -> Result<Vec<String>> {
    let me = std::env::current_exe()?;
    let mut said = Vec::new();
    for file in config_files(repo) {
        let existing = fs::read_to_string(&file).ok();
        let ours = existing.as_deref().is_none_or(|t| t.starts_with(MARK));
        if !ours {
            said.push(format!("{} has settings of its own, so it was left alone", file.display()));
            continue;
        }
        if on {
            fs::create_dir_all(file.parent().context("no folder")?)?;
            let text = format!(
                "{MARK}: every compile under this folder goes through the shared compile cache.\n\
                 # `xt init --rust-cache off` removes this file.\n[build]\nrustc-wrapper = '{}'\n",
                me.display()
            );
            crate::repo::atomic_write(&file, text)?;
            said.push(format!("wrote {}", file.display()));
        } else if existing.is_some() {
            fs::remove_file(&file)?;
            said.push(format!("removed {}", file.display()));
        }
    }
    Ok(said)
}

/// Write the settings if the cache is on and they are missing, name a program
/// that is gone, or point to an older `xt` executable at another path.
pub fn ensure(repo: &crate::repo::Repo) {
    if !repo.rust_cache_on() {
        return;
    }
    let current = std::env::current_exe().ok();
    let stale = installed(repo).iter().any(|(file, named)| match named {
        Some(exe) => !exe.is_file() || current.as_ref().is_some_and(|cur| !crate::repo::same_path(exe, cur)),
        None => !file.exists(),
    });
    if stale {
        let _ = install(repo, true);
    }
}

/// The program the settings name, when xt wrote them, and whether it is still there.
pub fn installed(repo: &crate::repo::Repo) -> Vec<(PathBuf, Option<PathBuf>)> {
    config_files(repo)
        .into_iter()
        .map(|file| {
            let named = fs::read_to_string(&file).ok().filter(|t| t.starts_with(MARK)).and_then(|t| {
                t.lines().find_map(|l| l.strip_prefix("rustc-wrapper = '").and_then(|v| v.strip_suffix('\'')).map(PathBuf::from))
            });
            (file, named)
        })
        .collect()
}

/// Remove the whole cache.
pub fn clear(repo: &crate::repo::Repo) -> Result<()> {
    let dir = folder(repo);
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wire_is_taken_out_and_put_back_in_every_spelling() {
        let a = Root { plain: r"X:\repo\w\alpha".into() };
        let b = Root { plain: r"X:\repo\w\beta".into() };
        let text = r#"{"artifact":"X:\\repo\\w\\alpha\\target\\deps\\liba.rmeta"} x:\repo\w\ALPHA\src X:/repo/w/alpha/out"#;
        let n = a.normalize(text);
        assert!(!n.to_lowercase().contains("alpha"), "{n}");
        assert_eq!(
            b.denormalize(&n),
            r#"{"artifact":"X:\\repo\\w\\beta\\target\\deps\\liba.rmeta"} X:\repo\w\beta\src X:/repo/w/beta/out"#
        );
    }

    #[test]
    fn a_dependency_list_gives_files_and_variables() {
        let d = "C:\\w\\target\\deps\\b-1.d: b\\src\\lib.rs C:\\w\\target\\out/gen.rs\n\nb\\src\\lib.rs:\nC:\\w\\target\\out/gen.rs:\n\n# env-dep:CARGO_MANIFEST_DIR=C:\\\\w\\\\net\\\\b\n# env-dep:MULTI=line1\\nline2\n# env-dep:UNSET\n";
        let (files, env) = read_depinfo(d);
        assert_eq!(files, ["C:\\w\\target\\out/gen.rs", "b\\src\\lib.rs"]);
        assert_eq!(
            env,
            [
                ("CARGO_MANIFEST_DIR".to_string(), Some("C:\\w\\net\\b".to_string())),
                ("MULTI".to_string(), Some("line1\nline2".to_string())),
                ("UNSET".to_string(), None),
            ]
        );
    }

    #[test]
    fn only_ordinary_compiles_are_taken() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let ok = "--crate-name a --edition=2021 a/src/lib.rs --crate-type lib --emit=dep-info,metadata,link -C extra-filename=-12 --out-dir x";
        assert!(parse("rustc".into(), args("--crate-name app app/src/main.rs --crate-type bin --emit=dep-info,link --out-dir x")).is_some());
        assert!(parse("rustc".into(), args(ok)).is_some());
        assert!(parse("rustc".into(), args("-vV")).is_none());
        assert!(parse("rustc".into(), args("- --crate-name ___ --print=file-names")).is_none());
        assert!(parse("rustc".into(), args(&ok.replace("dep-info,metadata,link", "asm"))).is_none());
        let test = parse("rustc".into(), args(&format!("{ok} --test"))).unwrap();
        assert!(test.links);
    }
}
