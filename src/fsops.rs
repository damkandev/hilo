//! Validating and writing paths that arrive from other machines.
//! The receiver trusts nothing the sender validated.
use crate::crypto::{hex, random};
#[cfg(unix)]
use std::ffi::{c_char, c_int, CString};
#[cfg(unix)]
use std::fs::File;
use std::io::{self, Write};
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const MAX_FILE: u64 = 50 * 1024 * 1024;
pub const TMP_PREFIX: &str = ".hilo-tmp-";

fn tmp_name() -> String {
    format!("{TMP_PREFIX}{}", hex(&random::<8>()))
}

/// A symlink travels as a "file" whose content is this prefix plus its target.
const LINK_MAGIC: &[u8; 14] = b"\0hilo-symlink\0";

pub fn link_payload(target: &str) -> Vec<u8> {
    [&LINK_MAGIC[..], target.as_bytes()].concat()
}

pub fn parse_link(data: &[u8]) -> Option<&str> {
    std::str::from_utf8(data.strip_prefix(&LINK_MAGIC[..])?).ok()
}

/// A link at `rel` to `target` stays inside the root and out of `.git` and `.hilo`, judged on the
/// text alone: `..` can't climb above the root, and a link to the root itself is refused.
pub fn link_ok(rel: &str, target: &str) -> bool {
    if !valid_path(rel) || target.is_empty() || target.len() > 4096 || target.contains(['\0', '\\']) || target.starts_with('/') {
        return false;
    }
    let mut stack: Vec<&str> = rel.split('/').collect();
    stack.pop();
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            c if is_dotgit(c) || c.eq_ignore_ascii_case(".hilo") || (cfg!(windows) && !win_ok(c)) => return false,
            c => stack.push(c),
        }
    }
    !stack.is_empty()
}

/// Characters HFS+/APFS ignore when comparing names (same set git checks).
fn ignorable(c: char) -> bool {
    matches!(c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)
}

/// `.git` under any case, with ignorable code points stripped.
// ponytail: no full Unicode normalization; NFD look-alikes of ".git" need decomposed letters, which ASCII ".git" has none of.
pub fn is_dotgit(comp: &str) -> bool {
    let s: String = comp.chars().filter(|c| !ignorable(*c)).collect();
    s.eq_ignore_ascii_case(".git")
}

pub fn valid_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 4096
        && !p.starts_with('/')
        && !p.contains('\0')
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && c.len() <= 255 && !is_dotgit(c) && (!cfg!(windows) || win_ok(c)))
}

/// Names Windows can't hold, or that alias another name there: `a\b` is two components, `a:b` a
/// stream of `a`, `.git.` and `.git ` are `.git`, `GIT~1` its 8.3 short name, `NUL` a device.
fn win_ok(c: &str) -> bool {
    let stem = c.split('.').next().unwrap_or(c).trim_end().to_ascii_uppercase();
    let device = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    !device && !c.ends_with(['.', ' ']) && !c.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) && !c.chars().any(char::is_control) && !c.eq_ignore_ascii_case("git~1")
}

/// `std::fs::canonicalize` without Windows' `\\?\` prefix: a verbatim path takes no `/` as a separator
/// (so `root.join("a/b")` would break) and never equals the plain paths git and agents hand us.
pub fn canonical(p: impl AsRef<Path>) -> io::Result<PathBuf> {
    let c = std::fs::canonicalize(p)?;
    #[cfg(windows)]
    if let Some(s) = c.to_str() {
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(d) = s.strip_prefix(r"\\?\").filter(|d| d.as_bytes().get(1) == Some(&b':')) {
            return Ok(PathBuf::from(d));
        }
    }
    Ok(c)
}

/// A relative local path as hilo writes it everywhere: `/`-separated (Windows says `a\b`).
pub fn slash(p: &Path) -> Option<String> {
    let s = p.to_str()?;
    Some(if cfg!(windows) { s.replace('\\', "/") } else { s.to_string() })
}

/// `.env`, `.env.local`, ... (not `.env.example`, which belongs in git). They travel through the vault.
pub fn is_env_name(name: &str) -> bool {
    (name == ".env" || name.starts_with(".env.")) && name != ".env.example"
}

/// Secret files that never travel as files.
pub fn is_secret(p: &str) -> bool {
    let name = p.rsplit('/').next().unwrap_or(p);
    is_env_name(name)
        || [".pem", ".key", ".p12"].iter().any(|s| name.ends_with(s))
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].iter().any(|s| name.starts_with(s))
        || (name.starts_with("serviceAccount") && name.ends_with(".json"))
        || ["credentials.json", ".npmrc", ".dev.vars", "local.settings.json"].contains(&name)
}

/// Paths a file sync must never carry: hilo temp files and secrets.
pub fn excluded(p: &str) -> bool {
    p.rsplit('/').next().unwrap_or(p).starts_with(TMP_PREFIX) || is_secret(p)
}

/// Paths that run code: a remote change to them waits for `hilo approve`.
/// `package.json` only counts when its "scripts" change (see `scripts_of`).
pub fn runs_code(p: &str) -> bool {
    let name = p.rsplit('/').next().unwrap_or(p);
    let first = p.split('/').next().unwrap_or(p);
    [".claude", ".vscode", ".husky"].contains(&first)
        || p.starts_with(".github/workflows/")
        || [".github", ".github/workflows"].contains(&p) // a symlink there redirects every workflow
        || [".mcp.json", ".envrc", "Makefile", "package.json", "CLAUDE.md", "AGENTS.md"].contains(&name)
}

/// The "scripts" object of a package.json, as JSON text (None if absent or unparsable).
pub fn scripts_of(pkg: Option<&[u8]>) -> Option<String> {
    let j = crate::json::Json::parse(std::str::from_utf8(pkg?).ok()?)?;
    j.get("scripts").map(|s| s.to_string())
}

/// Known key formats, as whole tokens: AWS key ids are `AKIA` + 16 of [A-Z0-9], GitHub tokens
/// `ghp_` + 36 alphanumerics, Stripe live keys `sk_live_` + 16 or more. A match glued to other token
/// characters (base64 blobs, minified code) is not a key.
pub fn has_secret(data: &[u8]) -> bool {
    let tok = |c: u8| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'_' || c == b'-';
    let rule = |pre: &[u8], n: usize, ok: fn(u8) -> bool, exact: bool| {
        data.windows(pre.len()).enumerate().any(|(i, w)| {
            if w != pre || (i > 0 && tok(data[i - 1])) {
                return false;
            }
            let rest = &data[i + pre.len()..];
            let len = rest.iter().take_while(|c| ok(**c)).count();
            len >= n && (!exact || len == n) && rest.get(len).is_none_or(|c| !tok(*c))
        })
    };
    rule(b"AKIA", 16, |c| c.is_ascii_uppercase() || c.is_ascii_digit(), true)
        || rule(b"ghp_", 36, |c| c.is_ascii_alphanumeric(), true)
        || rule(b"sk_live_", 16, |c| c.is_ascii_alphanumeric(), false)
        || data.windows(16).any(|w| w == b"PRIVATE KEY-----")
}

// ---- openat-based writes: a parent turned into a symlink can't redirect us ----

#[cfg(target_os = "macos")]
mod c {
    pub const O_WRONLY: i32 = 1;
    pub const O_NONBLOCK: i32 = 0x4;
    pub const O_NOFOLLOW: i32 = 0x100;
    pub const O_CREAT: i32 = 0x200;
    pub const O_EXCL: i32 = 0x800;
    pub const O_DIRECTORY: i32 = 0x100000;
    pub const O_CLOEXEC: i32 = 0x1000000;
    pub const ELOOP: i32 = 62;
    pub type Mode = u16;
}
#[cfg(target_os = "linux")]
mod c {
    pub const O_WRONLY: i32 = 1;
    pub const O_CREAT: i32 = 0x40;
    pub const O_NONBLOCK: i32 = 0x800;
    pub const O_EXCL: i32 = 0x80;
    pub const O_CLOEXEC: i32 = 0x80000;
    pub const ELOOP: i32 = 40;
    #[cfg(target_arch = "aarch64")]
    pub const O_DIRECTORY: i32 = 0x4000;
    #[cfg(target_arch = "aarch64")]
    pub const O_NOFOLLOW: i32 = 0x8000;
    #[cfg(not(target_arch = "aarch64"))]
    pub const O_DIRECTORY: i32 = 0x10000;
    #[cfg(not(target_arch = "aarch64"))]
    pub const O_NOFOLLOW: i32 = 0x20000;
    pub type Mode = u32;
}

#[cfg(unix)]
extern "C" {
    fn openat(fd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn mkdirat(fd: c_int, path: *const c_char, mode: c::Mode) -> c_int;
    fn renameat(from_fd: c_int, from: *const c_char, to_fd: c_int, to: *const c_char) -> c_int;
    fn unlinkat(fd: c_int, path: *const c_char, flags: c_int) -> c_int;
    fn symlinkat(target: *const c_char, fd: c_int, path: *const c_char) -> c_int;
}

/// Hands a file to the drive without waiting for the drive's own cache: what `fsync` does on macOS,
/// 60x cheaper than the F_FULLFSYNC behind `sync_all` there. Elsewhere it is `sync_all`.
pub fn sync_soft(f: &std::fs::File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn fsync(fd: c_int) -> c_int;
        }
        check(unsafe { fsync(f.as_raw_fd()) }).map(|_| ())
    }
    #[cfg(not(target_os = "macos"))]
    f.sync_all()
}

#[cfg(unix)]
fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))
}

#[cfg(unix)]
fn check(r: c_int) -> io::Result<c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

#[cfg(unix)]
fn open_at(dir: &OwnedFd, name: &str, flags: c_int, mode: u32) -> io::Result<OwnedFd> {
    let n = cstr(name)?;
    let fd = check(unsafe { openat(dir.as_raw_fd(), n.as_ptr(), flags | c::O_NOFOLLOW | c::O_CLOEXEC, mode) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Refuse `name` when only a case-insensitive twin exists: on APFS both are the same file.
// ponytail: one readdir per component per write; cache listings if deep trees with huge dirs get slow.
fn case_twin(dir: &Path, name: &str) -> io::Result<()> {
    let mut twin = None;
    for e in std::fs::read_dir(dir)? {
        let other = e?.file_name();
        let other = other.to_string_lossy();
        if other == name {
            return Ok(());
        }
        if other.eq_ignore_ascii_case(name) {
            twin = Some(other.into_owned());
        }
    }
    match twin {
        Some(o) => Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("case collision with {o}"))),
        None => Ok(()),
    }
}

/// Opens every parent of `rel` with O_NOFOLLOW, creating missing ones if asked.
#[cfg(unix)]
fn open_parent(root: &Path, rel: &str, create: bool) -> io::Result<(OwnedFd, PathBuf, String)> {
    if !valid_path(rel) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid path"));
    }
    let mut dir: OwnedFd = File::open(root)?.into();
    let mut at = root.to_path_buf();
    let mut comps: Vec<&str> = rel.split('/').collect();
    let name = comps.pop().unwrap().to_string();
    for comp in comps {
        let flags = c::O_DIRECTORY;
        case_twin(&at, comp)?;
        dir = match open_at(&dir, comp, flags, 0) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                let n = cstr(comp)?;
                check(unsafe { mkdirat(dir.as_raw_fd(), n.as_ptr(), 0o755) })?;
                open_at(&dir, comp, flags, 0)?
            }
            r => r?,
        };
        at.push(comp);
    }
    Ok((dir, at, name))
}

pub type Stamp = (i64, i64, u64, u64); // mtime s, mtime ns, size, inode

#[cfg(unix)]
pub fn stamp(m: &std::fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    (m.mtime(), m.mtime_nsec(), m.size(), m.ino())
}

/// The regular file at `rel`, or the payload of a symlink there, never following a symlink on the way.
/// None: neither is there (nothing, a directory, a FIFO).
#[cfg(unix)]
pub fn read(root: &Path, rel: &str) -> io::Result<Option<Vec<u8>>> {
    let (dir, at, name) = match open_parent(root, rel, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r?,
    };
    let p = at.join(&name);
    // a rename may swap a file for a link (or back) between two looks: look again (bounded, never spins)
    for _ in 0..1000 {
        // O_NONBLOCK: a FIFO there must not hang the daemon
        let mut f = match open_at(&dir, &name, c::O_NONBLOCK, 0) {
            Ok(fd) => File::from(fd),
            Err(e) if e.raw_os_error() == Some(c::ELOOP) => match read_link(&p) {
                Err(e) if matches!(e.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::NotFound) => continue,
                r => return r.map(Some),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) => return Err(e),
            Err(_) => return Ok(None), // a socket or the like
        };
        if !f.metadata()?.is_file() {
            return Ok(None);
        }
        let mut d = vec![];
        f.read_to_end(&mut d)?;
        return Ok(Some(d));
    }
    Err(io::Error::new(io::ErrorKind::Interrupted, "kept changing while read"))
}

/// The payload of the symlink at `p` (Windows' `\` read back as `/`).
fn read_link(p: &Path) -> io::Result<Vec<u8>> {
    let t = std::fs::read_link(p)?;
    let t = t.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "symlink target is not UTF-8"))?;
    Ok(link_payload(&if cfg!(windows) { t.replace('\\', "/") } else { t.to_string() }))
}

pub fn write(root: &Path, rel: &str, data: Option<&[u8]>) -> io::Result<Option<Stamp>> {
    write_mode(root, rel, data, 0o644)
}

/// Atomic write (O_EXCL temp + renameat) or delete. Keeps the existing mode bits (`new_mode` for new files),
/// never setuid/setgid. Returns the written file's stamp, so the scanner doesn't re-read it.
#[cfg(unix)]
pub fn write_mode(root: &Path, rel: &str, data: Option<&[u8]>, new_mode: u32) -> io::Result<Option<Stamp>> {
    let Some(data) = data else {
        let (dir, at, name) = match open_parent(root, rel, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            r => r?,
        };
        match case_twin(&at, &name) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(None), // only `foo` for `Foo`: not ours to delete
            r => r?,
        }
        let n = cstr(&name)?;
        return match check(unsafe { unlinkat(dir.as_raw_fd(), n.as_ptr(), 0) }) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            r => r.map(|_| None),
        };
    };
    if data.len() as u64 > MAX_FILE {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "file too large"));
    }
    let (dir, at, name) = open_parent(root, rel, true)?;
    case_twin(&at, &name)?;
    let mode = file_mode(&dir, &name)?.unwrap_or(new_mode & 0o777);
    let tmp = tmp_name();
    let mut f = File::from(open_at(&dir, &tmp, c::O_WRONLY | c::O_CREAT | c::O_EXCL, 0o600)?);
    let res = (|| {
        f.write_all(data)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        let st = stamp(&f.metadata()?); // rename keeps inode and mtime
        // ponytail: no fsync per file (PRD perf); a crash may leave the old version, which the anchor still has.
        let (t, n) = (cstr(&tmp)?, cstr(&name)?);
        check(unsafe { renameat(dir.as_raw_fd(), t.as_ptr(), dir.as_raw_fd(), n.as_ptr()) }).map(|_| Some(st))
    })();
    if res.is_err() {
        let t = cstr(&tmp)?;
        unsafe { unlinkat(dir.as_raw_fd(), t.as_ptr(), 0) };
    }
    res
}

/// The mode of the regular file at `name`; None if nothing or a symlink is there (rename replaces
/// either). Anything else (directory, FIFO) is an error, so it stays.
#[cfg(unix)]
fn file_mode(dir: &OwnedFd, name: &str) -> io::Result<Option<u32>> {
    // O_NONBLOCK: a FIFO there must not hang the daemon
    match open_at(dir, name, c::O_NONBLOCK, 0) {
        Ok(fd) => {
            let m = File::from(fd).metadata()?;
            if !m.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "target is not a regular file"));
            }
            Ok(Some(m.permissions().mode() & 0o777))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(c::ELOOP) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Atomic symlink write (symlinkat to a temp name + renameat) over nothing, a file or a symlink.
#[cfg(unix)]
pub fn write_link(root: &Path, rel: &str, target: &str) -> io::Result<Option<Stamp>> {
    if !link_ok(rel, target) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unsafe symlink"));
    }
    let (dir, at, name) = open_parent(root, rel, true)?;
    case_twin(&at, &name)?;
    file_mode(&dir, &name)?;
    let tmp = tmp_name();
    let (tg, t, n) = (cstr(target)?, cstr(&tmp)?, cstr(&name)?);
    check(unsafe { symlinkat(tg.as_ptr(), dir.as_raw_fd(), t.as_ptr()) })?;
    let res = check(unsafe { renameat(dir.as_raw_fd(), t.as_ptr(), dir.as_raw_fd(), n.as_ptr()) })
        .and_then(|_| Ok(Some(stamp(&std::fs::symlink_metadata(at.join(&name))?))));
    if res.is_err() {
        unsafe { unlinkat(dir.as_raw_fd(), t.as_ptr(), 0) };
    }
    res
}

/// (device, inode) of a directory: tells a drive folder from another one later put at its path.
#[cfg(unix)]
pub fn dir_id(p: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p)?;
    Ok((m.dev(), m.ino()))
}

// ---- Windows: no openat. Every parent is checked to be a real directory, not a symlink or junction ----
// ponytail: check-then-use, so a parent swapped for a junction between the check and the write wins
// the race; per-component handles (NtCreateFile relative to the parent's handle) would close it.

/// Windows: parents checked by `open_parent` (no openat there); a FIFO can't sit in a folder.
#[cfg(windows)]
pub fn read(root: &Path, rel: &str) -> io::Result<Option<Vec<u8>>> {
    let (dir, name) = match open_parent(root, rel, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r?,
    };
    let p = dir.join(name);
    match std::fs::symlink_metadata(&p) {
        Ok(m) if m.is_symlink() => read_link(&p).map(Some),
        Ok(m) if m.is_file() => std::fs::read(p).map(Some),
        _ => Ok(None),
    }
}

#[cfg(windows)]
fn open_parent(root: &Path, rel: &str, create: bool) -> io::Result<(PathBuf, String)> {
    if !valid_path(rel) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid path"));
    }
    let mut at = root.to_path_buf();
    let mut comps: Vec<&str> = rel.split('/').collect();
    let name = comps.pop().unwrap().to_string();
    for comp in comps {
        case_twin(&at, comp)?;
        at.push(comp);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => {} // std reports symlinks and junctions as symlinks, never as dirs
            Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{comp} is a link or a file"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => std::fs::create_dir(&at)?,
            Err(e) => return Err(e),
        }
    }
    Ok((at, name))
}

/// 100 ns ticks since 1601. No inode: std has no stable file index, and directory listings carry none.
#[cfg(windows)]
pub fn stamp(m: &std::fs::Metadata) -> Stamp {
    use std::os::windows::fs::MetadataExt;
    let t = m.last_write_time();
    ((t / 10_000_000) as i64, (t % 10_000_000 * 100) as i64, m.file_size(), 0)
}

/// Atomic write (create_new temp + rename, which replaces on Windows) or delete. No mode bits to keep.
#[cfg(windows)]
pub fn write_mode(root: &Path, rel: &str, data: Option<&[u8]>, _new_mode: u32) -> io::Result<Option<Stamp>> {
    let Some(data) = data else {
        let (at, name) = match open_parent(root, rel, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            r => r?,
        };
        let p = at.join(name);
        let res = match std::fs::remove_file(&p) {
            // a link to a directory goes with remove_dir; a real directory stays (symlink_metadata says dir)
            Err(e) if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_symlink()) => std::fs::remove_dir(&p).map_err(|_| e),
            r => r,
        };
        return match res {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            r => r.map(|_| None),
        };
    };
    if data.len() as u64 > MAX_FILE {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "file too large"));
    }
    let (at, name) = open_parent(root, rel, true)?;
    case_twin(&at, &name)?;
    let target = at.join(&name);
    replaceable(&target)?;
    let tmp = at.join(tmp_name());
    let res = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
        let st = stamp(&f.metadata()?); // rename keeps mtime
        drop(f);
        std::fs::rename(&tmp, &target).map(|_| Some(st))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Nothing, a file or a symlink at `p`: a rename may replace it. Anything else stays.
#[cfg(windows)]
fn replaceable(p: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if !m.is_file() && !m.is_symlink() => Err(io::Error::new(io::ErrorKind::InvalidInput, "target is not a regular file")),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Windows: `symlink_dir` when the target is a directory now, else `symlink_file`; temp + rename.
#[cfg(windows)]
pub fn write_link(root: &Path, rel: &str, target: &str) -> io::Result<Option<Stamp>> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    if !link_ok(rel, target) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unsafe symlink"));
    }
    let (at, name) = open_parent(root, rel, true)?;
    case_twin(&at, &name)?;
    let dest = at.join(&name);
    replaceable(&dest)?;
    let tmp = at.join(tmp_name());
    let t = target.replace('/', "\\");
    let res = (|| {
        if at.join(&t).is_dir() { symlink_dir(&t, &tmp) } else { symlink_file(&t, &tmp) }?;
        std::fs::rename(&tmp, &dest)?;
        Ok(Some(stamp(&std::fs::symlink_metadata(&dest)?)))
    })();
    if res.is_err() && std::fs::remove_file(&tmp).is_err() {
        let _ = std::fs::remove_dir(&tmp);
    }
    res
}

/// (volume serial, file index) of a directory, Windows' (device, inode). Not in stable std.
#[cfg(windows)]
pub fn dir_id(p: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(h: *mut std::ffi::c_void, info: *mut [u32; 13]) -> i32;
    }
    const BACKUP_SEMANTICS: u32 = 0x0200_0000; // needed to open a directory
    let f = std::fs::OpenOptions::new().access_mode(0).custom_flags(BACKUP_SEMANTICS).open(p)?;
    // BY_HANDLE_FILE_INFORMATION: attributes, 3 FILETIMEs, volume serial, size hi/lo, links, index hi/lo
    let mut i = [0u32; 13];
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((i[7] as u64, (i[11] as u64) << 32 | i[12] as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        for bad in ["", "/etc/passwd", "a/../b", "./a", "a//b", ".git/config", "x/.GIT/hooks/pre-commit", "x/.g\u{200c}it/y", "a\0b"] {
            assert!(!valid_path(bad), "{bad:?}");
        }
        for ok in ["a", "src/a.ts", ".gitignore", ".github/x.yml", "a/.gitkeep"] {
            assert!(valid_path(ok), "{ok:?}");
        }
        assert!(excluded(".env") && excluded("apps/web/.env.local") && excluded("a/.hilo-tmp-1"));
        assert!(!excluded(".env.example") && !excluded("src/main.rs") && !excluded(".envrc"));
        assert!(runs_code(".claude/settings.json") && runs_code(".github/workflows/ci.yml") && !runs_code("src/a.ts"));
        assert_eq!(scripts_of(Some(br#"{"name":"x","scripts":{"dev":"vite"}}"#)).as_deref(), Some(r#"{"dev":"vite"}"#));
        assert!(has_secret(b"key = AKIAABCDEFGHIJKLMNOP") && !has_secret(b"AKIA is a prefix"));
        assert!(has_secret(b"AWS_ID=\"AKIAIOSFODNN7EXAMPLE\"\n"));
        assert!(!has_secret(b"data:font/woff2;base64,xxAKIAAgAAAJwApgACAAAAnACqyy")); // base64 blob
        assert!(!has_secret(b" AKIAowAAgAAAogCkluQPWACi ")); // lowercase: not an AWS id
        assert!(has_secret(b"-----BEGIN OPENSSH PRIVATE KEY-----"));
        for bad in ["a\\b", "f:s", ".git.", ".git ", "GIT~1", "nul", "Com1.txt", "x?", "a."] {
            assert!(!win_ok(bad), "{bad:?}");
        }
        for ok in ["a.txt", ".gitignore", "console.log", "com10", "nullish.ts"] {
            assert!(win_ok(ok), "{ok:?}");
        }
    }

    #[test]
    #[cfg(unix)] // symlinks and mode bits
    fn writes_refuse_symlinked_parents() {
        let base = std::env::temp_dir().join(format!("hilo-fs-{}", hex(&random::<4>())));
        let root = base.join("repo");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write(&root, "a/b/c.txt", Some(b"hi")).unwrap();
        assert_eq!(std::fs::read(root.join("a/b/c.txt")).unwrap(), b"hi");
        std::os::unix::fs::symlink(&outside, root.join("evil")).unwrap();
        assert!(write(&root, "evil/x.txt", Some(b"pwn")).is_err());
        assert!(!outside.join("x.txt").exists());
        std::os::unix::fs::symlink(outside.join("t"), root.join("link")).unwrap();
        write(&root, "link", Some(b"pwn")).unwrap(); // replaces the link, never writes through it
        assert!(!outside.join("t").exists());
        write(&root, "A/b/c.txt", Some(b"x")).unwrap_err(); // case twin of "a"
        std::fs::set_permissions(root.join("a/b/c.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        write(&root, "a/b/c.txt", Some(b"v2")).unwrap();
        assert_eq!(std::fs::metadata(root.join("a/b/c.txt")).unwrap().permissions().mode() & 0o777, 0o755);
        write(&root, "a/b/C.txt", None).unwrap(); // a delete of a case twin leaves this one alone
        assert_eq!(read(&root, "a/b/c.txt").unwrap().as_deref(), Some(&b"v2"[..]));
        assert_eq!(read(&root, "evil/x.txt").ok().flatten(), None);
        write(&root, "a/b/c.txt", None).unwrap();
        assert!(!root.join("a/b/c.txt").exists());
        assert_eq!(read(&root, "a/b/c.txt").unwrap(), None);
        // a FIFO where a file goes: refused, not a hang
        assert!(std::process::Command::new("mkfifo").arg(root.join("p")).status().unwrap().success());
        assert!(write(&root, "p", Some(b"x")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn links() {
        assert_eq!(parse_link(&link_payload("a/b")), Some("a/b"));
        assert_eq!(parse_link(b"hola"), None);
        for (r, t) in [("CLAUDE.md", "AGENTS.md"), ("a/b", "../docs/x.md"), ("l", "sub/dir"), ("a/l", ".")] {
            assert!(link_ok(r, t), "{r} {t}");
        }
        for (r, t) in [("l", "/etc/passwd"), ("a", "../../fuera"), ("a/l", ".."), ("l", "a/../../x"), ("l", "x/.GIT/hooks"), ("l", ".hilo/key"), ("l", "a\\b"), ("../l", "a")] {
            assert!(!link_ok(r, t), "{r} {t}");
        }
        let root = std::env::temp_dir().join(format!("hilo-ln-{}", hex(&random::<4>())));
        std::fs::create_dir_all(root.join("d")).unwrap();
        let st = write_link(&root, "x/l", "../d").unwrap().unwrap(); // nothing -> link
        assert_eq!(st, stamp(&std::fs::symlink_metadata(root.join("x/l")).unwrap()));
        write_link(&root, "x/l", "gone").unwrap(); // link -> link
        assert_eq!(read(&root, "x/l").unwrap(), Some(link_payload("gone")));
        write(&root, "x/l", Some(b"f")).unwrap(); // link -> file
        assert!(std::fs::symlink_metadata(root.join("x/l")).unwrap().is_file() && !root.join("x/gone").exists());
        write_link(&root, "x/l", "../d").unwrap(); // file -> link
        assert!(write(&root, "x/l/y", Some(b"pwn")).is_err() && !root.join("d/y").exists());
        assert!(write_link(&root, "d", "x").is_err()); // a directory stays
        write(&root, "x/l", None).unwrap();
        assert!(root.join("d").is_dir() && std::fs::read_dir(root.join("x")).unwrap().next().is_none());
        // a reader never sees nothing (nor an error) while file and link replace each other
        write(&root, "x/l", Some(b"f")).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..300 {
                    write_link(&root, "x/l", "../d").unwrap();
                    write(&root, "x/l", Some(b"f")).unwrap();
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            // bounded: a panicking writer must fail the test, not hang it
            for _ in 0..100_000 {
                let d = read(&root, "x/l").unwrap();
                assert!(d.as_deref() == Some(b"f") || d == Some(link_payload("../d")), "{d:?}");
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
            }
        });
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod symlink_tests;
