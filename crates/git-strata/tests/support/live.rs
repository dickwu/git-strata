//! An in-process git-stratad for the end-to-end tests: the real startup,
//! handlers and socket protocol, with the confirm seams scripted
//! (strata_daemon::seams). The socket is the cli's own
//! `$HOME/Library/Application Support/git-strata/daemon.sock` under a
//! short /tmp HOME; repositories, bare origins and the store live in a
//! subdirectory of the same fixture. No launchd, no network remote.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use strata_daemon::handlers;
use strata_daemon::seams::{Confirmer, FakeClock, PromptLog, ScriptedAuth, Verdict};
use strata_daemon::startup::{self, Core, Daemon, Options};
use strata_types::{RepoName, SessionId};

use super::{Home, Run, git};

pub struct Live {
    pub home: Home,
    sandbox: tempfile::TempDir,
    pub sb: PathBuf,
    pub root: PathBuf,
    pub repos: BTreeMap<String, PathBuf>,
    /// Repos configured as bun projects (deps dir `node_modules`).
    pub deps_repos: Vec<String>,
    /// The fake `bun` lives here; it is first on the install PATH.
    pub bin: PathBuf,
    pub alerts: Arc<Mutex<Vec<String>>>,
    /// The method of every request the in-process daemon received.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// One-shot hooks run (with the daemon's core) just before the next
    /// request of the named method is handled.
    pub on_request: Arc<Mutex<Vec<(String, OnRequest)>>>,
}

pub type OnRequest = Box<dyn FnOnce(&Core) + Send>;

impl Drop for Live {
    /// Sealed sets are 0555: make directories writable so the sandbox goes.
    fn drop(&mut self) {
        fn writable(p: &Path) {
            let Ok(m) = fs::symlink_metadata(p) else {
                return;
            };
            if !m.is_dir() {
                return;
            }
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    writable(&e.path());
                }
            }
        }
        writable(&self.sb);
    }
}

impl Live {
    /// Repos `names`, each with `files` committed on main and pushed to a
    /// local bare origin; config.toml written (push and confirm off).
    pub fn new(names: &[&str], files: &[(&str, &[u8])]) -> Live {
        Live::with_deps(names, files, &[])
    }

    /// As `new`; the repos in `deps` are also bun projects: `package.json`
    /// and `bun.lock` committed, `node_modules/` ignored, installed by a
    /// fake `bun` that writes `node_modules/x`.
    pub fn with_deps(names: &[&str], files: &[(&str, &[u8])], deps: &[&str]) -> Live {
        let home = Home::new();
        let sandbox = tempfile::Builder::new()
            .prefix("strata-cli-")
            .tempdir_in(home.path())
            .expect("sandbox");
        let sb = fs::canonicalize(sandbox.path()).unwrap();
        let root = sb.join("strata");
        let mut repos = BTreeMap::new();
        for n in names {
            let p = sb.join(n);
            fs::create_dir_all(&p).unwrap();
            git(&p, home.path(), &["init", "-q"]);
            let bun = deps.contains(n);
            write(
                &p,
                ".gitignore",
                if bun {
                    b".DS_Store\nnode_modules/\n"
                } else {
                    b".DS_Store\n"
                },
            );
            git(&p, home.path(), &["add", "-f", "--", ".gitignore"]);
            let project: &[(&str, &[u8])] = if bun {
                &[
                    ("package.json", PACKAGE_JSON.as_bytes()),
                    ("bun.lock", b"lock v1\n"),
                ]
            } else {
                &[]
            };
            for (rel, content) in files.iter().chain(project) {
                write(&p, rel, content);
                git(&p, home.path(), &["add", "-f", "--", rel]);
            }
            git(&p, home.path(), &["commit", "-q", "-m", "initial"]);
            let origin = sb.join(format!("{n}-origin.git"));
            git(
                &sb,
                home.path(),
                &["init", "-q", "--bare", origin.to_str().unwrap()],
            );
            git(
                &p,
                home.path(),
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            git(&p, home.path(), &["push", "-q", "origin", "main"]);
            repos.insert(n.to_string(), p);
        }
        let bin = sb.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let bun = bin.join("bun");
        fs::write(&bun, FAKE_BUN).unwrap();
        fs::set_permissions(&bun, fs::Permissions::from_mode(0o755)).unwrap();
        let deps_repos = deps.iter().map(|s| s.to_string()).collect();
        let live = Live {
            home,
            sandbox,
            sb,
            root,
            repos,
            deps_repos,
            bin,
            alerts: Arc::new(Mutex::new(Vec::new())),
            requests: Arc::new(Mutex::new(Vec::new())),
            on_request: Arc::new(Mutex::new(Vec::new())),
        };
        live.write_config();
        live
    }

    pub fn write_config(&self) {
        self.write_config_guarded(&[]);
    }

    /// config.toml where the repos in `guarded` push, confirm and deploy
    /// on push (the confirm-class fixture); the others do none of these.
    pub fn write_config_guarded(&self, guarded: &[&str]) {
        // Auto-close off: a Live test asserts what stays open after a publish.
        // `live_product_default_closes_on_publish` takes this table out.
        let mut t = format!(
            "[paths]\nroot = {:?}\n\n[publish]\nauto_close = false\n",
            self.root.to_string_lossy()
        );
        for (n, p) in &self.repos {
            let g = guarded.contains(&n.as_str());
            let deps = if self.deps_repos.contains(n) {
                "deps_dirs = [\"node_modules\"]\nseed_caches = []\ninstall_inputs = [\"package.json\", \"bun.lock\"]\ninstall = \"bun install --frozen-lockfile\""
            } else {
                "deps_dirs = []"
            };
            t.push_str(&format!(
                "\n[repo.{n}]\npath = {p:?}\ndefault_branch = \"main\"\n{deps}\ndeploy_on_push = {g}\n\n[repo.{n}.publish]\nbranch = \"main\"\npush = {g}\nconfirm = {g}\n\n[repo.{n}.rebase]\nquiet_secs = 0\n",
                p = p.to_string_lossy(),
            ));
        }
        fs::write(self.home.config_dir().join("config.toml"), &t).unwrap();
    }

    fn options(&self) -> Options {
        let alerts = self.alerts.clone();
        let home = self.home.canon();
        let config_dir = strata_daemon::config_dir_for_home(&home);
        Options {
            lock_wait: Duration::from_millis(500),
            install_path: format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()),
            alert: Arc::new(move |l: &str| alerts.lock().unwrap().push(l.to_string())),
            reconcile_every: strata_daemon::RECONCILE_EVERY,
            catch_up_every: strata_daemon::CATCH_UP_EVERY,
            config_poll_every: Duration::from_millis(50),
            background_main_sync: false,
            ..strata_daemon::fixture::WorkerFixture::new(&home, &home, &config_dir)
                .unwrap()
                .options()
        }
    }

    /// Start the daemon, run `f` with it serving, stop it (also on panic).
    pub fn serve<R>(&self, f: impl FnOnce(&Core) -> R) -> R {
        self.serve_with(vec![], f)
    }

    pub fn serve_with<R>(&self, verdicts: Vec<Verdict>, f: impl FnOnce(&Core) -> R) -> R {
        self.serve_scripted(verdicts, |c, _| f(c))
    }

    /// Run the real background loops (including webhook delivery) instead of
    /// the request observer. Other tests keep the RPC-only server by default.
    pub fn serve_with_background<R>(&self, f: impl FnOnce(&Core) -> R) -> R {
        self.serve_inner(vec![], true, |d, _| f(d.core))
    }

    /// As `serve`, for a test that makes the background passes itself.
    pub fn serve_daemon<R>(&self, f: impl FnOnce(&Daemon<'_>) -> R) -> R {
        self.serve_inner(vec![], false, |d, _| f(d))
    }

    /// As `serve_with`, also handing `f` the authenticator's prompt log.
    /// Every request's method is appended to `self.requests`.
    pub fn serve_scripted<R>(
        &self,
        verdicts: Vec<Verdict>,
        f: impl FnOnce(&Core, &PromptLog) -> R,
    ) -> R {
        self.serve_inner(verdicts, false, |d, log| f(d.core, log))
    }

    fn serve_inner<R>(
        &self,
        verdicts: Vec<Verdict>,
        background: bool,
        f: impl FnOnce(&Daemon<'_>, &PromptLog) -> R,
    ) -> R {
        let auth = ScriptedAuth::new(true, Ok(()), verdicts);
        let log = auth.log();
        let c = Confirmer::with_seams(
            auth,
            FakeClock::new(),
            Duration::from_secs(2),
            Duration::from_millis(200),
        );
        // A repo with no pin needs confirmation: pin the first config as if
        // a human had accepted it; later writes go through tighten/pending.
        let pins = self.home.config_dir().join("pins.json");
        if !pins.exists() {
            let c = strata_types::Config::parse(
                &fs::read_to_string(self.home.config_dir().join("config.toml")).unwrap(),
            )
            .expect("fixture config");
            let repos: serde_json::Map<String, serde_json::Value> = c
                .repos
                .iter()
                .map(|(n, rc)| {
                    (
                        n.as_str().to_string(),
                        serde_json::json!({ "deploy_on_push": rc.deploy_on_push, "confirm": rc.publish.confirm, "push": rc.publish.push }),
                    )
                })
                .collect();
            fs::write(
                pins,
                serde_json::to_string_pretty(&serde_json::json!({ "repos": repos })).unwrap(),
            )
            .unwrap();
        }
        let opts = self.options();
        let fixture = opts.fixture.clone().unwrap();
        let core = startup::prepare(opts, c, &move |p| fixture.open_git(p)).expect("prepare");
        let d = Daemon::start(&core).expect("daemon start");
        let listener = startup::bind(&core.opts.socket).expect("bind");
        let ext = AtomicBool::new(false);
        let requests = self.requests.clone();
        let hooks = self.on_request.clone();
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                if background {
                    return handlers::serve(&d, &listener, &ext);
                }
                let trackers = handlers::Trackers::new(&core);
                let r = {
                    let server = handlers::Server::new(&d, &trackers);
                    server.serve(&listener, &ext, &|req| {
                        let name = req.method.name().to_string();
                        let hook = {
                            let mut h = hooks.lock().unwrap();
                            h.iter()
                                .position(|(m, _)| *m == name)
                                .map(|i| h.remove(i).1)
                        };
                        if let Some(hook) = hook {
                            hook(&core);
                        }
                        requests.lock().unwrap().push(name);
                    })
                };
                trackers.clear();
                r
            });
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&d, &log)));
            d.request_stop();
            h.join().unwrap().unwrap();
            r.unwrap_or_else(|p| std::panic::resume_unwind(p))
        })
    }

    /// The cli in `dir` with a pseudo-terminal on stdin and extra `env`.
    pub fn run_tty_env(&self, dir: &Path, args: &[&str], env: &[(String, String)]) -> Run {
        let (master, slave) = super::pty();
        let mut c = self.home.cmd(args);
        c.current_dir(dir).stdin(std::process::Stdio::from(slave));
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().expect("spawn git-strata");
        drop(master);
        Run::from(out).with_args(args)
    }

    /// The cli in `dir` (stdin /dev/null).
    pub fn run_in(&self, dir: &Path, args: &[&str]) -> Run {
        Run::from(
            self.home
                .cmd(args)
                .current_dir(dir)
                .output()
                .expect("spawn git-strata"),
        )
        .with_args(args)
    }

    /// The cli in `dir` with `input` on a piped stdin.
    pub fn run_piped(&self, dir: &Path, args: &[&str], input: &[u8]) -> Run {
        use std::io::Write;
        let mut c = self.home.cmd(args);
        c.current_dir(dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = c.spawn().expect("spawn git-strata");
        child.stdin.take().unwrap().write_all(input).unwrap();
        Run::from(child.wait_with_output().unwrap()).with_args(args)
    }

    pub fn run(&self, args: &[&str]) -> Run {
        self.home.run(args)
    }

    /// `git-strata new` over `repos`; the new session id.
    pub fn new_session(&self, ticket: &str, repos: &str) -> SessionId {
        let r = self.run(&["new", "--ticket", ticket, "--repos", repos]);
        let d = r.ok();
        SessionId::try_from(
            d["manifest"]["id"]
                .as_str()
                .expect("session id")
                .to_string(),
        )
        .unwrap()
    }

    /// The workspace of `repo` in session `s` (read from a reader store).
    pub fn ws(&self, s: &SessionId, repo: &str) -> PathBuf {
        let store = strata_store::Store::open_read_only(&self.root).unwrap();
        let rec = store.session(s).unwrap().expect("session row");
        rec.manifest.repos[&RepoName::try_from(repo.to_string()).unwrap()]
            .path
            .clone()
    }

    pub fn main(&self, repo: &str) -> PathBuf {
        self.repos[repo].clone()
    }
}

pub fn write(dir: &Path, rel: &str, content: &[u8]) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

pub const PACKAGE_JSON: &str = "{\n  \"name\": \"tool\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": { \"x\": \"^1.0.0\" }\n}\n";

/// A bun stand-in: `--version`, else installs `x` from package.json.
const FAKE_BUN: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "1.1.0"; exit 0; fi
mkdir -p node_modules/x || exit 1
cp package.json node_modules/x/package.json || exit 1
echo 'module.exports = 1' > node_modules/x/index.js
echo installed
"#;
