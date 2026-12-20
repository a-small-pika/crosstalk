//! The clone engine: copies that share disk blocks where the volume allows it,
//! and plain copies everywhere else. Timestamps are always preserved, because
//! both Git's index and build tools decide freshness from them.

use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rayon::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    /// Blocks are shared with the source.
    Shared,
    /// Bytes were copied.
    Copied,
    /// The file is a hard link to the source: same file, another name.
    Linked,
}

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub root: PathBuf,
    pub fs_name: String,
    pub supports_clone: bool,
    pub cluster: u64,
    pub serial: u64,
    pub free: u64,
    pub total: u64,
}

/// Nearest existing ancestor of `p` (the path itself when it exists).
fn existing_ancestor(p: &Path) -> PathBuf {
    let mut cur = p.to_path_buf();
    loop {
        if cur.exists() {
            return cur;
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent.to_path_buf(),
            _ => return PathBuf::from("."),
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::*;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetVolumeInformationW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::Ioctl::{
        DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        std::ffi::OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .into_owned()
    }

    pub fn volume_info(p: &Path) -> io::Result<VolumeInfo> {
        let existing = fs::canonicalize(existing_ancestor(p))?;
        let path_w = wide(&existing);
        let mut root_w = vec![0u16; 512];
        // SAFETY: both buffers are valid and sized as declared.
        if unsafe { GetVolumePathNameW(path_w.as_ptr(), root_w.as_mut_ptr(), root_w.len() as u32) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut fs_w = vec![0u16; 64];
        let (mut serial, mut max_comp, mut flags) = (0u32, 0u32, 0u32);
        // SAFETY: root_w is NUL-terminated; out-pointers are valid for writes.
        if unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                &mut max_comp,
                &mut flags,
                fs_w.as_mut_ptr(),
                fs_w.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let (mut spc, mut bps, mut free_c, mut total_c) = (0u32, 0u32, 0u32, 0u32);
        // SAFETY: as above.
        unsafe { GetDiskFreeSpaceW(root_w.as_ptr(), &mut spc, &mut bps, &mut free_c, &mut total_c) };
        let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
        // SAFETY: as above.
        unsafe { GetDiskFreeSpaceExW(root_w.as_ptr(), &mut free, &mut total, &mut total_free) };
        Ok(VolumeInfo {
            root: PathBuf::from(from_wide(&root_w)),
            fs_name: from_wide(&fs_w),
            supports_clone: flags & FILE_SUPPORTS_BLOCK_REFCOUNTING != 0,
            cluster: (spc as u64 * bps as u64).max(512),
            serial: serial as u64,
            free,
            total,
        })
    }

    /// Point `dst`'s blocks at `src`'s. `dst` must already have length `len`.
    pub fn share_blocks(src: &File, dst: &File, len: u64, cluster: u64) -> io::Result<()> {
        const CHUNK: u64 = 1 << 30; // a multiple of every cluster size ReFS uses
        let mut off = 0u64;
        while off < len {
            let want = (len - off).min(CHUNK);
            // The region must end on a cluster boundary; the tail rounds up.
            let count = want.div_ceil(cluster) * cluster;
            let data = DUPLICATE_EXTENTS_DATA {
                FileHandle: src.as_raw_handle() as _,
                SourceFileOffset: off as i64,
                TargetFileOffset: off as i64,
                ByteCount: count as i64,
            };
            let mut returned = 0u32;
            // SAFETY: `data` outlives the call and its size is passed exactly.
            let ok = unsafe {
                DeviceIoControl(
                    dst.as_raw_handle() as _,
                    FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                    &data as *const _ as *const _,
                    std::mem::size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            off += want;
        }
        Ok(())
    }

    /// The bytes of an open file that no other file shares, how many names
    /// the file has, and the runs of clusters it shares (see [`FileBlocks`]).
    /// `None` for the bytes when the volume cannot say (it has no block
    /// sharing, so everything a file holds is its own).
    pub fn blocks(file: &File, cluster: u64, supports_clone: bool, buffer: &mut [u64]) -> io::Result<FileBlocks> {
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        use windows_sys::Win32::System::Ioctl::{
            FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT, RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER,
            RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER_0, STARTING_VCN_INPUT_BUFFER,
        };
        const MORE_DATA: i32 = 234;
        const HANDLE_EOF: i32 = 38;
        let handle = file.as_raw_handle() as _;
        // SAFETY: an out-structure of the declared type.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let links = info.nNumberOfLinks;
        let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
        let mut out = FileBlocks { own: None, links, index, shared: Vec::new() };
        if !supports_clone {
            return Ok(out);
        }
        let mut own = 0u64;
        let mut start = 0i64;
        let header = std::mem::size_of::<RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER>()
            - std::mem::size_of::<RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER_0>();
        loop {
            let input = STARTING_VCN_INPUT_BUFFER { StartingVcn: start };
            let mut returned = 0u32;
            // SAFETY: both buffers are valid and sized as passed.
            let ok = unsafe {
                DeviceIoControl(
                    handle,
                    FSCTL_GET_RETRIEVAL_POINTERS_AND_REFCOUNT,
                    &input as *const _ as *const _,
                    std::mem::size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                    buffer.as_mut_ptr() as *mut _,
                    (buffer.len() * 8) as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            let error = if ok == 0 { io::Error::last_os_error().raw_os_error() } else { None };
            match error {
                None | Some(MORE_DATA) => {}
                // An empty file has no extents to list.
                Some(HANDLE_EOF) => return Ok(FileBlocks { own: Some(own), ..out }),
                // No reference counts on this volume.
                Some(_) => return Ok(out),
            }
            if (returned as usize) < header {
                return Ok(FileBlocks { own: Some(own), ..out });
            }
            // SAFETY: the volume filled the buffer with this layout.
            let head = unsafe { &*(buffer.as_ptr() as *const RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER) };
            let room = (returned as usize - header) / std::mem::size_of::<RETRIEVAL_POINTERS_AND_REFCOUNT_BUFFER_0>();
            let count = (head.ExtentCount as usize).min(room);
            let extents = unsafe { std::slice::from_raw_parts(head.Extents.as_ptr(), count) };
            let mut vcn = head.StartingVcn;
            for e in extents {
                let clusters = (e.NextVcn - vcn).max(0) as u64;
                // A file with several names owns nothing alone: its blocks
                // are shared by its names.
                if e.Lcn >= 0 && e.ReferenceCount <= 1 && links <= 1 {
                    own += clusters * cluster;
                } else if e.Lcn >= 0 && clusters > 0 {
                    out.shared.push((e.Lcn as u64, clusters));
                }
                vcn = e.NextVcn;
            }
            if error != Some(MORE_DATA) || count == 0 {
                return Ok(FileBlocks { own: Some(own), ..out });
            }
            start = vcn;
        }
    }

    pub fn file_times(meta: &fs::Metadata) -> io::Result<FileTimes> {
        use std::os::windows::fs::FileTimesExt;
        Ok(FileTimes::new()
            .set_accessed(meta.accessed()?)
            .set_modified(meta.modified()?)
            .set_created(meta.created()?))
    }
}

#[cfg(not(windows))]
mod sys {
    use super::*;

    pub fn volume_info(p: &Path) -> io::Result<VolumeInfo> {
        use std::os::unix::fs::MetadataExt;
        let existing = fs::canonicalize(existing_ancestor(p))?;
        let meta = fs::metadata(&existing)?;
        Ok(VolumeInfo {
            root: existing,
            fs_name: String::from("unknown"),
            // Probed for real on the first clone; see `Cloner::clone_file`.
            supports_clone: cfg!(target_os = "linux"),
            cluster: meta.blksize().max(512),
            serial: meta.dev(),
            free: 0,
            total: 0,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn share_blocks(src: &File, dst: &File, _len: u64, _cluster: u64) -> io::Result<()> {
        rustix::fs::ioctl_ficlone(dst, src).map_err(io::Error::from)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn share_blocks(_src: &File, _dst: &File, _len: u64, _cluster: u64) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no clone support"))
    }

    pub fn file_times(meta: &fs::Metadata) -> io::Result<FileTimes> {
        Ok(FileTimes::new()
            .set_accessed(meta.accessed()?)
            .set_modified(meta.modified()?))
    }

    /// Not measured here: the volume is not asked which blocks are shared.
    pub fn blocks(file: &File, _cluster: u64, _supports_clone: bool, _buffer: &mut [u64]) -> io::Result<FileBlocks> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(FileBlocks { own: None, links: meta.nlink() as u32, index: meta.ino(), shared: Vec::new() })
    }
}

pub fn volume_info(p: &Path) -> io::Result<VolumeInfo> {
    sys::volume_info(p)
}

/// Decides, once per source and destination pair, whether blocks can be shared.
#[derive(Debug, Clone)]
pub struct Cloner {
    pub share: bool,
    pub cluster: u64,
    /// Files smaller than this are copied: sharing them saves nothing.
    pub min_share: u64,
    /// Make hard links instead of clones. The source must be write-protected,
    /// because both names are then the same file.
    pub hard: bool,
}

impl Cloner {
    pub fn for_paths(src: &Path, dst: &Path) -> Cloner {
        match (volume_info(src), volume_info(dst)) {
            (Ok(a), Ok(b)) => Cloner {
                share: a.supports_clone && b.supports_clone && a.serial == b.serial && a.root == b.root,
                cluster: b.cluster,
                // XT_MIN_SHARE overrides the threshold, for experiments.
                min_share: std::env::var("XT_MIN_SHARE")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(b.cluster),
                hard: false,
            },
            _ => Cloner { share: false, cluster: 4096, min_share: 4096, hard: false },
        }
    }

    pub fn hard(mut self, on: bool) -> Cloner {
        self.hard = on;
        self
    }

    /// Replace `path` with a private, writable clone of itself. Used on a
    /// hard-linked file just before it is edited.
    pub fn privatise(&self, path: &Path) -> io::Result<()> {
        let name = path.file_name().ok_or_else(|| io::Error::other("no file name"))?;
        let tmp = path.with_file_name(format!(".{}.xt-own", name.to_string_lossy()));
        let _ = fs::remove_file(&tmp);
        let soft = Cloner { hard: false, ..self.clone() };
        soft.clone_file(path, &tmp)?;
        fs::rename(&tmp, path)
    }

    /// Create `dst` as a clone of `src`. `dst` must not exist.
    pub fn clone_file(&self, src: &Path, dst: &Path) -> io::Result<Method> {
        // A hard link costs one directory entry and no data. Fall back to a
        // clone when the volume refuses (link limit, other volume).
        if self.hard && fs::hard_link(src, dst).is_ok() {
            return Ok(Method::Linked);
        }
        let s = File::open(src)?;
        let meta = s.metadata()?;
        let len = meta.len();
        let d = OpenOptions::new().write(true).create_new(true).open(dst)?;
        let mut method = Method::Copied;
        if self.share && len >= self.min_share {
            d.set_len(len)?;
            if sys::share_blocks(&s, &d, len, self.cluster).is_ok() {
                method = Method::Shared;
            } else {
                d.set_len(0)?;
            }
        }
        if method == Method::Copied && len > 0 {
            io::copy(&mut &s, &mut &d)?;
        }
        d.set_times(sys::file_times(&meta)?)?;
        drop(d);
        #[cfg(unix)]
        fs::set_permissions(dst, meta.permissions())?;
        #[cfg(windows)]
        if meta.permissions().readonly() {
            fs::set_permissions(dst, meta.permissions())?;
        }
        Ok(method)
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct TreeStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub shared_files: u64,
    pub shared_bytes: u64,
    /// Files that are hard links to the base.
    #[serde(default)]
    pub linked_files: u64,
}

impl TreeStats {
    pub fn add(&mut self, other: &TreeStats) {
        self.files += other.files;
        self.dirs += other.dirs;
        self.bytes += other.bytes;
        self.shared_files += other.shared_files;
        self.shared_bytes += other.shared_bytes;
        self.linked_files += other.linked_files;
    }
}

/// True when `path` cannot be written in place: a protected hard link.
pub fn is_protected(path: &Path) -> bool {
    matches!(
        OpenOptions::new().append(true).open(path),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied
    )
}

/// Running totals shared by the threads of one [`clone_tree`].
#[derive(Default)]
struct Tally<'a> {
    report: Option<Progress<'a>>,
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    shared_files: AtomicU64,
    shared_bytes: AtomicU64,
    linked_files: AtomicU64,
    failed: std::sync::atomic::AtomicBool,
    error: std::sync::Mutex<Option<io::Error>>,
}

impl Tally<'_> {
    fn fail(&self, e: io::Error) {
        self.failed.store(true, Ordering::Relaxed);
        let mut slot = self.error.lock().unwrap_or_else(|p| p.into_inner());
        slot.get_or_insert(e);
    }
}

/// What the keep-or-skip question looks like to the threads.
type Keep<'a> = &'a (dyn Fn(&Path, bool) -> bool + Sync);

/// One folder: make it, start a task for each sub-folder, clone its files.
/// Every folder is its own task, so reading, making folders and cloning all
/// run on every core at once; walking the tree first on one thread used to
/// take as long as the cloning itself.
fn clone_dir<'s>(
    scope: &rayon::Scope<'s>,
    src: &'s Path,
    dst: &'s Path,
    rel: PathBuf,
    cloner: &'s Cloner,
    keep: Keep<'s>,
    tally: &'s Tally<'_>,
) {
    if tally.failed.load(Ordering::Relaxed) {
        return;
    }
    let from = src.join(&rel);
    let entries = match fs::read_dir(&from) {
        Ok(e) => e,
        Err(e) => return tally.fail(io::Error::new(e.kind(), format!("{}: {e}", from.display()))),
    };
    let mut files: Vec<(PathBuf, PathBuf, u64)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => return tally.fail(e),
        };
        let child = rel.join(entry.file_name());
        let ty = match entry.file_type() {
            Ok(t) => t,
            Err(e) => return tally.fail(e),
        };
        if ty.is_dir() {
            if !keep(&child, true) {
                continue;
            }
            // Only "already there" is acceptable; anything else stops the clone.
            match fs::create_dir(dst.join(&child)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return tally.fail(io::Error::new(e.kind(), format!("{}: {e}", dst.join(&child).display()))),
            }
            tally.dirs.fetch_add(1, Ordering::Relaxed);
            scope.spawn(move |s| clone_dir(s, src, dst, child, cloner, keep, tally));
        } else if ty.is_file() {
            if keep(&child, false) {
                // On Windows the size comes with the folder listing: no extra call.
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                files.push((entry.path(), dst.join(&child), len));
            }
        } else {
            #[cfg(unix)]
            if keep(&child, false) {
                if let Err(e) = fs::read_link(entry.path()).and_then(|t| std::os::unix::fs::symlink(t, dst.join(&child))) {
                    return tally.fail(e);
                }
            }
        }
    }
    let one = |(from, to, len): &(PathBuf, PathBuf, u64)| {
        if tally.failed.load(Ordering::Relaxed) {
            return;
        }
        match cloner.clone_file(from, to) {
            Ok(how) => {
                let files = tally.files.fetch_add(1, Ordering::Relaxed) + 1;
                let bytes = tally.bytes.fetch_add(*len, Ordering::Relaxed) + len;
                if let Some(report) = tally.report {
                    report(files, bytes);
                }
                match how {
                    Method::Shared => {
                        tally.shared_files.fetch_add(1, Ordering::Relaxed);
                        tally.shared_bytes.fetch_add(*len, Ordering::Relaxed);
                    }
                    Method::Linked => {
                        tally.linked_files.fetch_add(1, Ordering::Relaxed);
                    }
                    Method::Copied => {}
                }
            }
            Err(e) => tally.fail(io::Error::new(e.kind(), format!("{} -> {}: {e}", from.display(), to.display()))),
        }
    };
    // A folder with many files spreads them over the cores as well.
    if files.len() > 48 {
        files.par_iter().for_each(one);
    } else {
        files.iter().for_each(one);
    }
}

/// Clone every file under `src` into `dst`, which may already exist.
/// `keep` is asked for each entry (path relative to `src`, and whether it is a
/// folder); returning false leaves that entry, and everything under it, out.
pub fn clone_tree(src: &Path, dst: &Path, cloner: &Cloner, keep: Keep) -> io::Result<TreeStats> {
    clone_reporting(src, dst, cloner, keep, None)
}

pub type Progress<'a> = &'a (dyn Fn(u64, u64) + Sync);

pub fn clone_reporting(
    src: &Path, dst: &Path, cloner: &Cloner, keep: Keep, report: Option<Progress>,
) -> io::Result<TreeStats> {
    fs::create_dir_all(dst)?;
    let tally = Tally { report, ..Default::default() };
    rayon::scope(|scope| clone_dir(scope, src, dst, PathBuf::new(), cloner, keep, &tally));
    if let Some(e) = tally.error.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return Err(e);
    }
    Ok(TreeStats {
        files: tally.files.into_inner(),
        dirs: tally.dirs.into_inner(),
        bytes: tally.bytes.into_inner(),
        shared_files: tally.shared_files.into_inner(),
        shared_bytes: tally.shared_bytes.into_inner(),
        linked_files: tally.linked_files.into_inner(),
    })
}

/// What one file's blocks are, as the volume says.
pub struct FileBlocks {
    /// Bytes no other file shares; `None` where the volume cannot say.
    pub own: Option<u64>,
    /// How many names the file has.
    pub links: u32,
    /// The file's number on its volume, the same for every name it has.
    pub index: u64,
    /// Runs of clusters it shares with other files, or, for a file with
    /// several names, every run it has: (first cluster, how many).
    pub shared: Vec<(u64, u64)>,
}

/// What a folder holds on its own, for `xt du`.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct Footprint {
    pub files: u64,
    /// The sizes of its files, as a listing shows them.
    pub logical: u64,
    /// Bytes no other file shares: what removing the folder would free.
    /// Where the volume cannot say, every byte of a file of its own.
    pub owned: u64,
    /// Files that are hard links to a base: they cost the folder nothing.
    pub hard_linked: u64,
    /// The volume said which blocks are shared.
    pub measured: bool,
    /// What it shares with other files, for [`Shared`] to count once.
    #[serde(skip)]
    pub shared: Shared,
}

/// Blocks several files share, gathered from many folders and counted once:
/// runs of clusters where the volume names them, and files with several
/// names where it does not.
#[derive(Debug, Default, Clone)]
pub struct Shared {
    runs: Vec<(u64, u64)>,
    /// (file number, bytes it takes up), for files with several names on a
    /// volume that does not list clusters.
    files: Vec<(u64, u64)>,
    cluster: u64,
}

impl Shared {
    pub fn add(&mut self, other: &Shared) {
        self.runs.extend_from_slice(&other.runs);
        self.files.extend_from_slice(&other.files);
        self.cluster = self.cluster.max(other.cluster);
    }

    /// The bytes these blocks take up, each counted once.
    pub fn bytes(&self) -> u64 {
        let mut runs = self.runs.clone();
        runs.sort_unstable();
        let (mut clusters, mut end) = (0u64, 0u64);
        for (start, len) in runs {
            let stop = start + len;
            if stop <= end {
                continue;
            }
            clusters += stop - start.max(end);
            end = stop;
        }
        let mut files = self.files.clone();
        files.sort_unstable();
        files.dedup_by_key(|f| f.0);
        clusters * self.cluster + files.iter().map(|f| f.1).sum::<u64>()
    }
}

/// What `root` holds on its own: files are asked which of their blocks no
/// other file shares, on every core. Hard links to a base, and folders that
/// are links, are left out: they belong to the base. Rounded to clusters.
/// What files share is kept aside, so that it can be counted once over many
/// folders.
pub fn footprint(root: &Path) -> Footprint {
    let files: Vec<(PathBuf, u64)> = walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .follow_links(false)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            let len = e.metadata().map(|m| m.len()).unwrap_or(0);
            (e.into_path(), len)
        })
        .collect();
    selected(root, files, None)
}

pub fn selected(root: &Path, files: Vec<(PathBuf, u64)>, sizes: Option<&mut Vec<u64>>) -> Footprint {
    let vol = volume_info(root).ok();
    let cluster = vol.as_ref().map(|v| v.cluster).unwrap_or(4096);
    let supports_clone = vol.as_ref().is_some_and(|v| v.supports_clone);
    // (size, own bytes, several names, measured, what it shares)
    type Row = (u64, u64, bool, Option<bool>, Option<FileBlocks>);
    let rows: Vec<Row> = files
        .par_iter()
        .map_init(
            || if supports_clone { vec![0u64; 8192] } else { Vec::new() },
            |buffer, (path, len)| {
                let mut open = OpenOptions::new();
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    // Attributes only, sharing everything: never in anyone's way.
                    open.access_mode(0x80).share_mode(7);
                }
                #[cfg(not(windows))]
                open.read(true);
                let Ok(file) = open.open(path) else { return (*len, 0, false, None, None) };
                match sys::blocks(&file, cluster, supports_clone && *len > 0, buffer) {
                    Ok(b) if b.links > 1 => (*len, 0, true, None, Some(b)),
                    Ok(b) => match b.own {
                        Some(own) => (*len, own, false, Some(true), Some(b)),
                        None => (*len, len.div_ceil(cluster) * cluster, false, Some(false), None),
                    },
                    Err(_) => (*len, 0, false, None, None),
                }
            },
        )
        .collect();
    if let Some(sizes) = sizes {
        sizes.extend(rows.iter().map(|row| row.1));
    }
    let mut out = Footprint { files: rows.len() as u64, ..Footprint::default() };
    out.shared.cluster = cluster;
    for (len, own, hard, measured, blocks) in rows {
        out.logical += len;
        out.owned += own;
        out.hard_linked += hard as u64;
        out.measured |= measured == Some(true);
        if let Some(b) = blocks {
            match (b.own.is_none() && b.links > 1, b.shared.is_empty()) {
                // No clusters to name: the file itself, by its number.
                (true, _) => out.shared.files.push((b.index, len.div_ceil(cluster) * cluster)),
                (false, false) => out.shared.runs.extend(b.shared),
                (false, true) => {}
            }
        }
    }
    out
}

/// Count files and logical bytes under `root`, without following links.
pub fn measure(root: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0u64, 0u64);
    for entry in walkdir::WalkDir::new(root).follow_links(false).into_iter().flatten() {
        if entry.file_type().is_file() {
            files += 1;
            bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_blocks_are_counted_once_however_many_files_name_them() {
        let mut a = Shared { runs: vec![(100, 10), (300, 5)], files: vec![(7, 4096)], cluster: 4096 };
        // Another folder names part of the same run, one run reaching past
        // it, a new run, and the same file with several names again.
        let b = Shared { runs: vec![(104, 4), (108, 6), (500, 1)], files: vec![(7, 4096), (9, 8192)], cluster: 4096 };
        a.add(&b);
        // Clusters 100-113, 300-304 and 500; files 7 and 9 once each.
        assert_eq!(a.bytes(), (14 + 5 + 1) * 4096 + 4096 + 8192);
        assert_eq!(Shared::default().bytes(), 0);
    }
}
