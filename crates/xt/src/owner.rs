//! Who owns the places Git checks before it works in a wire.
//!
//! Git refuses a worktree whose folder, `.git` file or record under
//! `.git/worktrees` belongs to another account ("detected dubious
//! ownership"). On Windows, what a process running as administrator creates
//! belongs to the Administrators group, which the same person's ordinary
//! sessions are not: a wire or build slot made from an elevated session is
//! then refused everywhere else. Crosstalk keeps that from happening, and
//! gives back what it finds.
//!
//! Only what Crosstalk manages for this repository (its wires, build slots
//! and gate lane, and their records), and only from the Administrators
//! group, is ever given back. Git's check guards against a repository
//! planted by another account; whoever can write as administrator can
//! already run anything as anyone, so trusting their folders adds nothing.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A place Git checks, owned by another account.
#[derive(Debug, Clone, Serialize)]
pub struct Foreign {
    pub path: PathBuf,
    /// The owning account, as Windows names it.
    pub owner: String,
    /// The owner is the Administrators group, so Crosstalk may give it back.
    pub administrators: bool,
}

/// What giving back a wire's places did.
#[derive(Debug, Default, Serialize)]
pub struct Repaired {
    /// Now owned by this account.
    pub fixed: Vec<PathBuf>,
    /// Records this account could not take, made again as copies it owns.
    pub rebuilt: Vec<PathBuf>,
    /// What is still another account's, and why.
    pub left: Vec<(PathBuf, String)>,
}

impl Repaired {
    pub fn is_empty(&self) -> bool {
        self.fixed.is_empty() && self.rebuilt.is_empty() && self.left.is_empty()
    }

    /// Whether Git will now accept the wire, as far as owners go.
    pub fn whole(&self) -> bool {
        self.left.is_empty()
    }
}

/// Where Crosstalk's own wires, slots and records are, as the repositories
/// opened by this process say.
static MANAGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Note folders whose worktrees Crosstalk manages, and may give back.
pub fn manage(roots: &[&Path]) {
    let mut managed = MANAGED.lock().unwrap_or_else(|e| e.into_inner());
    for root in roots {
        let folded = crate::procs::fold(root);
        if !managed.contains(&folded) {
            managed.push(folded);
        }
    }
}

fn is_managed(path: &Path) -> bool {
    let folded = crate::procs::fold(path);
    MANAGED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|root| crate::procs::within(&folded, root))
}

/// The record a worktree's `.git` file points to.
fn record_of(dot_git: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dot_git).ok()?;
    let to = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let to = PathBuf::from(to);
    Some(match to.is_absolute() {
        true => to,
        false => dot_git.parent()?.join(to),
    })
}

/// The places Git checks the owner of for the worktree at `root`: the
/// folder, its `.git` file and the record that file points to.
pub fn checked(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    let dot = root.join(".git");
    if dot.is_file() {
        out.push(dot.clone());
        out.extend(record_of(&dot));
    } else if dot.is_dir() {
        out.push(dot);
    }
    out
}

/// What of the worktree at `root` another account owns.
pub fn foreign(root: &Path) -> Vec<Foreign> {
    checked(root).into_iter().filter_map(|path| sys::foreign_owner(&path).map(|(owner, administrators)| Foreign { path, owner, administrators })).collect()
}

/// Give the worktree at `root` back to this account, where its places
/// belong to the Administrators group and Crosstalk manages it. A record
/// this account may not take is made again as a copy it owns.
pub fn repair(root: &Path) -> Repaired {
    let mut done = Repaired::default();
    let found = foreign(root);
    if found.is_empty() {
        return done;
    }
    for f in found {
        // Each place on its own: a `.git` file may point anywhere.
        let managed = is_managed(&f.path);
        if !f.administrators || !managed {
            let why = match managed {
                true => format!("it belongs to {}, not to the Administrators group", f.owner),
                false => "Crosstalk does not manage it".to_string(),
            };
            done.left.push((f.path, why));
            continue;
        }
        match sys::take(&f.path) {
            Ok(()) => done.fixed.push(f.path),
            // Where it may not be taken, a record or `.git` file is made
            // again; the wire's own folder cannot be.
            Err(e) => {
                let again = match (is_record(&f.path), f.path.file_name().is_some_and(|n| n == ".git") && f.path.is_file()) {
                    (true, _) => Some(rebuild(&f.path)),
                    (_, true) => Some(rewrite(&f.path)),
                    _ => None,
                };
                match again {
                    Some(Ok(())) => done.rebuilt.push(f.path),
                    Some(Err(e)) => done.left.push((f.path, format!("{e:#}"))),
                    None => done.left.push((f.path, format!("{e:#}"))),
                }
            }
        }
    }
    done
}

/// Why Git refuses the worktree at `root` for its owner, and what to do,
/// or nothing when its owners are as Git wants them.
pub fn refusal(root: &Path) -> Option<String> {
    let found = foreign(root);
    if found.is_empty() {
        return None;
    }
    let who = sys::me().unwrap_or_else(|| "this account".into());
    let named: Vec<String> = found.iter().map(|f| format!("{} ({})", f.path.display(), f.owner)).collect();
    Some(format!(
        "Git refuses it: another account owns {}. As that account or as administrator, `icacls <path> /setowner \"{who}\"` \
         gives each back. Meanwhile `git -c safe.directory=<path> -C <path> ...` reads it, and a new wire can carry on its work.",
        named.join(", ")
    ))
}

/// One line on what [`repair`] did for the worktree at `root`, or nothing.
pub fn describe(root: &Path, done: &Repaired) -> Option<String> {
    if done.is_empty() {
        return None;
    }
    let who = sys::me().unwrap_or_else(|| "this account".into());
    let mut line = String::new();
    if !done.fixed.is_empty() || !done.rebuilt.is_empty() {
        line.push_str(&format!(
            "gave {} back to {who}: {} of its place(s) belonged to the Administrators group (made from a session run as \
             administrator), so Git refused it",
            root.display(),
            done.fixed.len() + done.rebuilt.len()
        ));
    }
    if !done.left.is_empty() {
        if !line.is_empty() {
            line.push_str("; ");
        }
        let named: Vec<String> = done.left.iter().map(|(p, why)| format!("{} ({why})", p.display())).collect();
        line.push_str(&format!(
            "Git refuses {}, because another account owns {}. As that account or as administrator, \
             `icacls <path> /setowner \"{who}\"` gives each back",
            root.display(),
            named.join(", ")
        ));
    }
    Some(line)
}

/// Repair the worktree Git refused in `stderr`, if Git said that it was for
/// its owner. Whether it was repaired, so that the command may run again.
pub fn after_refusal(stderr: &str) -> bool {
    const SAID: &str = "detected dubious ownership in repository at '";
    let Some(start) = stderr.find(SAID).map(|i| i + SAID.len()) else { return false };
    let Some(len) = stderr[start..].find('\'') else { return false };
    let at = PathBuf::from(&stderr[start..start + len]);
    // Git names the worktree, or the `.git` folder of a main checkout.
    let root = match at.file_name().is_some_and(|n| n == ".git") {
        true => at.parent().map(Path::to_path_buf).unwrap_or(at),
        false => at,
    };
    let done = repair(&root);
    if let Some(line) = describe(&root, &done) {
        eprintln!("crosstalk: {line}");
    }
    !done.is_empty() && done.whole()
}

/// A worktree record: a folder in `.git/worktrees`.
fn is_record(path: &Path) -> bool {
    path.is_dir() && path.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "worktrees")
}

/// Make a record this account owns, with the same contents. The record is
/// moved aside first, which fails while Git has a file in it open; Git then
/// refuses the wire for the moment the copy takes, rather than see a record
/// half made.
fn rebuild(record: &Path) -> Result<()> {
    if ["index.lock", "HEAD.lock"].iter().any(|l| record.join(l).exists()) {
        bail!("Git is working in it now (a lock file is there)");
    }
    let name = record.file_name().context("a record has a name")?.to_string_lossy().into_owned();
    let aside = record.with_file_name(format!("{name}.xt-foreign"));
    let made = record.with_file_name(format!("{name}.xt-owned"));
    let _ = fs::remove_dir_all(&made);
    fs::rename(record, &aside).context("Git is working in it now")?;
    let copied = copy_tree(&aside, &made).and_then(|()| fs::rename(&made, record).map_err(Into::into));
    if let Err(e) = copied {
        let _ = fs::remove_dir_all(&made);
        fs::rename(&aside, record).with_context(|| format!("putting {} back as {}", aside.display(), record.display()))?;
        return Err(e.context("copying the record"));
    }
    let _ = fs::remove_dir_all(&aside);
    Ok(())
}

/// Write a file again as a new one with the same contents, which this
/// account owns, in its place.
fn rewrite(file: &Path) -> Result<()> {
    let bytes = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    crate::repo::atomic_write(file, &bytes).with_context(|| format!("writing {} again", file.display()))
}

/// Copy a folder's files, keeping their times: Git compares the index's
/// time with its files' to tell which may have changed unseen.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir(to).with_context(|| format!("making {}", to.display()))?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_file() {
            fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
            if let Ok(when) = entry.metadata().and_then(|m| m.modified()) {
                let _ = fs::File::options().write(true).open(&dst).and_then(|f| f.set_modified(when));
            }
        } else {
            bail!("{} is neither a file nor a folder", src.display());
        }
    }
    Ok(())
}

/// When this process runs as administrator, make what it and the programs
/// it starts create belong to the account itself rather than to the
/// Administrators group, so that the same person's ordinary sessions can
/// use it.
pub fn own_what_is_made() {
    sys::own_what_is_made();
}

#[cfg(windows)]
mod sys {
    use anyhow::{bail, Result};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        EqualSid, GetLengthSid, GetTokenInformation, LookupAccountSidW, SetTokenInformation, TokenOwner, TokenUser,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE, TOKEN_ADJUST_DEFAULT, TOKEN_OWNER,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// BUILTIN\Administrators, S-1-5-32-544, as Windows lays a SID out.
    const ADMINISTRATORS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// The bytes of a SID.
    unsafe fn sid_bytes(sid: PSID) -> Vec<u8> {
        let len = GetLengthSid(sid) as usize;
        std::slice::from_raw_parts(sid as *const u8, len).to_vec()
    }

    /// One piece of this process's token. Eight-byte aligned, as the
    /// structures in it need; they point into the same buffer, so it is
    /// kept as it was filled.
    unsafe fn token_info(token: HANDLE, class: i32) -> Option<Vec<u64>> {
        let mut len = 0u32;
        GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        match GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len) {
            0 => None,
            _ => Some(buf),
        }
    }

    fn with_token<T>(access: u32, f: impl FnOnce(HANDLE) -> Option<T>) -> Option<T> {
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), access, &mut token) == 0 {
                return None;
            }
            let out = f(token);
            CloseHandle(token);
            out
        }
    }

    /// This account's SID.
    fn my_sid() -> Option<&'static [u8]> {
        static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
        SID.get_or_init(|| {
            with_token(TOKEN_QUERY, |token| unsafe {
                let info = token_info(token, TokenUser)?;
                let user = &*(info.as_ptr() as *const TOKEN_USER);
                Some(sid_bytes(user.User.Sid))
            })
        })
        .as_deref()
    }

    fn name_of(sid: PSID) -> Option<String> {
        unsafe {
            let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
            let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
            let mut kind: SID_NAME_USE = 0;
            let found = LookupAccountSidW(
                std::ptr::null(),
                sid,
                name.as_mut_ptr(),
                &mut name_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            );
            if found == 0 {
                return None;
            }
            let name = String::from_utf16_lossy(&name[..name_len as usize]);
            let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
            Some(match domain.is_empty() {
                true => name,
                false => format!("{domain}\\{name}"),
            })
        }
    }

    /// This account's name, `DOMAIN\name`.
    pub fn me() -> Option<String> {
        let mut sid = my_sid()?.to_vec();
        name_of(sid.as_mut_ptr().cast())
    }

    /// The owner of `path`, when it is not this account: its name, and
    /// whether it is the Administrators group.
    pub fn foreign_owner(path: &Path) -> Option<(String, bool)> {
        let me = my_sid()?;
        let name = wide(path);
        unsafe {
            let mut owner: PSID = std::ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let got = GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            if got != ERROR_SUCCESS || owner.is_null() {
                if !sd.is_null() {
                    LocalFree(sd);
                }
                return None;
            }
            let mut mine = me.to_vec();
            let out = match EqualSid(owner, mine.as_mut_ptr().cast()) {
                0 => {
                    let bytes = sid_bytes(owner);
                    let administrators = bytes == ADMINISTRATORS;
                    let shown = name_of(owner).unwrap_or_else(|| match administrators {
                        true => "BUILTIN\\Administrators".into(),
                        false => "another account".into(),
                    });
                    Some((shown, administrators))
                }
                _ => None,
            };
            LocalFree(sd);
            out
        }
    }

    /// Make this account the owner of `path`.
    pub fn take(path: &Path) -> Result<()> {
        let Some(me) = my_sid() else { bail!("this account's identity could not be read") };
        let mut mine = me.to_vec();
        let name = wide(path);
        let set = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                mine.as_mut_ptr().cast(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        match set {
            ERROR_SUCCESS => Ok(()),
            5 => bail!("this account may not take ownership there"),
            code => bail!("Windows error {code}"),
        }
    }

    pub fn own_what_is_made() {
        with_token(TOKEN_QUERY | TOKEN_ADJUST_DEFAULT, |token| unsafe {
            let user = token_info(token, TokenUser)?;
            let owner = token_info(token, TokenOwner)?;
            let user_sid = (*(user.as_ptr() as *const TOKEN_USER)).User.Sid;
            let owner_sid = (*(owner.as_ptr() as *const TOKEN_OWNER)).Owner;
            if EqualSid(user_sid, owner_sid) != 0 {
                return Some(());
            }
            let set = TOKEN_OWNER { Owner: user_sid };
            SetTokenInformation(
                token,
                TokenOwner,
                (&set as *const TOKEN_OWNER).cast(),
                std::mem::size_of::<TOKEN_OWNER>() as u32,
            );
            Some(())
        });
    }
}

#[cfg(not(windows))]
mod sys {
    use anyhow::{bail, Result};
    use std::path::Path;

    pub fn me() -> Option<String> {
        None
    }

    pub fn foreign_owner(_path: &Path) -> Option<(String, bool)> {
        None
    }

    pub fn take(_path: &Path) -> Result<()> {
        bail!("not on this system")
    }

    pub fn own_what_is_made() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_names_its_folder_file_and_record() {
        // As xt does when it starts: run as administrator (as CI is), what
        // this process makes would otherwise belong to the Administrators group.
        own_what_is_made();
        let dir = std::env::temp_dir().join(format!("xt-owner-{}", std::process::id()));
        let wire = dir.join("w");
        let record = dir.join("main").join(".git").join("worktrees").join("w");
        fs::create_dir_all(&wire).unwrap();
        fs::create_dir_all(&record).unwrap();
        fs::write(wire.join(".git"), format!("gitdir: {}\n", record.display())).unwrap();
        let places = checked(&wire);
        assert_eq!(places, vec![wire.clone(), wire.join(".git"), record.clone()]);
        assert!(is_record(&record));
        assert!(!is_record(&wire));
        // What this account made is its own.
        assert!(foreign(&wire).is_empty());
        assert!(repair(&wire).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_made_again_keeps_its_files_and_their_times() {
        let dir = std::env::temp_dir().join(format!("xt-owner-copy-{}", std::process::id()));
        let record = dir.join("worktrees").join("w");
        fs::create_dir_all(record.join("logs")).unwrap();
        fs::write(record.join("HEAD"), "ref: refs/heads/wire/w\n").unwrap();
        fs::write(record.join("logs").join("HEAD"), "log\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options().write(true).open(record.join("HEAD")).unwrap().set_modified(old).unwrap();
        rebuild(&record).unwrap();
        assert_eq!(fs::read_to_string(record.join("HEAD")).unwrap(), "ref: refs/heads/wire/w\n");
        assert_eq!(fs::read_to_string(record.join("logs").join("HEAD")).unwrap(), "log\n");
        let when = fs::metadata(record.join("HEAD")).unwrap().modified().unwrap();
        assert!(when.duration_since(old).unwrap_or_default() < std::time::Duration::from_secs(2));
        let left: Vec<_> = fs::read_dir(dir.join("worktrees")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("w")]);
        // Git busy there: nothing is moved.
        fs::write(record.join("index.lock"), "").unwrap();
        assert!(rebuild(&record).is_err());
        assert!(record.join("HEAD").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn another_accounts_folder_is_named_and_not_taken() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
        let found = foreign(&windows);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(!found[0].administrators);
        assert!(found[0].owner.contains("TrustedInstaller"), "{}", found[0].owner);
        manage(&[&windows]);
        let done = repair(&windows);
        assert!(done.fixed.is_empty() && !done.whole(), "{done:?}");
        assert!(refusal(&windows).is_some_and(|r| r.contains("TrustedInstaller")));
    }

    #[test]
    fn a_refusal_names_the_worktree() {
        // Not managed: nothing is given back, and the command is not run again.
        let said = "fatal: detected dubious ownership in repository at 'Z:/nowhere/w'\n'Z:/nowhere/w' is owned by: ...";
        assert!(!after_refusal(said));
        assert!(!after_refusal("fatal: not a git repository"));
    }
}
