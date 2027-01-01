//! What to do about a finding: one command, who runs it, and a note. Every
//! command doctor names is a [`Step`], so one test can put them all through
//! the real argument parser.

use std::path::PathBuf;

use serde_json::{Value, json};
use strata_store::SyncReportRow;
use strata_types::{ProposalId, RepoName, RepoPath, SessionId};

use super::report::Redactor;

/// Who may run a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum By {
    /// Any agent can inspect, apply a config or refresh existing skill copies.
    Agent,
    /// Only the agent that works in the session the step names: it changes
    /// that session (skills/git-strata/SKILL.md, hard rule 2).
    SessionAgent,
    /// It asks for a terminal or a confirmation, or touches the daemon or the
    /// main checkout (hard rule 1).
    Human,
}

impl By {
    pub(super) fn name(self) -> &'static str {
        match self {
            By::Agent => "agent",
            By::SessionAgent => "session_agent",
            By::Human => "human",
        }
    }
}

/// A step made out for one finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Next {
    pub by: By,
    /// The exact command; `None` when no command does it.
    pub run: Option<String>,
    pub note: String,
}

impl Next {
    pub(super) fn json(&self, redactor: &Redactor) -> Value {
        json!({
            "by": self.by.name(),
            "run": self.run.as_deref().map(|run| redactor.command(run)),
            "note": self.note,
        })
    }
}

/// What a step is about; each step reads the fields it needs.
#[derive(Clone, Debug, Default)]
pub(super) struct Target {
    pub session: Option<SessionId>,
    /// The session as it was asked for, while its id is not known.
    pub selector: Option<String>,
    pub repo: Option<RepoName>,
    pub proposal: Option<ProposalId>,
    pub checkout: Option<PathBuf>,
    /// The conflicts to acknowledge, and the saved report they may be in.
    pub paths: Vec<RepoPath>,
    pub report: Vec<SyncReportRow>,
    /// The sessions the step moves although forks can still be merged into them.
    pub forked: Vec<SessionId>,
    /// `--timeout` of a longer run, in seconds.
    pub timeout: u64,
}

macro_rules! steps {
    ($($(#[$doc:meta])* $name:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Step { $($(#[$doc])* $name),+ }

        impl Step {
            #[cfg(test)]
            pub(super) const ALL: &'static [Step] = &[$(Step::$name),+];
        }
    };
}

steps! {
    StartDaemon,
    RestartDaemon,
    /// The daemon holds its lock and does not answer.
    Unresponsive,
    /// The daemon's own status says more: it warns, or is not ready yet.
    DaemonStatus,
    /// The desktop app holds the daemon for an update or a move.
    OpenApp,
    /// The volume the store is on is not there, or the daemon cannot read it.
    MountStore,
    /// The CLI is older than the daemon or the store.
    UpdateCli,
    UpdateSkill,
    InspectSkill,
    InspectMemory,
    EditConfig,
    ReloadConfig,
    /// The store is damaged: nobody runs anything on it.
    KeepStore,
    /// The database is gone and what it describes is not.
    StoreLost,
    /// The user may not read a file or directory.
    AllowRead,
    /// The configured checkout path is not a usable repository.
    FixCheckout,
    /// git failed in the checkout for another reason.
    GitFailed,
    TestFetch,
    /// strata never fetched the branch.
    FirstFetch,
    CheckoutCommits,
    Push,
    /// Push a chain origin moved past, where no confirmation is needed.
    PushReplay,
    Chain,
    /// Origin dropped commits that were pushed.
    Rewound,
    /// A publish whose commit is on the chain of another branch than the config
    /// names now.
    PublishOffChain,
    /// A publish found nowhere that was for another branch than the config names
    /// now.
    PublishBranch,
    /// A failed publish that could not remove its staging directory.
    PublishStaging,
    /// A publish whose commit is not found in a history that is not whole.
    PublishShallow,
    /// Something is open in a repo that left the config.
    RepoGone,
    Status,
    Sync,
    /// The session is behind main because nobody uses it.
    SyncIdle,
    /// Acknowledge resolved conflicts.
    Resolved,
    /// Acknowledge generated files a move kept.
    Regenerated,
    /// The session's base is not on main any more.
    BaseDiverged,
    /// A push replaced the session's base, and something keeps the daemon from
    /// moving it to the copy.
    SyncToCopy,
    SwitchDeps,
    Approve,
    /// Approve again after an install failed.
    RetryInstall,
    /// Run the install the daemon does not get to start.
    TryInstall,
    /// A move that failed before it swapped the trees.
    AbandonMove,
    /// A move that failed after it swapped them.
    AcceptMove,
    /// A move that failed at the swap itself.
    ResolveMove,
    RestoreScene,
    /// What a failed `add` left.
    AddLeftover,
    /// Discard a session whose removal stopped.
    FinishRemove,
    /// Discard a session whose creation stopped.
    UndoCreate,
    /// Discard a session whose state nobody knows.
    Discard,
    Gc,
    /// Run doctor again with more time.
    MoreTime,
    /// Run doctor again: the system had no thread for it.
    LookAgain,
    /// Doctor itself is broken.
    ReportBug,
}

impl Step {
    pub(super) fn next(self, at: &Target) -> Next {
        let (by, run, note) = self.parts(at);
        let forked: Vec<&str> = at.forked.iter().map(SessionId::as_str).collect();
        let note = if forked.is_empty() {
            note.to_owned()
        } else {
            format!(
                "{note}. Before that, merge the forks you want to keep of {}: none can be merged into a session \
                 that has moved",
                forked.join(", ")
            )
        };
        Next { by, run, note }
    }

    fn parts(self, at: &Target) -> (By, Option<String>, &'static str) {
        use By::{Agent, Human, SessionAgent};
        let session = at.session.as_ref().map_or("", SessionId::as_str);
        let repo = at.repo.as_ref().map_or("", RepoName::as_str);
        let proposal = at.proposal.map_or(0, ProposalId::get);
        let sync = || {
            let repo = at.repo.as_ref()?;
            Some(strata_session::cwd::sync_command(session, repo, &[]))
        };
        let push = || Some(format!("git-strata push {repo}"));
        let approve = || Some(format!("git-strata deps approve {proposal}"));
        let discard = || Some(format!("git-strata rm --session {session} --discard"));
        let resolve = |choice: &str| {
            Some(format!(
                "git-strata resolve --session {session} --repo {repo} --{choice}"
            ))
        };
        match self {
            Step::StartDaemon => (
                Human,
                Some("git-strata daemon start".into()),
                "only a human starts the daemon; its error log is daemon.err.log beside config.toml",
            ),
            Step::RestartDaemon => (
                Human,
                Some(RESTART.into()),
                "do it while nothing runs. A stop that ends with bootout_wait still waits for a request: the daemon \
                 then stays down until you run git-strata daemon start",
            ),
            Step::Unresponsive => (
                Human,
                Some(RESTART.into()),
                "a daemon that is only starting or stopping answers within seconds: run doctor again first. A stop that \
                 ends with bootout_wait still waits for a request: run git-strata daemon start once the daemon is gone",
            ),
            Step::DaemonStatus => (
                Agent,
                Some("git-strata daemon status".into()),
                "shows the daemon's own alerts, holders and progress; then rerun doctor",
            ),
            Step::OpenApp => (
                Human,
                None,
                "an update or move holds the daemon: finish or cancel it in GIT STRATA",
            ),
            Step::MountStore => (
                Human,
                None,
                "mount the volume with the data root, or let the daemon read it; a daemon that runs then opens the \
                 store by itself",
            ),
            Step::UpdateSkill => (
                Agent,
                Some("git-strata skill update".into()),
                "refresh installed copies, then reread the skill",
            ),
            Step::InspectSkill => (
                Agent,
                Some("git-strata skill status".into()),
                "report blocked locations or state errors to the human before retrying",
            ),
            Step::InspectMemory => (
                Human,
                None,
                "I leave the files for owner inspection. I can run git-strata memory lint from a tracked workspace.",
            ),
            Step::UpdateCli => (
                Human,
                None,
                "update git-strata; the CLI and the daemon upgrade together",
            ),
            Step::EditConfig => (
                Human,
                None,
                "correct config.toml, then run git-strata config reload",
            ),
            Step::ReloadConfig => (
                Agent,
                Some("git-strata config reload".into()),
                "applies the edited config.toml, or says why it was refused",
            ),
            Step::KeepStore => (
                Human,
                None,
                "stop: run no gc or rm and start no repair; backups are in store/backups under the data root",
            ),
            Step::StoreLost => (
                Human,
                None,
                "the database is gone, its data is not: do not stop a daemon that runs, it may hold the last copy; \
                 backups are in store/backups under the data root",
            ),
            Step::AllowRead => (
                Human,
                None,
                "you may not read the path in evidence.error: give yourself access to it again",
            ),
            Step::FixCheckout => (
                Human,
                None,
                "correct the repo's path in config.toml, or put the checkout back",
            ),
            Step::GitFailed => (
                Human,
                None,
                "git failed in the checkout; evidence.error is its message",
            ),
            Step::TestFetch => (
                Human,
                at.checkout.as_deref().map(|path| {
                    let path = shell_word(&path.to_string_lossy());
                    format!("git -C {path} fetch --dry-run origin")
                }),
                "shows git's own error; it needs the checkout's credentials. If it works, the fault is not the fetch \
                 but what evidence.error says",
            ),
            Step::FirstFetch => (
                Human,
                None,
                "strata has not fetched this branch: the next publish of the repo does, and for main also the next new",
            ),
            Step::CheckoutCommits => (
                Human,
                None,
                "inspect the checkout commits in evidence.shas. git-strata pushes only the publish chain",
            ),
            Step::Push => (
                Human,
                push(),
                "pushes the published commits; asks for confirmation where the repo is gated",
            ),
            Step::PushReplay => (
                Human,
                push(),
                "origin moved: replays the unpushed commits onto it, reruns the checks and pushes",
            ),
            Step::Chain => (
                Human,
                Some(format!(
                    "git-strata chain --repo {repo} --accept-origin replay"
                )),
                "origin moved past the unpushed commits; --accept-origin drop gives them up instead",
            ),
            Step::Rewound => (
                Human,
                None,
                "origin dropped pushed commits: ask why, then run git-strata chain with --restore (push them back), \
                 --accept-origin drop (give up the chain) or --accept-origin replay (keep only what was never pushed)",
            ),
            Step::PublishOffChain => (
                Human,
                None,
                "its commit is on the publish chain of evidence.branch, and a push only sends that of publish.branch: \
                 set publish.branch back to it and push, or merge evidence.commit, not squashed, into publish.branch \
                 on origin. The next publish to the repo then closes this one; if its reason is publish_interrupted, \
                 restart the daemon first",
            ),
            Step::PublishBranch => (
                Human,
                None,
                "its commit is neither on origin nor on a publish chain, but publish.branch has changed since: the \
                 next publish to the repo closes this one only if origin still has evidence.branch. If that is gone, \
                 push a branch of that name to origin first",
            ),
            Step::PublishStaging => (
                Human,
                None,
                "it failed and could not remove its staging directory: delete evidence.staging, or remove the session. \
                 The next publish to the repo then closes this one",
            ),
            Step::PublishShallow => (
                Human,
                None,
                "the checkout's history is shallow, so nobody can tell whether origin has the commit: run git fetch \
                 --unshallow in it. The next publish to the repo then settles this one",
            ),
            Step::RepoGone => (
                Human,
                None,
                "config.toml has no such repo any more. Leave this if you removed the repo on purpose; else put it \
                 back and run git-strata config reload",
            ),
            Step::Status => (
                Agent,
                Some(format!("git-strata status --session {session}")),
                "shows the session's full state; tell the human what it reports",
            ),
            Step::Sync => (
                SessionAgent,
                sync(),
                "merges main into the workspace; leave its directory first, the workspace is replaced",
            ),
            Step::SyncIdle => (
                SessionAgent,
                sync(),
                "leave it as long as nobody uses the session: the daemon merges main soon after its next use. To have \
                 it at once, leave the workspace first, it is replaced",
            ),
            Step::Resolved => (
                SessionAgent,
                at.acknowledge(),
                "edit the conflicting files first, then acknowledge them",
            ),
            Step::Regenerated => (
                SessionAgent,
                at.acknowledge(),
                "regenerate evidence.generated with every input present and verify it first, and edit the other files; \
                 leave out a path that is not right yet",
            ),
            Step::BaseDiverged => (
                Human,
                None,
                "settle the repo's publish chain first (its chain check). A replay by git-strata push moves this \
                 session too; after git-strata chain, tell its agent to run sync with --accept-diverged",
            ),
            Step::SyncToCopy => (
                Human,
                sync().map(|sync| format!("{sync} --accept-diverged")),
                "a push replaced the commit that the workspace is based on, and the daemon cannot move it to the copy: \
                 evidence.cause says why. Main has the copy, with all of that commit, so this drops nothing. If it \
                 reports conflicts, the session's agent settles them, with --accept-diverged in that call too",
            ),
            Step::SwitchDeps => (
                SessionAgent,
                Some(format!(
                    "cd ~ && git-strata deps propose --session {session} --repo {repo} --switch"
                )),
                strata_session::DRIFT_NOTE,
            ),
            Step::Approve => (
                Human,
                approve(),
                "moves the other sessions onto the new dependencies; asks for confirmation",
            ),
            Step::RetryInstall => (
                Human,
                approve(),
                "inspect the kept staging directory and remove it first. This also moves the repo's sessions at once; \
                 asks for confirmation",
            ),
            Step::TryInstall => (
                Human,
                approve(),
                "the daemon tries every minute and does not get to install: this installs, or says why not, and also \
                 moves the repo's sessions at once; asks for confirmation",
            ),
            Step::AbandonMove => (
                Human,
                resolve("abandon"),
                "keeps the workspace as it is: the move failed before it replaced it",
            ),
            Step::AcceptMove => (
                Human,
                resolve("accept"),
                "keeps the new tree: the move failed after it replaced the workspace",
            ),
            Step::ResolveMove => (
                Human,
                resolve("abandon"),
                "look at both trees first. Either --abandon (not replaced yet) or --accept fits them; the other is \
                 refused, changes nothing and names the right one in detail.matches",
            ),
            Step::RestoreScene => (
                Human,
                None,
                "a restore stopped part way, so the workspace may be half restored: run the same restore again. If \
                 it refuses, move what you want to keep of detail.unproven back into the workspace, then delete the \
                 directory; a path that is null means that nobody knows where the file belongs",
            ),
            Step::AddLeftover => (
                Human,
                None,
                "a failed add left it, and it goes with the session. add refuses a repo whose own place is taken: use \
                 a new session for that repo",
            ),
            Step::FinishRemove => (
                Human,
                discard(),
                "finishes the interrupted removal; asks for confirmation",
            ),
            Step::UndoCreate => (
                Human,
                discard(),
                "removes what the interrupted creation left; asks for confirmation",
            ),
            Step::Discard => (
                Human,
                discard(),
                "look at it with git-strata status first: this gives up its unpublished work; asks for confirmation",
            ),
            Step::Gc => (
                Human,
                Some("git-strata gc".into()),
                "moves the leftovers to the trash; the daemon's next start does the same",
            ),
            Step::MoreTime => (Agent, Some(at.look_again()), "looks again with more time"),
            Step::LookAgain => (
                Agent,
                Some(at.look_again()),
                "the system had no thread left to look at this item: run it again once it is less busy",
            ),
            Step::ReportBug => (
                Human,
                None,
                "a bug in doctor: report it with this output; nobody looked at this item",
            ),
        }
    }
}

const RESTART: &str = "git-strata daemon stop && git-strata daemon start";

impl Target {
    /// The command that acknowledges `paths`, as `sync` itself names it: with
    /// the report's target and generation where it asks for them.
    fn acknowledge(&self) -> Option<String> {
        let (session, repo) = (self.session.as_ref()?, self.repo.as_ref()?);
        Some(strata_daemon::upstream::ack_command(
            session,
            repo,
            &self.paths,
            &self.report,
        ))
    }

    fn look_again(&self) -> String {
        let mut s = String::from("git-strata doctor");
        let session = self.session.as_ref().map(SessionId::as_str);
        if let Some(session) = session.or(self.selector.as_deref()) {
            s.push_str(&format!(" --session {}", shell_word(session)));
        }
        if let Some(repo) = &self.repo {
            s.push_str(&format!(" --repo {repo}"));
        }
        s.push_str(&format!(" --timeout {}", self.timeout));
        s
    }
}

/// `text` as one shell word. Of a path only the segments that need it are
/// quoted, so `~` still works in place of the home directory.
pub(super) fn shell_word(text: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-+".contains(&b);
    let segment = |s: &str| {
        if s.bytes().all(plain) {
            s.to_owned()
        } else {
            format!("'{}'", s.replace('\'', "'\\''"))
        }
    };
    text.split('/').map(segment).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::Cli;
    use clap::Parser;
    use strata_types::CommitOid;

    fn path(s: &str) -> RepoPath {
        RepoPath::try_from(s.to_owned()).unwrap()
    }

    fn target() -> Target {
        Target {
            session: Some(SessionId::try_from("s-aaaaaaaa".to_owned()).unwrap()),
            repo: Some(RepoName::try_from("tool".to_owned()).unwrap()),
            proposal: Some(ProposalId::from(7)),
            checkout: Some("/home/me/my tool".into()),
            paths: vec![path("a.txt"), path("dir/it's b.txt")],
            timeout: 120,
            ..Target::default()
        }
    }

    /// Every path of `at` is in a saved report.
    fn reported(at: Target) -> Target {
        let row = |path: &RepoPath| SyncReportRow {
            target: CommitOid::try_from("a".repeat(40)).unwrap(),
            generation: 3,
            path: path.clone(),
            kind: "text".into(),
            ours_blob: None,
            hunks: Value::Null,
        };
        Target {
            report: at.paths.iter().map(row).collect(),
            ..at
        }
    }

    /// Split a command as a shell does, for the quoting used here.
    fn words(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut word: Option<String> = None;
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            match c {
                ' ' => out.extend(word.take()),
                '\'' => {
                    let w = word.get_or_insert_default();
                    w.extend(chars.by_ref().take_while(|c| *c != '\''));
                }
                '\\' => word.get_or_insert_default().extend(chars.next()),
                c => word.get_or_insert_default().push(c),
            }
        }
        out.extend(word);
        out
    }

    #[test]
    fn every_command_a_step_names_parses() {
        let every = |at: Target| Step::ALL.iter().map(move |step| (*step, at.clone()));
        // The one step that is made out before the session's id is known.
        let ticket = Target {
            session: None,
            selector: Some("T 1".into()),
            ..target()
        };
        let all = every(target())
            .chain(every(reported(target())))
            .chain([(Step::MoreTime, ticket)]);
        let mut parsed = 0;
        for (step, at) in all {
            let next = step.next(&at);
            assert!(!next.note.is_empty(), "{step:?}");
            let Some(run) = next.run else { continue };
            for part in run.split(" && ") {
                let argv = words(part);
                match argv[0].as_str() {
                    "git-strata" => {
                        if let Err(e) = Cli::try_parse_from(&argv) {
                            panic!("{step:?}: {part}: {e}");
                        }
                        parsed += 1;
                    }
                    "cd" => assert_eq!(argv, ["cd", "~"], "{step:?}"),
                    "git" => {
                        let fetch = ["fetch", "--dry-run", "origin"];
                        assert_eq!(argv[..3], ["git", "-C", "/home/me/my tool"], "{step:?}");
                        assert_eq!(argv[3..], fetch, "{step:?}");
                    }
                    other => panic!("{step:?} runs {other}"),
                }
            }
        }
        assert!(parsed >= 50, "only {parsed} commands were parsed");
    }

    /// An agent only gets what may be run anywhere; what changes a session is
    /// for that session's agent, and everything else is the human's. So is a sync
    /// that leaves commits.
    #[test]
    fn an_agent_is_only_given_what_it_may_run() {
        let anywhere = [
            "git-strata daemon status",
            "git-strata config reload",
            "git-strata skill status",
            "git-strata skill update",
            "git-strata status --session s-aaaaaaaa",
            "git-strata doctor --session s-aaaaaaaa --repo tool --timeout 120",
        ];
        let its_own = [
            "cd ~ && git-strata sync --session s-aaaaaaaa --repo tool",
            "cd ~ && git-strata deps propose --session s-aaaaaaaa --repo tool --switch",
        ];
        for step in Step::ALL {
            let next = step.next(&target());
            let run = next.run.as_deref().unwrap_or("nothing");
            let by = if anywhere.contains(&run) {
                By::Agent
            } else if its_own.iter().any(|c| run.starts_with(c))
                && !run.contains("--accept-diverged")
            {
                By::SessionAgent
            } else {
                By::Human
            };
            assert_eq!(next.by, by, "{step:?}: {run}");
        }
    }

    #[test]
    fn an_acknowledgement_names_every_path_and_its_report() {
        for step in [Step::Resolved, Step::Regenerated] {
            let argv = |at: &Target| {
                let run = step.next(at).run.unwrap();
                words(run.strip_prefix("cd ~ && ").unwrap())
            };
            let plain = argv(&target());
            let paths = ["--resolved", "a.txt", "--resolved", "dir/it's b.txt"];
            assert_eq!(plain[plain.len() - 4..], paths, "{step:?}");
            // Without these `sync` answers `resolution_binding_required`.
            let bound = argv(&reported(target()));
            let binding = ["--target", &"a".repeat(40), "--generation", "3"];
            assert_eq!(bound[bound.len() - 4..], binding, "{step:?}");
            assert_eq!(bound[..plain.len()], plain, "{step:?}");
        }
    }

    #[test]
    fn a_longer_run_looks_at_the_same_things() {
        let run = |at: &Target| Step::MoreTime.next(at).run.unwrap();
        let ticket = Target {
            selector: Some("T 1".into()),
            timeout: 120,
            ..Target::default()
        };
        assert_eq!(
            run(&ticket),
            "git-strata doctor --session 'T 1' --timeout 120"
        );
        let all = Target {
            timeout: 120,
            ..Target::default()
        };
        assert_eq!(run(&all), "git-strata doctor --timeout 120");
    }
}
