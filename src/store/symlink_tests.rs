//! Acceptance tests of s5-u3 for the version store: `keep_and_write` is the one door for what
//! arrives from the network and for `hilo restore`, so it is where a link record becomes a real
//! symlink (or is refused), and where a link on disk is kept before it is replaced or deleted.
//! Child module of `store` (sees its private items). Wire it from src/store.rs with:
//!     #[cfg(test)]
//!     mod symlink_tests;

use super::*;
use crate::crypto::random;

/// A store and a worktree under one temp dir, removed on drop (also when the test panics).
struct Fx {
    dir: PathBuf,
    root: PathBuf,
    s: Store,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const UNIT: &str = "drive:notes";

fn fx() -> Fx {
    let dir = std::env::temp_dir().join(format!("hilo-store-links-{}", hex(&random::<6>())));
    let root = dir.join("wt");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(root.join("dir")).unwrap();
    std::fs::write(root.join("a.txt"), b"one").unwrap();
    // a `git` child spawned by another test holds the lock between fork and exec: retry briefly
    for _ in 0..200 {
        match Store::open_at(dir.join("store")) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(5)),
            r => return Fx { dir, root, s: r.unwrap() },
        }
    }
    panic!("store stayed locked")
}

impl Fx {
    fn put(&mut self, path: &str, data: Option<&[u8]>, kind: Kind, origin: &str) -> io::Result<Option<Stamp>> {
        self.s.keep_and_write(&self.root, UNIT, path, data, kind, origin)
    }

    /// The history of `path`, newest first: (kind, content; None = a deletion).
    #[cfg(unix)]
    fn history(&self, path: &str) -> Vec<(Kind, Option<Vec<u8>>)> {
        self.s.history(UNIT, path).iter().map(|e| (e.kind, self.s.get(&e.hash).unwrap())).collect()
    }

    /// The target of the symlink at `path` (None: no symlink there).
    #[cfg(unix)]
    fn target(&self, path: &str) -> Option<String> {
        let p = self.root.join(path);
        std::fs::symlink_metadata(&p).ok().filter(|m| m.file_type().is_symlink())?;
        Some(std::fs::read_link(p).unwrap().to_str().unwrap().to_string())
    }

    /// Every name in the worktree, to see that a refused write left nothing behind.
    fn listing(&self) -> Vec<String> {
        fn walk(d: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                out.push(e.path().to_string_lossy().into_owned());
                if e.file_type().unwrap().is_dir() {
                    walk(&e.path(), out);
                }
            }
        }
        let mut v = vec![];
        walk(&self.root, &mut v);
        v.sort();
        v
    }

    #[cfg(unix)]
    fn ln(&self, target: &str, path: &str) {
        std::os::unix::fs::symlink(target, self.root.join(path)).unwrap();
    }

    #[cfg(unix)]
    fn lstamp(&self, path: &str) -> Stamp {
        fsops::stamp(&std::fs::symlink_metadata(self.root.join(path)).unwrap())
    }
}

fn payload(target: &str) -> Vec<u8> {
    fsops::link_payload(target)[..].to_vec()
}

/// Records that start like a link but must never be written at `x` or at `sub/x`: a target that
/// is not UTF-8, is absolute, or leaves the folder from either place.
fn bad_records() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("a target that is not UTF-8", [payload(""), b"caf\xe9-\xff".to_vec()].concat()),
        ("an absolute target", payload("/etc/passwd")),
        ("a target that leaves the folder", payload("../../outside.txt")),
        ("a target that leaves the folder halfway", payload("sub/../../../outside.txt")),
    ]
}

#[test]
#[cfg(unix)]
fn a_link_record_is_written_as_a_symlink() {
    let mut f = fx();
    let st = f.put("CLAUDE.md", Some(&payload("AGENTS.md")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("CLAUDE.md").as_deref(), Some("AGENTS.md"), "a symlink with the record's target, even if the target does not exist");
    assert_eq!(st, Some(f.lstamp("CLAUDE.md")), "returns the stamp of the link itself");
    assert_eq!(f.history("CLAUDE.md"), [(Kind::Remote, Some(payload("AGENTS.md")))], "the version kept is the record");
    assert_eq!(f.s.history(UNIT, "CLAUDE.md")[0].origin, "mac");
    // inside a subfolder, to a directory, and to an existing file
    f.put("sub/same", Some(&payload("l")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("sub/same").as_deref(), Some("l"));
    let st = f.put("to-dir", Some(&payload("dir")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("to-dir").as_deref(), Some("dir"));
    assert_eq!(st, Some(f.lstamp("to-dir")));
    let st = f.put("to-file", Some(&payload("a.txt")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("to-file").as_deref(), Some("a.txt"));
    assert_eq!(st, Some(f.lstamp("to-file")));
    assert_eq!(std::fs::read(f.root.join("a.txt")).unwrap(), b"one", "the target is not touched");
}

#[test]
#[cfg(unix)]
fn a_link_record_replaces_a_file_after_keeping_it() {
    let mut f = fx();
    std::fs::write(f.root.join("CLAUDE.md"), b"mine, never synced").unwrap();
    let st = f.put("CLAUDE.md", Some(&payload("AGENTS.md")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("CLAUDE.md").as_deref(), Some("AGENTS.md"), "the file became the link");
    assert_eq!(st, Some(f.lstamp("CLAUDE.md")));
    assert_eq!(f.history("CLAUDE.md"), [(Kind::Remote, Some(payload("AGENTS.md"))), (Kind::Replaced, Some(b"mine, never synced".to_vec()))], "the file that was there is kept as replaced");
}

#[test]
#[cfg(unix)]
fn a_link_record_replaces_a_link_after_keeping_it() {
    let mut f = fx();
    f.ln("old.txt", "l"); // made here, never recorded
    f.put("l", Some(&payload("new.txt")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("l").as_deref(), Some("new.txt"));
    assert_eq!(f.history("l"), [(Kind::Remote, Some(payload("new.txt"))), (Kind::Replaced, Some(payload("old.txt")))], "the link that was there is kept as replaced, as its record");
    // the link on disk is already the newest version: not kept twice
    let st = f.put("l", Some(&payload("a.txt")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("l").as_deref(), Some("a.txt"));
    assert_eq!(st, Some(f.lstamp("l")));
    let kinds: Vec<Kind> = f.history("l").iter().map(|v| v.0).collect();
    assert_eq!(kinds, [Kind::Remote, Kind::Remote, Kind::Replaced], "no second replaced version when the disk has the newest one");
    assert_eq!(std::fs::read(f.root.join("a.txt")).unwrap(), b"one", "writing a link to a.txt does not touch a.txt");
}

#[test]
#[cfg(unix)]
fn a_file_replaces_a_link_after_keeping_the_link() {
    let mut f = fx();
    std::fs::write(f.root.join("AGENTS.md"), b"agents").unwrap();
    f.ln("AGENTS.md", "CLAUDE.md");
    let st = f.put("CLAUDE.md", Some(b"a plain file now"), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("CLAUDE.md"), None, "the link is gone");
    assert_eq!(std::fs::read(f.root.join("CLAUDE.md")).unwrap(), b"a plain file now", "a regular file took its place");
    assert_eq!(st, Some(f.lstamp("CLAUDE.md")), "returns the stamp of the file written");
    assert_eq!(std::fs::read(f.root.join("AGENTS.md")).unwrap(), b"agents", "nothing was written through the link: its target is untouched");
    assert_eq!(f.history("CLAUDE.md"), [(Kind::Remote, Some(b"a plain file now".to_vec())), (Kind::Replaced, Some(payload("AGENTS.md")))], "the link is kept as replaced before the file is written");
    // a dangling link and a link to a directory are replaced the same way
    f.ln("nowhere", "d");
    f.put("d", Some(b"x"), Kind::Remote, "mac").unwrap();
    assert_eq!(std::fs::read(f.root.join("d")).unwrap(), b"x");
    assert!(!f.root.join("nowhere").exists(), "the dangling target was not created");
    assert_eq!(f.history("d")[1], (Kind::Replaced, Some(payload("nowhere"))));
    f.ln("dir", "to-dir");
    f.put("to-dir", Some(b"y"), Kind::Remote, "mac").unwrap();
    assert!(std::fs::symlink_metadata(f.root.join("to-dir")).unwrap().is_file() && std::fs::symlink_metadata(f.root.join("dir")).unwrap().is_dir(), "the link became a file; the directory it pointed at stays");
    assert_eq!(f.history("to-dir")[1], (Kind::Replaced, Some(payload("dir"))));
}

#[test]
#[cfg(unix)]
fn a_deletion_removes_the_link_and_not_its_target() {
    let mut f = fx();
    f.ln("a.txt", "l"); // made here, never recorded
    f.put("l", None, Kind::Remote, "mac").unwrap();
    assert!(std::fs::symlink_metadata(f.root.join("l")).is_err(), "the link is gone");
    assert_eq!(std::fs::read(f.root.join("a.txt")).unwrap(), b"one", "its target stays");
    assert_eq!(f.history("l"), [(Kind::Remote, None), (Kind::Replaced, Some(payload("a.txt")))], "the link is kept as replaced before it is deleted");
    // a link to a directory: the directory and what it holds stay
    std::fs::write(f.root.join("dir/x"), b"x").unwrap();
    f.ln("dir", "to-dir");
    f.put("to-dir", None, Kind::Remote, "mac").unwrap();
    assert!(std::fs::symlink_metadata(f.root.join("to-dir")).is_err());
    assert_eq!(std::fs::read(f.root.join("dir/x")).unwrap(), b"x");
    assert_eq!(f.history("to-dir"), [(Kind::Remote, None), (Kind::Replaced, Some(payload("dir")))]);
    // a link hilo wrote is already the newest version: only the deletion is added
    f.put("m", Some(&payload("a.txt")), Kind::Remote, "mac").unwrap();
    f.put("m", None, Kind::Remote, "mac").unwrap();
    assert!(std::fs::symlink_metadata(f.root.join("m")).is_err());
    assert_eq!(f.history("m"), [(Kind::Remote, None), (Kind::Remote, Some(payload("a.txt")))]);
}

#[test]
#[cfg(unix)]
fn a_restored_link_version_is_a_symlink_again() {
    let mut f = fx();
    f.put("CLAUDE.md", Some(&payload("a.txt")), Kind::Remote, "mac").unwrap();
    f.put("CLAUDE.md", None, Kind::Remote, "mac").unwrap();
    // what `hilo restore` does: the content of an old version, written back as `Restored`
    let old = f.s.history(UNIT, "CLAUDE.md")[1].hash;
    let data = f.s.get(&old).unwrap().unwrap();
    let st = f.put("CLAUDE.md", Some(&data), Kind::Restored, "devbox").unwrap();
    assert_eq!(f.target("CLAUDE.md").as_deref(), Some("a.txt"), "the restored version is a symlink, not a file holding the record");
    assert_eq!(st, Some(f.lstamp("CLAUDE.md")));
    assert_eq!(f.history("CLAUDE.md")[0], (Kind::Restored, Some(payload("a.txt"))));
    assert_eq!(f.history("CLAUDE.md").len(), 3);
}

#[test]
fn an_invalid_link_record_is_refused_with_nothing_there() {
    for (what, rec) in bad_records() {
        for kind in [Kind::Remote, Kind::Restored] {
            let mut f = fx();
            let before = f.listing();
            let err = f.put("x", Some(&rec), kind, "mac").expect_err(what);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{what}");
            assert!(f.s.history(UNIT, "x").is_empty(), "{what}: nothing is recorded");
            assert_eq!(f.listing(), before, "{what}: nothing is written");
            // in a subfolder too
            let err = f.put("sub/x", Some(&rec), kind, "mac").expect_err(what);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{what} (sub/x)");
            assert!(f.s.history(UNIT, "sub/x").is_empty(), "{what}: nothing is recorded for sub/x");
            assert_eq!(f.listing(), before, "{what}: nothing is written under sub");
        }
    }
}

#[test]
fn an_invalid_link_record_leaves_the_file_there_alone() {
    for (what, rec) in bad_records() {
        let mut f = fx();
        std::fs::write(f.root.join("x"), b"mine, never synced").unwrap();
        f.put("y", Some(b"v1"), Kind::Remote, "mac").unwrap();
        let before = f.listing();
        for path in ["x", "y"] {
            let n = f.s.history(UNIT, path).len();
            let err = f.put(path, Some(&rec), Kind::Remote, "mac").expect_err(what);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{what}");
            assert_eq!(f.s.history(UNIT, path).len(), n, "{what}: the history of {path} does not change (not even a replaced version)");
        }
        assert_eq!(std::fs::read(f.root.join("x")).unwrap(), b"mine, never synced", "{what}: the file is intact");
        assert_eq!(std::fs::read(f.root.join("y")).unwrap(), b"v1", "{what}: the file is intact");
        assert_eq!(f.listing(), before, "{what}: nothing else is written");
    }
}

#[test]
#[cfg(unix)]
fn an_invalid_link_record_leaves_the_link_there_alone() {
    for (what, rec) in bad_records() {
        let mut f = fx();
        f.ln("a.txt", "l"); // made here, never recorded
        f.put("m", Some(&payload("a.txt")), Kind::Remote, "mac").unwrap();
        let before = f.listing();
        for path in ["l", "m"] {
            let n = f.s.history(UNIT, path).len();
            let err = f.put(path, Some(&rec), Kind::Remote, "mac").expect_err(what);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{what}");
            assert_eq!(f.s.history(UNIT, path).len(), n, "{what}: the history of {path} does not change");
            assert_eq!(f.target(path).as_deref(), Some("a.txt"), "{what}: the link at {path} is intact");
        }
        assert_eq!(f.listing(), before, "{what}: nothing else is written");
        assert_eq!(std::fs::read(f.root.join("a.txt")).unwrap(), b"one", "{what}");
    }
}

#[test]
#[cfg(unix)]
fn nothing_is_written_through_a_link_to_a_directory() {
    let mut f = fx();
    f.put("link", Some(&payload("dir")), Kind::Remote, "mac").unwrap();
    assert_eq!(f.target("link").as_deref(), Some("dir"));
    assert!(f.put("link/x", Some(b"pwn"), Kind::Remote, "mac").is_err(), "a path under a link is not a path in the folder");
    assert!(!f.root.join("dir/x").exists(), "nothing was written into the directory the link points at");
    assert!(f.put("link/y", Some(&payload("../a.txt")), Kind::Remote, "mac").is_err(), "nor a link");
    assert!(std::fs::symlink_metadata(f.root.join("dir/y")).is_err(), "no link was created through the link");
    assert_eq!(f.target("link").as_deref(), Some("dir"), "the link itself is intact");
}

/// Whatever `link_ok` says about a target for this path is what decides: written as a link, or refused.
#[test]
#[cfg(unix)]
fn link_ok_decides_which_link_records_are_written() {
    let cases = [("sub/up", "../a.txt"), ("sub/up2", "../../a.txt"), ("dot", "./a.txt"), ("back", "sub/../a.txt"), ("out-and-in", "../wt/a.txt"), ("slash", "sub/"), ("tilde", "~/a.txt")];
    let mut f = fx();
    for (path, target) in cases {
        let r = f.put(path, Some(&payload(target)), Kind::Remote, "mac");
        if fsops::link_ok(path, target) {
            assert!(r.is_ok(), "link_ok({path:?}, {target:?}) holds, so the link is written: {r:?}");
            assert_eq!(f.target(path).as_deref(), Some(target));
            assert_eq!(f.history(path), [(Kind::Remote, Some(payload(target)))]);
        } else {
            assert_eq!(r.err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput), "link_ok({path:?}, {target:?}) fails, so the record is refused");
            assert!(std::fs::symlink_metadata(f.root.join(path)).is_err(), "{path}: nothing is written");
            assert!(f.s.history(UNIT, path).is_empty(), "{path}: nothing is recorded");
        }
    }
}

/// A file whose content merely contains the record somewhere else is a file like any other.
#[test]
fn content_that_only_contains_the_record_later_is_a_regular_file() {
    let mut f = fx();
    let data = [b"x".to_vec(), payload("/etc/passwd")].concat();
    f.put("notes.md", Some(&data), Kind::Remote, "mac").unwrap();
    assert!(std::fs::symlink_metadata(f.root.join("notes.md")).unwrap().is_file());
    assert_eq!(std::fs::read(f.root.join("notes.md")).unwrap(), data);
}
