//! `read` never follows a symlink: it answers a clear error instead of the target's content.
#![cfg(unix)]
use super::*;
use std::os::unix::fs::symlink;

const MARK: &str = "TARGET-CONTENT-7f3a";

/// A temp folder that is the fake daemon's only unit; removed on drop.
struct Unit(PathBuf);

impl Unit {
    fn new() -> Unit {
        let d = std::env::temp_dir().join(format!("hilo-mcp-link-{}", crate::crypto::hex(&crate::crypto::random::<4>())));
        std::fs::create_dir_all(&d).unwrap();
        Unit(crate::fsops::canonical(&d).unwrap())
    }
    fn at(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    fn file(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.at(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        p
    }
    fn link(&self, rel: &str, target: impl AsRef<Path>) -> PathBuf {
        let p = self.at(rel);
        symlink(target, &p).unwrap();
        p
    }
    /// The fake daemon. With `resolve` it canonicalizes the path first, as the real `locate` does.
    fn daemon(&self, resolve: bool) -> impl Fn(&[&str]) -> io::Result<(u8, String)> {
        let root = self.0.clone();
        move |a: &[&str]| -> io::Result<(u8, String)> {
            Ok(match a {
                ["locate", p] => {
                    let q = if resolve { std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)) } else { PathBuf::from(p) };
                    match q.strip_prefix(&root) {
                        Ok(rel) => (0, format!("drive:t\0{}\0{}", root.display(), rel.display())),
                        Err(_) => (1, format!("{p} is not in a synced folder")),
                    }
                }
                _ => (0, String::new()),
            })
        }
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ask(name: &str, p: &Path, extra: Vec<(&str, Json)>, call: Call) -> (bool, String) {
    let mut args = vec![("path", Json::s(&p.display().to_string()))];
    args.extend(extra);
    call_tool(name, &Json::obj(args), "s", call)
}

fn read(p: &Path, call: Call) -> (bool, String) {
    ask("read", p, vec![], call)
}

fn refused(p: &Path) -> (bool, String) {
    (true, format!("{} is a symlink: read does not follow links", p.display()))
}

#[test]
fn read_of_a_symlink_to_a_file_is_refused() {
    let u = Unit::new();
    let target = u.file("a.txt", &format!("{MARK}\nline 2\n"));
    let d = u.daemon(false);
    let abs_link = u.link("abs.txt", &target);
    let rel_link = u.link("rel.txt", "a.txt");
    assert_eq!(read(&abs_link, &d), refused(&abs_link));
    assert_eq!(read(&rel_link, &d), refused(&rel_link));
    // offset and limit change nothing
    assert_eq!(ask("read", &abs_link, vec![("offset", Json::n(2)), ("limit", Json::n(1))], &d), refused(&abs_link));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), format!("{MARK}\nline 2\n"), "the target is left alone");
}

#[test]
fn read_of_a_symlink_to_a_folder_is_refused_as_a_symlink() {
    let u = Unit::new();
    u.file("sub/b.txt", MARK);
    let link = u.link("linkdir", u.at("sub"));
    assert_eq!(read(&link, &u.daemon(false)), refused(&link)); // not "is a folder: use list"
}

#[test]
fn read_of_a_dangling_symlink_is_refused_as_a_symlink() {
    let u = Unit::new();
    let link = u.link("dangling", u.at("missing.txt"));
    assert_eq!(read(&link, &u.daemon(false)), refused(&link));
}

#[test]
fn read_of_a_symlink_leaving_the_folder_does_not_leak_its_target() {
    let u = Unit::new();
    let outside = Unit::new(); // not a unit of this daemon
    let target = outside.file("private.txt", MARK);
    let link = u.link("notes.txt", &target);
    let (err, text) = read(&link, &u.daemon(false));
    assert!(!text.contains(MARK), "the target's content leaked: {text}");
    assert_eq!((err, text), refused(&link));
}

#[test]
fn read_of_a_symlink_is_refused_when_the_daemon_resolves_it() {
    // the real daemon canonicalizes: its answer names the target, so only the asked path shows the link
    let u = Unit::new();
    let target = u.file("src/a.txt", MARK);
    u.file("sub/b.txt", MARK);
    let d = u.daemon(true);
    let link = u.link("link.txt", &target);
    let dir = u.link("linkdir", u.at("sub"));
    assert_eq!(read(&link, &d), refused(&link));
    assert_eq!(read(&dir, &d), refused(&dir));
    assert_eq!(read(&target, &d), (false, MARK.to_string()), "a regular file still reads");
}

#[test]
fn read_of_a_symlink_outside_every_synced_folder_keeps_the_locate_error() {
    // link and target both live outside the unit: locate fails whether or not the daemon resolves links
    let u = Unit::new();
    let outside = Unit::new(); // not a unit of this daemon
    let target = outside.file("private.txt", MARK);
    let link = outside.link("link.txt", &target);
    let dangling = outside.link("dangling", outside.at("missing.txt"));
    for resolve in [false, true] {
        let d = u.daemon(resolve);
        for p in [&link, &dangling] {
            assert_eq!(read(p, &d), (true, format!("{} is not in a synced folder", p.display())), "resolve={resolve}");
        }
    }
}

#[test]
fn read_of_a_symlink_with_the_daemon_down_keeps_the_daemon_error() {
    let u = Unit::new();
    let target = u.file("a.txt", MARK);
    let link = u.link("link.txt", &target);
    let down = |_: &[&str]| -> io::Result<(u8, String)> { Err(io::Error::from(io::ErrorKind::NotFound)) };
    assert_eq!(read(&link, &down), (true, NOT_RUNNING.to_string()));
}

#[test]
fn read_through_a_symlinked_parent_folder_still_reads_the_file() {
    // only the last component counts
    let u = Unit::new();
    u.file("sub/b.txt", "1\n2\n3\n");
    u.link("linkdir", u.at("sub"));
    let p = u.at("linkdir/b.txt");
    assert_eq!(read(&p, &u.daemon(false)), (false, "1\n2\n3\n".to_string()));
    assert_eq!(read(&p, &u.daemon(true)), (false, "1\n2\n3\n".to_string()));
}

#[test]
fn read_of_a_symlink_involving_a_secret_is_refused_as_a_symlink() {
    let u = Unit::new();
    let d = u.daemon(false);
    let env = u.file(".env", &format!("KEY={MARK}"));
    let plain = u.file("a.txt", "plain");
    let to_secret = u.link("settings.txt", &env);
    let named_secret = u.link(".env.local", &plain);
    let (err, text) = read(&to_secret, &d);
    assert!(!text.contains(MARK), "the secret leaked: {text}");
    assert_eq!((err, text), refused(&to_secret));
    assert_eq!(read(&named_secret, &d), refused(&named_secret)); // the link check comes before the secret check
}

#[test]
fn read_of_regular_files_folders_and_secrets_is_unchanged() {
    let u = Unit::new();
    let d = u.daemon(false);
    let a = u.file("src/a.txt", "1\n2\n3\n");
    let bin = u.at("img.bin");
    std::fs::write(&bin, b"\x89PNG\0\0").unwrap();
    let env = u.file(".env", "K=secret");
    assert_eq!(read(&a, &d), (false, "1\n2\n3\n".to_string()));
    assert_eq!(ask("read", &a, vec![("offset", Json::n(2)), ("limit", Json::n(1))], &d), (false, "2\n[lines 2-2 of 3]".to_string()));
    assert_eq!(read(&bin, &d), (false, "binary file, 6 bytes".to_string()));
    assert_eq!(read(&u.at("src"), &d), (true, format!("{} is a folder: use list", u.at("src").display())));
    assert_eq!(read(&u.0, &d), (true, format!("{} is a folder: use list", u.0.display())));
    assert_eq!(read(&env, &d), (true, ".env: secret files are not readable here (hilo keeps .env values in its vault)".to_string()));
    assert_eq!(read(Path::new("/etc/hosts"), &d), (true, "/etc/hosts is not in a synced folder".to_string()));
}

#[test]
fn read_of_a_too_large_file_is_unchanged() {
    let u = Unit::new();
    let big = u.at("big.bin");
    std::fs::File::create(&big).unwrap().set_len(fsops::MAX_FILE + 1).unwrap(); // sparse: no real 50 MB
    assert_eq!(read(&big, &u.daemon(false)), (true, format!("big.bin: too large ({} bytes)", fsops::MAX_FILE + 1)));
}

#[test]
fn list_shows_symlinks_with_an_at_sign_and_does_not_enter_them() {
    let u = Unit::new();
    let a = u.file("a.txt", "12345");
    u.file("sub/b.txt", "123");
    u.link("link.txt", &a);
    u.link("linkdir", u.at("sub"));
    u.link("dangling", u.at("missing.txt"));
    let out = ask("list", &u.0, vec![("depth", Json::n(4))], &u.daemon(false));
    assert_eq!(out, (false, "a.txt  5 bytes\ndangling@\nlink.txt@\nlinkdir@\nsub/\nsub/b.txt  3 bytes".to_string()));
}
