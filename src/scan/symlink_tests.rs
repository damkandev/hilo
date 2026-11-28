//! Acceptance tests of s5-u3 for the scanner: a relative symlink is scanned as a file whose
//! content is `fsops::link_payload(target)`; anything else about a link stays on this machine.
//! Child module of `scan` (sees its private items). Wire it from src/scan.rs with:
//!     #[cfg(test)]
//!     mod symlink_tests;
//! Every test points HILO_HOME at its own temp dir under `config::TEST_HOME` (the index and a
//! drive's ignore repo live there) and builds its Scanner with `Scanner::new` / `Scanner::drive`.

use super::*;
use crate::crypto::random;

/// A fresh HILO_HOME for one test. Dropping it restores the variable and removes the directory,
/// also when the test panics.
struct Home {
    dir: PathBuf,
    old: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Home {
    fn new() -> Home {
        let lock = crate::config::TEST_HOME.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("hilo-scan-links-home-{}-{}", std::process::id(), hex(&random::<4>())));
        std::fs::create_dir_all(dir.join("index")).unwrap();
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        let old = std::env::var_os("HILO_HOME");
        std::env::set_var("HILO_HOME", &dir);
        Home { dir, old, _lock: lock }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        match self.old.take() {
            Some(o) => std::env::set_var("HILO_HOME", o),
            None => std::env::remove_var("HILO_HOME"),
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A synced folder with `a.txt` ("one") and `sub/b.txt` ("b"), and its scanner.
struct Fx {
    kind: &'static str,
    root: PathBuf,
    s: Scanner,
    _home: Home,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A drive: a plain folder, with `*.log` ignored by its `.gitignore`.
fn drive() -> Fx {
    let home = Home::new();
    let d = std::env::temp_dir().join(format!("hilo-scan-links-{}", hex(&random::<4>())));
    std::fs::create_dir_all(d.join("sub")).unwrap();
    std::fs::write(d.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(d.join("a.txt"), "one").unwrap();
    std::fs::write(d.join("sub/b.txt"), "b").unwrap();
    let root = fsops::canonical(&d).unwrap();
    let s = Scanner::drive(&root, &format!("t{}", hex(&random::<4>())));
    Fx { kind: "drive", root, s, _home: home }
}

/// A git worktree (`temp_repo`: `*.log` ignored, `a.txt` committed).
fn repo() -> Fx {
    let home = Home::new();
    let root = fsops::canonical(crate::git::tests::temp_repo()).unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/b.txt"), "b").unwrap();
    let s = Scanner::new(&root);
    Fx { kind: "repo", root, s, _home: home }
}

/// Both kinds of unit, one after the other (each holds TEST_HOME while it lives).
const BOTH: [fn() -> Fx; 2] = [drive, repo];

impl Fx {
    fn scan(&mut self) -> Changes {
        let mut c = Changes::default();
        self.s.scan(&mut c).unwrap_or_else(|e| panic!("{}: scan failed: {e}", self.kind));
        c
    }

    fn check(&mut self, rels: &[&str]) -> Changes {
        let rels: Vec<String> = rels.iter().map(|r| r.to_string()).collect();
        let mut c = Changes::default();
        self.s.check(&rels, &mut c).unwrap_or_else(|e| panic!("{}: check failed: {e}", self.kind));
        c
    }

    fn write(&self, rel: &str, data: &[u8]) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    /// `ln -s target rel`, replacing whatever file or link is there.
    #[cfg(unix)]
    fn ln(&self, target: impl AsRef<std::ffi::OsStr>, rel: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&p);
        std::os::unix::fs::symlink(target.as_ref(), &p).unwrap();
    }

    /// The stamp the scanner must hold for `rel`: the link's own (lstat), never its target's.
    #[cfg(unix)]
    fn lstamp(&self, rel: &str) -> Stamp {
        fsops::stamp(&std::fs::symlink_metadata(self.root.join(rel)).unwrap())
    }

    /// `rel` was neither reported nor remembered, and the scanner warned about it.
    fn assert_skipped_with_warning(&self, c: &Changes, rel: &str) {
        assert_eq!(of(c, rel), [], "{}: {rel} must not be reported", self.kind);
        assert!(!self.s.files.contains_key(rel), "{}: {rel} must not be in the scanner's files", self.kind);
        assert!(self.s.warned.contains(rel), "{}: the scanner must warn about {rel} (warned: {:?})", self.kind, self.s.warned);
    }

    /// `rel` was neither reported (as a file or as an env) nor remembered.
    #[cfg(unix)]
    fn assert_not_synced(&self, c: &Changes, rel: &str) {
        assert_eq!(of(c, rel), [], "{}: {rel} must not be reported", self.kind);
        assert!(!c.env.iter().any(|e| e.0 == rel), "{}: {rel} must not be reported as an env file", self.kind);
        assert!(!self.s.files.contains_key(rel), "{}: {rel} must not be in the scanner's files", self.kind);
    }
}

fn payload(target: &str) -> Vec<u8> {
    fsops::link_payload(target)[..].to_vec()
}

/// What was reported for `rel`, in order.
fn of(c: &Changes, rel: &str) -> Vec<Option<Vec<u8>>> {
    c.files.iter().filter(|f| f.0 == rel).map(|f| f.1.clone()).collect()
}

/// What a scan reports for a link to `target`: its record, once.
#[cfg(unix)]
fn link(target: &str) -> Vec<Option<Vec<u8>>> {
    vec![Some(payload(target))]
}

#[test]
#[cfg(unix)]
fn a_link_to_a_file_is_scanned_as_its_payload() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.write("AGENTS.md", b"be nice");
        fx.ln("AGENTS.md", "CLAUDE.md");
        let c = fx.scan();
        assert_eq!(of(&c, "CLAUDE.md"), link("AGENTS.md"), "{}: the link travels as link_payload(target), not as its target's content", fx.kind);
        assert_eq!(of(&c, "AGENTS.md"), [Some(b"be nice".to_vec())], "{}: the target is still a file of its own", fx.kind);
        assert_eq!(fx.s.files.get("CLAUDE.md"), Some(&(fx.lstamp("CLAUDE.md"), sha256(&payload("AGENTS.md")))), "{}: files[link] is (lstat stamp, sha256 of the payload)", fx.kind);
        assert_eq!(fx.scan().files, [], "{}: a second scan with nothing changed reports nothing", fx.kind);
        assert_eq!(fx.check(&["CLAUDE.md"]).files, [], "{}: a check of the unchanged link reports nothing", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn check_reports_a_link_in_a_subfolder() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.ln("b.txt", "sub/l");
        let c = fx.check(&["sub/l"]);
        assert_eq!(c.files, [("sub/l".to_string(), Some(payload("b.txt")))], "{}", fx.kind);
        assert_eq!(fx.s.files.get("sub/l"), Some(&(fx.lstamp("sub/l"), sha256(&payload("b.txt")))), "{}", fx.kind);
        assert_eq!(fx.check(&["sub/l"]).files, [], "{}: not reported twice", fx.kind);
        assert_eq!(fx.check(&["sub"]).files, [], "{}: nor when its folder is checked", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_dangling_link_travels() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.ln("AGENTS.md", "CLAUDE.md"); // AGENTS.md does not exist
        let c = fx.scan();
        assert_eq!(c.files, [("CLAUDE.md".to_string(), Some(payload("AGENTS.md")))], "{}", fx.kind);
        assert_eq!(fx.s.files.get("CLAUDE.md"), Some(&(fx.lstamp("CLAUDE.md"), sha256(&payload("AGENTS.md")))), "{}", fx.kind);
        assert_eq!(fx.scan().files, [], "{}: not reported twice", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_link_to_a_directory_travels_alone() {
    for make in BOTH {
        let mut fx = make();
        fx.write("dir/inner.txt", b"inner");
        fx.write("dir/deep/er.txt", b"deeper");
        fx.ln("dir", "link");
        let c = fx.scan();
        assert_eq!(of(&c, "link"), link("dir"), "{}: the link itself travels", fx.kind);
        assert_eq!(of(&c, "dir/inner.txt"), [Some(b"inner".to_vec())], "{}: the real folder's files travel under their own path", fx.kind);
        let through: Vec<&String> = c.files.iter().map(|f| &f.0).filter(|p| p.starts_with("link/")).collect();
        assert!(through.is_empty(), "{}: nothing is reported through the link: {through:?}", fx.kind);
        assert!(!fx.s.files.keys().any(|p| p.starts_with("link/")), "{}: nothing is remembered through the link", fx.kind);
        assert!(c.dirs.contains(&"dir".to_string()), "{}: the real folder is a directory seen", fx.kind);
        assert!(!c.dirs.iter().any(|d| d == "link" || d.starts_with("link/")), "{}: the link is not a directory to walk or watch: {:?}", fx.kind, c.dirs);
        assert_eq!(fx.s.files.get("link"), Some(&(fx.lstamp("link"), sha256(&payload("dir")))), "{}", fx.kind);
        // the same when only the link is looked at
        fx.s.forget("link");
        let c = fx.check(&["link"]);
        assert_eq!(c.files, [("link".to_string(), Some(payload("dir")))], "{}: check of the link alone", fx.kind);
        assert!(!c.dirs.iter().any(|d| d == "link"), "{}: check must not treat the link as a directory", fx.kind);
        assert_eq!(fx.scan().files, [], "{}: not reported twice", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn an_absolute_target_stays_here_with_a_warning() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.ln("/etc/passwd", "x");
        let abs_inside = fx.root.join("a.txt"); // absolute, even though it points inside the folder
        fx.ln(&abs_inside, "sub/inside");
        fx.write("marker.txt", b"marker");
        let c = fx.scan();
        fx.assert_skipped_with_warning(&c, "x");
        fx.assert_skipped_with_warning(&c, "sub/inside");
        assert_eq!(c.files, [("marker.txt".to_string(), Some(b"marker".to_vec()))], "{}: everything else still syncs", fx.kind);
        // looked at on its own: the same answer
        let c = fx.check(&["x"]);
        fx.assert_skipped_with_warning(&c, "x");
        assert_eq!(fx.scan().files, [], "{}: and never later either", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_target_that_leaves_the_folder_stays_here_with_a_warning() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.ln("../outside.txt", "up");
        fx.ln("../../outside.txt", "sub/up");
        fx.ln("sub/../../outside.txt", "sneaky");
        fx.ln("..", "parent");
        let c = fx.scan();
        for rel in ["up", "sub/up", "sneaky", "parent"] {
            fx.assert_skipped_with_warning(&c, rel);
        }
        assert_eq!(c.files, [], "{}: nothing is reported", fx.kind);
    }
}

/// Whatever `link_ok` decides for a target is what the scanner does with the link.
#[test]
#[cfg(unix)]
fn the_scanner_follows_link_ok_for_every_target() {
    let cases = [
        ("same", "a.txt"),
        ("into", "sub/b.txt"),
        ("sub/sibling", "b.txt"),
        ("sub/up", "../a.txt"),
        ("deep/er/up2", "../../a.txt"),
        ("deep/er/up3", "../../../a.txt"),
        ("dot", "./a.txt"),
        ("back", "sub/../a.txt"),
        ("out-and-in", "../x/a.txt"),
        ("slash", "sub/"),
        ("double", "sub//b.txt"),
        ("abs", "/tmp"),
        ("tilde", "~/a.txt"),
    ];
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        for (rel, target) in cases {
            fx.ln(target, rel);
        }
        let c = fx.scan();
        for (rel, target) in cases {
            if fsops::link_ok(rel, target) {
                assert_eq!(of(&c, rel), link(target), "{}: link_ok({rel:?}, {target:?}) holds, so {rel} travels", fx.kind);
                assert_eq!(fx.s.files.get(rel), Some(&(fx.lstamp(rel), sha256(&payload(target)))), "{}: {rel}", fx.kind);
            } else {
                fx.assert_skipped_with_warning(&c, rel);
            }
        }
        assert_eq!(of(&c, "same"), link("a.txt"), "{}: a plain relative target always travels", fx.kind);
        assert_eq!(of(&c, "abs"), [], "{}: an absolute target never travels", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_target_that_is_not_utf8_stays_here_with_a_warning() {
    use std::os::unix::ffi::OsStrExt;
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        let target = std::ffi::OsStr::from_bytes(b"caf\xe9-\xff.txt");
        if std::os::unix::fs::symlink(target, fx.root.join("latin1")).is_err() {
            eprintln!("this filesystem refuses a non-UTF-8 symlink target: nothing to test");
            return;
        }
        let c = fx.scan();
        fx.assert_skipped_with_warning(&c, "latin1");
        assert_eq!(c.files, [], "{}", fx.kind);
        let c = fx.check(&["latin1"]);
        fx.assert_skipped_with_warning(&c, "latin1");
    }
}

#[test]
fn a_regular_file_that_starts_like_a_link_record_stays_here_with_a_warning() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.write("fake", &payload("a.txt"));
        fx.write("sub/bare", &payload(""));
        fx.write("evil", &payload("/etc/passwd"));
        fx.write("long", &[payload("a.txt"), vec![b'x'; 10_000]].concat());
        fx.write("later", &[b"x".to_vec(), payload("a.txt")].concat()); // the record is not at the start: a file like any other
        let c = fx.scan();
        for rel in ["fake", "sub/bare", "evil", "long"] {
            fx.assert_skipped_with_warning(&c, rel);
        }
        assert_eq!(c.files, [("later".to_string(), Some([b"x".to_vec(), payload("a.txt")].concat()))], "{}: only the file that does not start with the record syncs", fx.kind);
        let c = fx.check(&["fake"]);
        fx.assert_skipped_with_warning(&c, "fake");
        assert_eq!(fx.scan().files, [], "{}: and never later either", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_new_target_is_a_new_change() {
    for make in BOTH {
        let mut fx = make();
        fx.ln("AGENTS.md", "CLAUDE.md");
        fx.ln("b.txt", "sub/l");
        fx.scan();
        fx.ln("a.txt", "CLAUDE.md");
        let c = fx.scan();
        assert_eq!(c.files, [("CLAUDE.md".to_string(), Some(payload("a.txt")))], "{}: only the link whose target changed, with its new payload", fx.kind);
        assert_eq!(fx.s.files.get("CLAUDE.md"), Some(&(fx.lstamp("CLAUDE.md"), sha256(&payload("a.txt")))), "{}", fx.kind);
        // and through a targeted check
        fx.ln("deeper/c.txt", "sub/l");
        let c = fx.check(&["sub/l"]);
        assert_eq!(c.files, [("sub/l".to_string(), Some(payload("deeper/c.txt")))], "{}: check sees the new target", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_deleted_link_is_a_deletion() {
    for make in BOTH {
        let mut fx = make();
        fx.ln("a.txt", "to-file");
        fx.ln("sub", "to-dir");
        fx.ln("nowhere", "dangling");
        fx.ln("b.txt", "sub/l");
        fx.scan();
        std::fs::remove_file(fx.root.join("to-file")).unwrap();
        std::fs::remove_file(fx.root.join("to-dir")).unwrap();
        std::fs::remove_file(fx.root.join("dangling")).unwrap();
        let mut c = fx.scan();
        c.files.sort();
        assert_eq!(c.files, [("dangling".to_string(), None), ("to-dir".to_string(), None), ("to-file".to_string(), None)], "{}: each deleted link is one deletion; their targets are untouched", fx.kind);
        assert!(!fx.s.files.contains_key("to-file") && fx.s.files.contains_key("a.txt") && fx.s.files.contains_key("sub/b.txt"), "{}", fx.kind);
        std::fs::remove_file(fx.root.join("sub/l")).unwrap();
        assert_eq!(fx.check(&["sub/l"]).files, [("sub/l".to_string(), None)], "{}: check sees the deletion", fx.kind);
        assert_eq!(fx.scan().files, [], "{}: reported once", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_file_replaced_by_a_link_and_back_is_one_change_each_time() {
    for make in BOTH {
        let mut fx = make();
        fx.write("doc.md", b"a regular file, longer than any target here");
        fx.scan();
        fx.ln("a.txt", "doc.md");
        let c = fx.scan();
        assert_eq!(c.files, [("doc.md".to_string(), Some(payload("a.txt")))], "{}: file -> link is one change with the payload", fx.kind);
        assert_eq!(fx.s.files.get("doc.md"), Some(&(fx.lstamp("doc.md"), sha256(&payload("a.txt")))), "{}", fx.kind);
        std::fs::remove_file(fx.root.join("doc.md")).unwrap();
        fx.write("doc.md", b"a regular file again");
        let c = fx.check(&["doc.md"]);
        assert_eq!(c.files, [("doc.md".to_string(), Some(b"a regular file again".to_vec()))], "{}: link -> file is one change with the file's content", fx.kind);
        assert_eq!(std::fs::read(fx.root.join("a.txt")).unwrap(), b"one", "{}: the old target is untouched", fx.kind);
        assert_eq!(fx.scan().files, [], "{}", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn a_synced_link_whose_target_turns_invalid_is_neither_a_change_nor_a_deletion() {
    for make in BOTH {
        let mut fx = make();
        fx.ln("a.txt", "l");
        fx.ln("b.txt", "sub/l");
        fx.scan();
        fx.ln("/etc/passwd", "l");
        fx.ln("../../outside.txt", "sub/l");
        let c = fx.scan();
        assert_eq!(c.files, [], "{}: no change and no deletion for a link that stopped being valid", fx.kind);
        assert!(fx.s.warned.contains("l") && fx.s.warned.contains("sub/l"), "{}: both are warned about (warned: {:?})", fx.kind, fx.s.warned);
        assert_eq!(fx.check(&["l", "sub/l"]).files, [], "{}: nor on a targeted check", fx.kind);
        assert_eq!(fx.scan().files, [], "{}: nor later", fx.kind);
        // valid again, pointing somewhere new: it travels
        fx.ln("sub/b.txt", "l");
        assert_eq!(fx.scan().files, [("l".to_string(), Some(payload("sub/b.txt")))], "{}", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn env_named_links_are_ignored() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.write("real-secrets", b"KEY=from-the-target");
        fx.ln("real-secrets", ".env");
        fx.ln("nowhere", ".env.local");
        fx.ln("../real-secrets", "sub/.env.production");
        fx.ln("/etc/passwd", "sub/.env");
        let c = fx.scan();
        for rel in [".env", ".env.local", "sub/.env.production", "sub/.env"] {
            fx.assert_not_synced(&c, rel);
        }
        assert_eq!(c.env, [], "{}: a link named like an env file is not an env file: its target is never read", fx.kind);
        assert_eq!(c.files, [("real-secrets".to_string(), Some(b"KEY=from-the-target".to_vec()))], "{}", fx.kind);
        let c = fx.check(&[".env", "sub/.env"]);
        assert_eq!((c.files, c.env), (vec![], vec![]), "{}: nor on a targeted check", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn secret_named_links_do_not_sync() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        for rel in ["id_rsa", "server.pem", "sub/tls.key", ".npmrc", "credentials.json"] {
            fx.ln("a.txt", rel);
        }
        let c = fx.scan();
        for rel in ["id_rsa", "server.pem", "sub/tls.key", ".npmrc", "credentials.json"] {
            fx.assert_not_synced(&c, rel);
        }
        assert_eq!(c.files, [], "{}", fx.kind);
        let c = fx.check(&["id_rsa", "sub/tls.key"]);
        assert_eq!(c.files, [], "{}: nor on a targeted check", fx.kind);
    }
}

#[test]
#[cfg(unix)]
fn gitignored_links_do_not_sync_and_do_not_warn() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.ln("a.txt", "x.log"); // *.log is ignored in both fixtures
        fx.ln("/etc/passwd", "abs.log"); // ignored by name before anyone reads its target
        fx.ln("b.txt", "sub/y.log");
        let c = fx.scan();
        for rel in ["x.log", "abs.log", "sub/y.log"] {
            fx.assert_not_synced(&c, rel);
            assert!(!fx.s.warned.contains(rel), "{}: an ignored link is skipped quietly, {rel} was warned about", fx.kind);
        }
        assert_eq!(c.files, [], "{}", fx.kind);
        let c = fx.check(&["x.log", "abs.log"]);
        assert_eq!(c.files, [], "{}: nor on a targeted check", fx.kind);
        assert!(!fx.s.warned.contains("x.log") && !fx.s.warned.contains("abs.log"), "{}", fx.kind);
    }
}

/// What hilo itself wrote (the daemon notes the link's stamp and the payload's hash) is not sent back.
#[test]
#[cfg(unix)]
fn a_link_noted_by_hilo_is_not_reported_back() {
    for make in BOTH {
        let mut fx = make();
        fx.scan();
        fx.ln("a.txt", "CLAUDE.md");
        let st = fx.lstamp("CLAUDE.md");
        fx.s.note("CLAUDE.md", Some(st), sha256(&payload("a.txt")));
        assert_eq!(fx.check(&["CLAUDE.md"]).files, [], "{}", fx.kind);
        assert_eq!(fx.scan().files, [], "{}", fx.kind);
        // deleted by hilo and noted: not a local deletion either
        std::fs::remove_file(fx.root.join("CLAUDE.md")).unwrap();
        fx.s.note("CLAUDE.md", None, sha256(b""));
        assert_eq!(fx.scan().files, [], "{}", fx.kind);
    }
}
