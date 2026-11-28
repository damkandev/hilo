//! s5-u3: what `scripts/e2e-drive.sh` and CI must say about symlinks.
//!
//! These tests only read the two files: the script must make the two links, carry the eight
//! checks under their exact descriptions (as the first argument of `wait_for` or the argument of
//! `ok`), and CI's `test` job must run the script on the release binary right after building it.
//! No daemon starts here: running the script for real is part of the test command
//! (`bash scripts/e2e-drive.sh target/release/hilo`).
use std::path::Path;

fn read(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display())).replace("\r\n", "\n")
}

/// The script's code: no blank lines, no comment lines.
fn code() -> Vec<String> {
    read("scripts/e2e-drive.sh").lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect()
}

fn assert_runs(command: &str) {
    assert!(code().iter().any(|l| l.contains(command)), "scripts/e2e-drive.sh must run, literally: {command}");
}

/// A check with this exact description: `wait_for "DESCRIPTION" ...` or `ok "DESCRIPTION"`.
fn assert_checks(description: &str) {
    let forms = [format!("wait_for \"{description}\""), format!("wait_for '{description}'"), format!("ok \"{description}\""), format!("ok '{description}'")];
    assert!(
        code().iter().any(|l| forms.iter().any(|f| l.contains(f.as_str()))),
        "scripts/e2e-drive.sh must have a check described exactly as {description:?} (first argument of wait_for, or argument of ok)"
    );
}

#[test]
fn the_script_links_claude_md_to_agents_md_on_mac() {
    assert_runs(r#"ln -s AGENTS.md "$A/CLAUDE.md""#);
}

#[test]
fn the_script_makes_an_absolute_link_on_mac() {
    assert_runs(r#"ln -s /etc/passwd "$A/x""#);
}

#[test]
fn check_1_a_relative_symlink_reaches_devbox() {
    assert_checks("a relative symlink reaches devbox as a symlink with the same target");
}

#[test]
fn check_2_a_changed_target_reaches_devbox() {
    assert_checks("a changed symlink target reaches devbox");
}

#[test]
fn check_3_hilo_log_shows_link_versions() {
    assert_checks("hilo log shows a link version as -> target");
}

#[test]
fn check_4_a_deleted_symlink_is_deleted_on_devbox() {
    assert_checks("a deleted symlink is deleted on devbox");
}

#[test]
fn check_5_restore_brings_the_symlink_back() {
    assert_checks("hilo restore brings the symlink back as a symlink");
}

#[test]
fn check_6_the_restored_symlink_syncs_back_to_mac() {
    assert_checks("the restored symlink syncs back to mac");
}

#[test]
fn check_7_an_absolute_symlink_stays_on_mac() {
    assert_checks("an absolute symlink stays on mac");
}

#[test]
fn check_8_a_committed_symlink_reaches_devbox() {
    assert_checks("a committed symlink reaches devbox and git status is clean on both");
}

#[test]
fn the_script_still_ends_with_the_pass_line() {
    let code = code();
    let last = code.last().expect("scripts/e2e-drive.sh is empty");
    assert!(last.contains("PASS: $PASS checks"), "the script's last command must still print `PASS: N checks`, found: {last}");
}

#[test]
fn ci_runs_the_script_on_the_release_binary_after_building_it() {
    const RUN: &str = "run: bash scripts/e2e-drive.sh target/release/hilo";
    let ci = read(".github/workflows/ci.yml");
    let lines: Vec<&str> = ci.lines().collect();
    // the `test` job: from its header to the next key at the same depth
    let start = lines.iter().position(|l| l.trim_end() == "  test:").expect("ci.yml has no `test` job");
    let job_header = |l: &&str| l.starts_with("  ") && !l[2..].starts_with([' ', '#']) && !l.trim().is_empty();
    let end = lines[start + 1..].iter().position(|l| job_header(l)).map_or(lines.len(), |i| start + 1 + i);
    let job = &lines[start..end];
    let build = job.iter().position(|l| l.contains("cargo build --release --offline --locked")).expect("the `test` job no longer builds the release binary");
    let step = job.iter().position(|l| {
        let t = l.trim();
        t == RUN || t.strip_prefix("- ") == Some(RUN)
    });
    let step = step.unwrap_or_else(|| panic!("the `test` job of ci.yml needs a step whose run is exactly: bash scripts/e2e-drive.sh target/release/hilo"));
    assert!(step > build, "the e2e step must come after the `cargo build --release --offline --locked` step");
}
