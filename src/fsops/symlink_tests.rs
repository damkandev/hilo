//! Symlinks in fsops: the payload format (`link_payload`, `parse_link`), `link_ok`, `write_link`,
//! and what `read` / `write` / `write_mode` do with a symlink at `rel`.
//! Child module of `fsops` (sees its private items). Wire it from the end of src/fsops.rs with:
//!     #[cfg(test)]
//!     mod symlink_tests;
//! The tests that create symlinks live in `unix`: Windows needs a privilege to create one.

use super::*;
use std::io;

/// The 14 magic bytes, pieced together so the literal itself only lives in src/fsops.rs.
fn magic() -> Vec<u8> {
    [&[0u8][..], b"hilo", b"-", b"symlink", &[0u8]].concat()
}

#[test]
fn payload_is_the_magic_prefix_then_the_target() {
    assert_eq!(magic().len(), 14);
    assert_eq!(link_payload(""), magic());
    assert_eq!(link_payload("AGENTS.md"), [&magic()[..], b"AGENTS.md"].concat());
    assert_eq!(link_payload("../año/ñandú.md"), [&magic()[..], "../año/ñandú.md".as_bytes()].concat());
    // how the rest of hilo asks "is this a link?"
    assert!(link_payload("../docs/x.md").starts_with(&link_payload("")));
    assert!(!b"hola".starts_with(&link_payload("")));
}

#[test]
fn parse_link_inverts_link_payload() {
    let own_magic = String::from_utf8(magic()).unwrap();
    let long = "d/".repeat(3000);
    // parse_link is format only: targets link_ok would refuse still round-trip
    for t in ["", "AGENTS.md", "../docs/x.md", "sub/dir", ".", "/etc/passwd", "a b/ñandú.md", "a\\b", "x\0y", "línea\nnueva", &own_magic, &long] {
        let p = link_payload(t);
        assert_eq!(parse_link(&p), Some(t), "{t:?}");
    }
    assert_eq!(parse_link(&magic()), Some(""));
}

#[test]
fn parse_link_refuses_what_is_not_a_link_payload() {
    let m = magic();
    assert_eq!(parse_link(b"hola"), None);
    assert_eq!(parse_link(b""), None);
    for cut in 1..m.len() {
        assert_eq!(parse_link(&m[..cut]), None, "prefix cut at {cut}");
    }
    // the prefix anywhere but at the start, or damaged
    assert_eq!(parse_link(&[b"x", &m[..], b"AGENTS.md"].concat()), None);
    assert_eq!(parse_link(&[&m[1..], b"AGENTS.md"].concat()), None); // no leading NUL
    assert_eq!(parse_link(&[&m[..13], b"AGENTS.md"].concat()), None); // no closing NUL
    assert_eq!(parse_link(&[&m.to_ascii_uppercase()[..], b"AGENTS.md"].concat()), None);
    // prefix + bytes that are not UTF-8
    assert_eq!(parse_link(&[&m[..], &[0xff, 0xfe]].concat()), None);
    assert_eq!(parse_link(&[&m[..], b"ok", &[0xc3]].concat()), None); // cut in the middle of a character
    assert_eq!(parse_link(&[&m[..], &[0xed, 0xa0, 0x80]].concat()), None); // a lone surrogate
}

#[test]
fn link_ok_accepts_links_that_stay_inside_the_root() {
    let cases = [
        ("CLAUDE.md", "AGENTS.md"),
        ("a/b", "../docs/x.md"),
        ("l", "sub/dir"),
        ("l", ".gitignore"),
        ("a/l", "."),
        // empty and `.` components are skipped
        ("l", "./x"),
        ("l", "a//b"),
        ("l", "a/./b/"),
        // `..` up to the root and back down
        ("a/l", "../a"),
        ("a/b/l", "../../x"),
        ("a/b/l", ".."),
        ("l", "a/../b"),
    ];
    for (rel, target) in cases {
        assert!(link_ok(rel, target), "({rel:?}, {target:?})");
    }
    // only the exact names are reserved, not what starts like them
    for target in [".hilorc", ".hilo-notes/x", "x.hilo", ".github/workflows", ".gitkeep", "git", "hilo"] {
        assert!(link_ok("l", target), "{target:?}");
    }
    // the limit is 4096 bytes, inclusive
    let max = format!("{}aa", "a/".repeat(2047));
    assert_eq!(max.len(), 4096);
    assert!(link_ok("l", &max));
}

#[test]
fn link_ok_refuses_links_that_leave_the_root_or_reach_reserved_folders() {
    let cases = [
        ("l", "/etc/passwd"),
        ("a", "../../fuera"),
        ("l", ".."),
        ("a/l", ".."),
        ("l", "a/../../x"),
        ("l", ".git/config"),
        ("l", "x/.GIT/hooks"),
        ("l", ".hilo/key"),
        ("l", ""),
        ("l", "a\0b"),
        ("l", "a\\b"),
        ("../l", "a"),
        // absolute, however it is spelled
        ("l", "/"),
        ("a/l", "//x"),
        // climbing out: every `..` pops one, an empty stack refuses
        ("l", "../x"),
        ("a/b/l", "../../../x"),
        ("a/l", "../../a/x"),
        ("l", "x/../.."),
        // the root itself
        ("l", "."),
        ("l", "./"),
        ("l", "a/.."),
        ("a/b/l", "../.."),
        ("a/l", "../x/.."),
        // .git and hilo's folder, at any depth and under any spelling
        ("l", ".git"),
        ("a/l", "../.git"),
        ("a/l", "../.git/hooks/pre-commit"),
        ("l", "x/.g\u{200c}it/y"),
        ("l", ".hilo"),
        ("l", ".HILO/key"),
        ("l", "sub/.Hilo"),
        ("a/l", "../.hilo/key"),
        // refused when stepped on, even if a later `..` steps back out
        ("l", ".git/../x"),
        ("l", ".hilo/../x"),
        // backslash, alone or mixed
        ("l", "\\"),
        ("l", "a/b\\c"),
        ("l", "..\\x"),
        // NUL anywhere
        ("l", "\0"),
        ("l", "a/b\0"),
        // rel must be a valid path
        ("", "a"),
        ("/l", "a"),
        ("a//l", "x"),
        ("./l", "a"),
        ("a/../l", "x"),
        (".git/l", "x"),
        ("a\0b", "x"),
    ];
    for (rel, target) in cases {
        assert!(!link_ok(rel, target), "({rel:?}, {target:?})");
    }
    // one byte over the limit
    let over = format!("{}aaa", "a/".repeat(2047));
    assert_eq!(over.len(), 4097);
    assert!(!link_ok("l", &over));
}

#[test]
fn link_ok_applies_windows_name_rules_only_on_windows() {
    // names Windows can't hold are fine targets everywhere else
    for target in ["nul", "sub/aux.txt", "a:b", "x?", "dir./x", "GIT~1/config"] {
        assert_eq!(link_ok("l", target), !cfg!(windows), "{target:?}");
    }
}

#[test]
fn write_link_refuses_an_invalid_link_without_touching_the_disk() {
    let base = std::env::temp_dir().join(format!("hilo-link-inv-{}", hex(&random::<6>())));
    let bad = [("new/dir/l", "/etc/passwd"), ("l", ".git/config"), ("l", ".hilo/key"), ("a/l", "../.."), ("l", "a\\b"), ("l", ""), ("../l", "a")];
    // the root is not there yet: the answer is about the link, nobody went looking for the root
    for (rel, target) in bad {
        assert_eq!(write_link(&base, rel, target).unwrap_err().kind(), io::ErrorKind::InvalidInput, "({rel:?}, {target:?})");
    }
    assert!(!base.exists());
    std::fs::create_dir_all(&base).unwrap();
    for (rel, target) in bad {
        assert_eq!(write_link(&base, rel, target).unwrap_err().kind(), io::ErrorKind::InvalidInput, "({rel:?}, {target:?})");
    }
    let left: Vec<_> = std::fs::read_dir(&base).unwrap().map(|e| e.unwrap().file_name()).collect();
    std::fs::remove_dir_all(&base).unwrap();
    assert!(left.is_empty(), "{left:?}"); // no parent directory, no link, no temp
}

#[cfg(unix)]
mod unix {
    use super::super::*;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, FileTypeExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `root` (the synced folder) and `outside` (a sibling it must never reach), gone on drop.
    struct Dirs {
        base: PathBuf,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Dirs {
        fn new() -> Dirs {
            let base = std::env::temp_dir().join(format!("hilo-link-{}", hex(&random::<6>())));
            let (root, outside) = (base.join("repo"), base.join("outside"));
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&outside).unwrap();
            Dirs { base, root, outside }
        }

        /// Every `.hilo-tmp-*` under root and outside (symlinks are not followed).
        fn temps(&self) -> Vec<PathBuf> {
            fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
                for e in fs::read_dir(dir).unwrap() {
                    let e = e.unwrap();
                    if e.file_name().to_string_lossy().starts_with(TMP_PREFIX) {
                        out.push(e.path());
                    }
                    if e.file_type().unwrap().is_dir() {
                        walk(&e.path(), out);
                    }
                }
            }
            let mut out = vec![];
            walk(&self.base, &mut out);
            out
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn is_link(p: &Path) -> bool {
        fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
    }

    fn is_regular(p: &Path) -> bool {
        fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
    }

    fn gone(p: &Path) -> bool {
        fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    }

    fn target_of(p: &Path) -> String {
        fs::read_link(p).unwrap().to_str().unwrap().to_string()
    }

    fn mode_of(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    fn mkfifo(p: &Path) {
        assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success());
    }

    // ---- write_link ----

    #[test]
    fn write_link_creates_a_link_and_returns_its_stamp() {
        let d = Dirs::new();
        fs::write(d.root.join("AGENTS.md"), b"agents").unwrap();
        let st = write_link(&d.root, "CLAUDE.md", "AGENTS.md").unwrap();
        let p = d.root.join("CLAUDE.md");
        assert!(is_link(&p));
        assert_eq!(target_of(&p), "AGENTS.md");
        assert_eq!(st, Some(stamp(&fs::symlink_metadata(&p).unwrap())));
        assert_eq!(fs::read(&p).unwrap(), b"agents"); // a working link
        assert_eq!(fs::read(d.root.join("AGENTS.md")).unwrap(), b"agents");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_creates_missing_parent_directories() {
        let d = Dirs::new();
        let st = write_link(&d.root, "x/y/l", "../z.md").unwrap();
        for dir in ["x", "x/y"] {
            assert!(fs::symlink_metadata(d.root.join(dir)).unwrap().is_dir(), "{dir}");
        }
        let p = d.root.join("x/y/l");
        assert_eq!(target_of(&p), "../z.md");
        assert_eq!(st, Some(stamp(&fs::symlink_metadata(&p).unwrap())));
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_accepts_dangling_and_directory_targets() {
        let d = Dirs::new();
        // nothing at the target: a dangling link, and the target is not created
        write_link(&d.root, "dangling", "no/such/file").unwrap();
        assert_eq!(target_of(&d.root.join("dangling")), "no/such/file");
        assert!(gone(&d.root.join("no")));
        // a directory at the target
        fs::create_dir_all(d.root.join("sub/dir")).unwrap();
        fs::write(d.root.join("sub/dir/f"), b"in").unwrap();
        write_link(&d.root, "l", "sub/dir").unwrap();
        assert!(is_link(&d.root.join("l")));
        assert_eq!(target_of(&d.root.join("l")), "sub/dir");
        assert_eq!(fs::read(d.root.join("l/f")).unwrap(), b"in");
        // the directory the link itself lives in
        write_link(&d.root, "sub/here", ".").unwrap();
        assert_eq!(target_of(&d.root.join("sub/here")), ".");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_stores_the_target_verbatim() {
        let d = Dirs::new();
        // accepted by link_ok, and not tidied up on the way to disk
        for (rel, target) in [("a/b", "../docs/./x.md"), ("l", "sub//dir/"), ("m", "./ñandú/../año.md")] {
            assert!(link_ok(rel, target), "({rel:?}, {target:?})");
            write_link(&d.root, rel, target).unwrap();
            assert_eq!(target_of(&d.root.join(rel)), target);
        }
    }

    #[test]
    fn write_link_replaces_a_regular_file() {
        let d = Dirs::new();
        fs::write(d.root.join("CLAUDE.md"), b"a regular file").unwrap();
        let st = write_link(&d.root, "CLAUDE.md", "AGENTS.md").unwrap();
        let p = d.root.join("CLAUDE.md");
        assert!(is_link(&p));
        assert_eq!(target_of(&p), "AGENTS.md");
        assert_eq!(st, Some(stamp(&fs::symlink_metadata(&p).unwrap())));
        assert!(gone(&d.root.join("AGENTS.md"))); // the old content went nowhere
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_replaces_a_link_without_touching_its_old_target() {
        let d = Dirs::new();
        fs::write(d.root.join("old.md"), b"old").unwrap();
        fs::write(d.outside.join("o"), b"out").unwrap();
        fs::create_dir(d.root.join("dir")).unwrap();
        fs::write(d.root.join("dir/f"), b"in").unwrap();
        symlink("old.md", d.root.join("to-file")).unwrap();
        symlink("dir", d.root.join("to-dir")).unwrap();
        symlink(d.outside.join("o"), d.root.join("to-outside")).unwrap();
        symlink(&d.outside, d.root.join("to-outside-dir")).unwrap();
        symlink("nowhere", d.root.join("dangling")).unwrap();
        for rel in ["to-file", "to-dir", "to-outside", "to-outside-dir", "dangling"] {
            let st = write_link(&d.root, rel, "new.md").unwrap();
            let p = d.root.join(rel);
            assert!(is_link(&p), "{rel}");
            assert_eq!(target_of(&p), "new.md", "{rel}");
            assert_eq!(st, Some(stamp(&fs::symlink_metadata(&p).unwrap())), "{rel}");
        }
        assert_eq!(fs::read(d.root.join("old.md")).unwrap(), b"old");
        assert_eq!(fs::read(d.root.join("dir/f")).unwrap(), b"in");
        assert_eq!(fs::read(d.outside.join("o")).unwrap(), b"out");
        // nothing was written through the old links
        assert_eq!(fs::read_dir(d.root.join("dir")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&d.outside).unwrap().count(), 1);
        assert!(gone(&d.root.join("nowhere")) && gone(&d.root.join("new.md")));
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_refuses_a_directory_at_rel_and_leaves_it_intact() {
        let d = Dirs::new();
        fs::create_dir(d.root.join("empty")).unwrap();
        fs::create_dir(d.root.join("full")).unwrap();
        fs::write(d.root.join("full/f"), b"keep").unwrap();
        for rel in ["empty", "full"] {
            assert!(write_link(&d.root, rel, "AGENTS.md").is_err(), "{rel}");
            assert!(fs::symlink_metadata(d.root.join(rel)).unwrap().is_dir(), "{rel}");
        }
        assert_eq!(fs::read_dir(d.root.join("empty")).unwrap().count(), 0);
        assert_eq!(fs::read(d.root.join("full/f")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(d.root.join("full")).unwrap().count(), 1);
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_refuses_a_fifo_at_rel_and_leaves_it_intact() {
        let d = Dirs::new();
        mkfifo(&d.root.join("p"));
        assert!(write_link(&d.root, "p", "AGENTS.md").is_err());
        assert!(fs::symlink_metadata(d.root.join("p")).unwrap().file_type().is_fifo());
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_does_not_cross_a_symlinked_parent() {
        let d = Dirs::new();
        fs::create_dir(d.root.join("real")).unwrap();
        symlink("real", d.root.join("inside")).unwrap(); // to a directory of the root
        symlink(&d.outside, d.root.join("evil")).unwrap(); // out of the root
        fs::create_dir(d.root.join("deep")).unwrap();
        symlink("../real", d.root.join("deep/hop")).unwrap(); // not the first component
        for rel in ["inside/l", "inside/new/l", "evil/l", "evil/new/l", "deep/hop/l", "deep/hop/new/l"] {
            assert!(write_link(&d.root, rel, "x.md").is_err(), "{rel}");
        }
        assert_eq!(fs::read_dir(d.root.join("real")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&d.outside).unwrap().count(), 0);
        // the links in the way are still what they were
        assert_eq!(target_of(&d.root.join("inside")), "real");
        assert_eq!(fs::read_link(d.root.join("evil")).unwrap(), d.outside);
        assert_eq!(target_of(&d.root.join("deep/hop")), "../real");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_link_refuses_a_case_twin() {
        let d = Dirs::new();
        fs::write(d.root.join("Readme.md"), b"keep").unwrap();
        fs::create_dir(d.root.join("Docs")).unwrap();
        // the name itself
        assert!(write_link(&d.root, "README.md", "x.md").is_err());
        assert!(is_regular(&d.root.join("Readme.md")));
        assert_eq!(fs::read(d.root.join("Readme.md")).unwrap(), b"keep");
        // a parent
        assert!(write_link(&d.root, "docs/l", "x.md").is_err());
        assert_eq!(fs::read_dir(d.root.join("Docs")).unwrap().count(), 0);
        let mut names: Vec<String> = fs::read_dir(&d.root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["Docs", "Readme.md"]);
        // the exact name is no twin
        write_link(&d.root, "Readme.md", "x.md").unwrap();
        assert_eq!(target_of(&d.root.join("Readme.md")), "x.md");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    /// The four replacements (file→file, file→link, link→link, link→file) while another thread keeps
    /// looking at `rel`: a rename swaps the entry, so there is always one.
    #[test]
    fn replacing_never_leaves_rel_without_an_entry() {
        let d = Dirs::new();
        write(&d.root, "dir/e", Some(b"0")).unwrap();
        let p = d.root.join("dir/e");
        let done = AtomicBool::new(false);
        let (looks, written) = std::thread::scope(|s| {
            let watcher = s.spawn(|| {
                let mut looks = 0u64;
                while !done.load(Ordering::Relaxed) {
                    fs::symlink_metadata(&p).map_err(|e| format!("look {looks}: {e}"))?;
                    looks += 1;
                }
                Ok::<u64, String>(looks)
            });
            let written = (|| {
                for i in 0..400u32 {
                    write(&d.root, "dir/e", Some(format!("v{i}").as_bytes()))?; // link→file (file→file the first time)
                    write(&d.root, "dir/e", Some(format!("w{i}").as_bytes()))?; // file→file
                    write_link(&d.root, "dir/e", "../AGENTS.md")?; // file→link
                    write_link(&d.root, "dir/e", "other.md")?; // link→link
                }
                io::Result::Ok(())
            })();
            done.store(true, Ordering::Relaxed); // before any unwrap: the watcher must stop
            (watcher.join().unwrap(), written)
        });
        written.unwrap();
        assert!(looks.unwrap() > 0);
        assert_eq!(target_of(&p), "other.md");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    // ---- read ----

    #[test]
    fn read_returns_the_payload_of_a_symlink() {
        let d = Dirs::new();
        fs::write(d.root.join("AGENTS.md"), b"the content, which is not what read returns").unwrap();
        fs::create_dir_all(d.root.join("sub/dir")).unwrap();
        fs::write(d.outside.join("o"), b"out").unwrap();
        let abs = d.outside.join("o").to_str().unwrap().to_string();
        // relative, dangling, to a directory, absolute, leaving the root, not normalized: all as stored
        let links = [
            ("CLAUDE.md", "AGENTS.md"),
            ("dangling", "no/such/file"),
            ("to-dir", "sub/dir"),
            ("sub/up", "../AGENTS.md"),
            ("abs", abs.as_str()),
            ("passwd", "/etc/passwd"),
            ("escape", "../outside/o"),
            ("git", ".git/config"),
            ("odd", "./sub//dir/"),
        ];
        for (rel, target) in links {
            symlink(target, d.root.join(rel)).unwrap();
            assert_eq!(read(&d.root, rel).unwrap(), Some(link_payload(target)), "{rel}");
        }
        // reading changed nothing
        for (rel, target) in links {
            assert_eq!(target_of(&d.root.join(rel)), target, "{rel}");
        }
    }

    #[test]
    fn read_gives_back_what_write_link_wrote() {
        let d = Dirs::new();
        for (rel, target) in [("CLAUDE.md", "AGENTS.md"), ("a/b", "../docs/x.md"), ("a/l", ".")] {
            write_link(&d.root, rel, target).unwrap();
            let data = read(&d.root, rel).unwrap().unwrap();
            assert_eq!(data, link_payload(target), "{rel}");
            assert_eq!(parse_link(&data), Some(target), "{rel}");
        }
    }

    #[test]
    fn read_refuses_a_symlink_whose_target_is_not_utf8() {
        let d = Dirs::new();
        symlink(std::ffi::OsStr::from_bytes(b"caf\xe9/\xff\xfe"), d.root.join("l")).unwrap();
        assert_eq!(read(&d.root, "l").unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_of_files_and_non_files_is_unchanged() {
        let d = Dirs::new();
        fs::write(d.root.join("f"), b"plain").unwrap();
        fs::create_dir(d.root.join("dir")).unwrap();
        mkfifo(&d.root.join("p"));
        assert_eq!(read(&d.root, "f").unwrap().as_deref(), Some(&b"plain"[..]));
        assert_eq!(read(&d.root, "nothing").unwrap(), None);
        assert_eq!(read(&d.root, "no/such/parent").unwrap(), None);
        assert_eq!(read(&d.root, "dir").unwrap(), None);
        assert_eq!(read(&d.root, "p").unwrap(), None); // and it does not hang
        // a regular file that holds a payload is just its bytes
        let fake = link_payload("AGENTS.md");
        fs::write(d.root.join("fake"), &fake).unwrap();
        assert_eq!(read(&d.root, "fake").unwrap(), Some(fake));
        assert!(is_regular(&d.root.join("fake")));
    }

    #[test]
    fn read_does_not_cross_a_symlinked_parent() {
        let d = Dirs::new();
        fs::create_dir(d.root.join("dir")).unwrap();
        fs::write(d.root.join("dir/x"), b"in").unwrap();
        symlink("inner", d.root.join("dir/l")).unwrap();
        fs::write(d.outside.join("x"), b"out").unwrap();
        symlink("dir", d.root.join("link")).unwrap();
        symlink(&d.outside, d.root.join("evil")).unwrap();
        assert_eq!(read(&d.root, "link/x").ok().flatten(), None);
        assert_eq!(read(&d.root, "link/l").ok().flatten(), None); // nor a link behind a link
        assert_eq!(read(&d.root, "evil/x").ok().flatten(), None);
        // the links themselves, and the real paths, read fine
        assert_eq!(read(&d.root, "link").unwrap(), Some(link_payload("dir")));
        assert_eq!(read(&d.root, "dir/x").unwrap().as_deref(), Some(&b"in"[..]));
        assert_eq!(read(&d.root, "dir/l").unwrap(), Some(link_payload("inner")));
    }

    // ---- write / write_mode ----

    #[test]
    fn write_replaces_a_symlink_with_a_regular_file() {
        let d = Dirs::new();
        fs::write(d.root.join("real.txt"), b"real").unwrap();
        fs::set_permissions(d.root.join("real.txt"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(d.outside.join("o"), b"out").unwrap();
        fs::create_dir(d.root.join("dir")).unwrap();
        fs::write(d.root.join("dir/f"), b"in").unwrap();
        symlink("real.txt", d.root.join("to-file")).unwrap();
        symlink("dir", d.root.join("to-dir")).unwrap();
        symlink(d.outside.join("o"), d.root.join("to-outside")).unwrap();
        symlink(d.outside.join("t"), d.root.join("dangling-out")).unwrap();
        symlink("nowhere", d.root.join("dangling")).unwrap();
        for rel in ["to-file", "to-dir", "to-outside", "dangling-out", "dangling"] {
            let st = write(&d.root, rel, Some(b"new bytes")).unwrap();
            assert!(st.is_some(), "{rel}");
            let p = d.root.join(rel);
            assert!(is_regular(&p), "{rel}");
            assert_eq!(fs::read(&p).unwrap(), b"new bytes", "{rel}");
            assert_eq!(mode_of(&p), 0o644, "{rel}"); // write's mode for a new file, not the old target's
        }
        // the old targets: not modified, not created
        assert_eq!(fs::read(d.root.join("real.txt")).unwrap(), b"real");
        assert_eq!(mode_of(&d.root.join("real.txt")), 0o600);
        assert_eq!(fs::read(d.outside.join("o")).unwrap(), b"out");
        assert_eq!(fs::read(d.root.join("dir/f")).unwrap(), b"in");
        assert_eq!(fs::read_dir(d.root.join("dir")).unwrap().count(), 1);
        assert!(gone(&d.outside.join("t")) && gone(&d.root.join("nowhere")));
        assert_eq!(fs::read_dir(&d.outside).unwrap().count(), 1);
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_mode_over_a_symlink_uses_new_mode() {
        let d = Dirs::new();
        fs::write(d.root.join("real.sh"), b"real").unwrap();
        fs::set_permissions(d.root.join("real.sh"), fs::Permissions::from_mode(0o600)).unwrap();
        for (rel, new_mode, want) in [("x", 0o755, 0o755), ("ro", 0o444, 0o444), ("suid", 0o4755, 0o755), ("sticky", 0o7640, 0o640)] {
            symlink("real.sh", d.root.join(rel)).unwrap();
            write_mode(&d.root, rel, Some(b"#!/bin/sh\n"), new_mode).unwrap();
            let p = d.root.join(rel);
            assert!(is_regular(&p), "{rel}");
            assert_eq!(fs::read(&p).unwrap(), b"#!/bin/sh\n", "{rel}");
            assert_eq!(mode_of(&p), want, "{rel}");
        }
        assert_eq!(fs::read(d.root.join("real.sh")).unwrap(), b"real");
        assert_eq!(mode_of(&d.root.join("real.sh")), 0o600);
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_stores_bytes_with_the_magic_prefix_verbatim() {
        let d = Dirs::new();
        fs::write(d.root.join("AGENTS.md"), b"agents").unwrap();
        symlink("AGENTS.md", d.root.join("was-link")).unwrap();
        fs::write(d.root.join("was-file"), b"old").unwrap();
        let data = link_payload("AGENTS.md");
        // over a symlink, over a file, where nothing was: a regular file with those bytes, never a link
        for rel in ["was-link", "was-file", "new/was-nothing"] {
            write(&d.root, rel, Some(&data)).unwrap();
            let p = d.root.join(rel);
            assert!(is_regular(&p), "{rel}");
            assert_eq!(fs::read(&p).unwrap(), data, "{rel}");
            assert_eq!(read(&d.root, rel).unwrap().as_deref(), Some(&data[..]), "{rel}");
        }
        assert_eq!(fs::read(d.root.join("AGENTS.md")).unwrap(), b"agents");
    }

    #[test]
    fn deleting_a_symlink_removes_the_link_not_its_target() {
        let d = Dirs::new();
        fs::write(d.root.join("real.txt"), b"real").unwrap();
        fs::write(d.outside.join("o"), b"out").unwrap();
        fs::create_dir(d.root.join("dir")).unwrap();
        fs::write(d.root.join("dir/f"), b"in").unwrap();
        symlink("real.txt", d.root.join("to-file")).unwrap();
        symlink("dir", d.root.join("to-dir")).unwrap();
        symlink(d.outside.join("o"), d.root.join("to-outside")).unwrap();
        symlink(&d.outside, d.root.join("to-outside-dir")).unwrap();
        symlink("nowhere", d.root.join("dangling")).unwrap();
        for rel in ["to-file", "to-dir", "to-outside", "to-outside-dir", "dangling"] {
            assert_eq!(write(&d.root, rel, None).unwrap(), None, "{rel}");
            assert!(gone(&d.root.join(rel)), "{rel}");
            assert_eq!(read(&d.root, rel).unwrap(), None, "{rel}");
        }
        assert_eq!(fs::read(d.root.join("real.txt")).unwrap(), b"real");
        assert_eq!(fs::read(d.root.join("dir/f")).unwrap(), b"in");
        assert_eq!(fs::read(d.outside.join("o")).unwrap(), b"out");
        // a link made by write_link goes the same way
        write_link(&d.root, "CLAUDE.md", "real.txt").unwrap();
        assert_eq!(write(&d.root, "CLAUDE.md", None).unwrap(), None);
        assert!(gone(&d.root.join("CLAUDE.md")));
        assert_eq!(fs::read(d.root.join("real.txt")).unwrap(), b"real");
    }

    #[test]
    fn write_does_not_cross_a_symlinked_parent() {
        let d = Dirs::new();
        fs::create_dir(d.root.join("destino")).unwrap();
        fs::write(d.root.join("destino/keep"), b"keep").unwrap();
        symlink("destino", d.root.join("link")).unwrap();
        symlink(&d.outside, d.root.join("evil")).unwrap();
        assert!(write(&d.root, "link/x", Some(b"pwn")).is_err());
        assert!(gone(&d.root.join("destino/x")));
        assert!(write(&d.root, "link/new/x", Some(b"pwn")).is_err());
        assert!(gone(&d.root.join("destino/new")));
        assert!(write(&d.root, "evil/x", Some(b"pwn")).is_err());
        assert_eq!(fs::read_dir(&d.outside).unwrap().count(), 0);
        // a delete through the link removes nothing behind it
        let _ = write(&d.root, "link/keep", None);
        assert_eq!(fs::read(d.root.join("destino/keep")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(d.root.join("destino")).unwrap().count(), 1);
        assert_eq!(target_of(&d.root.join("link")), "destino");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }

    #[test]
    fn write_over_files_fifos_and_directories_is_unchanged() {
        let d = Dirs::new();
        // file→file keeps the mode bits it had; a new file takes new_mode
        write_mode(&d.root, "run.sh", Some(b"v1"), 0o755).unwrap();
        assert_eq!(mode_of(&d.root.join("run.sh")), 0o755);
        write(&d.root, "run.sh", Some(b"v2")).unwrap();
        assert_eq!(fs::read(d.root.join("run.sh")).unwrap(), b"v2");
        assert_eq!(mode_of(&d.root.join("run.sh")), 0o755);
        write(&d.root, "plain", Some(b"v1")).unwrap();
        fs::set_permissions(d.root.join("plain"), fs::Permissions::from_mode(0o600)).unwrap();
        write_mode(&d.root, "plain", Some(b"v2"), 0o755).unwrap();
        assert_eq!(mode_of(&d.root.join("plain")), 0o600);
        // a FIFO or a directory at rel: refused, and still there
        mkfifo(&d.root.join("p"));
        assert!(write(&d.root, "p", Some(b"x")).is_err());
        assert!(fs::symlink_metadata(d.root.join("p")).unwrap().file_type().is_fifo());
        fs::create_dir(d.root.join("dir")).unwrap();
        fs::write(d.root.join("dir/f"), b"in").unwrap();
        assert!(write(&d.root, "dir", Some(b"x")).is_err());
        assert_eq!(fs::read(d.root.join("dir/f")).unwrap(), b"in");
        assert_eq!(d.temps(), Vec::<PathBuf>::new());
    }
}
