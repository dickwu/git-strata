//! Real CLI under a throw-away HOME, with no daemon, config or inherited XDG lock.
mod support;

use std::fs;
use std::os::unix::fs::symlink;

use serde_json::Value;
use strata_daemon::skill::{FILES, VERSION};
use support::doctor::{assert_check, assert_step};
use support::tree::Tree;
use support::{Home, Run};

const DIR: &str = ".agents/skills/git-strata";
const STATE: &str = ".agents/.git-strata-skill.json";

fn cli(home: &Home, args: &[&str]) -> Run {
    Run::from(home.cmd(args).output().unwrap()).with_args(args)
}

fn location(status: &Value, agent: &str) -> String {
    let locations = status["locations"].as_array().unwrap();
    locations.iter().find(|v| v["agent"] == agent).unwrap()["status"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn show_is_embedded_markdown_even_without_home_and_never_reads_an_arbitrary_path() {
    let home = Home::new();
    let before = Tree::of(home.path());
    let show = |args: &[&str]| {
        Run::from(
            home.cmd(args)
                .env_remove("HOME")
                .env_remove("XDG_STATE_HOME")
                .output()
                .unwrap(),
        )
    };
    assert_eq!(show(&["skill", "show"]).stdout, FILES[0].1);
    for &(name, text) in FILES {
        let run = show(&["skill", "show", name]);
        assert_eq!(run.code, 0);
        assert_eq!(run.stdout, text);
    }
    assert_eq!(
        show(&["skill", "show", "../.gitconfig"]).reason(),
        "skill_file"
    );
    for action in ["status", "update", "install"] {
        assert_eq!(show(&["skill", action]).reason(), "no_home");
    }
    let bad = cli(
        &home,
        &["skill", "install", "--agent", "claude-code,../bad"],
    );
    assert_eq!(bad.err_code(), "InvalidInput");
    assert_eq!(bad.reason(), "skill_agent");
    assert_eq!(
        cli(&home, &["skill", "no-such-command"]).env()["error"]["detail"]["group"],
        "skill"
    );
    before.assert_same(home.path());
}

#[test]
fn explicit_install_targets_only_named_missing_locations_and_update_honors_force() {
    let home = Home::new();
    let before = Tree::of(home.path());
    let status = cli(&home, &["skill", "status"]).ok();
    assert_eq!(status, cli(&home, &["skill", "status", "--json"]).ok());
    assert_eq!(status["embedded_version"], VERSION);
    assert_eq!(status["auto_update"], true);
    assert_eq!(location(&status, "agents"), "missing");
    assert_eq!(
        cli(&home, &["skill", "update", "--force"]).ok()["installed"],
        0
    );
    before.assert_same(home.path());
    let installed = cli(
        &home,
        &[
            "skill",
            "install",
            "--agent",
            "cc-switch,gemini",
            "--agent",
            "claude-code",
        ],
    )
    .ok();
    assert_eq!(installed["installed"], 3);
    assert!(!home.path().join(DIR).exists());
    assert!(!home.path().join(".cursor").exists());
    let status = cli(&home, &["skill", "status"]).ok();
    for id in ["cc-switch", "gemini", "claude-code"] {
        assert_eq!(location(&status, id), "current");
    }
    assert_eq!(
        cli(&home, &["skill", "update"]).ok()["updated"],
        serde_json::json!([])
    );
    assert_eq!(
        cli(&home, &["skill", "update", "--force"]).ok()["updated"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(!home.path().join(DIR).exists());
}

#[test]
fn doctor_reports_drift_and_last_failure_without_touching_any_files() {
    let home = Home::new();
    cli(&home, &["skill", "install"]).ok();
    let doctor = || {
        let before = Tree::of(home.path());
        let report = cli(&home, &["doctor", "--json"]).ok();
        before.assert_same(home.path());
        report
    };
    assert_check(&doctor(), "skill/sync", "pass", "ok");
    let file = home.path().join(DIR).join("SKILL.md");
    fs::write(&file, "custom").unwrap();
    let report = doctor();
    assert_check(&report, "skill/sync", "warn", "skill_drift");
    assert_step(&report, "skill/sync", "agent", "git-strata skill update");
    assert_eq!(
        location(&cli(&home, &["skill", "status"]).ok(), "agents"),
        "modified"
    );
    assert_eq!(
        cli(&home, &["skill", "auto-update", "off"]).ok()["auto_update"],
        false
    );
    let update = cli(&home, &["skill", "update"]).ok();
    assert_eq!(update["auto_update"], false);
    assert_eq!(update["backups"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), FILES[0].1);
    let state = home.path().join(STATE);
    let mut data: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    data["last_error"] = "ReadOnly".into();
    fs::write(&state, data.to_string()).unwrap();
    assert_check(&doctor(), "skill/sync", "warn", "skill_sync_failed");
    cli(&home, &["skill", "update"]).ok();
    assert_check(&doctor(), "skill/sync", "pass", "ok");
    assert_eq!(
        cli(&home, &["skill", "auto-update", "on"]).ok()["auto_update"],
        true
    );
}

#[test]
fn a_state_or_writer_symlink_cannot_redirect_an_explicit_update() {
    let home = Home::new();
    let agents = home.path().join(".agents");
    fs::create_dir_all(&agents).unwrap();
    let other = home.path().join("outside");
    fs::write(&other, "untouched").unwrap();
    for name in [".git-strata-skill.json", ".git-strata-skill.lock"] {
        let link = agents.join(name);
        symlink(&other, &link).unwrap();
        assert_ne!(cli(&home, &["skill", "install"]).code, 0);
        assert!(link.is_symlink());
        assert!(!home.path().join(DIR).exists());
        assert_eq!(fs::read(&other).unwrap(), b"untouched");
        fs::remove_file(link).unwrap();
    }
}

#[test]
fn doctor_reports_preflight_failures_even_when_the_skill_is_current() {
    let home = Home::new();
    cli(&home, &["skill", "install"]).ok();
    let before = Tree::of(home.path());
    let invalid_xdg = |args: &[&str]| {
        Run::from(
            home.cmd(args)
                .env("XDG_STATE_HOME", "relative")
                .output()
                .unwrap(),
        )
        .ok()
    };
    assert_check(
        &invalid_xdg(&["doctor", "--json"]),
        "skill/sync",
        "warn",
        "skill_sync_failed",
    );
    assert_eq!(
        invalid_xdg(&["skill", "status"])["blocked_reason"],
        "skill_xdg"
    );
    before.assert_same(home.path());
    let writer = home.path().join(".agents/.git-strata-skill.lock");
    fs::remove_file(&writer).unwrap();
    symlink(home.path().join("outside"), &writer).unwrap();
    let before = Tree::of(home.path());
    assert_check(
        &cli(&home, &["doctor", "--json"]).ok(),
        "skill/sync",
        "warn",
        "skill_sync_failed",
    );
    assert_eq!(
        cli(&home, &["skill", "status"]).ok()["blocked_reason"],
        "skill_writer"
    );
    before.assert_same(home.path());
}

#[test]
fn a_read_only_state_parent_is_visible_without_creating_a_writer() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    cli(&home, &["skill", "install"]).ok();
    let agents = home.path().join(".agents");
    let writer = agents.join(".git-strata-skill.lock");
    fs::remove_file(&writer).unwrap();
    let permissions = fs::metadata(&agents).unwrap().permissions();
    fs::set_permissions(&agents, fs::Permissions::from_mode(0o555)).unwrap();
    let before = Tree::of(home.path());
    let status = cli(&home, &["skill", "status"]).ok();
    let doctor = cli(&home, &["doctor", "--json"]).ok();
    before.assert_same(home.path());
    fs::set_permissions(agents, permissions).unwrap();
    assert!(!writer.exists());
    assert_eq!(status["blocked_reason"], "skill_writer");
    assert_check(&doctor, "skill/sync", "warn", "skill_sync_failed");
}

#[test]
fn unset_home_refuses_writes_even_with_an_absolute_xdg_lock() {
    let home = Home::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir(xdg.path().join("skills")).unwrap();
    fs::write(
        xdg.path().join("skills/.skill-lock.json"),
        br#"{"skills":{"git-strata":true}}"#,
    )
    .unwrap();
    let before = Tree::of(xdg.path());
    for args in [
        &["skill", "install"][..],
        &["skill", "update"],
        &["skill", "auto-update", "off"],
    ] {
        let run = Run::from(
            home.cmd(args)
                .env_remove("HOME")
                .env("XDG_STATE_HOME", xdg.path())
                .output()
                .unwrap(),
        );
        assert_eq!(run.reason(), "no_home");
    }
    before.assert_same(xdg.path());
}

#[test]
fn ordinary_dev_commands_cannot_auto_write() {
    let home = Home::new();
    let dir = home.path().join(DIR);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "from a different version").unwrap();
    let before = Tree::of(home.path());
    for args in [
        &["--help"][..],
        &["--version"],
        &["help", "skill"],
        &["skill", "status"],
        &["ls"],
        &["doctor", "--json"],
        &["--internal-skill-sync", VERSION],
        &[
            "--internal-skill-sync",
            VERSION,
            "0123456789abcdef0123456789abcdef01234567",
        ],
    ] {
        let _ = cli(&home, args);
        before.assert_same(home.path());
    }
}

#[test]
fn a_separate_process_holding_the_writer_lock_prevents_cli_changes() {
    use std::os::fd::AsRawFd;

    let home = Home::new();
    cli(&home, &["skill", "install"]).ok();
    let file = home.path().join(DIR).join("SKILL.md");
    fs::write(&file, "local").unwrap();
    let lock = fs::File::open(home.path().join(".agents/.git-strata-skill.lock")).unwrap();
    // SAFETY: lock is a live, owned descriptor until the explicit drop below.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let before = Tree::of(home.path());
    let busy = cli(&home, &["skill", "update", "--force"]);
    assert_eq!(busy.err_code(), "Busy");
    assert_eq!(busy.reason(), "skill_busy");
    before.assert_same(home.path());
    drop(lock);
    let updated = cli(&home, &["skill", "update"]).ok();
    assert_eq!(updated["updated"], serde_json::json!(["agents"]));
    assert_eq!(fs::read_to_string(file).unwrap(), FILES[0].1);
}

#[test]
fn the_shell_xdg_lock_wins_and_an_absolute_external_state_root_is_supported() {
    let home = Home::new();
    let external = tempfile::tempdir().unwrap();
    let xdg = external.path().canonicalize().unwrap();
    let dir = xdg.join("skills");
    fs::create_dir_all(&dir).unwrap();
    let chosen = dir.join(".skill-lock.json");
    let fallback = home.path().join(".agents/.skill-lock.json");
    fs::create_dir_all(fallback.parent().unwrap()).unwrap();
    let original = br#"{"skills":{"git-strata":{},"keep":{}},"version":3}"#;
    for file in [&chosen, &fallback] {
        fs::write(file, original).unwrap();
    }
    let run = Run::from(
        home.cmd(&["skill", "install"])
            .env("XDG_STATE_HOME", &xdg)
            .output()
            .unwrap(),
    );
    let result = run.ok();
    assert_eq!(
        fs::read(&chosen).unwrap(),
        br#"{"skills":{"keep":{}},"version":3}"#
    );
    assert_eq!(fs::read(&fallback).unwrap(), original);
    assert_eq!(
        fs::read(result["backups"][0].as_str().unwrap()).unwrap(),
        original
    );
    assert_eq!(
        dir.read_dir().unwrap().count(),
        2,
        "lock plus backup, no staging or mutex"
    );
}

#[test]
fn skill_sync_and_memory_health_are_independent_and_never_refresh_each_other() {
    use std::os::unix::fs::PermissionsExt;
    use support::live::Live;
    let lv = Live::new(&["api"], &[("a", b"fixture")]);
    lv.serve(|_| {
        let id = lv.new_session("private-ticket", "api");
        let ws = lv.ws(&id, "api");
        let home = &lv.home;
        cli(home, &["skill", "install"]).ok();
        let memory = lv.root.join("memory");
        fs::create_dir(&memory).unwrap();
        fs::set_permissions(&memory, fs::Permissions::from_mode(0o755)).unwrap();
        let agents = home.path().join(".agents");
        let current = Tree::of(&agents);
        let unhealthy = cli(home, &["doctor", "--json"]).ok();
        assert_check(&unhealthy, "memory/root", "warn", "memory_root");
        assert_check(&unhealthy, "skill/sync", "pass", "ok");
        current.assert_same(&agents);

        fs::set_permissions(&memory, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(home.path().join(DIR).join("SKILL.md"), "private-local-edit").unwrap();
        let before = Tree::of(&agents);
        let vault = Tree::of(&memory);
        for args in [
            &["memory", "query", "private-search"][..],
            &["memory", "lint"],
        ] {
            let run = lv.run_in(&ws, args);
            assert_eq!(run.ok()["repos"][0]["state"], "empty");
            assert!(run.stderr.is_empty() && !run.stdout.contains("private-"));
        }
        let drift = cli(home, &["doctor", "--session", id.as_str(), "--json"]).ok();
        assert_check(&drift, "memory/root", "pass", "ok");
        assert_check(&drift, "repo:api/memory", "pass", "empty");
        assert_check(&drift, "skill/sync", "warn", "skill_drift");
        before.assert_same(&agents);
        vault.assert_same(&memory);
    });
}
