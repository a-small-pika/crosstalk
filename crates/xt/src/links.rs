//! Folder links: a wire can show a folder of its base without holding a single
//! file of it. On Windows this is a junction, which needs no special rights;
//! elsewhere a symbolic link.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false)
}

/// Where a link points.
pub fn target(link: &Path) -> io::Result<PathBuf> {
    let raw = fs::read_link(link)?;
    let text = raw.to_string_lossy();
    Ok(match text.strip_prefix(r"\??\") {
        Some(rest) => PathBuf::from(rest),
        None => raw,
    })
}

/// Remove the link itself, never what it points at. On Windows a link to a
/// folder (a junction, or a folder symbolic link) goes as a folder and a
/// link to a file as a file; neither call follows it.
pub fn remove(link: &Path) -> io::Result<()> {
    if cfg!(windows) {
        fs::remove_dir(link).or_else(|e| fs::remove_file(link).map_err(|_| e))
    } else {
        fs::remove_file(link)
    }
}

#[cfg(not(windows))]
pub fn make(link: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(std::path::absolute(target)?, link)
}

#[cfg(windows)]
pub fn make(link: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

    let absolute = std::path::absolute(target)?;
    let mut shown = absolute.to_string_lossy().replace('/', "\\");
    if let Some(rest) = shown.strip_prefix(r"\\?\") {
        shown = rest.to_string();
    }
    let print: Vec<u16> = std::ffi::OsStr::new(&shown).encode_wide().collect();
    let subst: Vec<u16> = std::ffi::OsStr::new(&format!(r"\??\{shown}")).encode_wide().collect();
    let (subst_len, print_len) = ((subst.len() * 2) as u16, (print.len() * 2) as u16);

    // REPARSE_DATA_BUFFER for a mount point, laid out by hand.
    let mut buf: Vec<u8> = Vec::with_capacity(32 + subst_len as usize + print_len as usize);
    buf.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend((8 + subst_len + 2 + print_len + 2).to_le_bytes()); // data length
    buf.extend(0u16.to_le_bytes()); // reserved
    buf.extend(0u16.to_le_bytes()); // substitute name offset
    buf.extend(subst_len.to_le_bytes());
    buf.extend((subst_len + 2).to_le_bytes()); // print name offset
    buf.extend(print_len.to_le_bytes());
    for unit in &subst {
        buf.extend(unit.to_le_bytes());
    }
    buf.extend([0u8, 0]);
    for unit in &print {
        buf.extend(unit.to_le_bytes());
    }
    buf.extend([0u8, 0]);

    fs::create_dir(link)?;
    let set = || -> io::Result<()> {
        let dir = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let mut returned = 0u32;
        // SAFETY: `buf` is a complete reparse buffer and outlives the call.
        let ok = unsafe {
            DeviceIoControl(
                dir.as_raw_handle() as _,
                FSCTL_SET_REPARSE_POINT,
                buf.as_ptr() as *const _,
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    let result = set();
    if result.is_err() {
        let _ = fs::remove_dir(link);
    }
    result
}

