//! What the run log keeps, and for how long. `tests/runs.rs` has it over real
//! requests.
use std::panic::{AssertUnwindSafe, catch_unwind};

use strata_session::observe::{Observer, Work};
use strata_types::stage::{self, StageScope, StageTimes};
use strata_types::{RepoName, SessionId};

use super::*;
use crate::activity::{Activities, ActivityGuard};

fn rn(repo: &str) -> RepoName {
    RepoName::try_from(repo.to_owned()).unwrap()
}

fn sid(session: &str) -> SessionId {
    SessionId::try_from(session.to_owned()).unwrap()
}

/// A request or background pass on this thread, as `activity::Entered` is one.
struct Op {
    _stages: StageScope,
    run: OpenRun,
}

fn enter(reg: &Arc<Activities>, method: &str, about: Option<Subject>) -> Op {
    let run = reg.runs.open(method, about);
    let times = StageTimes::watched(Some(run.watch()));
    Op {
        _stages: stage::enter(Some(Arc::new(times))),
        run,
    }
}

fn request(reg: &Arc<Activities>, method: &str) -> Op {
    enter(reg, method, Some(Subject::default()))
}

fn push(reg: &Arc<Activities>, repo: &str) -> ActivityGuard {
    ActivityGuard::begin(reg, Activity::new(Kind::Push, Some(rn(repo)), None))
}

fn runs(reg: &Activities) -> Vec<Value> {
    let Value::Array(runs) = reg.runs.json() else {
        panic!("a list")
    };
    runs
}

/// Each entry of a run in a few words.
fn lines(run: &Value) -> Vec<String> {
    let entries = run["entries"].as_array().unwrap().iter();
    let line = |e: &Value| {
        let words = ["kind", "name", "about"].map(|k| e[k].as_str().unwrap_or_default());
        words.join(" ").trim_end().to_owned()
    };
    entries.map(line).collect()
}

fn methods(reg: &Activities) -> Vec<String> {
    let method = |r: &Value| r["method"].as_str().unwrap().to_owned();
    runs(reg).iter().map(method).collect()
}

#[test]
fn a_run_has_its_sections_and_their_steps_in_order() {
    let reg = Arc::new(Activities::default());
    let about = Subject {
        session: Some(sid("s-abcdefgh")),
        repo: None,
    };
    let op = enter(&reg, "publish", Some(about));
    assert!(runs(&reg).is_empty(), "nothing goes on in it yet");
    let publish = ActivityGuard::begin(
        &reg,
        Activity::new(
            Kind::Publish {
                step: None,
                sessions: vec![sid("s-abcdefgh"), sid("s-bcdefghi")],
            },
            Some(rn("tool")),
            None,
        ),
    );
    drop(stage::start_on(Stage::Check, Some("bun test")));
    drop(publish);
    let id = reg.begin(Work::Move {
        repo: rn("tool"),
        session: sid("s-abcdefgh"),
    });
    for step in ["checkpoint", "swap", "swap"] {
        reg.step(id, step);
    }

    let run = &runs(&reg)[0];
    assert_eq!(run["state"], "running", "{run:#}");
    assert_eq!(run["session"], "s-abcdefgh", "{run:#}");
    let ended = |run: &Value| {
        let sections = run["sections"].as_array().unwrap().iter();
        let one = |s: &Value| (s["kind"].clone(), s["ended"].clone());
        sections.map(one).collect::<Vec<_>>()
    };
    let publish = (json!("publish"), json!(true));
    assert_eq!(ended(run), [publish.clone(), (json!("move"), json!(false))]);

    reg.end(id);
    drop(op);
    let run = &runs(&reg)[0];
    assert_eq!(
        (&run["state"], &run["error"]),
        (&json!("done"), &Value::Null)
    );
    let of_both = json!(["s-abcdefgh", "s-bcdefghi"]);
    assert_eq!(run["sections"][0]["session_ids"], of_both, "{run:#}");
    assert_eq!(ended(run), [publish, (json!("move"), json!(true))]);
    let expected = [
        "begin",
        "stage check bun test",
        "end",
        "begin",
        "step checkpoint",
        "step swap",
        "end",
    ];
    assert_eq!(lines(run), expected);
    let of = |i: usize| run["sections"][i]["id"].clone();
    let sections: Vec<&Value> = run["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["section"])
        .collect();
    let (first, second) = (of(0), of(1));
    let expected = [&first, &first, &first, &second, &second, &second, &second];
    assert_eq!(sections, expected);
    assert_eq!(run["sections"][1]["phase"], "swap");
}

/// Most requests do none of the work that a run lists, or are refused first.
#[test]
fn an_operation_without_a_section_is_not_listed() {
    let reg = Arc::new(Activities::default());
    let op = request(&reg, "checkpoint");
    drop(stage::start(Stage::Check));
    let taken = StrataError::new(Code::Busy, "taken");
    op.run.failed(Subject::default(), &taken);
    drop(op);
    // The old-tree checks go on all the time.
    let pass = enter(&reg, "old_tree_check", None);
    let id = reg.begin(Work::OldTreeCheck {
        repo: rn("tool"),
        session: sid("s-abcdefgh"),
        n: 1,
    });
    reg.step(id, "scan");
    reg.end(id);
    drop(pass);
    assert!(runs(&reg).is_empty(), "{:#}", reg.runs.json());
    assert!(reg.runs.lock().list.is_empty(), "nothing is left behind");
}

#[test]
fn a_run_says_how_it_failed() {
    let reg = Arc::new(Activities::default());
    let op = request(&reg, "push");
    drop(push(&reg, "tool"));
    let long = "x".repeat(MESSAGE + 1);
    let e = StrataError::new(Code::Conflict, long);
    op.run.failed(Subject::default(), &e);
    drop(op);
    let run = &runs(&reg)[0];
    assert_eq!(run["state"], "failed", "{run:#}");
    let expected = json!({
        "code": "Conflict", "reason": null, "message": "x".repeat(MESSAGE),
        "session": null, "repo": null,
    });
    assert_eq!(run["error"], expected);

    // A pass works for several.
    let op = enter(&reg, "catch_up", None);
    drop(push(&reg, "tool"));
    let at = Subject {
        session: Some(sid("s-abcdefgh")),
        repo: Some(rn("tool")),
    };
    let e = StrataError::new(Code::Unknown, "exit code 1")
        .with_detail(json!({ "reason": "install_failed", "staging": "/private" }));
    op.run.failed(at, &e);
    drop(op);
    let expected = json!({
        "code": "Unknown", "reason": "install_failed", "message": "exit code 1",
        "session": "s-abcdefgh", "repo": "tool",
    });
    assert_eq!(runs(&reg)[0]["error"], expected);
}

/// The client is told that the outcome is unknown once anything may have been
/// written, and a run says the same.
#[test]
fn a_run_that_panics_says_what_its_client_is_told() {
    let reg = Arc::new(Activities::default());
    let died = |about: Option<Subject>| {
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _op = enter(&reg, "sync", about);
            let _work = push(&reg, "tool");
            panic!("unwind");
        }));
        assert!(panicked.is_err());
        let run = runs(&reg).remove(0);
        assert_eq!(run["state"], "failed", "{run:#}");
        assert_eq!(run["sections"][0]["ended"], true, "{run:#}");
        run["error"].clone()
    };
    assert_eq!(died(Some(Subject::default())), Value::Null);
    crate::handlers::writing();
    let told = crate::handlers::panicked("sync").unwrap();
    let error = died(Some(Subject::default()));
    assert_eq!(error["code"], "Unknown");
    assert_eq!(error["message"], told.message);
    assert_eq!(error["reason"], "handler_panicked");
    assert_eq!(died(None), Value::Null, "a pass answers nobody");
}

/// Of the stages only those that took long are kept, and one that goes on is
/// shown once it has.
#[test]
fn a_short_stage_leaves_no_entry() {
    let reg = Arc::new(Activities::default());
    let op = request(&reg, "publish");
    let _work = push(&reg, "tool");
    let shown = || lines(&runs(&reg)[0]);
    // Supply the duration: a real thread can be descheduled for longer
    // than any threshold, even between starting and dropping a stage.
    let watch = op.run.watch();
    for stage in Stage::ALL {
        let id = watch.begin(stage, None);
        watch.end(id, stage, None, Duration::ZERO);
    }
    let check = ["begin", "stage check"];
    assert_eq!(shown(), check, "a check always counts");
    let id = watch.begin(Stage::GitOp, None);
    {
        let mut log = reg.runs.lock();
        let run = log.run(op.run.id).unwrap();
        let start = run.entries.back().unwrap().at;
        assert_eq!(lines(&run.json(start)), check, "git may end soon");
    }
    watch.end(id, Stage::GitOp, None, Duration::ZERO);

    let git = stage::start_on(Stage::GitOp, Some("push"));
    let tx = stage::start(Stage::StoreTx);
    std::thread::sleep(least(Stage::GitOp));
    assert_eq!(shown(), ["begin", "stage check", "stage git_op push"]);
    let last = |run: &Value| run["entries"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last(&runs(&reg)[0])["took_ms"], Value::Null);
    drop(tx);
    drop(git);
    let expected = [
        "begin",
        "stage check",
        "stage git_op push",
        "stage store_tx",
    ];
    assert_eq!(shown(), expected, "in the order they began");
    let run = &runs(&reg)[0];
    let took = |i: usize| run["entries"][i]["took_ms"].as_u64().unwrap();
    assert!(took(2) >= 250 && took(3) >= 250, "{run:#}");
}

#[test]
fn a_helper_works_for_the_section_that_is_open_alone() {
    let reg = Arc::new(Activities::default());
    let _op = request(&reg, "publish");
    let times = stage::current();
    let check_on_a_helper = |about: &str| {
        std::thread::scope(|s| {
            s.spawn(|| {
                let _stages = stage::enter(times.clone());
                drop(stage::start_on(Stage::Check, Some(about)));
            });
        });
    };
    let first = push(&reg, "tool");
    check_on_a_helper("one open");
    let second = push(&reg, "web");
    check_on_a_helper("two open");
    drop(stage::start_on(Stage::Check, Some("here")));
    drop(second);
    check_on_a_helper("one left");

    let run = &runs(&reg)[0];
    let ids = [0, 1].map(|i| run["sections"][i]["id"].clone());
    let section = |about: &str| {
        let mut entries = run["entries"].as_array().unwrap().iter();
        entries.find(|e| e["about"] == about).unwrap()["section"].clone()
    };
    assert_eq!(section("one open"), ids[0]);
    assert_eq!(section("two open"), Value::Null, "it may be either's");
    assert_eq!(section("here"), ids[1], "the newest that this thread began");
    assert_eq!(section("one left"), ids[0]);
    drop(first);
}

/// A dependency install of the main sync runs in no request or pass.
#[test]
fn work_outside_an_operation_is_a_run_of_its_own() {
    let reg = Arc::new(Activities::default());
    let work = push(&reg, "tool");
    let run = &runs(&reg)[0];
    let is = |run: &Value| ["method", "origin", "repo", "state"].map(|k| run[k].clone());
    assert_eq!(
        is(run),
        ["push", "background", "tool", "running"].map(Value::from)
    );
    drop(work);
    let run = &runs(&reg)[0];
    assert_eq!(run["state"], "done", "it ends with its section");
    assert_eq!(lines(run), ["begin", "end"]);

    let gone = StrataError::new(Code::Unknown, "exit code 1");
    let ended = |run: &Value| (run["state"].clone(), run["error"]["message"].clone());
    let work = push(&reg, "tool");
    work.failed(&gone);
    drop(work);
    let failed = (json!("failed"), json!("exit code 1"));
    assert_eq!(ended(&runs(&reg)[0]), failed);
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _work = push(&reg, "tool");
        panic!("unwind");
    }));
    assert!(panicked.is_err());
    assert_eq!(ended(&runs(&reg)[0]), (json!("failed"), Value::Null));

    // An operation can go on without one of its parts.
    let op = request(&reg, "publish");
    push(&reg, "tool").failed(&gone);
    drop(op);
    assert_eq!(ended(&runs(&reg)[0]), (json!("done"), Value::Null));
}

#[test]
fn a_run_keeps_its_newest_entries_and_sections() {
    let reg = Arc::new(Activities::default());
    let op = request(&reg, "deps_approve");
    let open = push(&reg, "tool");
    for i in 0..ENTRIES + 5 {
        drop(stage::start_on(Stage::Check, Some(&i.to_string())));
    }
    let run = &runs(&reg)[0];
    let kept = lines(run);
    assert_eq!(kept.len(), ENTRIES);
    assert_eq!(
        kept.last().unwrap(),
        &format!("stage check {}", ENTRIES + 4)
    );
    // Its beginning went first, then the five oldest.
    assert_eq!(run["dropped"], 6, "{}", run["dropped"]);
    assert_eq!(kept[0], "stage check 5");

    // What is too short to be kept pushes nothing out while it goes on.
    let size = || {
        let run = &runs(&reg)[0];
        (lines(run).len(), run["dropped"].as_u64().unwrap())
    };
    let going = stage::start_on(Stage::Check, Some("going"));
    let watch = op.run.watch();
    let id = watch.begin(Stage::GitOp, Some("status"));
    watch.end(id, Stage::GitOp, Some("status"), Duration::ZERO);
    assert_eq!(size(), (ENTRIES + 1, 6));
    drop(going);
    assert_eq!(size(), (ENTRIES, 7));

    for _ in 0..SECTIONS + 5 {
        drop(push(&reg, "web"));
    }
    let run = &runs(&reg)[0];
    let sections = run["sections"].as_array().unwrap();
    assert_eq!(sections.len(), SECTIONS);
    assert_eq!(
        (&sections[0]["repo"], &sections[0]["ended"]),
        (&json!("tool"), &json!(false)),
        "the one that goes on stays"
    );
    let listed: Vec<&Value> = sections.iter().map(|s| &s["id"]).collect();
    let entries = run["entries"].as_array().unwrap();
    assert!(
        entries.iter().all(|e| listed.contains(&&e["section"])),
        "no entry of a section that is gone"
    );
    drop(open);
}

/// What somebody asked for is not pushed out by the passes, and what goes on
/// is first.
#[test]
fn the_last_ended_runs_of_each_origin_are_kept() {
    let reg = Arc::new(Activities::default());
    // Goes on in a thread of its own, until after the test.
    std::thread::scope(|s| {
        s.spawn(|| std::mem::forget((request(&reg, "new"), push(&reg, "tool"))));
    });
    let run = |i: usize| {
        let pass = i % 2 == 1;
        let about = (!pass).then(Subject::default);
        let _op = enter(&reg, &format!("m{i}"), about);
        drop(push(&reg, "tool"));
    };
    let last = KEPT * 2 + 4;
    (0..last).for_each(run);
    let newest = (4..last).rev().map(|i| format!("m{i}"));
    let expected: Vec<String> = std::iter::once("new".to_owned()).chain(newest).collect();
    assert_eq!(methods(&reg), expected);
    let ids: Vec<u64> = runs(&reg)[1..]
        .iter()
        .map(|r| r["id"].as_u64().unwrap())
        .collect();
    assert!(ids.windows(2).all(|w| w[0] > w[1]), "{ids:?}");
}

/// A publish can take longer than many small requests together.
#[test]
fn a_long_run_outlives_the_short_ones_beside_it() {
    let reg = Arc::new(Activities::default());
    let long = (request(&reg, "publish"), push(&reg, "tool"));
    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 0..=KEPT {
                let _op = request(&reg, &format!("m{i}"));
                drop(push(&reg, "tool"));
            }
        });
    });
    assert_eq!(methods(&reg).len(), 1 + KEPT, "it goes on");
    drop(long);
    let kept = methods(&reg);
    assert_eq!(kept.len(), KEPT);
    assert!(kept.contains(&"publish".to_owned()), "{kept:?}");
    let gone = ["m0", "m1"].map(str::to_owned);
    assert!(gone.iter().all(|m| !kept.contains(m)), "{kept:?}");
}
