//! Running the probes: each on its own thread, a bounded number at once and
//! each for a bounded time. A wedged volume blocks a read for good, so a
//! probe out of time is left behind: it only reads, and it ends with the
//! process. Whatever a probe did not get to is reported as unchecked.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::json;

use super::report::Check;
use super::step::{Step, Target};

/// One probe gets this share of the whole budget, so a few that hang do not
/// use it up.
const SHARE: u32 = 3;
/// The name of every probe's thread.
const THREAD: &str = "doctor-probe";

/// The time doctor has.
#[derive(Clone, Copy, Debug)]
pub(super) struct Clock {
    started: Instant,
    /// The whole budget and one probe's share; `None` = no limit.
    budget: Option<(Duration, Duration)>,
}

impl Clock {
    pub(super) fn new(budget: Option<Duration>) -> Clock {
        Clock {
            started: Instant::now(),
            budget: budget.map(|all| (all, all / SHARE)),
        }
    }

    pub(super) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// The time a probe starting now gets.
    pub(super) fn limit(&self) -> Option<Duration> {
        self.budget
            .map(|(all, each)| all.saturating_sub(self.elapsed()).min(each))
    }

    /// `--timeout` for the run that looks again: four times this one's.
    pub(super) fn longer(&self) -> u64 {
        self.budget
            .map_or(0, |(all, _)| all.as_secs_f64().ceil() as u64 * 4)
    }
}

/// Where a probe reports a check, as soon as it knows it.
pub(super) struct Sink<T> {
    id: usize,
    tx: Sender<(usize, Event<T>)>,
}

enum Event<T> {
    Found(Box<Check>),
    /// What was found so far is out of date.
    Again,
    /// What the probe looks at is not there any more.
    Gone,
    /// The probe returned, or why it did not.
    Ended(std::result::Result<T, String>),
}

impl<T> Sink<T> {
    pub(super) fn add(&self, check: Check) {
        self.send(Event::Found(Box::new(check)));
    }

    /// Take back all it reported: it looks once more, at a newer record. What
    /// it then has no time for is unchecked.
    pub(super) fn again(&self) {
        self.send(Event::Again);
    }

    /// Take back all it reported, and owe nothing: its object went away while
    /// it was looked at.
    pub(super) fn gone(&self) {
        self.send(Event::Gone);
    }

    fn send(&self, event: Event<T>) {
        // The other end is gone once doctor stopped waiting.
        let _ = self.tx.send((self.id, event));
    }
}

type Run<T> = Box<dyn FnOnce(&Sink<T>) -> T + Send>;

/// One object's checks.
pub(super) struct Probe<T> {
    pub object: String,
    /// The checks it reports. One that is missing when it ends is unchecked.
    pub owes: &'static [&'static str],
    /// What a longer run is told to look at.
    pub at: Target,
    pub run: Run<T>,
}

/// What came of one probe: its checks, in the order found, and its value
/// when it finished.
pub(super) struct Outcome<T> {
    pub checks: Vec<Check>,
    pub value: Option<T>,
}

/// Why a probe did not return.
enum End {
    /// The system gave no thread to run it on.
    NoThread(String),
    Panicked(String),
    OutOfTime(Duration),
}

/// Run every probe, at most `width` at once; one outcome each, in order.
pub(super) fn run_all<T: Send + 'static>(
    clock: &Clock,
    width: usize,
    probes: Vec<Probe<T>>,
) -> Vec<Outcome<T>> {
    let (tx, rx) = mpsc::channel();
    let mut out: Vec<Outcome<T>> = Vec::new();
    let mut owed = Vec::new();
    let mut waiting = VecDeque::new();
    for (id, p) in probes.into_iter().enumerate() {
        out.push(Outcome {
            checks: Vec::new(),
            value: None,
        });
        owed.push((p.object, p.owes, p.at));
        waiting.push_back((id, p.run));
    }
    let mut ends: BTreeMap<usize, End> = BTreeMap::new();
    let mut running: BTreeMap<usize, Option<(Instant, Duration)>> = BTreeMap::new();
    loop {
        while running.len() < width.max(1)
            && let Some((id, run)) = waiting.pop_front()
        {
            let limit = clock.limit();
            if limit == Some(Duration::ZERO) {
                ends.insert(id, End::OutOfTime(Duration::ZERO));
                continue;
            }
            running.insert(id, limit.map(|l| (Instant::now() + l, l)));
            let sink = Sink { id, tx: tx.clone() };
            if let Err(e) = start(sink, run) {
                running.remove(&id);
                ends.insert(id, End::NoThread(e.to_string()));
            }
        }
        if running.is_empty() {
            break;
        }
        // A probe given up on may still report.
        match next_event(&rx, &running).filter(|(id, _)| running.contains_key(id)) {
            Some((id, Event::Found(check))) => out[id].checks.push(*check),
            Some((id, Event::Again)) => out[id].checks.clear(),
            Some((id, Event::Gone)) => {
                out[id].checks.clear();
                owed[id].1 = &[];
            }
            Some((id, Event::Ended(Ok(value)))) => {
                running.remove(&id);
                out[id].value = Some(value);
            }
            Some((id, Event::Ended(Err(why)))) => {
                running.remove(&id);
                ends.insert(id, End::Panicked(why));
            }
            // Nobody reported in time.
            None => {}
        }
        let now = Instant::now();
        running.retain(|id, deadline| match deadline {
            Some((at, limit)) if *at <= now => {
                ends.insert(*id, End::OutOfTime(*limit));
                false
            }
            _ => true,
        });
    }
    for (id, (object, owes, at)) in owed.into_iter().enumerate() {
        let found = &mut out[id].checks;
        for name in owes {
            if !found.iter().any(|c| c.name == *name) {
                found.push(missing(clock, &object, name, &at, ends.get(&id)));
            }
        }
    }
    out
}

/// Run one probe on a thread of its own.
fn start<T: Send + 'static>(sink: Sink<T>, run: Run<T>) -> std::io::Result<()> {
    keep_panics_quiet();
    let probe = move || {
        let value = catch_unwind(AssertUnwindSafe(|| run(&sink)));
        sink.send(Event::Ended(value.map_err(|_| PANIC.take())));
    };
    let thread = std::thread::Builder::new().name(THREAD.into());
    thread.spawn(probe).map(drop)
}

thread_local! {
    /// Where the probe on this thread panicked.
    static PANIC: Cell<String> = const { Cell::new(String::new()) };
}

/// The text of a panic may quote what was read, and stderr is not redacted:
/// of a probe's panic only the place is kept, for its check.
fn keep_panics_quiet() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let others = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() != Some(THREAD) {
                return others(info);
            }
            let at = info.location().map(ToString::to_string);
            PANIC.set(format!("panicked at {}", at.unwrap_or_default()));
        }));
    });
}

/// The next event, or `None` once the first deadline of `running` passed.
fn next_event<T>(
    rx: &Receiver<(usize, Event<T>)>,
    running: &BTreeMap<usize, Option<(Instant, Duration)>>,
) -> Option<(usize, Event<T>)> {
    match running.values().flatten().map(|(at, _)| *at).min() {
        None => rx.recv().ok(),
        Some(at) => rx
            .recv_timeout(at.saturating_duration_since(Instant::now()))
            .ok(),
    }
}

/// A check its probe owed and did not report.
fn missing(
    clock: &Clock,
    object: &str,
    name: &'static str,
    at: &Target,
    end: Option<&End>,
) -> Check {
    let at = Target {
        timeout: clock.longer(),
        ..at.clone()
    };
    let fail = |reason: &str, step: Step| Check::fail(object, name, reason, step.next(&at));
    match end {
        Some(End::OutOfTime(limit)) => {
            Check::timed_out(object, name, *limit, Step::MoreTime.next(&at))
        }
        Some(End::NoThread(why)) => {
            fail("no_thread", Step::LookAgain).with(json!({ "error": why }))
        }
        Some(End::Panicked(why)) => {
            fail("probe_panicked", Step::ReportBug).with(json!({ "error": why }))
        }
        None => fail("not_reported", Step::ReportBug),
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::Status;
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn probe(object: &str, run: impl FnOnce(&Sink<u32>) -> u32 + Send + 'static) -> Probe<u32> {
        Probe {
            object: object.into(),
            owes: &["first", "second"],
            at: Target::default(),
            run: Box::new(run),
        }
    }

    fn both(object: &str, sink: &Sink<u32>) {
        sink.add(Check::pass(object, "first"));
        sink.add(Check::pass(object, "second"));
    }

    #[test]
    fn a_hanging_probe_keeps_what_it_found_and_stops_no_other() {
        let clock = Clock::new(Some(Duration::from_millis(900)));
        let out = run_all(
            &clock,
            2,
            vec![
                probe("hangs", |sink| {
                    sink.add(Check::pass("hangs", "first"));
                    std::thread::sleep(Duration::from_secs(60));
                    unreachable!("left behind")
                }),
                probe("a", |sink| {
                    both("a", sink);
                    1
                }),
                probe("b", |sink| {
                    both("b", sink);
                    2
                }),
            ],
        );
        assert!(clock.elapsed() < Duration::from_secs(20), "it did not wait");
        assert_eq!(out[0].value, None);
        assert_eq!(out[0].checks[0].status, Status::Pass);
        let second = &out[0].checks[1];
        assert_eq!((second.name, second.status), ("second", Status::Unchecked));
        assert_eq!(second.timeout, Some(Duration::from_millis(300)), "a third");
        assert_eq!(
            second.next.as_ref().unwrap().run.as_deref(),
            Some("git-strata doctor --timeout 4")
        );
        assert_eq!((out[1].value, out[2].value), (Some(1), Some(2)));
        assert!(out[1..].iter().all(|o| o.checks.len() == 2));
    }

    #[test]
    fn probes_with_no_time_left_are_unchecked_not_passed() {
        let clock = Clock::new(Some(Duration::from_nanos(1)));
        std::thread::sleep(Duration::from_millis(1));
        let ran = Arc::new(AtomicUsize::new(0));
        let seen = ran.clone();
        let out = run_all(
            &clock,
            4,
            vec![probe("late", move |sink| {
                seen.fetch_add(1, Ordering::SeqCst);
                both("late", sink);
                0
            })],
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        let status: Vec<_> = out[0].checks.iter().map(|c| c.status).collect();
        assert_eq!(status, [Status::Unchecked, Status::Unchecked]);
    }

    #[test]
    fn a_panic_or_a_forgotten_check_is_a_failure() {
        let clock = Clock::new(None);
        let out = run_all(
            &clock,
            1,
            vec![
                probe("panics", |_| panic!("probe bug")),
                probe("forgets", |sink| {
                    sink.add(Check::pass("forgets", "second"));
                    7
                }),
            ],
        );
        let of = |i: usize, name: &str| {
            let c = out[i].checks.iter().find(|c| c.name == name).unwrap();
            // More time would not help: no command does.
            let run = c.next.as_ref().and_then(|n| n.run.as_deref());
            assert_eq!(run, None, "{name}");
            (c.status, c.reason.clone())
        };
        assert_eq!(of(0, "first"), (Status::Fail, "probe_panicked".into()));
        // Where it was, and not its text, which may quote anything.
        let error = &out[0].checks[0].evidence["error"];
        let error = error.as_str().unwrap();
        assert!(error.starts_with("panicked at "), "{error}");
        assert!(error.contains("probe.rs:"), "{error}");
        assert!(!error.contains("probe bug"), "{error}");
        assert_eq!(of(1, "first"), (Status::Fail, "not_reported".into()));
        assert_eq!(of(1, "second").0, Status::Pass);
        assert_eq!(out[1].value, Some(7));
    }

    /// The system had no thread: nobody looked, and nothing is wrong with
    /// doctor.
    #[test]
    fn an_item_without_a_thread_is_looked_at_by_the_next_run() {
        let at = Target {
            selector: Some("T-1".into()),
            ..Target::default()
        };
        let end = End::NoThread("Resource temporarily unavailable".into());
        let c = missing(&Clock::new(None), "a", "first", &at, Some(&end));
        assert_eq!((c.status, c.reason.as_str()), (Status::Fail, "no_thread"));
        let run = c.next.and_then(|n| n.run);
        let again = "git-strata doctor --session T-1 --timeout 0";
        assert_eq!(run.as_deref(), Some(again));
    }

    #[test]
    fn a_probe_corrects_what_it_reported_and_drops_what_went_away() {
        let next = || Step::ReportBug.next(&Target::default());
        let wrong = move |object: &str| Check::fail(object, "first", "late", next());
        let out = run_all(
            &Clock::new(Some(Duration::from_millis(900))),
            3,
            vec![
                probe("changed", move |sink| {
                    sink.add(wrong("changed"));
                    sink.again();
                    both("changed", sink);
                    1
                }),
                probe("went", move |sink| {
                    sink.add(wrong("went"));
                    sink.gone();
                    2
                }),
                // It has no time to look again: what it found is out of date.
                probe("slow", move |sink| {
                    both("slow", sink);
                    sink.again();
                    std::thread::sleep(Duration::from_secs(60));
                    unreachable!("left behind")
                }),
            ],
        );
        let found =
            |o: &Outcome<u32>| -> Vec<_> { o.checks.iter().map(|c| (c.name, c.status)).collect() };
        let both = |status| [("first", status), ("second", status)];
        assert_eq!(found(&out[0]), both(Status::Pass));
        assert_eq!(found(&out[1]), [], "and nothing is missing");
        assert_eq!(found(&out[2]), both(Status::Unchecked));
        assert_eq!((out[0].value, out[1].value), (Some(1), Some(2)));
    }

    #[test]
    fn no_more_than_width_run_at_once() {
        let now = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let probes = (0..12)
            .map(|i| {
                let (now, most) = (now.clone(), most.clone());
                probe(&format!("p{i}"), move |sink| {
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    now.fetch_sub(1, Ordering::SeqCst);
                    both("p", sink);
                    i
                })
            })
            .collect();
        let out = run_all(&Clock::new(None), 3, probes);
        let values: Vec<_> = out.iter().filter_map(|o| o.value).collect();
        assert_eq!(values, (0..12).collect::<Vec<_>>(), "in order");
        assert!(most.load(Ordering::SeqCst) <= 3);
    }
}
