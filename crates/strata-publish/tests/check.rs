//! Task 3: read-only checks (publish.md §5.5, D3, D4).

mod support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use strata_publish::{Staged, check, stage};
use strata_types::{Code, CommitOid, RepoConfig};
use support::*;

const ORIGIN: &str = "refs/strata/remotes/origin/main";

/// A staged layout for `tool` (one edited file) in a session over `repos`.
fn staged(fx: &Fx, repos: &[&str]) -> (Staged, strata_types::SessionId) {
    fx.git_of("tool").fetch("origin", "main").unwrap();
    for r in repos {
        fx.git_of(r).fetch("origin", "main").unwrap();
    }
    let base = CommitOid::try_from(fx.read_ref("tool", ORIGIN).unwrap()).unwrap();
    let s = fx.new_session(repos);
    fx.edit(&s, "tool", &[("src/index.ts", b"export const a = 2\n")]);
    let c = fx.checkpoint(&s, "tool");
    let d = fx.deps_ctx("tool");
    let ss = fx.sessions();
    let ctx = fx.ctx(&d, &ss);
    let st = stage(&ctx, &group(vec![batch(&s, "tool", c.id, &["src/index.ts"])]), &base).unwrap();
    (st, s)
}

fn cfg_with(fx: &Fx, checks: &[String]) -> RepoConfig {
    let mut cfg = fx.config.repos[&repo_name("tool")].clone();
    cfg.checks = checks.to_vec();
    cfg
}

/// A check program that records its argv and cwd under `state/`.
fn recorder(fx: &Fx, name: &str, body: &str) -> String {
    let st = fx.sb.state.display();
    fx.sb.write_program(name, &format!("#!/bin/sh\necho \"$0 $*\" >> \"{st}/checks.log\"\n{body}\n"));
    fx.sb.bin.join(name).display().to_string()
}

fn log(fx: &Fx) -> String {
    fs::read_to_string(fx.sb.state.join("checks.log")).unwrap_or_default()
}

#[test]
fn check_mutating_command_is_config_error() {
    let fx = Fx::with(&["tool"]);
    let fmt = recorder(&fx, "fmt", "exit 0");
    let csfix = recorder(&fx, "cs-fix", "exit 0");
    let ok = recorder(&fx, "ok", "exit 0");
    let dir = fx.sb.root.join("nothing-here");
    for checks in [vec![ok.clone(), format!("{fmt} --write src")], vec![format!("{csfix} src"), ok.clone()]] {
        let e = check(&cfg_with(&fx, &checks), &dir).unwrap_err();
        assert_eq!(e.code, Code::CheckMutates, "{e:?}");
    }
    // `cs-fix --dry-run` is read-only.
    let cfg = cfg_with(&fx, &[format!("{csfix} --dry-run src")]);
    cfg.validate_commands().unwrap();
    assert_eq!(log(&fx), "", "no check process started");
    assert!(!dir.exists());
}

#[test]
fn check_failed_does_not_commit() {
    let fx = Fx::with(&["tool"]);
    let (st, _s) = staged(&fx, &["tool"]);
    let layout = st.layout_root().to_path_buf();
    let fail = recorder(&fx, "fails", "echo some output; echo to stderr >&2; exit 3");
    let never = recorder(&fx, "never", "exit 0");
    let e = check(&cfg_with(&fx, &[fail.clone(), never.clone()]), &st.worktree).unwrap_err();
    assert_eq!(e.code, Code::CheckFailed, "{e:?}");
    let d = e.detail.as_ref().unwrap();
    assert_eq!(d["command"], fail);
    assert_eq!(d["exit_code"], 3);
    let out = d["output_tail"].as_str().unwrap();
    assert!(out.contains("some output") && out.contains("to stderr"), "{out}");
    assert!(!log(&fx).contains("never"), "later checks do not run");
    assert!(!layout.exists());
    assert!(!st.worktree.join(".git").exists());
    assert_eq!(fx.read_ref("tool", &strata_publish::chain_ref("main")), None);

    // A layout that cannot be removed → Unknown, not CheckFailed.
    let (st, _s2) = staged(&fx, &["tool"]);
    // The check leaves a directory behind; while removing, it is swapped
    // for a symlink just before it is opened, so the removal cannot finish.
    let inner = st.worktree.join("inner");
    let mk = recorder(&fx, "leaves", &format!("mkdir -p '{}/x' && exit 1", inner.display()));
    let swap = inner.clone();
    strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
        if name == "inner" && swap.is_dir() && !swap.is_symlink() {
            fs::rename(&swap, swap.with_file_name("inner.gone")).unwrap();
            std::os::unix::fs::symlink("/nonexistent", &swap).unwrap();
        }
    })));
    let e = check(&cfg_with(&fx, &[mk]), &st.worktree).unwrap_err();
    strata_apfs::seams::set_before_open(None);
    assert_eq!(e.code, Code::Unknown, "{e:?}");
    let cause = &e.detail.as_ref().unwrap()["cause"];
    assert_eq!(cause["code"], "CheckFailed");
    assert_eq!(cause["detail"]["exit_code"], 1);
    assert!(st.layout_root().exists());
    fs::remove_dir_all(st.layout_root()).unwrap();
}

#[test]
fn failed_check_masks_credentials_before_returning_the_bounded_tail() {
    let fx = Fx::with(&["tool"]);
    let (st, _) = staged(&fx, &["tool"]);
    let fail = recorder(&fx, "typecheck", r#"
printf 'TOKEN=%027000d' 0
echo clipped-canary
echo 'Authorization: Bearer header-canary'
echo 'https://user:url-canary@example.invalid/'
echo 'DB_PASSWORD=settings-canary'
echo 'final diagnostic' >&2
exit 9"#);
    let command = format!("{fail} --token argument-canary");
    let error = check(&cfg_with(&fx, &[command]), &st.worktree).unwrap_err();
    assert_eq!(error.code, Code::CheckFailed);
    assert!(!serde_json::to_string(&error).unwrap().contains("canary"));
    let detail = error.detail.unwrap();
    assert_eq!(detail["exit_code"], 9);
    assert!(detail["command"].as_str().unwrap().contains("typecheck"));
    let tail = detail["output_tail"].as_str().unwrap();
    assert!(tail.ends_with("final diagnostic\n"));
    assert!(tail.len() <= strata_publish::CHECK_OUTPUT_TAIL);
}

#[test]
fn zero_checks_reports_zero_ran() {
    let fx = Fx::with(&["tool"]);
    let (st, _s) = staged(&fx, &["tool"]);
    assert_eq!(check(&cfg_with(&fx, &[]), &st.worktree).unwrap().ran, 0);
    let ok = recorder(&fx, "ok", "exit 0");
    assert_eq!(check(&cfg_with(&fx, &[ok.clone(), format!("{ok} again")]), &st.worktree).unwrap().ran, 2);
    assert!(st.worktree.exists(), "a passing check keeps the layout");
}

#[test]
fn sibling_layout_matches_workspace() {
    let fx = Fx::new();
    let (st, s) = staged(&fx, &["front", "tool"]);
    let out = fx.sb.state.join("sibling.txt");
    let probe = recorder(
        &fx,
        "probe",
        &format!(
            "{{ pwd -P; cd ../front && pwd -P; cd - >/dev/null; git rev-parse --show-toplevel; \
             git ls-files --error-unmatch bun.lock; cat ../front/package.json | head -1; }} > '{}' 2>&1",
            out.display()
        ),
    );
    let ran = check(&cfg_with(&fx, &[probe]), &st.worktree).unwrap();
    assert_eq!(ran.ran, 1);
    let text = fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let canon = |p: PathBuf| fs::canonicalize(p).unwrap().display().to_string();
    assert_eq!(lines[0], canon(st.worktree.clone()));
    assert_eq!(lines[1], canon(st.layout_root().join("front")));
    assert_ne!(lines[1], canon(fx.ws(&s, "front")));
    assert_eq!(lines[2], canon(st.worktree.clone()), "{text}");
    assert_eq!(lines[3], "bun.lock", "{text}");
    assert_eq!(lines[4], "{");
    assert!(st.worktree.join(".git").exists());
    assert!(!fx.ws(&s, "front").starts_with(st.layout_root()));
}

/// Review H3: a check that runs an executable present only in the
/// publishing repo's sealed deps set (`node_modules/.bin/lint`) finds it in
/// staging. The staged copy is a private clone (writing it leaves the
/// sealed set alone) and the deps dir does not enter the staged tree.
#[test]
fn staging_has_the_publishing_repos_sealed_deps() {
    let fx = Fx::with(&["tool"]);
    fx.sb.set_install_script(&format!(
        "{DEFAULT_INSTALL}\nprintf '#!/bin/sh\\nexit 0\\n' > node_modules/.bin/lint && chmod +x node_modules/.bin/lint || exit 1\n"
    ));
    let (st, s) = staged(&fx, &["tool"]);
    let lint = st.worktree.join("node_modules/.bin/lint");
    assert!(lint.is_file(), "the sealed deps are in staging");
    let ran = check(&cfg_with(&fx, &["node_modules/.bin/lint".to_string()]), &st.worktree).unwrap();
    assert_eq!(ran.ran, 1);

    // A private clone: the sealed set is untouched by a write in staging.
    let rec = fx.store().session(&s).unwrap().unwrap();
    let set = fx.store().deps_dir(&repo_name("tool"), &rec.manifest.repos[&repo_name("tool")].base.deps);
    let sealed = set.join("node_modules/x/index.js");
    let before = fs::read(&sealed).unwrap();
    fs::write(st.worktree.join("node_modules/x/index.js"), b"changed in staging\n").unwrap();
    assert_eq!(fs::read(&sealed).unwrap(), before);

    // Not part of the commit tree.
    let names = fx.sb.git(&fx.main("tool"), &["ls-tree", "-r", "--name-only", st.tree.as_str()]);
    assert!(!names.contains("node_modules"), "{names}");
}

#[test]
fn staging_seeds_the_checked_tree_only_and_never_the_index() {
    let mut fx = Fx::with(&["tool"]);
    let main = fx.main("tool");
    fx.sb.commit(&main, &[(".gitignore", b"node_modules/\nnext-env.d.ts\nconfig/*.local\n")], "ignore generated files");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    fx.sb.write(&main, "next-env.d.ts", b"generated\n");
    fx.sb.write(&main, "config/app.local", b"settings\n");
    fx.sb.write(&main, "config/other.local", b"private\n");
    fx.cfg_mut("tool").seed_files = Some(rps(&["next-env.d.ts", "config/app.local", "config/missing.local"]));
    let probe = recorder(&fx, "typecheck", r#"set -eu
test "$(cat next-env.d.ts)" = generated
test "$(cat config/app.local)" = settings
test ! -e config/other.local
test ! -e config/missing.local
test -z "$(git ls-files -- next-env.d.ts config)"
echo private-copy > next-env.d.ts"#);
    // The standalone staging API prepares the layout before the caller
    // supplies its commands to check(), as it does for sealed dependencies.
    let (st, s) = staged(&fx, &["tool"]);
    assert_eq!(check(&cfg_with(&fx, &[probe]), &st.worktree).unwrap().ran, 1);
    for dir in [main.clone(), fx.ws(&s, "tool")] {
        assert_eq!(fs::read(dir.join("next-env.d.ts")).unwrap(), b"generated\n");
    }
    let names = fx.sb.git(&main, &["ls-tree", "-r", "--name-only", st.tree.as_str()]);
    assert!(!names.contains("next-env.d.ts") && !names.contains("config/"), "{names}");
}

#[test]
fn check_seeds_reject_escapes_oversize_files_and_changes_to_tracking_or_ignores() {
    let fx = Fx::with(&["tool"]);
    let main = fx.main("tool");
    let (st, _) = staged(&fx, &["tool"]);
    let seed = |path: &str| {
        let mut cfg = cfg_with(&fx, &["true".into()]);
        cfg.seed_files = Some(rps(&[path]));
        strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree)
    };
    let outside = fx.sb.state.join(".DS_Store");
    fs::write(&outside, "must stay outside").unwrap();
    symlink(&fx.sb.state, main.join("source-link")).unwrap();
    symlink(&fx.sb.state, st.worktree.join("dest-link")).unwrap();
    fx.sb.write(&main, "dest-link/.DS_Store", b"source\n");
    assert_eq!(reason(&seed("source-link/.DS_Store").unwrap_err()), Some("symlink"));
    assert_eq!(reason(&seed("dest-link/.DS_Store").unwrap_err()), Some("parent_not_directory"));
    assert_eq!(fs::read_to_string(&outside).unwrap(), "must stay outside");
    let source = main.join(".DS_Store");
    for target in [outside.as_path(), std::path::Path::new("../outside"), std::path::Path::new("dest-link/.DS_Store")] {
        symlink(target, &source).unwrap();
        assert_eq!(reason(&seed(".DS_Store").unwrap_err()), Some("unsafe_seed_link"));
        fs::remove_file(&source).unwrap();
    }
    fs::File::create(&source).unwrap().set_len(16 * 1024 * 1024 + 1).unwrap();
    assert_eq!(seed(".DS_Store").unwrap_err().code, Code::TooLarge);
    assert!(!st.worktree.join(".DS_Store").exists());
    fs::remove_file(&source).unwrap();
    symlink("src/index.ts", &source).unwrap();
    seed(".DS_Store").unwrap();
    assert_eq!(fs::read_link(st.worktree.join(".DS_Store")).unwrap(), PathBuf::from("src/index.ts"));

    assert_eq!(reason(&seed("src/index.ts").unwrap_err()), Some("tracked"));
    fx.sb.write(&main, "not-ignored", b"private");
    assert_eq!(reason(&seed("not-ignored").unwrap_err()), Some("not_ignored"));
    assert_eq!(fs::read(st.worktree.join("src/index.ts")).unwrap(), b"export const a = 2\n");
}

#[test]
fn check_seed_source_must_stay_stable_during_the_copy_pass() {
    let fx = Fx::with(&["tool"]);
    let (st, _) = staged(&fx, &["tool"]);
    let source = fx.main("tool").join(".DS_Store");
    fs::write(&source, b"before").unwrap();
    let mut cfg = cfg_with(&fx, &["true".into()]);
    cfg.seed_files = Some(rps(&[".DS_Store", "missing-second-seed"]));
    // Change the already inspected source while inspecting the second
    // seed. Setting a fixed mtime makes this independent of clock resolution.
    strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
        if name == "missing-second-seed" {
            fs::write(&source, b"edited").unwrap();
            fs::File::open(&source).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
        }
    })));
    let result = strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree);
    strata_apfs::seams::set_before_open(None);
    let error = result.unwrap_err();
    assert_eq!(error.code, Code::Drift);
    assert_eq!(reason(&error), Some("seed_changed"));
    assert!(!st.worktree.join(".DS_Store").exists());
}

#[test]
fn check_seeds_detect_replacement_or_edit_even_with_the_original_size_and_mtime() {
    let fx = Fx::with(&["tool"]);
    let (st, _) = staged(&fx, &["tool"]);
    let mut cfg = cfg_with(&fx, &["true".into()]);
    cfg.seed_files = Some(rps(&[".DS_Store", "missing-second-seed"]));
    for replace in [true, false] {
        let source = fx.main("tool").join(".DS_Store");
        fs::write(&source, b"before").unwrap();
        let original = fs::metadata(&source).unwrap().modified().unwrap();
        strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
            if name == "missing-second-seed" {
                if replace {
                    let other = source.with_file_name("replacement");
                    fs::write(&other, b"edited").unwrap();
                    fs::rename(other, &source).unwrap();
                } else {
                    fs::write(&source, b"edited").unwrap();
                }
                fs::File::open(&source)
                    .unwrap()
                    .set_modified(original)
                    .unwrap();
            }
        })));
        let result =
            strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree);
        strata_apfs::seams::set_before_open(None);
        let error = result.unwrap_err();
        assert_eq!(error.code, Code::Drift);
        assert_eq!(reason(&error), Some("seed_changed"));
        assert!(!st.worktree.join(".DS_Store").exists());
    }
}

#[test]
fn check_seeds_detect_a_path_replaced_after_the_descriptor_was_copied() {
    let fx = Fx::with(&["tool"]);
    let (st, _) = staged(&fx, &["tool"]);
    let mut cfg = cfg_with(&fx, &["true".into()]);
    cfg.seed_files = Some(rps(&[".DS_Store"]));
    let source = fx.main("tool").join(".DS_Store");
    let copy = st.worktree.join(".DS_Store");
    fs::write(&source, "before").unwrap();
    let original = fs::metadata(&source).unwrap().modified().unwrap();
    strata_apfs::seams::set_before_open(Some(Box::new(move |_, name| {
        if name == ".DS_Store" && fs::read(&copy).is_ok_and(|bytes| bytes == b"before") {
            let replacement = source.with_file_name("replacement");
            fs::write(&replacement, "edited").unwrap();
            fs::File::open(&replacement).unwrap().set_modified(original).unwrap();
            fs::rename(replacement, &source).unwrap();
        }
    })));
    let result = strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree);
    strata_apfs::seams::set_before_open(None);
    let error = result.unwrap_err();
    assert_eq!(error.code, Code::Drift);
    assert_eq!(reason(&error), Some("seed_changed"));
    assert_eq!(fs::read(fx.main("tool").join(".DS_Store")).unwrap(), b"edited");
}

#[test]
fn check_seed_links_can_backtrack_over_a_real_directory_but_never_a_link_or_git() {
    let fx = Fx::with(&["tool"]);
    let (st, _) = staged(&fx, &["tool"]);
    let mut cfg = cfg_with(&fx, &["true".into()]);
    let seed = |cfg: &RepoConfig| {
        strata_session::seed_for_checks(cfg, fx.git_of("tool"), &st.worktree, &st.tree)
    };
    cfg.seed_files = Some(rps(&["config/.GiT/local"]));
    assert_eq!(reason(&seed(&cfg).unwrap_err()), Some("git_metadata"));
    cfg.seed_files = Some(rps(&[".DS_Store"]));
    let source = fx.main("tool").join(".DS_Store");
    symlink("src", st.worktree.join("alias")).unwrap();
    for target in [
        "alias/../src/index.ts",
        ".git/../src/index.ts",
        "src/.GiT/config",
    ] {
        symlink(target, &source).unwrap();
        assert_eq!(reason(&seed(&cfg).unwrap_err()), Some("unsafe_seed_link"));
        fs::remove_file(&source).unwrap();
    }
    symlink("src/../.gitignore", &source).unwrap();
    seed(&cfg).unwrap();
    assert_eq!(
        fs::read(st.worktree.join(".DS_Store")).unwrap(),
        fs::read(st.worktree.join(".gitignore")).unwrap()
    );
}

#[test]
fn check_seed_backtracking_uses_the_directories_the_copy_will_create() {
    let fx = Fx::with(&["tool"]);
    let main = fx.main("tool");
    let (st, _) = staged(&fx, &["tool"]);
    let mut cfg = cfg_with(&fx, &["true".into()]);
    cfg.seed_files = Some(rps(&[".DS_Store", "generated/.DS_Store"]));
    fx.sb.write(&main, "generated/.DS_Store", b"settings\n");
    let link = main.join(".DS_Store");
    symlink("generated/../src/index.ts", &link).unwrap();
    for _ in 0..2 {
        strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree).unwrap();
        assert_eq!(
            fs::read(st.worktree.join(".DS_Store")).unwrap(),
            fs::read(st.worktree.join("src/index.ts")).unwrap()
        );
        fs::remove_file(st.worktree.join(".DS_Store")).unwrap();
        fs::remove_file(st.worktree.join("generated/.DS_Store")).unwrap();
        fs::remove_dir(st.worktree.join("generated")).unwrap();
        cfg.seed_files.as_mut().unwrap().reverse();
    }
}

#[test]
fn check_seed_link_cannot_target_a_directory_created_by_another_seed() {
    let fx = Fx::with(&["tool"]);
    let main = fx.main("tool");
    let (st, _) = staged(&fx, &["tool"]);
    let mut cfg = cfg_with(&fx, &["true".into()]);
    cfg.seed_files = Some(rps(&[".DS_Store", "generated/.DS_Store"]));
    fx.sb.write(&main, "generated/.DS_Store", b"settings\n");
    symlink("generated", main.join(".DS_Store")).unwrap();
    let error = strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree)
        .unwrap_err();
    assert_eq!(reason(&error), Some("unsafe_seed_link"));
    assert!(!st.worktree.join(".DS_Store").is_symlink());
    assert!(!st.worktree.join("generated").exists());
}

#[test]
fn check_seed_links_cannot_form_a_second_hop_or_reach_git_metadata() {
    let fx = Fx::with(&["tool"]);
    let main = fx.main("tool");
    let (st, _) = staged(&fx, &["tool"]);
    let mut cfg = cfg_with(&fx, &["true".into()]);
    cfg.seed_files = Some(rps(&[".DS_Store", "sub/.DS_Store"]));
    fs::create_dir(main.join("sub")).unwrap();
    symlink("sub/.DS_Store", main.join(".DS_Store")).unwrap();
    symlink("../src/index.ts", main.join("sub/.DS_Store")).unwrap();
    for _ in 0..2 {
        let error = strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree).unwrap_err();
        assert_eq!(reason(&error), Some("unsafe_seed_link"));
        assert!(!st.worktree.join(".DS_Store").is_symlink());
        assert!(!st.worktree.join("sub/.DS_Store").is_symlink());
        cfg.seed_files.as_mut().unwrap().reverse();
    }
    fs::remove_file(main.join(".DS_Store")).unwrap();
    symlink(".git", main.join(".DS_Store")).unwrap();
    cfg.seed_files = Some(rps(&[".DS_Store"]));
    let error = strata_session::seed_for_checks(&cfg, fx.git_of("tool"), &st.worktree, &st.tree).unwrap_err();
    assert_eq!(reason(&error), Some("unsafe_seed_link"));
}

#[test]
fn check_seeds_honor_default_candidates_and_explicit_opt_out() {
    let mut fx = Fx::with(&["tool"]);
    let main = fx.main("tool");
    fx.sb.commit(&main, &[(".gitignore", b"node_modules/\n.env\n.env.local\n")], "ignore local settings");
    fx.sb.git(&main, &["push", "-q", "origin", "main"]);
    fx.sb.write(&main, ".env", b"seed\n");
    fx.sb.write(&main, "CLAUDE.md", b"not ignored\n");
    symlink("../outside", main.join(".env.local")).unwrap();
    fx.cfg_mut("tool").checks = vec!["true".into()];
    let (st, _) = staged(&fx, &["tool"]);
    assert_eq!(fs::read(st.worktree.join(".env")).unwrap(), b"seed\n");
    assert!(!st.worktree.join("CLAUDE.md").exists());
    assert!(!st.worktree.join(".env.local").is_symlink());
    fx.cfg_mut("tool").seed_files = Some(vec![]);
    let (other, _) = staged(&fx, &["tool"]);
    assert!(!other.worktree.join(".env").exists());
}

/// check-tmpdir: every check runs with TMPDIR/TMP/TEMP in `<layout>/+tmp`,
/// created before it runs; it leaves with the layout; no checks → no dir.
#[test]
fn checks_get_their_own_tmpdir_under_the_layout() {
    let fx = Fx::with(&["tool"]);
    let (st, _s) = staged(&fx, &["tool"]);
    let tmp = st.layout_root().join(strata_publish::CHECK_TMP_DIR);
    assert_eq!(check(&cfg_with(&fx, &[]), &st.worktree).unwrap().ran, 0);
    assert!(!tmp.exists(), "no checks, no temp dir");
    let out = fx.sb.state.join("tmp.txt");
    let probe = recorder(
        &fx,
        "tmpprobe",
        &format!(
            "printf '%s\\n%s\\n%s\\n' \"$TMPDIR\" \"$TMP\" \"$TEMP\" > '{o}' && test -d \"$TMPDIR\" && mkdir -p \"$TMPDIR/phpstan\" && echo x > \"$TMPDIR/phpstan/resultCache.php\"",
            o = out.display()
        ),
    );
    assert_eq!(check(&cfg_with(&fx, &[probe.clone(), probe.clone()]), &st.worktree).unwrap().ran, 2);
    let text = fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], format!("{}/", tmp.display()));
    assert_eq!(lines[1], tmp.display().to_string());
    assert_eq!(lines[2], tmp.display().to_string());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(tmp.join("phpstan/resultCache.php").exists());
    strata_publish::remove_layout(&fx.sb.root, &strata_types::RepoPath::try_from(
        st.layout_root().strip_prefix(&fx.sb.root).unwrap().to_string_lossy().into_owned()).unwrap()).unwrap();
    assert!(!tmp.exists(), "the temp dir leaves with the layout");

    // A second publish gets a fresh dir: nothing of the first one's cache.
    let (st2, _s2) = staged(&fx, &["tool"]);
    let tmp2 = st2.layout_root().join(strata_publish::CHECK_TMP_DIR);
    assert_ne!(tmp, tmp2);
    let seen = fx.sb.state.join("seen.txt");
    let look = recorder(&fx, "look", &format!("ls -A \"$TMPDIR\" > '{}'; exit 1", seen.display()));
    let e = check(&cfg_with(&fx, &[look]), &st2.worktree).unwrap_err();
    assert_eq!(e.code, Code::CheckFailed, "{e:?}");
    assert_eq!(fs::read_to_string(&seen).unwrap(), "", "starts empty");
    assert!(!tmp2.exists() && !st2.layout_root().exists(), "removed with the layout on CheckFailed");
}

/// check-tmpdir: a `+tmp` that cannot be made (a file is in the way) fails
/// like a spawn error, names the path, runs nothing, removes the layout.
/// An inherited XDG_CACHE_HOME reaches the check unchanged.
#[test]
fn tmpdir_in_the_way_is_a_check_failure_and_xdg_is_kept() {
    let fx = Fx::with(&["tool"]);
    let (st, _s) = staged(&fx, &["tool"]);
    let tmp = st.layout_root().join(strata_publish::CHECK_TMP_DIR);
    fs::write(&tmp, b"not a dir").unwrap();
    let ran = recorder(&fx, "ran", "exit 0");
    let e = check(&cfg_with(&fx, &[ran]), &st.worktree).unwrap_err();
    assert_eq!(e.code, Code::CheckFailed, "{e:?}");
    let detail = e.detail.as_ref().unwrap();
    assert!(detail["exit_code"].is_null());
    assert_eq!(detail["output_tail"], "");
    let msg = detail["spawn_error"].as_str().unwrap().to_string();
    assert!(msg.contains("+tmp"), "{msg}");
    assert_eq!(log(&fx), "", "no check process started");
    assert!(!st.layout_root().exists());

    let (st, _s2) = staged(&fx, &["tool"]);
    let out = fx.sb.state.join("xdg.txt");
    let probe = recorder(&fx, "xdg", &format!("printf '%s' \"${{XDG_CACHE_HOME-unset}}\" > '{}'", out.display()));
    let want = std::env::var("XDG_CACHE_HOME").unwrap_or_else(|_| "unset".into());
    check(&cfg_with(&fx, &[probe]), &st.worktree).unwrap();
    assert_eq!(fs::read_to_string(&out).unwrap(), want);
}
