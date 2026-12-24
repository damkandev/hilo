//! The per-machine loop: watch worktrees, send changes, apply what the anchor orders,
//! keep commits, envs and leases in step, and answer the CLI, hooks and MCP over a Unix socket.
#![forbid(unsafe_code)]
use crate::anchor::{self, now_ms};
use crate::config::{self, Config};
use crate::crypto::{ct_eq, sha256, unhex};
use crate::fsops::{self, excluded, is_env_name, runs_code, scripts_of, valid_path, MAX_FILE};
use crate::git;
use crate::json::Json;
use crate::lease;
use crate::log;
use crate::net;
use crate::scan::{Changes, Scanner};
use crate::store::Kind;
use crate::sync::{hash_of, meta_hash, meta_payload, parse_meta, parse_ref, ref_hash, ref_payload, Data, Effect, Hash, Key, Op, Reject, Replica, META, NONE, REF};
use crate::vault::{self, Store};
use crate::watch::Watcher;
use crate::wire::{Msg, Rd, MAX_MSG, W};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

const TICK: Duration = Duration::from_millis(250);
const VERIFY: Duration = Duration::from_secs(30); // full walk even with a watcher (FSEvents can drop), one worktree at a time
const POLL: Duration = Duration::from_secs(1); // plan B without a watcher
const SAVE: Duration = Duration::from_secs(2);
const TIME_SYNC: Duration = Duration::from_secs(30);
const PRUNE: Duration = Duration::from_secs(3600);

/// Set by SIGTERM (a restart, an update, a shutdown): save and leave. Without it, what arrived since
/// the last save looks like an edit made on this machine when the daemon is back.
pub static STOP: AtomicBool = AtomicBool::new(false);

pub enum Ev {
    Up(Sender<Msg>),
    Down,
    Net(Msg),
    Fs(Option<Vec<PathBuf>>),
    Touched(PathBuf),
    Ipc(Vec<String>, Sender<(u8, String)>),
}

/// What the socket threads read without waiting for the main loop (hooks must stay < 5 ms).
pub struct Shared {
    pub name: String,
    pub leases: Mutex<lease::Table>,
    pub roots: RwLock<Vec<(PathBuf, String)>>,
    pub out: Mutex<Option<Sender<Msg>>>,
    pub notices: Mutex<HashMap<String, Vec<String>>>,
    pub authors: Mutex<HashMap<Key, String>>,
    /// messages for every session + how many each session has read
    pub broadcast: Mutex<(Vec<String>, HashMap<String, usize>)>,
}

impl Shared {
    /// (worktree id, relative path) for an absolute path inside a synced worktree.
    pub fn locate(&self, p: &Path) -> Option<(String, String)> {
        self.unit_of(p).filter(|u| !u.2.is_empty()).map(|(id, _, rel)| (id, rel))
    }
    /// (unit id, root, relative path) for a path inside a synced unit; `""` is the root itself.
    pub fn unit_of(&self, p: &Path) -> Option<(String, PathBuf, String)> {
        let abs = canonical_maybe_missing(p);
        let roots = self.roots.read().unwrap();
        let (root, id) = &roots[deepest(roots.iter().map(|r| r.0.as_path()), &abs)?];
        let rel = fsops::slash(abs.strip_prefix(root).ok()?)?;
        (rel.is_empty() || valid_path(&rel)).then(|| (id.clone(), root.clone(), rel))
    }
    pub fn send(&self, m: Msg) {
        if let Some(o) = self.out.lock().unwrap().as_ref() {
            let _ = o.send(m);
        }
    }
    pub fn notices_for(&self, session: &str) -> Vec<String> {
        let mut v = self.notices.lock().unwrap().remove(session).unwrap_or_default();
        let mut b = self.broadcast.lock().unwrap();
        let (msgs, seen) = &mut *b;
        // a session first seen now starts at the end: older broadcasts (holds since approved) are history
        let n = seen.entry(session.to_string()).or_insert(msgs.len());
        v.extend(msgs[*n..].iter().cloned());
        *n = msgs.len();
        v
    }
    fn notify_session(&self, session: Option<String>, msg: String) {
        match session {
            Some(s) => self.notices.lock().unwrap().entry(s).or_default().push(msg),
            None => self.broadcast.lock().unwrap().0.push(msg),
        }
    }
}

/// Index of the longest root holding `p` (a unit may sit inside another's folder).
fn deepest<'a>(roots: impl Iterator<Item = &'a Path>, p: &Path) -> Option<usize> {
    roots.enumerate().filter(|(_, r)| p.starts_with(r)).max_by_key(|(_, r)| r.as_os_str().len()).map(|(i, _)| i)
}

/// Canonical path even if the file itself doesn't exist yet.
pub fn canonical_maybe_missing(p: &Path) -> PathBuf {
    if let Ok(c) = fsops::canonical(p) {
        return c;
    }
    match (p.parent(), p.file_name()) {
        (Some(d), Some(f)) => canonical_maybe_missing(d).join(f),
        _ => p.to_path_buf(),
    }
}

struct Repo {
    root: PathBuf,
    id: String,
    common: PathBuf,
    name: String,
    wt_stamp: Option<Option<SystemTime>>,
    label: Option<String>, // the linked folder it lives in, if any
}

/// A linked folder: every repo directly inside it syncs, new ones included.
/// Machines match folders by label (the folder's name, lowercased).
pub fn folder_label(p: &Path) -> String {
    p.file_name().map_or(String::new(), |n| n.to_string_lossy().to_lowercase())
}

/// What `hilo add` makes of `path` when it would be a drive, and its label: `mode` "drive" forces
/// it, "auto" picks it for a folder with files in it, no repos directly inside, and not a repo
/// itself (an empty folder stays a folder that receives repos).
pub fn drive_label(path: &Path, mode: &str, label: &str) -> Option<String> {
    let top = git::toplevel(path).and_then(|t| fsops::canonical(t).ok()).is_some_and(|t| t == path);
    let files = std::fs::read_dir(path).into_iter().flatten().flatten().any(|e| !e.file_name().to_string_lossy().starts_with('.'));
    let auto = mode == "auto" && !top && files && crate::repos_in(path).is_empty();
    (mode == "drive" || auto).then(|| if label.is_empty() { folder_label(path) } else { label.to_string() })
}

/// Why `path`, added as a `kind` ("drive", "folder" or "repo"), would nest with a drive, or a drive
/// with a linked folder or repo. A repo may sit inside a drive: the drive skips it.
pub fn nests(cfg: &Config, path: &Path, kind: &str) -> Option<String> {
    let mut roots: Vec<(&str, PathBuf)> = vec![];
    for k in ["folder", "repo"] {
        roots.extend(cfg.all(k).into_iter().map(|p| (k, PathBuf::from(p))));
    }
    roots.extend(cfg.drives().into_iter().map(|d| ("drive", d.1)));
    roots.into_iter().filter(|(k, _)| kind == "drive" || *k == "drive").find_map(|(k, r)| {
        let r = fsops::canonical(&r).unwrap_or(r);
        let (p, rr) = (crate::tui::tilde(path), crate::tui::tilde(&r));
        if path.starts_with(&r) && !(kind == "repo" && k == "drive" && path != r) {
            Some(format!("{p} is inside the {k} {rr}; synced folders don't nest"))
        } else if r.starts_with(path) && !(kind == "drive" && k == "repo" && path != r) {
            Some(format!("{p} holds the {k} {rr}; synced folders don't nest"))
        } else {
            None
        }
    })
}

/// A drive must not hold hilo's own folder (its keys and history) nor sit inside it.
pub fn holds_home(path: &Path) -> Option<String> {
    let home = canonical_maybe_missing(&config::home());
    (path.starts_with(&home) || home.starts_with(path))
        .then(|| format!("{} and hilo's own folder {} overlap: hilo's keys and history never sync. Pick another folder (--folder DIR)", crate::tui::tilde(path), crate::tui::tilde(&home)))
}

/// Checks and records `drive = <label> <path>` (`path` canonical). Ok(false): it was already there.
pub fn register_drive(cfg: &mut Config, path: &Path, label: &str) -> Result<bool, String> {
    let drives = cfg.drives();
    if drives.iter().any(|(l, p)| l == label && p == path) {
        return Ok(false);
    }
    if !crate::sync::safe_name(label) || label.contains(char::is_whitespace) {
        return Err(format!("\"{label}\" can't be a drive label; pick one with --as LABEL"));
    }
    if drives.iter().any(|d| d.0 == label) {
        return Err(format!("another drive is already called \"{label}\"; pick another with --as LABEL"));
    }
    if let Some(t) = git::toplevel(path) {
        return Err(format!("{} is inside the git repo {}; add the repo instead", crate::tui::tilde(path), crate::tui::tilde(&t)));
    }
    if let Some(e) = holds_home(path).or_else(|| nests(cfg, path, "drive")) {
        return Err(e);
    }
    cfg.add("drive", &format!("{label} {}", path.display()));
    Ok(true)
}

struct GitWt {
    gitdir: PathBuf,
    common: PathBuf,
    repo: String,
    branch: Option<String>, // None = detached HEAD: not synced in v1
    refs: git::RefCache,
    later: Vec<String>, // paths to look at once git is done with the files
    waiting: Option<Instant>, // since when there are some
}

/// A unit of sync: a git worktree, or a drive (any folder, matched across machines by label).
enum Unit {
    Git(GitWt),
    Drive(String),
}

struct Wt {
    root: PathBuf,
    unit: Unit,
    scanner: Scanner,
}

impl Wt {
    fn id(&self) -> Option<String> {
        match &self.unit {
            Unit::Git(g) => g.branch.as_ref().map(|b| format!("{}:{b}", g.repo)),
            Unit::Drive(l) => Some(format!("drive:{l}")),
        }
    }
    fn git(&self) -> Option<&GitWt> {
        match &self.unit {
            Unit::Git(g) => Some(g),
            Unit::Drive(_) => None,
        }
    }
    /// Drives: is `path` inside a repo nested in the drive? (skipped here, so never written)
    fn in_nested_repo(&self, path: &str) -> bool {
        self.git().is_none() && path.match_indices('/').any(|(i, _)| std::fs::symlink_metadata(self.root.join(&path[..i]).join(".git")).is_ok())
    }
}

struct Held {
    wt: String,
    path: String,
    data: Data,
    origin: String,
    reason: String,
}

/// Recent contents by hash, so edits travel as deltas.
#[derive(Default)]
struct Cache {
    map: HashMap<Hash, Vec<u8>>,
    order: VecDeque<Hash>,
    size: usize,
}
impl Cache {
    const MAX: usize = 8 << 20;
    fn put(&mut self, h: Hash, d: &[u8]) {
        if d.len() > 1 << 20 || self.map.contains_key(&h) {
            return;
        }
        self.map.insert(h, d.to_vec());
        self.order.push_back(h);
        self.size += d.len();
        while self.size > Self::MAX {
            let Some(old) = self.order.pop_front() else { break };
            self.size -= self.map.remove(&old).map_or(0, |v| v.len());
        }
    }
}

struct D {
    sh: Arc<Shared>,
    r: Replica,
    repos: Vec<Repo>,
    folders: Vec<(PathBuf, String)>,
    last_folders: Instant,
    wts: Vec<Wt>,
    vaults: HashMap<String, Store>,
    store: crate::store::Store,
    vkeys: BTreeMap<u32, [u8; 32]>,
    held: Vec<Held>,
    cache: Cache,
    outstanding: HashMap<Key, u64>,
    needs_resync: HashSet<String>,
    whole: HashSet<String>, // branches left behind that nobody changed since: coming back needs no resync
    ref_sha: HashMap<String, String>,
    out: Option<Sender<Msg>>,
    caught: bool,
    offset: i64,
    lat: VecDeque<(u64, u64)>,
    peers: Vec<String>,
    readonly: Vec<String>,
    strict: bool,
    mirrors: Option<PathBuf>,
    mirror_on: bool,
    watcher: Option<Watcher>,
    fs_tx: Sender<Option<Vec<PathBuf>>>,
    role: String,
    anchor_addr: String,
    atx: Option<Sender<anchor::In>>,
    dirty: bool,
    rescan: bool,
    next_verify: usize, // the worktree the periodic check walked last
    warned: HashSet<String>,
    paused: Vec<Wt>, // drives whose folder is gone or another folder now: back when the same one is
    scope: Option<(config::Scope, bool)>, // from the anchor, when this sandbox joined with a scoped token (+ read-only)
    outside: HashMap<Key, Hash>,          // files changed here that the token may not sync: they stay here
    tmp: PathBuf,
}

/// The file at `rel`, or the payload of a symlink there (what the scanner syncs).
fn read_disk(root: &Path, rel: &str) -> Option<Vec<u8>> {
    fsops::read(root, rel).ok().flatten()
}

/// Why a remote change to `path` must wait for `hilo approve`, judged on the path alone.
fn code_hold(path: &str, disk: Option<&[u8]>, new: Option<&[u8]>) -> Option<&'static str> {
    if !runs_code(path) {
        return None;
    }
    // a link's effective content is its target's, which never goes through the scripts comparison
    if path.rsplit('/').next() == Some("package.json") && !new.is_some_and(|d| d.starts_with(&fsops::link_payload(""))) {
        return (scripts_of(disk) != scripts_of(new)).then_some("changes the scripts in package.json");
    }
    Some("this path runs code")
}

fn human(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1048576 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1048576.0),
    }
}

fn safe_dir(b: &str) -> String {
    b.replace('/', "__").chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect()
}

fn load_state() -> Replica {
    let bytes = std::fs::read(config::path("state")).unwrap_or_default();
    let mut r = Replica::default();
    let mut rd = Rd(&bytes);
    if let Some(seq) = rd.u64() {
        r.last_seq = seq;
        while let (Some(wt), Some(path), Some(h)) = (rd.str(), rd.str(), rd.hash()) {
            r.confirmed.insert((wt, path), h);
        }
    }
    r
}

fn load_held() -> Vec<Held> {
    let raw = std::fs::read(config::path("held")).unwrap_or_default();
    let mut r = Rd(&raw);
    let mut v = vec![];
    while let Some(h) = (|| Some(Held { wt: r.str()?, path: r.str()?, data: r.data()?, origin: r.str()?, reason: r.str()? }))() {
        v.push(h);
    }
    v
}

impl D {
    fn log_once(&mut self, key: String, msg: String) {
        if self.warned.insert(key) {
            log!("{msg}");
        }
    }

    fn wt_index(&self, id: &str) -> Option<usize> {
        self.wts.iter().position(|w| w.id().as_deref() == Some(id))
    }

    // ---------- linked folders ----------

    fn add_repo(&mut self, root: &Path, label: Option<String>) -> Option<usize> {
        let id = git::repo_id(root).ok()?;
        let common = git::common_dir(root).ok()?;
        if let Some(i) = self.repos.iter().position(|r| r.id == id) {
            return Some(i);
        }
        let name = root.file_name().map_or("repo".into(), |n| n.to_string_lossy().into_owned());
        log!("syncing repo {name} ({})", root.display());
        self.repos.push(Repo { root: root.into(), id, common, name, wt_stamp: None, label });
        let ri = self.repos.len() - 1;
        self.announce(ri);
        Some(ri)
    }

    /// Drives whose folder went away or was swapped stop syncing (remote changes for them wait in
    /// the anchor), so nothing is read as deleted and nothing is written where the folder was.
    fn pause_drives(&mut self) {
        let before = self.wts.len();
        for mut w in std::mem::take(&mut self.wts) {
            if w.git().is_some() || w.scanner.root_ok().is_ok() {
                self.wts.push(w);
                continue;
            }
            let _ = w.scanner.save_index();
            let id = w.id().unwrap_or_default();
            // unsent edits go; the stale index entries make them be read again on the way back
            for k in self.r.pending_keys().filter(|k| k.0 == id).cloned().collect::<Vec<_>>() {
                self.r.drop_pending(&k);
            }
            self.outstanding.retain(|k, _| k.0 != id);
            self.dirty = true; // the resume point may move
            self.paused.push(w);
        }
        if self.wts.len() != before {
            self.publish_roots();
            self.rebuild_watcher();
        }
        self.resume_drives();
    }

    /// Paused drives whose folder is back, the same one as before. They resync: they may have missed changes.
    fn resume_drives(&mut self) {
        let mut back = false;
        for w in std::mem::take(&mut self.paused) {
            let Unit::Drive(label) = &w.unit else { continue };
            let label = label.clone();
            match w.scanner.root_ok() {
                Ok(_) => {
                    log!("syncing drive {label} ({})", w.root.display());
                    self.warned.retain(|k| !k.starts_with(&format!("paused {label}\0")));
                    self.add_unit(w);
                    back = true;
                }
                Err(e) => {
                    self.log_once(format!("paused {label}\0{e}"), format!("drive {label} paused: {e}"));
                    self.paused.push(w);
                }
            }
        }
        if back {
            self.rebuild_watcher();
        }
    }

    /// Picks up new repos in linked folders (one level deep; they need a first commit).
    fn scan_folders(&mut self) {
        self.last_folders = Instant::now();
        self.pause_drives();
        // repos deleted from disk: stop watching them (their history stays on the anchor)
        let gone: Vec<String> = self.repos.iter().filter(|r| !r.root.join(".git").exists()).map(|r| r.id.clone()).collect();
        if !gone.is_empty() {
            for r in self.repos.iter().filter(|r| gone.contains(&r.id)) {
                log!("{} is gone; no longer syncing it here", r.root.display());
            }
            self.repos.retain(|r| !gone.contains(&r.id));
            self.warned.retain(|k| !k.starts_with("dup ")); // a second copy may take its place
            self.wts.retain(|w| w.git().is_none_or(|g| !gone.contains(&g.repo)));
            self.publish_roots();
            self.rebuild_watcher();
        }
        for (dir, label) in self.folders.clone() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                if self.repos.iter().any(|r| r.root == p) {
                    continue; // the usual case: no need to resolve links every 2 s
                }
                if !p.join(".git").is_dir() || e.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let Ok(p) = fsops::canonical(&p) else { continue };
                if self.repos.iter().any(|r| r.root == p) {
                    continue;
                }
                let g = p.join(".git");
                // the stamps: at the same path there may be another repo later
                let dup = format!("dup {} {:?} {:?}", p.display(), git::stamp_of(&g.join("HEAD")), git::stamp_of(&g.join("config")));
                if self.warned.contains(&dup) {
                    continue;
                }
                let unborn = !g.join("reftable").exists() && git::branch(&g).is_some_and(|b| !g.join("refs/heads").join(&b).exists() && git::read_ref(&g, &b).is_none());
                if unborn || git::repo_id(&p).is_err() {
                    self.log_once(format!("nocommit {}", p.display()), format!("{}: will sync after its first commit", p.display()));
                    continue;
                }
                if let Some(i) = self.add_repo(&p, Some(label.clone())).filter(|&i| self.repos[i].root != p) {
                    let other = self.repos[i].root.display().to_string();
                    self.log_once(dup, format!("{}: same repo as {other}, which is the one that syncs", p.display()));
                }
            }
        }
        self.discover(); // once for every repo added: each watcher rebuild costs
    }

    /// Tells the other machines about a repo in a linked folder, once.
    fn announce(&mut self, ri: usize) {
        if !self.caught {
            return; // after catch-up we know whether someone already announced it
        }
        let Some(label) = self.repos[ri].label.clone() else { return };
        let (root, name, id) = (self.repos[ri].root.clone(), self.repos[ri].name.clone(), self.repos[ri].id.clone());
        let key = (format!("repo:{id}"), META.to_string());
        // once anyone has announced a repo, nobody re-announces it (folder names may differ per machine)
        if self.r.expected(&key) != NONE || !crate::sync::safe_name(&name) {
            return;
        }
        let origin = git::origin_url(&root);
        let h = meta_hash(&label, &name, &origin);
        let branch = git::branch(&git::gitdir(&root).unwrap_or_default()).unwrap_or_else(|| "main".into());
        let bundle = git::bundle_all(&root, &self.tmp, 48 << 20);
        if let Some(op) = self.r.local(&key.0, META, h, Data::Full(meta_payload(&label, &name, &origin, &branch, bundle.as_deref()))) {
            log!("announcing {name} to the other machines");
            self.send_op(op);
        }
    }

    fn on_meta_op(&mut self, op: Op) {
        let id = op.wt.trim_start_matches("repo:").to_string();
        if self.repos.iter().any(|r| r.id == id) {
            let fx = self.r.applied(&op, op.new, Data::Omitted); // we have it: just agree
            debug_assert!(fx.is_empty());
            return;
        }
        let Some(Some(m)) = op.data.content().map(|c| c.and_then(parse_meta)) else { return self.bump(op.seq) };
        if op.new != meta_hash(&m.label, &m.name, &m.origin) {
            return self.bump(op.seq);
        }
        // same folder name, or this machine's only linked folder (e.g. ~/code here, ~/codigo there)
        let only = if self.folders.len() == 1 { self.folders.first() } else { None };
        let Some((dir, _)) = self.folders.iter().find(|f| f.1 == m.label).or(only).cloned() else {
            self.log_once(format!("nofolder {}", m.label), format!("{} has a linked folder \"{}\" this machine doesn't: `hilo add <folder>` to get its repos", op.origin, m.label));
            return self.bump(op.seq);
        };
        let target = dir.join(&m.name);
        if target.exists() {
            if git::repo_id(&target).ok().as_deref() == Some(&id) {
                let _ = self.r.applied(&op, op.new, Data::Omitted);
                let t = fsops::canonical(&target).unwrap_or(target);
                let label = folder_label(&dir);
                self.add_repo(&t, Some(label));
                self.discover();
            } else {
                self.log_once(format!("exists {}", target.display()), format!("not cloning {}: {} already exists and is something else", m.name, target.display()));
                self.bump(op.seq);
            }
            return;
        }
        match git::clone_into(&target, &m.branch, &m.origin, m.bundle.as_deref(), &self.tmp) {
            Ok(()) => {
                log!("cloned {} from {} into {}", m.name, op.origin, target.display());
                let _ = self.r.applied(&op, op.new, Data::Omitted);
                let t = fsops::canonical(&target).unwrap_or(target);
                self.add_repo(&t, Some(folder_label(&dir)));
                self.discover();
            }
            Err(e) => {
                log!("could not clone {}: {e}", m.name);
                self.bump(op.seq);
            }
        }
    }

    /// `hilo add <path>`: a folder of repos, one repo, or (`mode`, see `drive_label`) a drive.
    fn add_path(&mut self, p: &str, mode: &str, label: &str) -> (u8, String) {
        let Ok(path) = fsops::canonical(p) else { return (1, format!("{p}: no such folder")) };
        let mut cfg = Config::load();
        if let Some(label) = drive_label(&path, mode, label) {
            return match register_drive(&mut cfg, &path, &label) {
                Err(e) => (1, e),
                Ok(added) => {
                    let _ = cfg.save();
                    match self.paused.iter().position(|w| w.root == path) {
                        // added again: whatever folder is there now is the drive
                        Some(i) => self.paused[i].scanner.reset_root(),
                        None if added => self.paused.push(Wt { root: path.clone(), unit: Unit::Drive(label.clone()), scanner: Scanner::drive(&path, &label) }),
                        None => return (0, format!("{} is already the drive {label}", crate::tui::tilde(&path))),
                    }
                    self.resume_drives();
                    match self.wt_index(&format!("drive:{label}")) {
                        Some(wi) => (0, format!("drive {label}: syncing {} ({} files)", crate::tui::tilde(&path), self.wts[wi].scanner.files.len())),
                        None => (1, format!("drive {label}: added, but paused (see `hilo status`)")),
                    }
                }
            };
        }
        let top = git::toplevel(&path).is_some_and(|t| fsops::canonical(t).ok() == Some(path.clone()));
        if let Some(e) = nests(&cfg, &path, if top { "repo" } else { "folder" }) {
            return (1, e);
        }
        if top {
            if git::repo_id(&path).is_err() {
                return (1, "that repo needs at least one commit first".into());
            }
            cfg.add("repo", &path.to_string_lossy());
            let _ = cfg.save();
            let label = self.folders.iter().find(|f| path.parent() == Some(f.0.as_path())).map(|f| f.1.clone());
            self.add_repo(&path, label);
            self.discover();
            return (0, format!("syncing {}", crate::tui::tilde(&path)));
        }
        if self.folders.iter().any(|f| f.0 == path) {
            return (0, format!("{} is already linked", crate::tui::tilde(&path)));
        }
        let label = folder_label(&path);
        if self.folders.iter().any(|f| f.1 == label) {
            return (1, format!("another linked folder is already called \"{label}\""));
        }
        cfg.add("folder", &path.to_string_lossy());
        let _ = cfg.save();
        self.folders.push((path.clone(), label));
        self.scan_folders();
        self.send(Msg::Resync { wt: "repo:*".into() }); // repos the others already announced
        let n = self.repos.iter().filter(|r| r.root.parent() == Some(path.as_path())).count();
        let hint = if n == 0 { format!("; to sync its files instead: hilo add --drive {}", crate::tui::tilde(&path)) } else { String::new() };
        (0, format!("linked {} ({n} repos; new ones sync on their own{hint})", crate::tui::tilde(&path)))
    }

    fn publish_roots(&self) {
        *self.sh.roots.write().unwrap() = self.wts.iter().filter_map(|w| Some((w.root.clone(), w.id()?))).collect();
    }

    fn rebuild_watcher(&mut self) {
        let roots: Vec<PathBuf> = self.wts.iter().map(|w| w.root.clone()).collect();
        self.watcher = None; // drop the old stream first
        self.watcher = Watcher::new(&roots, self.fs_tx.clone());
        if self.watcher.is_none() {
            self.log_once("watcher".into(), "file watcher unavailable; polling every second".into());
        }
        self.rescan = true; // a new watcher has only the roots (inotify): a full scan adds the folders under them
    }

    /// Never persist or resume past a change we still have to fetch.
    fn safe_seq(&self) -> u64 {
        self.outstanding.values().map(|s| s.saturating_sub(1)).min().unwrap_or(u64::MAX).min(self.r.last_seq)
    }

    fn save(&mut self) {
        for wt in &mut self.wts {
            let _ = wt.scanner.save_index();
            wt.scanner.rest();
        }
        self.store.flush_later();
        if !self.dirty {
            return;
        }
        let mut w = W::default();
        w.u64(self.safe_seq());
        for ((wt, path), h) in &self.r.confirmed {
            w.str(wt).str(path).hash(h);
        }
        let mut h = W::default();
        for x in &self.held {
            h.str(&x.wt).str(&x.path).data(&x.data).str(&x.origin).str(&x.reason);
        }
        match config::write_private("state", &w.0).and_then(|_| config::write_private("held", &h.0)) {
            Ok(()) => self.dirty = false,
            Err(e) => log!("cannot save state: {e}"), // still dirty: tried again next time
        }
    }

    // ---------- outgoing ----------

    fn send(&self, m: Msg) {
        if let Some(o) = &self.out {
            let _ = o.send(m);
        }
    }

    /// A sandbox with a scoped token only sends what the anchor would take (the anchor drops the rest
    /// without a word, so it would wait here forever).
    fn may_send(&self, wt: &str, path: &str) -> bool {
        self.scope.as_ref().is_none_or(|(s, _)| config::may_write(s, wt, path))
    }

    /// A file the token may not sync: it stays here, and whoever wrote it hears so once per version.
    fn keep_here(&mut self, key: Key, h: Hash) {
        if self.outside.insert(key.clone(), h) == Some(h) {
            return;
        }
        let Some((s, _)) = &self.scope else { return };
        let msg = format!("{} is outside what this sandbox's token may sync ({s}): it stays on this machine only", key.1);
        self.log_once(format!("outside {}\0{}", key.0, key.1), msg.clone());
        let author = self.sh.authors.lock().unwrap().get(&key).cloned();
        self.sh.notify_session(author, format!("hilo: {msg}"));
    }

    /// The anchor said what this sandbox may sync: what waits to be sent outside it never will be.
    fn on_scope(&mut self, s: config::Scope, ro: bool) {
        log!("this sandbox's token syncs {s}{}", if ro { ", read-only" } else { "" });
        self.scope = Some((s, ro));
        let keys: Vec<Key> = self.r.pending_keys().filter(|k| !self.may_send(&k.0, &k.1)).cloned().collect();
        for k in keys {
            let h = self.r.expected(&k);
            self.r.drop_pending(&k);
            if k.1 != REF && self.wt_index(&k.0).is_some() {
                self.keep_here(k, h);
            } else {
                log!("not sending {} {:?}: outside what this sandbox's token may sync", k.0, k.1);
            }
        }
        self.dirty = true;
    }

    fn send_op(&mut self, mut op: Op) {
        if !self.may_send(&op.wt, &op.path) {
            // a branch move, .env value or repo announcement outside the scope (files never get here)
            self.r.drop_pending(&(op.wt.clone(), op.path.clone()));
            return self.log_once(format!("outside {}\0{}", op.wt, op.path), format!("not sending {} {:?}: outside what this sandbox's token may sync", op.wt, op.path));
        }
        if let Some(Some(d)) = op.data.content() {
            let mut delta = None;
            if self.caught && op.path != REF && !op.wt.starts_with("vault:") && d.len() > 4096 {
                // the cache holds files up to 1 MB; bigger bases come from the history
                delta = match self.cache.map.get(&op.base) {
                    Some(base) => Some(Data::delta(base, d)),
                    None => self.store.get(&op.base).ok().flatten().map(|base| Data::delta(&base, d)),
                }
                .filter(|x| matches!(x, Data::Delta(p) if p.len() < d.len() / 2));
            }
            self.cache.put(op.new, d); // after reading the base: putting can evict it
            if let Some(x) = delta {
                op.data = x;
            }
        }
        if !self.caught {
            return; // stays pending; resent after catch-up
        }
        op.t_event = (now_ms() as i64 + self.offset) as u64;
        self.send(Msg::Op(op));
    }

    fn local_changes(&mut self, wi: usize, ch: Changes) {
        let Some(id) = self.wts[wi].id() else { return };
        for (path, data) in ch.files {
            if self.held.iter().any(|h| h.wt == id && h.path == path) {
                continue; // waiting for approval: don't overwrite it from here
            }
            let h = hash_of(data.as_deref());
            let key = (id.clone(), path.clone());
            if h == self.r.expected(&key) {
                self.outside.remove(&key);
                continue;
            }
            // a restore was already recorded with this content
            if self.store.history(&id, &path).first().map(|e| e.hash) != Some(h) {
                if let Err(e) = self.store.put(&id, &path, data.as_deref(), Kind::Local, &self.sh.name) {
                    self.log_once(format!("store {e}"), format!("history: cannot keep {path}: {e}"));
                }
            }
            if !self.may_send(&id, &path) {
                self.keep_here(key, h);
                continue;
            }
            if let Some(op) = self.r.local(&id, &path, h, Data::from_opt(data)) {
                self.send_op(op);
            }
        }
        for (rel, data, ignored) in ch.env {
            self.on_env(wi, &rel, data, ignored);
        }
        if let Some(w) = &mut self.watcher {
            let root = self.wts[wi].root.clone();
            let dirs: Vec<PathBuf> = ch.dirs.iter().map(|d| root.join(d)).collect();
            let fresh = w.add_dirs(&dirs.iter().map(PathBuf::as_path).collect::<Vec<_>>());
            // inotify race: files created before the watch existed. Look at those dirs once more.
            let rels: Vec<String> = fresh.iter().filter_map(|p| fsops::slash(p.strip_prefix(&root).ok()?)).filter(|r| !r.is_empty()).collect();
            if !rels.is_empty() {
                self.scan_wt(wi, Some(&rels));
            }
        }
    }

    fn scan_wt(&mut self, wi: usize, rels: Option<&[String]>) {
        if self.wts[wi].id().is_none() {
            return;
        }
        if self.git_busy(wi) {
            return self.look_later(wi, rels.map_or(vec![String::new()], <[_]>::to_vec));
        }
        let mut ch = Changes::default();
        let res = match rels {
            None => self.wts[wi].scanner.scan(&mut ch),
            Some(r) => self.wts[wi].scanner.check(r, &mut ch),
        };
        if let Err(e) = res {
            let root = self.wts[wi].root.display().to_string();
            self.log_once(format!("scan {root}"), format!("scan {root}: {e}"));
        }
        if self.git_busy(wi) {
            // a checkout started meanwhile: what looks changed may be the other branch. As if never seen
            let id = self.wts[wi].id().unwrap_or_default();
            let mut again = ch.dirs;
            for (rel, h) in ch.files.into_iter().map(|(rel, _)| (rel.clone(), self.r.expected(&(id.clone(), rel)))) {
                self.wts[wi].scanner.note(&rel, (h != NONE).then(Default::default), h);
                again.push(rel);
            }
            for (rel, data, _) in ch.env {
                self.wts[wi].scanner.note(&rel, data.is_none().then(Default::default), NONE);
                again.push(rel);
            }
            return self.look_later(wi, again);
        }
        // what was found before the error is already marked seen: send it now or never
        self.local_changes(wi, ch);
    }

    /// Is git switching branches, committing or the like in this worktree? It changes the files first and
    /// HEAD last, so a file of the new branch would pass for a change (or a deletion) in the old one.
    fn git_busy(&mut self, wi: usize) -> bool {
        let Unit::Git(g) = &mut self.wts[wi].unit else { return false };
        let age = |f: &str| std::fs::metadata(g.gitdir.join(f)).and_then(|m| m.modified()).ok()?.elapsed().ok();
        // a lock left behind by a git that died doesn't count; between the index and HEAD there is a moment too
        // nor does an index that something rewrites all the time
        let waited = g.waiting.is_some_and(|t| t.elapsed() > Duration::from_secs(10));
        let working = !waited && (age("index.lock").is_some_and(|t| t < Duration::from_secs(10)) || age("index").is_some_and(|t| t < Duration::from_millis(100)));
        working || g.refs.branch(&g.gitdir) != g.branch
    }

    fn look_later(&mut self, wi: usize, rels: Vec<String>) {
        if let Unit::Git(g) = &mut self.wts[wi].unit {
            g.later.extend(rels);
            g.waiting.get_or_insert_with(Instant::now);
        }
    }

    fn full_scan(&mut self) {
        for wi in 0..self.wts.len() {
            self.scan_wt(wi, None);
        }
    }

    fn on_fs(&mut self, paths: Option<Vec<PathBuf>>) {
        let Some(paths) = paths else { return self.full_scan() };
        let mut by_wt: HashMap<usize, Vec<String>> = HashMap::new();
        for p in paths {
            let Some(wi) = deepest(self.wts.iter().map(|w| w.root.as_path()), &p) else { continue };
            let w = &self.wts[wi];
            let Some(rel) = p.strip_prefix(&w.root).ok().and_then(fsops::slash) else { continue };
            if rel.split('/').next().is_some_and(fsops::is_dotgit) {
                continue; // refs and HEAD are checked every tick
            }
            by_wt.entry(wi).or_default().push(rel);
        }
        for (wi, rels) in by_wt {
            self.scan_wt(wi, Some(&rels));
        }
    }

    // ---------- worktrees ----------

    fn discover(&mut self) {
        let mut changed = false;
        for ri in 0..self.repos.len() {
            let stamp = std::fs::metadata(self.repos[ri].common.join("worktrees")).and_then(|m| m.modified()).ok();
            if self.repos[ri].wt_stamp == Some(stamp) {
                continue;
            }
            self.repos[ri].wt_stamp = Some(stamp);
            let (root, id) = (self.repos[ri].root.clone(), self.repos[ri].id.clone());
            let Ok(list) = git::worktrees(&root) else { continue };
            let roots: Vec<PathBuf> = list.iter().filter_map(|(p, _)| fsops::canonical(p).ok()).collect();
            let before = self.wts.len();
            self.wts.retain(|w| w.git().is_none_or(|g| g.repo != id) || roots.contains(&w.root));
            changed |= before != self.wts.len();
            for r in roots {
                if !self.wts.iter().any(|w| w.root == r) {
                    self.add_wt(&r, &id);
                    changed = true;
                }
            }
        }
        if changed {
            self.publish_roots();
            self.rebuild_watcher();
        }
    }

    fn add_wt(&mut self, root: &Path, repo: &str) -> Option<usize> {
        let gitdir = git::gitdir(root).ok()?;
        let common = git::common_dir(root).ok()?;
        let branch = git::branch(&gitdir);
        log!("watching {} ({})", root.display(), branch.as_deref().unwrap_or("detached HEAD, paused"));
        Some(self.add_unit(Wt { root: root.into(), unit: Unit::Git(GitWt { gitdir, common, repo: repo.into(), branch, refs: git::RefCache::default(), later: vec![], waiting: None }), scanner: Scanner::new(root) }))
    }

    fn add_unit(&mut self, mut wt: Wt) -> usize {
        if let Some(id) = wt.id() {
            // index entries the replica doesn't agree with get re-read
            let stale: Vec<String> =
                wt.scanner.files.iter().filter(|(rel, (_, h))| self.r.confirmed.get(&(id.clone(), rel.to_string())) != Some(h)).map(|(r, _)| r.clone()).collect();
            stale.iter().for_each(|r| wt.scanner.forget(r));
            // a drive may have been paused or away: it always asks for what it missed
            if wt.git().is_none() || !self.r.confirmed.keys().any(|k| k.0 == id) {
                self.needs_resync.insert(id.clone());
            }
        }
        self.wts.push(wt);
        let wi = self.wts.len() - 1;
        self.publish_roots();
        self.materialize_all(wi);
        self.resync_pending();
        self.scan_wt(wi, None);
        wi
    }

    fn resync_pending(&mut self) {
        if !self.caught {
            return;
        }
        for wt in std::mem::take(&mut self.needs_resync) {
            self.send(Msg::Resync { wt });
        }
    }

    /// Branch switches, new commits, new repos in linked folders.
    fn tick(&mut self) {
        if self.last_folders.elapsed() >= Duration::from_secs(2) {
            self.scan_folders();
        }
        if self.caught {
            for ri in 0..self.repos.len() {
                self.announce(ri);
            }
        }
        self.discover();
        for wi in 0..self.wts.len() {
            let Unit::Git(g) = &mut self.wts[wi].unit else { continue };
            let b = g.refs.branch(&g.gitdir);
            if b != g.branch {
                log!("{}: branch is now {}", self.wts[wi].root.display(), b.as_deref().unwrap_or("detached (paused)"));
                let root = self.wts[wi].root.clone();
                let left = self.wts[wi].id().filter(|id| !self.needs_resync.contains(id));
                if let Unit::Git(g) = &mut self.wts[wi].unit {
                    (g.branch, g.later, g.waiting) = (b, vec![], None);
                }
                let mut scanner = Scanner::new(&root);
                self.whole.extend(left);
                let mut known = false;
                if let Some(id) = self.wts[wi].id() {
                    known = self.r.confirmed.keys().any(|k| k.0 == id);
                    // the saved index may be from before the last thing sent about a file: read it again
                    let stale = |rel: &String, h: &Hash| {
                        let k = (id.clone(), rel.clone());
                        self.r.confirmed.contains_key(&k) && self.r.expected(&k) != *h
                    };
                    let stale: Vec<String> = scanner.files.iter().filter(|(rel, (_, h))| stale(rel, h)).map(|(r, _)| r.clone()).collect();
                    stale.iter().for_each(|r| scanner.forget(r));
                    if !self.whole.contains(&id) {
                        self.needs_resync.insert(id);
                    }
                }
                self.wts[wi].scanner = scanner;
                self.publish_roots();
                self.resync_pending();
                if known {
                    // events from before this tick went to the old branch, or nowhere. A branch that is new here
                    // waits for what the others have, or files they deleted would come back as new
                    self.scan_wt(wi, None);
                }
                continue;
            }
            if self.git_busy(wi) {
                continue;
            }
            if let Unit::Git(g) = &mut self.wts[wi].unit {
                let later = std::mem::take(&mut g.later);
                if !later.is_empty() {
                    self.scan_wt(wi, Some(&later));
                }
            }
            if let Unit::Git(g) = &mut self.wts[wi].unit {
                g.waiting = g.waiting.filter(|_| !g.later.is_empty());
            }
            self.check_ref(wi);
        }
    }

    fn check_ref(&mut self, wi: usize) {
        let Some(g) = self.wts[wi].git() else { return };
        let (common, repo) = (g.common.clone(), g.repo.clone());
        let (Some(id), Some(branch)) = (self.wts[wi].id(), g.branch.clone()) else { return };
        if self.held.iter().any(|h| h.wt == id && h.path == REF) {
            return; // a branch move waits for approval: ours is not a new commit on top of it
        }
        let Unit::Git(g) = &mut self.wts[wi].unit else { return };
        let Some(tip) = g.refs.tip(&common, &branch) else { return };
        let h = ref_hash(&tip);
        if h == self.r.expected(&(id.clone(), REF.into())) {
            return;
        }
        // a commit never travels before its files
        self.scan_wt(wi, None);
        let root = self.wts[wi].root.clone();
        let old = self.ref_sha.get(&id).cloned();
        let exclude: Vec<String> = match &old {
            Some(o) => vec![o.clone()],
            None => self.wts.iter().filter(|w| w.git().is_some_and(|g| g.repo == repo)).filter_map(|w| self.ref_sha.get(&w.id()?).cloned()).collect(),
        };
        let bundle = match git::bundle(&root, &tip, &exclude, &self.tmp) {
            Ok(b) => b.filter(|b| b.len() < MAX_MSG - (1 << 20)),
            Err(e) => {
                log!("bundle for {branch}: {e}");
                None
            }
        };
        let forced = old.as_ref().is_some_and(|o| !git::is_ancestor(&root, o, &tip));
        if let Some(op) = self.r.local(&id, REF, h, Data::Full(ref_payload(&tip, forced, bundle.as_deref()))) {
            log!("{branch}: sending {} {}", &tip[..7], if forced { "(rewritten)" } else { "" });
            self.send_op(op);
        }
    }

    /// A branch another machine has and this one doesn't: create a worktree for it.
    fn mirror(&mut self, wt_id: &str, sha: &str, bundle: Option<&[u8]>) -> Option<usize> {
        if !self.mirror_on {
            return None;
        }
        let (repo_id, branch) = wt_id.split_once(':')?;
        let ri = self.repos.iter().position(|r| r.id == repo_id)?;
        // default: `<repo>.worktrees/` beside the repo; `mirrors = <dir>` puts them in <dir>/<repo>/
        let base = match &self.mirrors {
            Some(dir) => dir.join(safe_dir(&self.repos[ri].name)),
            None => self.repos[ri].root.parent()?.join(format!("{}.worktrees", self.repos[ri].name)),
        };
        if !git::valid_branch(branch) {
            self.log_once(format!("badbranch {branch}"), format!("not mirroring branch {branch:?}: invalid name"));
            return None;
        }
        let root = self.repos[ri].root.clone();
        let path = base.join(safe_dir(branch));
        if path.exists() {
            self.log_once(format!("mirror {}", path.display()), format!("not mirroring {branch}: {} already exists", path.display()));
            return None;
        }
        if !git::has_commit(&root, sha) {
            if let Some(b) = bundle {
                if let Err(e) = git::fetch_bundle(&root, b, &self.tmp) {
                    log!("mirror {branch}: {e}");
                }
            }
        }
        let made = std::fs::create_dir_all(path.parent()?).and_then(|_| git::worktree_add(&root, &path, branch, sha));
        if let Err(e) = made {
            self.log_once(format!("mirror {branch}"), format!("mirror {branch}: {e}"));
            return None;
        }
        log!("mirrored branch {branch} at {}", path.display());
        let canon = fsops::canonical(&path).ok()?;
        self.repos[ri].wt_stamp = None; // re-list worktrees next tick
        let wi = self.add_wt(&canon, repo_id)?;
        self.rebuild_watcher();
        Some(wi)
    }

    // ---------- incoming ----------

    /// A change to a branch that isn't checked out here: ours, now confirmed, or one to ask for on the way back.
    fn elsewhere(&mut self, op: &Op) {
        let k = (op.wt.clone(), op.path.clone());
        if self.r.is_waiting(&k, op.new) {
            self.r.applied(op, op.new, Data::Omitted);
        } else if self.r.confirmed.get(&k) != Some(&op.new) {
            self.whole.remove(&op.wt);
        }
        self.bump(op.seq);
    }

    fn bump(&mut self, seq: u64) {
        self.r.last_seq = self.r.last_seq.max(seq);
    }

    fn on_op(&mut self, op: Op) {
        self.dirty = true;
        if op.t_event > 0 && op.t_seq > 0 && op.origin != self.sh.name {
            let now = (now_ms() as i64 + self.offset) as u64;
            self.lat.push_back((op.t_seq.saturating_sub(op.t_event), now.saturating_sub(op.t_seq)));
            if self.lat.len() > 1000 {
                self.lat.pop_front();
            }
        }
        if op.wt.starts_with("repo:") {
            self.on_meta_op(op)
        } else if op.wt.starts_with("vault:") {
            self.on_vault_op(op)
        } else if op.path == REF {
            self.on_ref_op(op)
        } else {
            self.on_file_op(op)
        }
    }

    fn on_file_op(&mut self, mut op: Op) {
        let Some(wi) = self.wt_index(&op.wt) else { return self.elsewhere(&op) };
        if !valid_path(&op.path) || excluded(&op.path) {
            log!("refused remote change to {:?}", op.path);
            return self.bump(op.seq);
        }
        if self.wts[wi].in_nested_repo(&op.path) {
            self.log_once(format!("nested {}", op.path), format!("not writing {}: it is inside a git repo in the drive", op.path));
            return self.bump(op.seq);
        }
        let k = (op.wt.clone(), op.path.clone());
        let root = self.wts[wi].root.clone();
        let disk = read_disk(&root, &op.path);
        let dh = hash_of(disk.as_deref());
        let here = dh != NONE || self.wts[wi].scanner.files.contains_key(&op.path); // not a file this checkout never had
        if dh != op.new && here && self.r.confirmed.get(&k) == Some(&op.new) && self.wts[wi].git().is_some() {
            // the answer to a resync, and nothing new: what is on disk was changed here since
            self.bump(op.seq);
            return self.scan_wt(wi, Some(&[op.path]));
        }
        let mut rebuilt = false; // already checked against op.new
        if self.r.needs_content(&op, dh) && op.data.content().is_none() {
            let base = self.cache.map.get(&op.base).map(Vec::as_slice).or(disk.as_deref().filter(|_| dh == op.base));
            let full = base.and_then(|b| op.data.apply_delta(b)).filter(|d| sha256(d) == op.new);
            match full {
                Some(d) => (op.data, rebuilt) = (Data::Full(d), true),
                None => {
                    self.outstanding.insert(k.clone(), op.seq);
                    return self.send(Msg::NeedFull { wt: k.0, path: k.1 });
                }
            }
        }
        if let Some(c) = op.data.content() {
            if (!rebuilt && hash_of(c) != op.new) || c.map_or(0, |d| d.len() as u64) > MAX_FILE {
                log!("refused remote change to {:?}: bad content", op.path);
                return self.bump(op.seq);
            }
            if let Some(d) = c {
                self.cache.put(op.new, d);
            }
        }
        self.outstanding.remove(&k);
        let before = self.r.confirmed.get(&k).copied();
        let fx = self.r.applied(&op, dh, Data::from_opt(disk));
        if !self.apply_file(wi, &op.path, fx, &op.origin, false) {
            self.unconfirm(k, before);
        }
    }

    /// A version this machine could not apply is not what it has: confirmed goes back, so the file
    /// is neither trusted as up to date nor sent as a fresh edit on top of a version it never had.
    fn unconfirm(&mut self, k: Key, before: Option<Hash>) {
        match before {
            Some(h) => self.r.confirmed.insert(k, h),
            None => self.r.confirmed.remove(&k),
        };
    }

    fn hold_reason(&self, wi: usize, path: &str, origin: &str, new: Option<&[u8]>) -> Option<String> {
        let id = self.wts[wi].id()?;
        if self.held.iter().any(|h| h.wt == id && h.path == path) {
            return Some("a newer version of a change already waiting".into());
        }
        if !origin.is_empty() && self.readonly.iter().any(|r| r == origin) {
            return Some(format!("{origin} is trusted read-only"));
        }
        // reading the disk only matters for package.json
        let disk = if path.rsplit('/').next() == Some("package.json") { read_disk(&self.wts[wi].root, path) } else { None };
        code_hold(path, disk.as_deref(), new).map(String::from)
    }

    fn hold(&mut self, wt: String, path: String, data: Data, origin: &str, reason: String) {
        self.held.retain(|h| !(h.wt == wt && h.path == path));
        let msg = format!(
            "hilo: a change to {path} from {} is waiting for approval ({reason}). Ask the human to run `hilo approve`.",
            if origin.is_empty() { "another machine" } else { origin }
        );
        log!("{msg}");
        crate::notify(&format!("{path}: change waiting for `hilo approve`"));
        self.sh.notify_session(None, msg);
        self.held.push(Held { wt, path, data, origin: origin.into(), reason });
        self.dirty = true;
    }

    /// False if something could not be done (the file is left alone).
    fn apply_file(&mut self, wi: usize, path: &str, fx: Vec<Effect>, origin: &str, approved: bool) -> bool {
        if self.wts[wi].git().is_none() && self.wts[wi].scanner.root_ok().is_err() {
            return false; // the drive's folder is gone: it gets paused and resyncs on its way back
        }
        let root = self.wts[wi].root.clone();
        let branch = self.wts[wi].git().map(|g| g.branch.clone().unwrap_or_else(|| "detached".into())); // None = a drive
        let id = self.wts[wi].id().unwrap_or_default();
        for e in fx {
            match e {
                Effect::Save(d) => {
                    let Some(c) = d.content() else { continue };
                    if c.is_none() && branch.is_none() {
                        continue; // a drive's deletion lost: the file just comes back, nothing to keep
                    }
                    if let Err(e) = self.store.put(&id, path, c, Kind::Conflict, &self.sh.name) {
                        log!("conflict on {path}: could not keep this machine's version in history ({e}); leaving the file alone");
                        return false;
                    }
                    // a drive keeps it in the history only; a repo also on a conflict branch
                    let (kept, how) = match &branch {
                        None => ("in hilo's history".to_string(), format!("`hilo log {path}`, `hilo restore {path} --conflict`")),
                        Some(_) if git::in_head(&root, path, c) => continue, // already in a commit: nothing to lose
                        Some(branch) => match git::save_conflict(&root, branch, path, c, &self.tmp) {
                            Ok(b) => (format!("on branch {b}"), format!("`git show {b}:{path}`")),
                            Err(e) => {
                                // never overwrite what we could not save
                                log!("conflict on {path}: could not save this machine's version ({e}); leaving the file alone");
                                return false;
                            }
                        },
                    };
                    let who = if origin.is_empty() { "another machine" } else { origin };
                    let author = self.sh.authors.lock().unwrap().get(&(id.clone(), path.into())).cloned();
                    if self.scope.as_ref().is_some_and(|s| s.1) {
                        // nobody won: the anchor turns down every write from a read-only sandbox
                        let msg = format!("this sandbox's token is read-only: your edit to {path} was reverted; your version is in `hilo log {path}`");
                        self.log_once(format!("ro {id}\0{path}"), msg.clone());
                        self.sh.notify_session(author, format!("hilo: {msg}"));
                        continue;
                    }
                    log!("conflict on {path}: {who} won; this machine's version is {kept}");
                    self.sh.notify_session(
                        author,
                        format!("hilo: while you were editing {path}, an agent on {who} saved it first. Your version is {kept} ({how}); the file now has theirs. Re-read it before editing again."),
                    );
                }
                Effect::Write(d) => {
                    let Some(c) = d.content() else { continue };
                    if !approved {
                        if let Some(reason) = self.hold_reason(wi, path, origin, c) {
                            self.hold(id.clone(), path.into(), d.clone(), origin, reason);
                            continue;
                        }
                    }
                    match self.store.keep_and_write(&root, &id, path, c, Kind::Remote, origin) {
                        Ok(st) => self.wts[wi].scanner.note(path, st, hash_of(c)),
                        Err(e) => {
                            log!("could not write {path}: {e}; leaving the file alone");
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn on_reject(&mut self, rej: Reject) {
        self.dirty = true;
        if rej.wt.starts_with("repo:") {
            let _ = self.r.rejected(&rej, rej.current, Data::Omitted);
            return;
        }
        if let Some(repo) = rej.wt.strip_prefix("vault:").map(str::to_string) {
            let Some((file, key)) = vault::split_path(&rej.path).map(|(a, b)| (a.to_string(), b.to_string())) else { return };
            if !self.repos.iter().any(|r| r.id == repo) {
                return;
            }
            let disk = self.vault(&repo).current(&file, &key).cloned();
            let fx = self.r.rejected(&rej, hash_of(disk.as_deref()), Data::from_opt(disk));
            return self.apply_vault(&repo, &file, &key, fx, &rej.origin, false);
        }
        let Some(wi) = self.wt_index(&rej.wt) else { return };
        if rej.path == REF {
            if self.wts[wi].git().is_none() {
                return;
            }
            if let Some(Some((sha, _, _))) = rej.data.content().map(|c| c.and_then(parse_ref)) {
                self.ref_sha.insert(rej.wt.clone(), sha);
            }
            let (dh, disk) = self.ref_disk(wi);
            let k = (rej.wt.clone(), REF.to_string());
            let before = self.r.confirmed.get(&k).copied();
            let fx = self.r.rejected(&rej, dh, disk);
            if !self.apply_ref(wi, fx, &rej.origin, false) {
                self.unconfirm(k, before);
            }
            return;
        }
        if !valid_path(&rej.path) || excluded(&rej.path) || hash_of(rej.data.content().flatten()) != rej.current || self.wts[wi].in_nested_repo(&rej.path) {
            return;
        }
        let disk = read_disk(&self.wts[wi].root, &rej.path);
        let k = (rej.wt.clone(), rej.path.clone());
        let before = self.r.confirmed.get(&k).copied();
        let fx = self.r.rejected(&rej, hash_of(disk.as_deref()), Data::from_opt(disk));
        if !self.apply_file(wi, &rej.path, fx, &rej.origin, false) {
            self.unconfirm(k, before);
        }
    }

    // ---------- commits ----------

    fn ref_disk(&self, wi: usize) -> (Hash, Data) {
        let w = &self.wts[wi];
        match w.git().and_then(|g| git::read_ref(&g.common, g.branch.as_ref()?)) {
            Some(t) => (ref_hash(&t), Data::Full(ref_payload(&t, false, None))),
            None => (NONE, Data::Absent),
        }
    }

    fn on_ref_op(&mut self, op: Op) {
        let Some(Some((sha, _, bundle))) = op.data.content().map(|c| c.and_then(parse_ref)) else { return self.bump(op.seq) };
        if op.new != ref_hash(&sha) {
            return self.bump(op.seq);
        }
        let wi = match self.wt_index(&op.wt) {
            Some(i) => i,
            None => match self.mirror(&op.wt, &sha, bundle.as_deref()) {
                Some(i) => i,
                None => return self.elsewhere(&op),
            },
        };
        if self.wts[wi].git().is_none() {
            return self.bump(op.seq); // drives have no branch
        }
        self.ref_sha.insert(op.wt.clone(), sha);
        let (dh, disk) = self.ref_disk(wi);
        let k = (op.wt.clone(), REF.to_string());
        let before = self.r.confirmed.get(&k).copied();
        if dh != op.new && before == Some(op.new) {
            return self.bump(op.seq); // the answer to a resync, and nothing new: the next tick sends the commit made here since
        }
        let fx = self.r.applied(&op, dh, disk);
        if !self.apply_ref(wi, fx, &op.origin, false) {
            // the branch stays where it was: sending it later as if on top of theirs would rewind everyone
            self.unconfirm(k, before);
        }
    }

    /// False if the branch could not be moved (it is left alone).
    fn apply_ref(&mut self, wi: usize, fx: Vec<Effect>, origin: &str, approved: bool) -> bool {
        let root = self.wts[wi].root.clone();
        let id = self.wts[wi].id().unwrap_or_default();
        let Some(g) = self.wts[wi].git() else { return true };
        let (branch, common) = (g.branch.clone().unwrap_or_default(), g.common.clone());
        for e in fx {
            let Some(Some((sha, _, bundle))) = (match &e {
                Effect::Save(d) | Effect::Write(d) => d.content().map(|c| c.and_then(parse_ref)),
            }) else {
                continue;
            };
            match e {
                Effect::Save(_) => {
                    let winner = self.ref_sha.get(&id).cloned().unwrap_or_default();
                    if git::is_ancestor(&root, &sha, &winner) {
                        continue; // nothing of ours is lost
                    }
                    match git::save_conflict_commit(&root, &branch, &sha) {
                        Ok(b) => log!("{branch}: another machine committed first; this machine's commit {} is on {b}", &sha[..7]),
                        Err(e) => {
                            log!("{branch}: could not keep commit {}: {e}; leaving the branch alone", &sha[..7]);
                            return false;
                        }
                    }
                }
                Effect::Write(d) => {
                    if !approved && !origin.is_empty() && self.readonly.iter().any(|r| r == origin) {
                        self.hold(id.clone(), REF.into(), d, origin, format!("{origin} is trusted read-only"));
                        continue;
                    }
                    if !git::has_commit(&root, &sha) {
                        if let Some(b) = &bundle {
                            if let Err(e) = git::fetch_bundle(&root, b, &self.tmp) {
                                log!("{branch}: {e}");
                            }
                        }
                    }
                    if !git::has_commit(&root, &sha) {
                        log!("{branch}: commit {} is missing here (try `git fetch`)", &sha[..7]);
                        return false;
                    }
                    if git::read_ref(&common, &branch).as_deref() != Some(&sha) {
                        match git::reset_mixed(&root, &sha) {
                            Ok(()) => log!("{branch} -> {}", &sha[..7]),
                            Err(e) => {
                                log!("{branch}: {e}");
                                return false;
                            }
                        }
                    }
                }
            }
        }
        true
    }

    // ---------- envs ----------

    fn vault(&mut self, repo: &str) -> &mut Store {
        self.vault_keys(repo).0
    }

    /// The vault and the keys that open it, borrowed at once.
    fn vault_keys(&mut self, repo: &str) -> (&mut Store, &BTreeMap<u32, [u8; 32]>) {
        (self.vaults.entry(repo.to_string()).or_insert_with(|| Store::load(repo)), &self.vkeys)
    }

    fn save_vault(&mut self, repo: &str) {
        if let Err(e) = self.vault(repo).save() {
            log!("cannot save vault: {e}");
        }
    }

    fn on_env(&mut self, wi: usize, rel: &str, data: Option<Vec<u8>>, ignored: bool) {
        let Some(repo) = self.wts[wi].git().map(|g| g.repo.clone()) else { return };
        let root_s = self.wts[wi].root.to_string_lossy().to_string();
        let mk = (root_s.clone(), rel.to_string());
        let Some(data) = data else {
            self.vault(&repo).materialized.remove(&mk);
            return;
        };
        if !ignored {
            if self.vault(&repo).materialized.remove(&mk) {
                let _ = fsops::write(&self.wts[wi].root, rel, None);
                log!("removed {rel} in {root_s}: git no longer ignores it, so it could end up in a commit");
                self.save_vault(&repo);
            } else {
                self.log_once(format!("envnotignored {root_s}/{rel}"), format!("not syncing {rel} in {root_s}: git does not ignore it"));
            }
            return;
        }
        let wanted: BTreeMap<String, String> = vault::parse(&String::from_utf8_lossy(&data)).into_iter().collect();
        let (st, keys) = self.vault_keys(&repo);
        let eff = st.effective(keys, rel, false);
        let mut changed = false;
        for (k, v) in &wanted {
            if eff.get(k) != Some(v) {
                changed |= self.set_key(&repo, rel, k, v).is_ok();
            }
        }
        for k in eff.keys().filter(|k| !wanted.contains_key(*k)) {
            changed |= self.unset_key(&repo, rel, k).is_ok();
        }
        if changed {
            self.materialize(&repo, rel, Some(wi));
        }
    }

    /// The caller saves the vault (`materialize` does).
    fn set_key(&mut self, repo: &str, file: &str, k: &str, v: &str) -> Result<(), String> {
        let (st, keys) = self.vault_keys(repo);
        if let Some((_, val)) = st.local.get_mut(&(file.to_string(), k.to_string())) {
            *val = v.to_string();
            return Ok(());
        }
        let ct = vault::seal(keys, repo, file, k, v.as_bytes()).ok_or("no vault key yet (is this machine paired?)")?;
        st.set_shared(file, k, Some(ct.clone()));
        if let Some(op) = self.r.local(&vault::wt_of(repo), &vault::key_path(file, k), sha256(&ct), Data::Full(ct)) {
            self.send_op(op);
        }
        Ok(())
    }

    fn unset_key(&mut self, repo: &str, file: &str, k: &str) -> Result<(), String> {
        let st = self.vault(repo);
        if st.local.remove(&(file.to_string(), k.to_string())).is_none() {
            st.set_shared(file, k, None);
            if let Some(op) = self.r.local(&vault::wt_of(repo), &vault::key_path(file, k), NONE, Data::Absent) {
                self.send_op(op);
            }
        }
        Ok(())
    }

    fn on_vault_op(&mut self, op: Op) {
        let Some(repo) = op.wt.strip_prefix("vault:").map(str::to_string) else { return };
        let Some((file, key)) = vault::split_path(&op.path).map(|(a, b)| (a.to_string(), b.to_string())) else { return self.bump(op.seq) };
        let ok = self.repos.iter().any(|r| r.id == repo)
            && valid_path(&file)
            && is_env_name(file.rsplit('/').next().unwrap_or(""))
            && vault::valid_key(&key)
            && op.data.content().is_some_and(|c| hash_of(c) == op.new);
        if !ok {
            return self.bump(op.seq);
        }
        let disk = self.vault(&repo).current(&file, &key).cloned();
        let fx = self.r.applied(&op, hash_of(disk.as_deref()), Data::from_opt(disk));
        self.apply_vault(&repo, &file, &key, fx, &op.origin, false);
    }

    fn apply_vault(&mut self, repo: &str, file: &str, key: &str, fx: Vec<Effect>, origin: &str, approved: bool) {
        for e in fx {
            match e {
                Effect::Save(d) => {
                    if let Some(Some(ct)) = d.content() {
                        let ct = ct.to_vec();
                        self.vault(repo).remember(file, key, Some(ct));
                        log!("vault: {origin} changed {key} first; this machine's value is in `hilo env history`");
                    }
                }
                Effect::Write(d) => {
                    if !approved && !origin.is_empty() && self.readonly.iter().any(|r| r == origin) {
                        self.hold(vault::wt_of(repo), vault::key_path(file, key), d, origin, format!("{origin} is trusted read-only"));
                        continue;
                    }
                    let Some(ct) = d.content().map(|c| c.map(<[u8]>::to_vec)) else { continue };
                    let (st, keys) = self.vault_keys(repo);
                    let prev = st.current(file, key).and_then(|c| vault::open(keys, repo, file, key, c)).filter(|p| !vault::is_mark(p));
                    let now_local = ct.as_ref().and_then(|c| vault::open(keys, repo, file, key, c)).is_some_and(|p| p == vault::LOCAL_MARK);
                    let lk = (file.to_string(), key.to_string());
                    if now_local && !st.local.contains_key(&lk) {
                        if let Some(p) = prev {
                            st.local.insert(lk, (false, String::from_utf8_lossy(&p).into_owned()));
                        }
                    }
                    st.set_shared(file, key, ct);
                }
            }
        }
        self.materialize(repo, file, None); // saves the vault
    }

    fn materialize_all(&mut self, wi: usize) {
        let Some(repo) = self.wts[wi].git().map(|g| g.repo.clone()) else { return };
        for f in self.vault(&repo).files() {
            self.materialize_one(&repo, &f, wi);
        }
        self.save_vault(&repo);
    }

    fn materialize(&mut self, repo: &str, file: &str, skip: Option<usize>) {
        for wi in 0..self.wts.len() {
            if self.wts[wi].git().is_some_and(|g| g.repo == repo) && Some(wi) != skip {
                self.materialize_one(repo, file, wi);
            }
        }
        self.save_vault(repo);
    }

    /// Writes `file` in worktree `wi` so it holds the effective values. Only where git ignores it.
    fn materialize_one(&mut self, repo: &str, file: &str, wi: usize) {
        if self.strict || self.wts[wi].git().is_none_or(|g| g.branch.is_none()) {
            return;
        }
        let (st, keys) = self.vault_keys(repo);
        let values = st.effective(keys, file, false);
        let root = self.wts[wi].root.clone();
        let p = root.join(file);
        if !p.parent().is_some_and(Path::is_dir) || (values.is_empty() && !p.exists()) {
            return;
        }
        match self.wts[wi].scanner.is_ignored(file) {
            Ok(true) => {}
            _ => {
                return self.log_once(format!("envnotignored {}/{file}", root.display()), format!("not writing {file} in {}: git does not ignore it", root.display()));
            }
        }
        let existing = std::fs::read_to_string(&p).unwrap_or_default();
        let text = vault::render(&existing, &values);
        if text == existing {
            return;
        }
        match fsops::write_mode(&root, file, Some(text.as_bytes()), 0o600) {
            Ok(st) => {
                self.wts[wi].scanner.note(file, st, sha256(text.as_bytes()));
                self.vault(repo).materialized.insert((root.to_string_lossy().into(), file.into()));
            }
            Err(e) => log!("could not write {file}: {e}"),
        }
    }

    // ---------- history ----------

    fn prune(&mut self) {
        let cfg = Config::load();
        let days = cfg.get("history_days").and_then(|v| v.parse().ok()).unwrap_or(30);
        let mb: u64 = cfg.get("history_max_mb").and_then(|v| v.parse().ok()).unwrap_or(5120);
        match self.store.prune(days, mb << 20) {
            Ok((0, 0)) => {}
            Ok((n, b)) => log!("history: pruned {n} old versions, freed {} MB", b >> 20),
            Err(e) => log!("history: prune failed: {e}"),
        }
    }

    /// (worktree index, unit id, path inside it) for a path from the CLI.
    fn locate(&self, p: &str) -> Option<(usize, String, String)> {
        // a symlink is its own file here, not its target: canonicalize only its folder
        let p = Path::new(p);
        let abs = match (p.parent(), p.file_name()) {
            (Some(d), Some(f)) if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) => canonical_maybe_missing(d).join(f),
            _ => canonical_maybe_missing(p),
        };
        let wi = deepest(self.wts.iter().map(|w| w.root.as_path()), &abs)?;
        let rel = fsops::slash(abs.strip_prefix(&self.wts[wi].root).ok()?)?;
        Some((wi, self.wts[wi].id()?, rel))
    }

    fn history_cmd(&mut self, a: &[&str]) -> Result<String, String> {
        let file = |d: &Self, p: &str| d.locate(p).filter(|x| valid_path(&x.2)).ok_or(format!("{p} is not a file in a synced folder"));
        // `--json` last: the same answer for the desktop app
        let (a, json) = match a {
            [rest @ .., "--json"] => (rest, true),
            _ => (a, false),
        };
        match a {
            ["log", p] => {
                let (_, id, rel) = file(self, p)?;
                let h = self.store.history(&id, &rel);
                if json {
                    let rows = h.iter().enumerate().map(|(i, e)| {
                        let size = if e.hash == NONE { Json::Null } else { self.store.size(&e.hash).map_or(Json::Null, |n| Json::n(n as i64)) };
                        Json::obj(vec![("n", Json::n(i as i64 + 1)), ("time", Json::n((e.t_ms / 1000) as i64)), ("kind", Json::s(e.kind.name())), ("origin", Json::s(&e.origin)), ("size", size)])
                    });
                    return Ok(Json::Arr(rows.collect()).to_string());
                }
                if h.is_empty() {
                    return Ok(format!("no history for {rel}"));
                }
                Ok(h.iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let size = if e.hash == NONE { "deleted".into() } else { self.store.size(&e.hash).map_or("-".into(), human) };
                        let who = if e.origin.is_empty() { "-" } else { &e.origin };
                        // a link version reads as its target; only small objects can be one
                        let link = (self.store.size(&e.hash).is_some_and(|n| n <= 14 + 4096))
                            .then(|| self.store.get(&e.hash).ok().flatten())
                            .flatten()
                            .and_then(|d| fsops::parse_link(&d).map(|t| format!("  -> {t}")))
                            .unwrap_or_default();
                        format!("{:>3}  {}  {:<8}  {who:<12}  {size:>9}  {}{link}", i + 1, crate::date(e.t_ms / 1000), e.kind.name(), &crate::crypto::hex(&e.hash)[..8])
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            ["restore", p, mode @ ..] => {
                let (wi, id, rel) = file(self, p)?;
                if self.held.iter().any(|h| h.wt == id && h.path == rel) {
                    return Err(format!("a change to {rel} is waiting for approval: run `hilo approve` (or `hilo approve --deny {rel}`) first"));
                }
                let root = self.wts[wi].root.clone();
                let disk = hash_of(read_disk(&root, &rel).as_deref());
                let h = self.store.history(&id, &rel);
                let e = match mode {
                    [] => h.iter().find(|e| e.hash != NONE && e.hash != disk).ok_or("no other version to restore")?,
                    ["--conflict"] => match h.iter().find(|e| e.kind == Kind::Conflict) {
                        Some(e) if e.hash == NONE => return Err("the version that lost was a deletion: nothing to bring back (`hilo log PATH`)".into()),
                        e => e.ok_or("no conflict on record for this file")?,
                    },
                    ["--at", n] => h.get(n.parse::<usize>().map_err(|_| "--at wants a line number from `hilo log`")?.wrapping_sub(1)).ok_or("no such version")?,
                    _ => return Err("usage: hilo restore PATH [--at N | --conflict]".into()),
                };
                if e.hash == NONE {
                    return Err("that version is a deletion; nothing to restore".into());
                }
                let (hash, when) = (e.hash, crate::date(e.t_ms / 1000));
                let data = self.store.get(&hash).ok().flatten().filter(|d| sha256(d) == hash).ok_or("that version is missing from the store")?;
                if hash == disk {
                    return Ok(format!("{rel} already has that version"));
                }
                self.store.keep_and_write(&root, &id, &rel, Some(&data), Kind::Restored, &self.sh.name).map_err(|e| format!("could not restore {rel}: {e}"))?;
                self.scan_wt(wi, Some(std::slice::from_ref(&rel))); // syncs as a new write
                Ok(format!("{rel}: restored the version from {when}"))
            }
            ["trash", dir, rest @ ..] => {
                let (wi, id, rel) = self.locate(dir).ok_or(format!("{dir} is not in a synced folder"))?;
                let prefix = if rest == ["--unit"] { "" } else { &rel };
                let root = self.wts[wi].root.clone();
                let gone = self.store.deleted(&id, prefix).into_iter().filter(|e| self.store.history(&id, &e.path).iter().any(|v| v.hash != NONE)).filter(|e| root.join(&e.path).symlink_metadata().is_err());
                if json {
                    let rows = gone.map(|e| Json::obj(vec![("time", Json::n((e.t_ms / 1000) as i64)), ("path", Json::s(&root.join(&e.path).to_string_lossy())), ("origin", Json::s(&e.origin))]));
                    return Ok(Json::Arr(rows.collect()).to_string());
                }
                let out: Vec<String> = gone.map(|e| format!("{}  {}  deleted by {}", crate::date(e.t_ms / 1000), e.path, if e.origin.is_empty() { "?" } else { &e.origin })).collect();
                Ok(if out.is_empty() { "nothing deleted here is in the history".into() } else { format!("{}\n\nhilo restore PATH brings one back", out.join("\n")) })
            }
            _ => Err("unknown request".into()),
        }
    }

    // ---------- the socket's slow path ----------

    fn wt_for_cwd(&self, cwd: &str) -> Option<usize> {
        deepest(self.wts.iter().map(|w| w.root.as_path()), &canonical_maybe_missing(Path::new(cwd)))
    }

    fn ipc(&mut self, a: Vec<String>) -> (u8, String) {
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        match a.as_slice() {
            ["status", "--json"] => (0, self.status_json().to_string()),
            ["status", rest @ ..] => (0, self.status(rest.contains(&"--latency"))),
            ["add", path] => self.add_path(path, "", ""),
            ["add", path, mode, label] => self.add_path(path, mode, label),
            ["progress"] => {
                let pending = self.r.pending_keys().count();
                (0, format!("pending={pending} caught={} repos={} worktrees={} online={}", self.caught as u8, self.repos.len(), self.wts.len(), self.peers.join(",")))
            }
            ["env", cwd, file, cmd, args @ ..] => match self.env_cmd(cwd, file, cmd, args) {
                Ok(s) => (0, s),
                Err(e) => (1, e),
            },
            ["approve", args @ ..] => self.approve(args),
            ["log" | "restore" | "trash", ..] => match self.history_cmd(&a) {
                Ok(s) => (0, s),
                Err(e) => (1, e),
            },
            ["trust", name, mode] => {
                let mut cfg = Config::load();
                let mut ro: Vec<String> = cfg.all("readonly").into_iter().map(str::to_string).filter(|n| n != name).collect();
                if *mode == "read-only" {
                    ro.push(name.to_string());
                }
                cfg.remove("readonly");
                for r in &ro {
                    cfg.add("readonly", r);
                }
                let _ = cfg.save();
                self.readonly = ro;
                (0, format!("{name}: {mode}"))
            }
            ["revoke", id] => {
                let gone = match config::revoke_cloud_token(id) {
                    Ok(Some(g)) => g,
                    Ok(None) => return (1, format!("no cloud token {id}")),
                    Err(e) => return (1, format!("revoke {id}: {e}")),
                };
                if let Some(atx) = &self.atx {
                    let _ = atx.send(anchor::In::Kick(gone.iter().map(|p| p.key).collect()));
                }
                (0, format!("token {id} revoked; {} cloud machine(s) cut off", gone.len()))
            }
            ["unpair", name] => {
                let Some(atx) = &self.atx else { return (1, "run this on the anchor".into()) };
                let (tx, rx) = channel();
                let _ = atx.send(anchor::In::Unpair(name.to_string(), tx));
                match rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(Ok(keys)) if keys.is_empty() => (0, format!("{name} unpaired. Vault key rotated.")),
                    Ok(Ok(keys)) => (0, format!("{name} unpaired. Vault key rotated.\nIt had seen these shared keys; rotate them at their source:\n  {}", keys.join("\n  "))),
                    Ok(Err(e)) => (1, e),
                    Err(_) => (1, "anchor did not answer".into()),
                }
            }
            _ => (1, "unknown request".into()),
        }
    }

    /// `hilo grep` / MCP `search`: the synced files of every unit under `dir` (or containing it),
    /// shown relative to `dir`. Ignored and untracked files are never searched.
    fn grep_files(&self, dir: &str) -> Vec<(PathBuf, String)> {
        let dir = canonical_maybe_missing(Path::new(dir));
        let mut files = vec![];
        for w in self.wts.iter().filter(|w| w.id().is_some()) {
            let prefix = match dir.strip_prefix(&w.root) {
                Ok(p) => fsops::slash(p).unwrap_or_else(|| p.to_string_lossy().into_owned()),
                Err(_) if w.root.starts_with(&dir) => String::new(),
                Err(_) => continue,
            };
            let under = format!("{prefix}/");
            let mut rels: Vec<&String> = w.scanner.files.keys().filter(|r| prefix.is_empty() || **r == prefix || r.starts_with(&under)).collect();
            rels.sort();
            for r in rels {
                let p = w.root.join(r);
                let shown = p.strip_prefix(&dir).ok().map(|s| s.to_string_lossy().into_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| r.clone());
                files.push((p, shown));
            }
        }
        files
    }

    /// `hilo status --json`, for the desktop app.
    fn status_json(&self) -> Json {
        let p = |p: &Path| Json::s(&p.to_string_lossy());
        let pending = |w: &Wt| Json::n(w.id().map_or(0, |id| self.r.pending_keys().filter(|k| k.0 == id).count()) as i64);
        let conn = if self.out.is_some() && self.caught { "in sync" } else if self.out.is_some() { "catching up" } else { "offline" };
        let mut drives: Vec<Json> = vec![];
        for w in &self.wts {
            if let Unit::Drive(l) = &w.unit {
                drives.push(Json::obj(vec![("path", p(&w.root)), ("label", Json::s(l)), ("files", Json::n(w.scanner.files.len() as i64)), ("pending", pending(w)), ("paused", Json::Null)]));
            }
        }
        for w in &self.paused {
            let why = w.scanner.root_ok().err().map_or("starting".into(), |e| e.to_string());
            let l = if let Unit::Drive(l) = &w.unit { l.as_str() } else { "" };
            drives.push(Json::obj(vec![("path", p(&w.root)), ("label", Json::s(l)), ("files", Json::n(0)), ("pending", Json::n(0)), ("paused", Json::s(&why))]));
        }
        let folders = self.folders.iter().map(|(f, _)| Json::obj(vec![("path", p(f)), ("repos", Json::n(self.repos.iter().filter(|r| r.root.parent() == Some(f.as_path())).count() as i64))]));
        let wts = self.wts.iter().filter_map(|w| Some(Json::obj(vec![("path", p(&w.root)), ("branch", w.git()?.branch.as_deref().map_or(Json::Null, Json::s)), ("pending", pending(w))])));
        let (versions, bytes) = self.store.totals();
        Json::obj(vec![
            ("machine", Json::s(&self.sh.name)),
            ("role", Json::s(&self.role)),
            ("anchor", Json::s(&self.anchor_addr)),
            ("connection", Json::s(if self.role == "anchor" { "in sync" } else { conn })),
            ("online", Json::Arr(self.peers.iter().map(|n| Json::s(n)).collect())),
            ("folders", Json::Arr(folders.collect())),
            ("drives", Json::Arr(drives)),
            ("worktrees", Json::Arr(wts.collect())),
            ("leases", Json::n(self.sh.leases.lock().unwrap().snapshot().len() as i64)),
            ("conflicts", Json::n(self.repos.iter().map(|r| git::conflict_branches(&r.root)).sum::<usize>() as i64)),
            ("drive_conflicts", Json::n(self.store.conflicts("drive:") as i64)),
            ("versions", Json::n(versions as i64)),
            ("history_bytes", Json::n(bytes as i64)),
            ("waiting_approval", Json::n(self.held.len() as i64)),
        ])
    }

    fn status(&self, latency: bool) -> String {
        let mut s = String::new();
        let conn = if self.out.is_some() && self.caught { "in sync" } else if self.out.is_some() { "catching up" } else { "offline" };
        s += &format!("machine   {} ({})\n", self.sh.name, self.role);
        if self.role == "member" {
            s += &format!("anchor    {} [{conn}]\n", self.anchor_addr);
        }
        s += &format!("online    {}\n", if self.peers.is_empty() { "-".into() } else { self.peers.join(", ") });
        for (f, _) in &self.folders {
            let n = self.repos.iter().filter(|r| r.root.parent() == Some(f.as_path())).count();
            s += &format!("folder    {} ({n} repos; new repos here sync on their own)\n", crate::tui::tilde(f));
        }
        if let Some((sc, ro)) = &self.scope {
            s += &format!("scope     {sc}{}\n", if *ro { ", read-only" } else { "" });
            if !self.outside.is_empty() {
                s += &format!("          {} files outside the scope, kept here only\n", self.outside.len());
            }
        }
        let waiting = |w: &Wt| match w.id().map_or(0, |id| self.r.pending_keys().filter(|k| k.0 == id).count()) {
            0 => String::new(),
            n => format!(" {n} changes waiting to send"),
        };
        for w in &self.wts {
            if let Unit::Drive(l) = &w.unit {
                s += &format!("drive     {} ({l}, {} files){}\n", crate::tui::tilde(&w.root), w.scanner.files.len(), waiting(w));
            }
        }
        for w in &self.paused {
            s += &format!("drive     {} (paused: {})\n", crate::tui::tilde(&w.root), w.scanner.root_ok().err().map_or("starting".into(), |e| e.to_string()));
        }
        s += "worktrees\n";
        for w in &self.wts {
            let Some(g) = w.git() else { continue };
            s += &format!("  {} [{}]{}\n", w.root.display(), g.branch.as_deref().unwrap_or("detached, paused"), waiting(w));
        }
        let leases = self.sh.leases.lock().unwrap().snapshot();
        s += &format!("leases    {}\n", leases.len());
        for l in leases {
            s += &format!("  {} — {} (session {}, {} s left)\n", l.path, l.machine, l.session.chars().take(4).collect::<String>(), l.ttl_ms / 1000);
        }
        let conflicts: usize = self.repos.iter().map(|r| git::conflict_branches(&r.root)).sum();
        s += &format!("conflicts {conflicts} saved branch(es) (git branch --list 'hilo/conflict/*')\n");
        if self.wts.iter().any(|w| w.git().is_none()) {
            s += &format!("          {} in drives, kept in the history (hilo log PATH)\n", self.store.conflicts("drive:"));
        }
        let (n, bytes) = self.store.totals();
        s += &format!("history   {n} versions, {:.1} MB (hilo log PATH)\n", bytes as f64 / 1048576.0);
        if self.store.broken() {
            s += "          the journal is damaged: changes from other machines are not written here (see the daemon log)\n";
        }
        s += &format!("approve   {} change(s) waiting{}\n", self.held.len(), if self.held.is_empty() { "" } else { " — run `hilo approve`" });
        if latency {
            let pct = |mut v: Vec<u64>, p: usize| {
                v.sort();
                v.get((v.len() * p / 100).min(v.len().saturating_sub(1))).copied().unwrap_or(0)
            };
            let a: Vec<u64> = self.lat.iter().map(|x| x.0).collect();
            let b: Vec<u64> = self.lat.iter().map(|x| x.1).collect();
            let t: Vec<u64> = self.lat.iter().map(|x| x.0 + x.1).collect();
            s += &format!("latency   {} samples (changes from other machines)\n", self.lat.len());
            s += &format!("  write → anchor   p50 {} ms  p95 {} ms\n", pct(a.clone(), 50), pct(a, 95));
            s += &format!("  anchor → here    p50 {} ms  p95 {} ms\n", pct(b.clone(), 50), pct(b, 95));
            s += &format!("  total            p50 {} ms  p95 {} ms\n", pct(t.clone(), 50), pct(t, 95));
        }
        s
    }

    fn env_cmd(&mut self, cwd: &str, file: &str, cmd: &str, args: &[&str]) -> Result<String, String> {
        let wi = self.wt_for_cwd(cwd).ok_or("not inside a synced worktree")?;
        let repo = self.wts[wi].git().ok_or("env files don't sync in a drive")?.repo.clone();
        let reldir = canonical_maybe_missing(Path::new(cwd)).strip_prefix(&self.wts[wi].root).ok().and_then(fsops::slash).unwrap_or_default();
        let file = if file.is_empty() { ".env".to_string() } else { file.to_string() };
        let file = if reldir.is_empty() || file.contains('/') { file } else { format!("{reldir}/{file}") };
        if !valid_path(&file) || !is_env_name(file.rsplit('/').next().unwrap_or("")) {
            return Err(format!("{file} is not an env file"));
        }
        // every request ends in `materialize`, which saves the vault once
        let res = match (cmd, args) {
            ("set", [k, v]) if vault::valid_key(k) => self.set_key(&repo, &file, k, v).map(|_| format!("{k} set in {file}")),
            ("unset", [k]) => self.unset_key(&repo, &file, k).map(|_| format!("{k} removed from {file}")),
            ("local" | "prod", [k]) => {
                let (st, keys) = self.vault_keys(&repo);
                let val = st.effective(keys, &file, true).get(*k).cloned().ok_or(format!("{k} is not set in {file}"))?;
                st.local.insert((file.clone(), k.to_string()), (cmd == "prod", val));
                if st.current(&file, k).is_some() {
                    let m = if cmd == "prod" { vault::PROD_MARK } else { vault::LOCAL_MARK };
                    let mark = vault::seal(keys, &repo, &file, k, m).ok_or("no vault key")?;
                    st.set_shared(&file, k, Some(mark.clone()));
                    if let Some(op) = self.r.local(&vault::wt_of(&repo), &vault::key_path(&file, k), sha256(&mark), Data::Full(mark)) {
                        self.send_op(op);
                    }
                }
                Ok(if cmd == "prod" {
                    format!("{k} now lives only on this machine and only reaches processes started with `hilo run`")
                } else {
                    format!("{k} is now local: each machine keeps its own value")
                })
            }
            ("ls", []) => {
                let (st, keys) = self.vault_keys(&repo);
                let mut out = String::new();
                for f in st.files() {
                    let mut ks: BTreeMap<String, &str> = BTreeMap::new();
                    for ((ff, k), v) in &st.shared {
                        if *ff == f && vault::open(keys, &repo, ff, k, v).is_some_and(|p| !vault::is_mark(&p)) {
                            ks.insert(k.clone(), "shared");
                        }
                    }
                    for ((ff, k), (prod, _)) in &st.local {
                        if *ff == f {
                            ks.insert(k.clone(), if *prod { "prod (this machine, hilo run only)" } else { "local (this machine)" });
                        }
                    }
                    out += &format!("{f}\n");
                    for (k, layer) in ks {
                        out += &format!("  {k:<32} {layer}\n");
                    }
                }
                Ok(if out.is_empty() { "no variables yet".into() } else { out })
            }
            ("history", rest) => {
                let st = self.vault(&repo);
                let out: Vec<String> = st
                    .history
                    .iter()
                    .rev()
                    .filter(|h| h.1 == file && rest.first().is_none_or(|k| h.2 == *k))
                    .map(|h| format!("{}  {}  previous value {}", h.0, h.2, if h.3.is_some() { "kept" } else { "(unset)" }))
                    .collect();
                Ok(if out.is_empty() { "no history".into() } else { out.join("\n") })
            }
            ("revert", [k, rest @ ..]) => {
                let n: usize = rest.first().and_then(|n| n.parse().ok()).unwrap_or(1).max(1);
                let (st, keys) = self.vault_keys(&repo);
                let ct = st.history.iter().rev().filter(|h| h.1 == file && h.2 == *k).filter_map(|h| h.3.clone()).nth(n - 1).ok_or("no such version")?;
                let pt = vault::open(keys, &repo, &file, k, &ct).ok_or("cannot open that version")?;
                let v = String::from_utf8_lossy(&pt).into_owned();
                self.set_key(&repo, &file, k, &v).map(|_| format!("{k} reverted"))
            }
            _ => Err("usage: hilo env set KEY=VALUE | unset KEY | local KEY | prod KEY | ls | history [KEY] | revert KEY [N]".into()),
        };
        self.materialize(&repo, &file, None);
        res
    }

    fn approve(&mut self, args: &[&str]) -> (u8, String) {
        if args.is_empty() {
            if self.held.is_empty() {
                return (0, "nothing waiting".into());
            }
            let mut s = String::new();
            for h in &self.held {
                let root = self.wt_index(&h.wt).map_or(h.wt.clone(), |i| self.wts[i].root.display().to_string());
                s += &format!("● {root}: {} from {} — {}\n", if h.path == REF { "branch move" } else { h.path.as_str() }, h.origin, h.reason);
                if let (Some(wi), Some(c)) = (self.wt_index(&h.wt), h.data.content()) {
                    if h.path != REF {
                        let tmp = self.tmp.join("approve.preview");
                        let _ = std::fs::write(&tmp, c.unwrap_or_default());
                        let cur = self.wts[wi].root.join(&h.path);
                        let cur = if cur.exists() { cur } else { PathBuf::from("/dev/null") };
                        s += &git::diff_files(&cur, &tmp);
                        let _ = std::fs::remove_file(tmp);
                    }
                }
            }
            s += "\nhilo approve --all | hilo approve PATH | hilo approve --deny PATH";
            return (0, s);
        }
        let (deny, targets): (bool, Vec<&str>) = match args {
            ["--deny", rest @ ..] => (true, rest.to_vec()),
            ["--all"] => (false, vec![]),
            rest => (false, rest.to_vec()),
        };
        let pick: Vec<Held> = {
            let (take, keep): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.held).into_iter().partition(|h| targets.is_empty() || targets.contains(&h.path.as_str()));
            self.held = keep;
            take
        };
        self.dirty = true;
        let (n, mut failed) = (pick.len(), 0);
        for h in pick {
            if deny {
                // keep ours: the next scan sends this machine's version
                if let Some(wi) = self.wt_index(&h.wt) {
                    self.wts[wi].scanner.forget(&h.path);
                    self.rescan = true;
                }
                continue;
            }
            if let Some(repo) = h.wt.strip_prefix("vault:").map(str::to_string) {
                if let Some((f, k)) = vault::split_path(&h.path).map(|(a, b)| (a.to_string(), b.to_string())) {
                    self.apply_vault(&repo, &f, &k, vec![Effect::Write(h.data)], &h.origin, true);
                }
            } else if let Some(wi) = self.wt_index(&h.wt) {
                let fx = vec![Effect::Write(h.data.clone())];
                let ok = if h.path == REF { self.apply_ref(wi, fx, &h.origin, true) } else { self.apply_file(wi, &h.path, fx, &h.origin, true) };
                if !ok {
                    // it keeps waiting: dropped, the next scan would send this machine's version over it
                    self.held.push(h);
                    failed += 1;
                }
            }
        }
        match failed {
            0 => (0, format!("{} {n} change(s)", if deny { "rejected" } else { "applied" })),
            _ => (1, format!("applied {} change(s); {failed} could not be applied and still wait (see the daemon log)", n - failed)),
        }
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Up(o) => {
                let _ = o.send(Msg::Hello { last_seq: self.safe_seq(), name: self.sh.name.clone() });
                *self.sh.out.lock().unwrap() = Some(o.clone());
                self.out = Some(o);
                self.caught = false;
                if self.role == "member" {
                    self.send(Msg::Time { t0: now_ms(), t1: 0 });
                }
            }
            Ev::Down => {
                self.out = None;
                *self.sh.out.lock().unwrap() = None;
                self.caught = false;
                self.peers.clear();
            }
            Ev::Net(Msg::CaughtUp) => {
                self.caught = true;
                for op in self.r.caught_up() {
                    self.send_op(op);
                }
                self.resync_pending();
                log!("in sync (seq {})", self.r.last_seq);
            }
            Ev::Net(Msg::Op(op)) => self.on_op(op),
            Ev::Net(Msg::Reject(r)) => self.on_reject(r),
            Ev::Net(Msg::Lease(l)) => self.sh.leases.lock().unwrap().apply(&l),
            Ev::Net(Msg::VaultKey { epoch, key }) => {
                if self.vkeys.get(&epoch) != Some(&key) {
                    if let Err(e) = vault::store_key(epoch, &key) {
                        log!("cannot store vault key: {e}");
                    }
                    self.vkeys = vault::keys();
                }
            }
            Ev::Net(Msg::Time { t0, t1 }) => {
                let t2 = now_ms();
                self.offset = t1 as i64 - ((t0 + t2) / 2) as i64;
            }
            Ev::Net(Msg::Peers(p)) => self.peers = p,
            Ev::Net(Msg::Scope { unit, prefix, ro }) => self.on_scope(config::Scope { unit, prefix }, ro),
            Ev::Net(_) => {}
            Ev::Fs(paths) => self.on_fs(paths),
            Ev::Touched(p) => {
                if let Some((wi, _, rel)) = p.to_str().and_then(|p| self.locate(p)) {
                    self.scan_wt(wi, Some(&[rel]));
                }
            }
            // the file list is cheap; reading the files happens off the main loop so syncing never waits on it
            Ev::Ipc(a, reply) if a.len() == 4 && a[0] == "grep" => {
                let files = self.grep_files(&a[2]);
                std::thread::spawn(move || reply.send((0, crate::grep::answer(&files, &a[1], a[3].contains('i')))));
            }
            Ev::Ipc(a, reply) => {
                let r = self.ipc(a);
                let _ = reply.send(r);
            }
        }
    }
}

/// Member side: keep a connection to the anchor alive.
fn connect_loop(addr: String, key: [u8; 32], anchor_key: [u8; 32], tx: Sender<Ev>) {
    let mut wait = Duration::from_secs(1);
    loop {
        let res = (|| -> io::Result<()> {
            let mut s: TcpStream = net::dial(&addr)?;
            s.set_nodelay(true)?;
            let (ctx, crx, remote) = net::initiate(&mut s, key, &net::ZERO_PSK)?;
            if !ct_eq(&remote, &anchor_key) {
                return Err(io::Error::other("anchor key changed; refusing"));
            }
            log!("connected to anchor {addr}");
            let (otx, orx) = channel();
            net::spawn_writer(s.try_clone()?, ctx, orx);
            let _ = tx.send(Ev::Up(otx));
            wait = Duration::from_secs(1); // connected: the next drop starts the backoff over
            let r = net::read_loop(&mut s, crx, |m| tx.send(Ev::Net(m)).is_ok());
            let _ = s.shutdown(std::net::Shutdown::Both);
            r
        })();
        let _ = tx.send(Ev::Down);
        match res {
            Err(e) => log!("anchor {addr}: {e}"),
            Ok(()) => return, // daemon is shutting down
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_secs(10));
    }
}

pub fn run() -> io::Result<()> {
    config::ensure_home()?; // before the key: a fresh HILO_HOME has no secrets/ yet
    let cfg = Config::load();
    let key = crate::secret::waiting_note(config::key)?;
    let name = config::name();
    let store = crate::store::Store::open()?; // before the socket: a second daemon stops here
    let sh = Arc::new(Shared {
        name: name.clone(),
        leases: Mutex::new(lease::Table::default()),
        roots: RwLock::new(vec![]),
        out: Mutex::new(None),
        notices: Mutex::new(HashMap::new()),
        authors: Mutex::new(HashMap::new()),
        broadcast: Mutex::new((vec![], HashMap::new())),
    });
    let (tx, rx) = channel::<Ev>();
    crate::ipc::serve(sh.clone(), tx.clone())?;

    let role = cfg.get("role").unwrap_or_default().to_string();
    let mut atx_keep = None;
    match role.as_str() {
        "anchor" => {
            let atx = anchor::start(cfg.get("bind").or(cfg.get("listen")).unwrap_or("127.0.0.1:7710"), key)?;
            // The local replica talks to the anchor in-process, through the same messages.
            let (otx, orx) = channel::<Msg>();
            let (ctx, crx) = channel::<Msg>();
            atx.send(anchor::In::Connect { id: 0, tx: ctx, key: crate::noise::public_key(&key), ip: String::new(), stream: None }).ok();
            let a2 = atx.clone();
            std::thread::spawn(move || orx.into_iter().all(|m| a2.send(anchor::In::Msg(0, m)).is_ok()));
            let t = tx.clone();
            std::thread::spawn(move || crx.into_iter().all(|m| t.send(Ev::Net(m)).is_ok()));
            tx.send(Ev::Up(otx)).ok();
            atx_keep = Some(atx);
        }
        "member" => {
            let addr = cfg.get("anchor").unwrap_or_default().to_string();
            let anchor_key: [u8; 32] = cfg
                .get("anchor_key")
                .and_then(unhex)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(|| io::Error::other("no anchor key: run `hilo join` again"))?;
            let t = tx.clone();
            std::thread::spawn(move || connect_loop(addr, key, anchor_key, t));
        }
        _ => return Err(io::Error::other("not set up: run `hilo init` or `hilo join`")),
    }

    let (fs_tx, fs_rx) = channel();
    let t = tx.clone();
    std::thread::spawn(move || fs_rx.into_iter().all(|e| t.send(Ev::Fs(e)).is_ok()));

    let folders: Vec<(PathBuf, String)> = cfg
        .all("folder")
        .into_iter()
        .filter_map(|f| fsops::canonical(f).ok())
        .map(|p| {
            let l = folder_label(&p);
            (p, l)
        })
        .collect();
    let mut repos: Vec<Repo> = vec![];
    for r in cfg.all("repo") {
        let root = fsops::canonical(r).unwrap_or_else(|_| PathBuf::from(r));
        match (git::repo_id(&root), git::common_dir(&root)) {
            (Ok(id), Ok(common)) if !repos.iter().any(|x| x.id == id) => {
                let name = root.file_name().map_or("repo".into(), |n| n.to_string_lossy().into_owned());
                let label = folders.iter().find(|f| root.parent() == Some(f.0.as_path())).map(|f| f.1.clone());
                repos.push(Repo { root, id, common, name, wt_stamp: None, label });
            }
            (Ok(_), Ok(_)) => {}
            (Err(e), _) | (_, Err(e)) => log!("skipping {r}: {e}"),
        }
    }
    let mirror_on = cfg.get("mirrors") != Some("off");
    let mirrors = cfg.get("mirrors").filter(|m| *m != "off").map(PathBuf::from);
    let mut d = D {
        sh,
        r: load_state(),
        repos,
        folders,
        last_folders: Instant::now(), // scan_folders runs below
        wts: vec![],
        vaults: HashMap::new(),
        store,
        vkeys: crate::secret::waiting_note(vault::keys),
        held: load_held(),
        cache: Cache::default(),
        outstanding: HashMap::new(),
        needs_resync: HashSet::new(),
        whole: HashSet::new(),
        ref_sha: HashMap::new(),
        out: None,
        caught: false,
        offset: 0,
        lat: VecDeque::new(),
        peers: vec![],
        readonly: cfg.all("readonly").into_iter().map(str::to_string).collect(),
        strict: cfg.get("env") == Some("strict"),
        mirrors,
        mirror_on,
        watcher: None,
        fs_tx,
        role: role.clone(),
        anchor_addr: cfg.get("anchor").unwrap_or_default().to_string(),
        atx: atx_keep,
        dirty: false,
        rescan: false,
        next_verify: 0,
        warned: HashSet::new(),
        paused: vec![],
        scope: None,
        outside: HashMap::new(),
        tmp: config::path("tmp"),
    };
    // confirmed branch tips: needed to build small bundles
    for ((wt, _), h) in d.r.confirmed.iter().filter(|(k, _)| k.1 == REF) {
        let Some((repo, b)) = wt.split_once(':') else { continue };
        let Some(sha) = d.repos.iter().find(|r| r.id == repo).and_then(|r| git::read_ref(&r.common, b)) else { continue };
        if ref_hash(&sha) == *h {
            d.ref_sha.insert(wt.clone(), sha);
        }
    }
    d.prune();
    for (label, p) in cfg.drives() {
        let root = fsops::canonical(&p).unwrap_or(p);
        match holds_home(&root) {
            Some(e) => log!("drive {label}: {e}; not syncing it"),
            None => d.paused.push(Wt { scanner: Scanner::drive(&root, &label), root, unit: Unit::Drive(label) }),
        }
    }
    d.resume_drives();
    d.scan_folders(); // and discover()
    if d.watcher.is_none() && !d.wts.is_empty() {
        d.rebuild_watcher(); // drives only: discover() had nothing to watch
    }

    #[cfg(unix)]
    crate::catch_stop();
    let (mut last_tick, mut last_full, mut last_save, mut last_time, mut last_prune) = (Instant::now(), Instant::now(), Instant::now(), Instant::now(), Instant::now());
    loop {
        match rx.recv_timeout(TICK.saturating_sub(last_tick.elapsed())) {
            Ok(ev) => {
                d.on_event(ev);
                // take whatever else is already queued before housekeeping
                while let Ok(ev) = rx.try_recv() {
                    d.on_event(ev);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        if last_tick.elapsed() >= TICK {
            last_tick = Instant::now();
            d.tick();
        }
        if d.rescan || (d.watcher.is_none() && last_full.elapsed() >= POLL) {
            (last_full, d.rescan) = (Instant::now(), false);
            d.full_scan();
        } else if d.watcher.is_some() && !d.wts.is_empty() && last_full.elapsed() >= VERIFY / d.wts.len() as u32 {
            last_full = Instant::now();
            d.next_verify = (d.next_verify + 1) % d.wts.len();
            d.scan_wt(d.next_verify, None);
        }
        if d.role == "member" && d.out.is_some() && last_time.elapsed() >= TIME_SYNC {
            last_time = Instant::now();
            d.send(Msg::Time { t0: now_ms(), t1: 0 });
        }
        if last_prune.elapsed() >= PRUNE {
            last_prune = Instant::now();
            d.prune();
        }
        let stop = STOP.load(Ordering::Relaxed);
        if stop || last_save.elapsed() >= SAVE {
            last_save = Instant::now();
            d.save();
        }
        if stop {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod symlink_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_hold_covers_links() {
        let pkg = Some(&br#"{"scripts":{"a":"b"}}"#[..]);
        assert_eq!(code_hold("x/package.json", pkg, pkg), None);
        assert_eq!(code_hold("package.json", pkg, Some(&fsops::link_payload("other.json"))), Some("this path runs code"));
        assert_eq!(code_hold("CLAUDE.md", None, Some(&fsops::link_payload("AGENTS.md"))), Some("this path runs code"));
        assert_eq!(code_hold(".github", None, None), Some("this path runs code"));
        assert_eq!(code_hold("a.txt", None, None), None);
    }
    #[test]
    fn new_session_skips_old_broadcasts() {
        let sh = Shared {
            name: String::new(),
            leases: Mutex::new(lease::Table::default()),
            roots: RwLock::new(vec![]),
            out: Mutex::new(None),
            notices: Mutex::new(HashMap::new()),
            authors: Mutex::new(HashMap::new()),
            broadcast: Mutex::new((vec![], HashMap::new())),
        };
        assert!(sh.notices_for("a").is_empty());
        sh.notify_session(None, "old hold".into());
        assert_eq!(sh.notices_for("a"), ["old hold"]); // a was around: it hears it, once
        assert!(sh.notices_for("a").is_empty());
        assert!(sh.notices_for("b").is_empty()); // b started later: not a fake block on its first edit
        sh.notify_session(None, "new hold".into());
        assert_eq!(sh.notices_for("b"), ["new hold"]);
    }

    #[test]
    fn drive_roots_never_nest() {
        let base = fsops::canonical(std::env::temp_dir()).unwrap().join(format!("hilo-ov-{}", crate::crypto::hex(&crate::crypto::random::<4>())));
        for d in ["code/app", "notes/sub", "docs/r", "solo", "My Stuff", "empty"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        std::fs::write(base.join("My Stuff/a.md"), "a").unwrap();
        let p = |d: &str| base.join(d);
        let mut cfg = Config::default();
        cfg.add("folder", &p("code").to_string_lossy());
        cfg.add("repo", &p("solo").to_string_lossy());
        cfg.add("repo", &p("docs/r").to_string_lossy());
        assert_eq!(register_drive(&mut cfg, &p("notes"), "notes"), Ok(true));
        assert_eq!(register_drive(&mut cfg, &p("notes"), "notes"), Ok(false)); // again: nothing to do
        for (path, label) in [("notes/sub", "sub"), ("code/app", "app"), ("code", "c2"), ("solo", "s"), ("docs/r/x", "x"), ("empty", "notes"), ("empty", ".x"), ("empty", "a b")] {
            std::fs::create_dir_all(p(path)).unwrap();
            assert!(register_drive(&mut cfg, &p(path), label).is_err(), "{path} as {label}");
        }
        assert!(register_drive(&mut cfg, &base, "all").is_err()); // around everything
        assert_eq!(register_drive(&mut cfg, &p("docs"), "docs"), Ok(true)); // a repo inside a drive is fine: the drive skips it
        assert_eq!(register_drive(&mut cfg, &p("My Stuff"), "stuff"), Ok(true));
        assert_eq!(cfg.drives().iter().map(|d| d.0.as_str()).collect::<Vec<_>>(), ["notes", "docs", "stuff"]);
        // the other way round
        assert!(nests(&cfg, &p("notes/sub"), "folder").is_some() && nests(&cfg, &base, "folder").is_some());
        assert!(nests(&cfg, &base, "repo").is_some() && nests(&cfg, &p("notes"), "repo").is_some());
        assert_eq!(nests(&cfg, &p("notes/sub"), "repo"), None); // `hilo add` a repo found inside a drive
        assert_eq!(nests(&cfg, &p("empty"), "folder"), None);
        // never around or inside hilo's own folder
        let home = canonical_maybe_missing(&config::home());
        assert!(holds_home(&home).is_some() && holds_home(home.parent().unwrap()).is_some() && holds_home(&home.join("x")).is_some());
        assert_eq!(holds_home(&p("empty")), None);
        // `hilo add` picks a drive only for a folder with files and without repos
        assert_eq!(drive_label(&p("empty"), "auto", ""), None); // empty: a folder that receives repos
        assert_eq!(drive_label(&p("empty"), "drive", ""), Some("empty".into()));
        assert_eq!(drive_label(&p("My Stuff"), "auto", "mine"), Some("mine".into()));
        assert_eq!(drive_label(&p("My Stuff"), "", ""), None);
        std::fs::create_dir_all(p("code/app/.git")).unwrap();
        assert_eq!(drive_label(&p("code"), "auto", ""), None);
        assert_eq!(drive_label(&p("code"), "drive", ""), Some("code".into()));
        std::fs::remove_dir_all(base).unwrap();
    }
}
