//! What `hilo init` / `hilo join` touch outside ~/.hilo, and how `hilo uninstall` puts it back.
//! Every edit is marked so it can be found and removed without touching anything else.
use crate::json::Json;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
const LABEL: &str = "dev.hilo.daemon";

fn home() -> PathBuf {
    crate::config::user_home().unwrap_or_default()
}

fn sh_quote(p: &Path) -> String {
    if cfg!(windows) {
        // hooks may run under cmd.exe or Git Bash: double quotes mean the same in both, and Windows
        // paths hold no `"`
        return format!("\"{}\"", p.display());
    }
    format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"))
}

/// A config file's text: None if it doesn't exist. Any other error (no permission, not UTF-8) is
/// returned, so a file we couldn't read is never overwritten as if it were empty.
fn read(p: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        r => r.map(Some),
    }
}

/// Atomic replace: temp file + rename next to the real file (a symlinked dotfile stays a symlink),
/// keeping its permissions.
fn write(p: &Path, text: &str) -> std::io::Result<()> {
    let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut tmp = p.clone().into_os_string();
    tmp.push(".hilo-tmp");
    std::fs::write(&tmp, text)?;
    if let Ok(m) = std::fs::metadata(&p) {
        std::fs::set_permissions(&tmp, m.permissions())?;
    }
    std::fs::rename(&tmp, &p)
}

fn is_ours(cmd: &str) -> bool {
    cmd.contains("hilo") && (cmd.ends_with(" hook pre") || cmd.ends_with(" hook post") || cmd.ends_with(" hook stop"))
}

const DENY: [&str; 2] = ["Read(~/.hilo/**)", "Edit(~/.hilo/**)"];

fn strip_claude(j: &mut Json) {
    if let Some(Json::Obj(events)) = match j {
        Json::Obj(_) => Some(j.entry("hooks", Json::Obj(vec![]))),
        _ => None,
    } {
        for (_, arr) in events.iter_mut() {
            if let Json::Arr(groups) = arr {
                groups.retain(|g| !g.get("hooks").is_some_and(|h| h.arr().iter().any(|x| x.get("command").and_then(Json::str).is_some_and(is_ours))));
            }
        }
        events.retain(|(_, a)| !matches!(a, Json::Arr(v) if v.is_empty()));
    }
    if let Some(Json::Obj(_)) = j.get("permissions") {
        let p = j.entry("permissions", Json::Obj(vec![]));
        if let Some(Json::Arr(d)) = match p {
            Json::Obj(_) => Some(p.entry("deny", Json::Arr(vec![]))),
            _ => None,
        } {
            d.retain(|x| !x.str().is_some_and(|s| DENY.contains(&s)));
        }
    }
    if matches!(j.get("hooks"), Some(Json::Obj(v)) if v.is_empty()) {
        j.remove("hooks");
    }
}

/// Hooks in ~/.claude/settings.json (T3 Code loads the same file).
fn claude(bin: &Path, add: bool) -> Option<String> {
    let dir = home().join(".claude");
    if !dir.is_dir() {
        return None;
    }
    let p = dir.join("settings.json");
    let text = match read(&p) {
        Ok(t) => t,
        Err(e) => return Some(format!("skipped {}: {e}", p.display())),
    };
    let Some(mut j @ Json::Obj(_)) = Json::parse(text.as_deref().unwrap_or("{}")) else {
        return Some(format!("skipped {}: could not parse it", p.display()));
    };
    if let Some(t) = &text {
        // the first backup is the user's own file: later runs must not replace it with ours
        use std::io::Write;
        let bak = std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join("settings.json.hilo-bak"));
        let _ = bak.and_then(|mut f| f.write_all(t.as_bytes()));
    }
    strip_claude(&mut j);
    if add {
        let b = sh_quote(bin);
        let hooks = j.entry("hooks", Json::Obj(vec![]));
        for (event, matcher, cmd) in [
            ("PreToolUse", Some("Edit|Write|MultiEdit|NotebookEdit|Read|Grep|Bash"), "pre"),
            ("PostToolUse", Some("Edit|Write|MultiEdit|NotebookEdit"), "post"),
            ("Stop", None, "stop"),
        ] {
            let mut g = vec![];
            if let Some(m) = matcher {
                g.push(("matcher", Json::s(m)));
            }
            g.push(("hooks", Json::Arr(vec![Json::obj(vec![("type", Json::s("command")), ("command", Json::s(&format!("{b} hook {cmd}"))), ("timeout", Json::n(5))])])));
            if let Json::Arr(a) = hooks.entry(event, Json::Arr(vec![])) {
                a.push(Json::obj(g));
            }
        }
        let perms = j.entry("permissions", Json::Obj(vec![]));
        if let Json::Arr(d) = perms.entry("deny", Json::Arr(vec![])) {
            d.extend(DENY.iter().map(|s| Json::s(s)));
        }
    }
    write(&p, &j.pretty()).ok()?;
    Some(format!("{} hooks in {}", if add { "added" } else { "removed" }, p.display()))
}

/// Replaces (or removes) the text between our markers.
fn marked_block(p: &Path, begin: &str, end: &str, body: Option<&str>) -> bool {
    let Ok(text) = read(p).map(Option::unwrap_or_default) else { return false };
    let mut out = String::new();
    let mut skip = false;
    for l in text.lines() {
        if l.trim() == begin {
            skip = true;
        } else if l.trim() == end && skip {
            skip = false;
        } else if !skip {
            out.push_str(l);
            out.push('\n');
        }
    }
    if let Some(b) = body {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&format!("{begin}\n{b}\n{end}\n"));
    }
    out != text && write(p, &out).is_ok()
}

fn codex(bin: &Path, add: bool) -> Vec<String> {
    let dir = home().join(".codex");
    if !dir.is_dir() {
        return vec![];
    }
    let toml_bin = bin.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    let cfg = add.then(|| format!("[mcp_servers.hilo]\ncommand = \"{toml_bin}\"\nargs = [\"mcp\"]"));
    let agents = add.then_some("Before editing a file, call the hilo `claim` tool with its path. If another agent holds it, work on something else or wait. Call `release` when you are done with it.");
    let mut v = vec![];
    if marked_block(&dir.join("config.toml"), "# >>> hilo", "# <<< hilo", cfg.as_deref()) {
        v.push(format!("{} MCP server in {}", if add { "added" } else { "removed" }, dir.join("config.toml").display()));
    }
    if marked_block(&dir.join("AGENTS.md"), "<!-- hilo -->", "<!-- /hilo -->", agents) {
        v.push(format!("{} claim instructions in {}", if add { "added" } else { "removed" }, dir.join("AGENTS.md").display()));
    }
    v
}

/// JSON MCP configs: Cursor (`mcpServers`) and OpenCode (`mcp`).
fn json_mcp(path: PathBuf, key: &str, entry: Json, add: bool) -> Option<String> {
    if !path.parent()?.is_dir() {
        return None;
    }
    let text = match read(&path) {
        Ok(t) => t.unwrap_or_else(|| "{}".into()),
        Err(e) => return Some(format!("skipped {}: {e}", path.display())),
    };
    let mut j @ Json::Obj(_) = Json::parse(&text)? else { return None };
    let servers = j.entry(key, Json::Obj(vec![]));
    if !matches!(servers, Json::Obj(_)) {
        return None;
    }
    servers.remove("hilo");
    if add {
        servers.entry("hilo", entry);
    }
    write(&path, &j.pretty()).ok()?;
    Some(format!("{} MCP server in {}", if add { "added" } else { "removed" }, path.display()))
}

fn mcp_clients(bin: &Path, add: bool) -> Vec<String> {
    let b = bin.to_string_lossy().to_string();
    [
        json_mcp(home().join(".cursor/mcp.json"), "mcpServers", Json::obj(vec![("command", Json::s(&b)), ("args", Json::Arr(vec![Json::s("mcp")]))]), add),
        json_mcp(
            home().join(".config/opencode/opencode.json"),
            "mcp",
            Json::obj(vec![("type", Json::s("local")), ("command", Json::Arr(vec![Json::s(&b), Json::s("mcp")])), ("enabled", Json::Bool(true))]),
            add,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(unix)]
extern "C" {
    fn getuid() -> u32;
}

#[cfg(unix)]
fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn run(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

/// hilo's own settings, carried into the service (tests run with an isolated home and no Keychain).
#[cfg(unix)]
fn service_envs() -> Vec<(String, String)> {
    ["HILO_HOME", "HILO_KEYCHAIN", "HILO_NOTIFY"].iter().filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?))).collect()
}

/// Zo Computer: hay /home/workspace y no hay systemd de usuario usable.
#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_zo(workspace: bool, user_systemd: bool) -> bool {
    workspace && !user_systemd
}

/// /home/workspace alone could be any box; what matters is that `systemctl --user` can't work.
/// `/run/systemd/system` exists only when systemd is PID 1 (the same test as sd_booted()), and
/// `/run/user/<uid>` only when logind started a user manager for us. Zo's container has neither,
/// and probing the dirs is cheaper and quieter than running systemctl.
#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn zo_detected() -> bool {
    let user_systemd = Path::new("/run/systemd/system").is_dir() && Path::new(&format!("/run/user/{}", unsafe { getuid() })).is_dir();
    is_zo(Path::new("/home/workspace").is_dir(), user_systemd)
}

/// Instrucciones para registrar el daemon como service `process` de Zo.
#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn zo_instructions(bin: &Path, envs: &[(String, String)]) -> String {
    let mut s = format!(
        "Zo Computer has no systemd: register hilo as a Zo service so it survives restarts\nlabel: hilo\nmode: process\nentrypoint: {} daemon\nworkdir: /home/workspace\n",
        bin.display()
    );
    for (k, v) in envs {
        s.push_str(&format!("{k}={v}\n"));
    }
    s.pop();
    s
}

#[cfg(unix)]
fn service(bin: &Path, add: bool) -> Option<String> {
    if cfg!(target_os = "macos") {
        let envs = service_envs();
        let p = home().join(format!("Library/LaunchAgents/{LABEL}.plist"));
        let domain = format!("gui/{}", unsafe { getuid() });
        // The label is per user, not per HOME: only touch the loaded job if it is ours (our plist exists).
        if p.exists() {
            let job = format!("{domain}/{LABEL}");
            // it returns while the daemon is still saving, and until it is out launchd refuses a new one
            let mut tries = if run("launchctl", &["bootout", &job]) { 60 } else { 0 };
            while tries > 0 && run("launchctl", &["print", &job]) {
                std::thread::sleep(std::time::Duration::from_millis(100));
                tries -= 1;
            }
        }
        if !add {
            return std::fs::remove_file(&p).ok().map(|_| format!("removed {}", p.display()));
        }
        let env: String = envs.iter().map(|(k, v)| format!("<key>{k}</key><string>{}</string>", xml(v))).collect();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{}</string><string>daemon</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{}</string>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>{env}</dict>
</dict></plist>
"#,
            xml(&bin.to_string_lossy()),
            // outside the secrets dir: the log holds no secrets and agents may read it
            xml(&home().join("Library/Logs/hilo.log").to_string_lossy())
        );
        std::fs::create_dir_all(p.parent()?).ok()?;
        std::fs::write(&p, plist).ok()?;
        let ok = run("launchctl", &["bootstrap", &domain, &p.to_string_lossy()]);
        Some(if ok { format!("launchd service {} (starts at login)", p.display()) } else { format!("wrote {} but launchctl refused it; run `hilo daemon` yourself", p.display()) })
    } else {
        linux_service(&home(), bin, add, zo_detected(), &mut |c, a| run(c, a), &mut || if crate::daemon_up() { Ok(()) } else { crate::spawn_daemon() })
    }
}

/// Rama Linux de service(): una unidad systemd de usuario, o en Zo Computer las instrucciones para
/// registrar un service `process` de Zo más el daemon arrancado ya (como `hilo up`).
#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn linux_service(home: &Path, bin: &Path, add: bool, zo: bool, run: &mut dyn FnMut(&str, &[&str]) -> bool, start: &mut dyn FnMut() -> Result<(), String>) -> Option<String> {
    let p = home.join(".config/systemd/user/hilo.service");
    if !add {
        if !p.exists() {
            return None;
        }
        run("systemctl", &["--user", "disable", "--now", "hilo.service"]);
        return std::fs::remove_file(&p).ok().map(|_| format!("removed {}", p.display()));
    }
    let envs = service_envs();
    if zo {
        let mut s = zo_instructions(bin, &envs);
        match start() {
            Ok(()) => s.push_str(&format!("\nthe daemon is running now (log: {})", crate::config::path("daemon.log").display())),
            Err(e) => s.push_str(&format!("\ncould not start the daemon ({e}); run `hilo up` yourself")),
        }
        return Some(s);
    }
    let env: String = envs.iter().map(|(k, v)| format!("Environment={k}={v}\n")).collect();
    let unit = format!(
        "[Unit]\nDescription=hilo: same code on all your machines\nAfter=network-online.target\n\n[Service]\nExecStart={} daemon\nRestart=always\nRestartSec=2\n{env}\n[Install]\nWantedBy=default.target\n",
        sh_quote(bin)
    );
    std::fs::create_dir_all(p.parent()?).ok()?;
    std::fs::write(&p, unit).ok()?;
    let ok = run("systemctl", &["--user", "daemon-reload"]) && run("systemctl", &["--user", "enable", "--now", "hilo.service"]);
    let user = std::env::var("USER").unwrap_or_default();
    let linger = run("loginctl", &["enable-linger", &user]);
    Some(match (ok, linger) {
        (true, true) => format!("systemd user service {} (runs without a login session)", p.display()),
        (true, false) => format!("systemd user service {} (enable lingering to keep it running after logout: `sudo loginctl enable-linger {user}`)", p.display()),
        _ => format!("wrote {} but systemctl failed; run `hilo daemon` yourself", p.display()),
    })
}

/// Windows: a per-user Run key, which needs no admin (an ONLOGON scheduled task does). The daemon
/// lets go of the console window it gets there (see `leave_own_console`).
// ponytail: no restart if the daemon dies (launchd KeepAlive, systemd Restart=always), and HILO_HOME and
// friends aren't carried (set them as user environment variables); a Scheduled Task XML could do both.
#[cfg(windows)]
fn service(bin: &Path, add: bool) -> Option<String> {
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    if !add {
        if !run("reg", &["delete", KEY, "/v", "hilo", "/f"]) {
            return None;
        }
        // stop the running daemon too (like `systemctl disable --now`), or ~/.hilo stays locked
        let me = format!("PID ne {}", std::process::id());
        run("taskkill", &["/F", "/IM", "hilo.exe", "/FI", &me]);
        return Some(format!(r"removed {KEY}\hilo"));
    }
    let cmd = format!("\"{}\" daemon", bin.display());
    if !run("reg", &["add", KEY, "/v", "hilo", "/t", "REG_SZ", "/d", &cmd, "/f"]) {
        return Some("could not write the Run key; run `hilo daemon` yourself".into());
    }
    let log = crate::config::path("daemon.log");
    let log = std::fs::OpenOptions::new().create(true).append(true).open(log).ok();
    let mut c = Command::new(bin);
    c.arg("daemon").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(log.map_or(std::process::Stdio::null(), Into::into));
    let started = crate::detach(&mut c).spawn().is_ok();
    Some(if started { format!(r"{KEY}\hilo (starts at logon)") } else { format!(r"wrote {KEY}\hilo but could not start it; run `hilo daemon` yourself") })
}

/// Restarts the background service, if this machine has one. False: there is none (or it failed).
#[cfg(unix)]
pub fn restart_service() -> bool {
    if cfg!(target_os = "macos") {
        home().join(format!("Library/LaunchAgents/{LABEL}.plist")).exists() && run("launchctl", &["kickstart", "-k", &format!("gui/{}/{LABEL}", unsafe { getuid() })])
    } else {
        home().join(".config/systemd/user/hilo.service").exists() && run("systemctl", &["--user", "restart", "hilo.service"])
    }
}

// ponytail: a Run key can't be asked to restart; `hilo remove` tells the user to restart the daemon
#[cfg(windows)]
pub fn restart_service() -> bool {
    false
}

pub fn install(bin: &Path, with_service: bool) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    v.extend(claude(bin, true));
    v.extend(codex(bin, true));
    v.extend(mcp_clients(bin, true));
    // HILO_NO_SERVICE=1: tests drive the wizard without touching the real launchd/systemd job
    if with_service && std::env::var("HILO_NO_SERVICE").as_deref() != Ok("1") {
        v.extend(service(bin, true));
    }
    v
}

pub fn uninstall(bin: &Path) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    v.extend(service(bin, false));
    v.extend(claude(bin, false));
    v.extend(codex(bin, false));
    v.extend(mcp_clients(bin, false));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn claude_settings_roundtrip() {
        let src = r#"{"model":"x","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"other"}]}]},"permissions":{"deny":["Bash(rm:*)"]}}"#;
        let mut j = Json::parse(src).unwrap();
        // add
        let hooks = j.entry("hooks", Json::Obj(vec![]));
        if let Json::Arr(a) = hooks.entry("PreToolUse", Json::Arr(vec![])) {
            a.push(Json::parse(r#"{"matcher":"Edit","hooks":[{"type":"command","command":"'/bin/hilo' hook pre"}]}"#).unwrap());
        }
        if let Json::Arr(d) = j.entry("permissions", Json::Obj(vec![])).entry("deny", Json::Arr(vec![])) {
            d.push(Json::s(DENY[0]));
        }
        strip_claude(&mut j);
        assert_eq!(j, Json::parse(src).unwrap());
    }

    #[test]
    #[cfg(unix)] // symlinks
    fn unreadable_files_are_left_alone_and_links_stay_links() {
        let d = std::env::temp_dir().join(format!("hilo-inst-{}", crate::crypto::hex(&crate::crypto::random::<4>())));
        std::fs::create_dir_all(&d).unwrap();
        let bad = d.join("AGENTS.md");
        std::fs::write(&bad, b"\xff not utf-8").unwrap();
        assert!(!marked_block(&bad, "<!-- hilo -->", "<!-- /hilo -->", Some("x")));
        assert_eq!(std::fs::read(&bad).unwrap(), b"\xff not utf-8");
        std::fs::write(d.join("real.toml"), "a = 1\n").unwrap();
        std::os::unix::fs::symlink(d.join("real.toml"), d.join("config.toml")).unwrap();
        assert!(marked_block(&d.join("config.toml"), "# >>> hilo", "# <<< hilo", Some("b = 2")));
        assert!(std::fs::symlink_metadata(d.join("config.toml")).unwrap().file_type().is_symlink());
        assert!(std::fs::read_to_string(d.join("real.toml")).unwrap().contains("b = 2"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn zo_needs_workspace_and_no_user_systemd() {
        assert!(is_zo(true, false));
        assert!(!is_zo(true, true));
        assert!(!is_zo(false, false));
        assert!(!is_zo(false, true));
    }

    #[test]
    #[cfg(unix)]
    fn zo_instructions_lines() {
        let envs = vec![("HILO_HOME".to_string(), "/x/h".to_string()), ("HILO_NOTIFY".to_string(), "0".to_string())];
        let t = zo_instructions(Path::new("/usr/bin/hilo"), &envs);
        let lines: Vec<&str> = t.lines().collect();
        for want in ["label: hilo", "mode: process", "entrypoint: /usr/bin/hilo daemon", "workdir: /home/workspace", "HILO_HOME=/x/h", "HILO_NOTIFY=0"] {
            assert!(lines.contains(&want), "{want} missing in {t}");
        }
        assert!(t.find("HILO_HOME=").unwrap() < t.find("HILO_NOTIFY=").unwrap());
        assert!(!t.contains("HILO_KEYCHAIN"));
    }

    /// (home, runner calls, start calls, result)
    #[cfg(unix)]
    fn linux(zo: bool, add: bool, unit: bool, start_ok: bool) -> (PathBuf, Vec<String>, usize, Option<String>) {
        let home = std::env::temp_dir().join(format!("hilo-zo-{}", crate::crypto::hex(&crate::crypto::random::<4>())));
        let p = home.join(".config/systemd/user/hilo.service");
        if unit {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
        }
        let mut calls = vec![];
        let mut starts = 0;
        let r = linux_service(&home, Path::new("/opt/hilo"), add, zo, &mut |c, a| {
            calls.push(format!("{c} {}", a.join(" ")));
            true
        }, &mut || {
            starts += 1;
            if start_ok { Ok(()) } else { Err("boom".into()) }
        });
        (home, calls, starts, r)
    }

    #[test]
    #[cfg(unix)]
    fn zo_starts_the_daemon_instead_of_systemd() {
        let (home, calls, starts, r) = linux(true, true, false, true);
        let r = r.unwrap();
        assert!(!home.join(".config/systemd/user/hilo.service").exists());
        assert!(calls.is_empty());
        assert_eq!(starts, 1);
        assert!(r.lines().any(|l| l == "mode: process") && r.contains("entrypoint: /opt/hilo daemon"));
        let (_, calls, starts, r) = linux(true, true, false, false);
        let r = r.unwrap();
        assert!(calls.is_empty() && starts == 1);
        assert!(r.contains("boom") && r.contains("hilo up"));
    }

    #[test]
    #[cfg(unix)]
    fn outside_zo_systemd_as_before() {
        let (home, calls, starts, r) = linux(false, true, false, true);
        let p = home.join(".config/systemd/user/hilo.service");
        assert!(std::fs::read_to_string(&p).unwrap().contains("ExecStart='/opt/hilo' daemon\nRestart=always"));
        let user = std::env::var("USER").unwrap_or_default();
        assert_eq!(calls, ["systemctl --user daemon-reload", "systemctl --user enable --now hilo.service", &format!("loginctl enable-linger {user}")]);
        assert_eq!(starts, 0);
        assert_eq!(r.unwrap(), format!("systemd user service {} (runs without a login session)", p.display()));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn removal_ignores_zo() {
        for zo in [true, false] {
            let (_, calls, starts, r) = linux(zo, false, false, true);
            assert!(r.is_none() && calls.is_empty() && starts == 0);
            let (home, calls, starts, r) = linux(zo, false, true, true);
            assert_eq!(calls, ["systemctl --user disable --now hilo.service"]);
            assert_eq!(starts, 0);
            assert!(r.unwrap().starts_with("removed ") && !home.join(".config/systemd/user/hilo.service").exists());
            std::fs::remove_dir_all(&home).unwrap();
        }
    }
}
