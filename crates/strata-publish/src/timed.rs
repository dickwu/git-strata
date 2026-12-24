//! A check that is measured (publish.md, "Checks of a comparison").
//!
//! A publish waits for a check as long as it takes, and asks only how it
//! ended. A comparison also says what it cost, gives up after a limit, and
//! puts the next state into the same directory. So a check is a process group
//! here, and nothing of that group is left once there is an answer. A helper
//! that made itself a daemon is not in the group. It stays, as after a publish.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use strata_types::RepoConfig;

use crate::Result;
use crate::check::{CHECK_OUTPUT_TAIL, argv_of, private_env, tail};

/// How often a running check is looked at.
const POLL: Duration = Duration::from_millis(20);
/// How long killed processes get to be gone.
const GONE_WAIT: Duration = Duration::from_secs(5);
/// How much of what a check prints is on disk before the start of it goes. Only
/// the end is ever shown.
const OUTPUT_MAX: u64 = 64 * 1024 * 1024;
/// At least this much stays, and what goes is a multiple of it. A file system
/// gives back whole blocks only.
const OUTPUT_KEPT: u64 = 1024 * 1024;

/// How one check came out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckRun {
    /// Its line in `checks`.
    pub command: String,
    pub passed: bool,
    /// `None` when a signal ended it, and when it never started.
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// It took longer than the limit and was ended.
    pub timed_out: bool,
    pub seconds: f64,
    /// The processor time of the check and of the children it waited for.
    /// Other work on the machine changes it far less than `seconds`.
    pub cpu_seconds: f64,
    /// The end of what it printed, unless it passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tail: Option<String>,
    /// Why it could not be started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_error: Option<String>,
}

/// Where a check runs.
pub(crate) struct Site<'a> {
    pub cwd: &'a Path,
    /// Its `TMPDIR`.
    pub tmp: &'a Path,
    /// The file that takes what it prints. A file and no pipe: a process that
    /// outlives the check cannot keep anybody waiting for its end.
    pub output: &'a Path,
}

/// Run one line of `checks`. `None`: `stop` ended it, and there is no result.
pub(crate) fn run(
    cfg: &RepoConfig,
    line: &str,
    site: &Site<'_>,
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Option<CheckRun>> {
    let argv = argv_of(cfg, line)?;
    let failed =
        |e: io::Error| strata_apfs::classify_io_error(&e, strata_apfs::IoSide::Write, site.output);
    // A new file, and not the old one made empty: a process that an earlier check
    // left behind may still print to that. If it stays, the next line fails.
    let _ = std::fs::remove_file(site.output);
    let printed = File::create_new(site.output).map_err(failed)?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(site.cwd)
        .stdin(Stdio::null())
        .stdout(printed.try_clone().map_err(failed)?)
        .stderr(printed.try_clone().map_err(failed)?)
        .process_group(0);
    private_env(&mut cmd, site.tmp);

    let began = Instant::now();
    let run = |ended: Option<(ExitStatus, Duration)>, timed_out: bool| CheckRun {
        command: line.to_owned(),
        passed: !timed_out && ended.is_some_and(|(status, _)| status.success()),
        exit_code: ended.and_then(|(status, _)| status.code()),
        signal: ended.and_then(|(status, _)| status.signal()),
        timed_out,
        seconds: seconds(began.elapsed()),
        cpu_seconds: seconds(ended.map_or(Duration::ZERO, |(_, cpu)| cpu)),
        output_tail: None,
        spawn_error: None,
    };
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let spawn_error = Some(e.to_string());
            return Ok(Some(CheckRun {
                spawn_error,
                ..run(None, false)
            }));
        }
    };
    let group = child.id() as libc::pid_t;
    let (mut stopped, mut timed_out) = (false, false);
    let mut dropped = 0;
    while !has_ended(group) {
        stopped = stop();
        timed_out = began.elapsed() >= limit;
        if stopped || timed_out {
            break;
        }
        let length = printed.metadata().map_or(0, |m| m.len());
        if length.saturating_sub(dropped) > OUTPUT_MAX {
            let start = (length / OUTPUT_KEPT - 1) * OUTPUT_KEPT;
            if drop_start(&printed, start).is_ok() {
                dropped = start;
            }
        }
        std::thread::sleep(POLL);
    }
    let run = run(Some(end(group).map_err(failed)?), timed_out);
    if stopped {
        return Ok(None);
    }
    let output_tail = if run.passed {
        None
    } else {
        Some(last_output(site.output).map_err(failed)?)
    };
    Ok(Some(CheckRun { output_tail, ..run }))
}

fn seconds(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0).round() / 1000.0
}

/// Give back the space on disk of the first `length` bytes. The file is as long
/// as before, so nothing that the check prints meanwhile can get lost.
fn drop_start(file: &File, length: u64) -> io::Result<()> {
    let hole = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: 0,
        fp_length: length as libc::off_t,
    };
    // SAFETY: the descriptor is open, and `hole` outlives the call.
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Whether the leader of a group has ended. It is not reaped yet, so its id
/// is still its own, and so is that of the group.
fn has_ended(leader: libc::pid_t) -> bool {
    // SAFETY: every bit pattern is a valid value of this plain C struct.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let how = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
    // SAFETY: `info` is valid for the write, and outlives the call.
    let rc = unsafe { libc::waitid(libc::P_PID, leader as libc::id_t, &mut info, how) };
    rc == 0 && info.si_signo == libc::SIGCHLD
}

/// End everything that is left of a check, and reap its leader. Gives how the
/// leader ended, and the processor time of what it waited for.
fn end(group: libc::pid_t) -> io::Result<(ExitStatus, Duration)> {
    // SAFETY: the group is the check's own. Its leader is not reaped yet, so
    // the id cannot belong to anything else.
    unsafe { libc::killpg(group, libc::SIGKILL) };
    let mut status = 0;
    // SAFETY: every bit pattern is a valid value of this plain C struct.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: both are valid for the write, and outlive the call.
    while unsafe { libc::wait4(group, &mut status, 0, &mut usage) } != group {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    let killed = Instant::now();
    // SAFETY: signal 0 only asks whether the group has members.
    while unsafe { libc::killpg(group, 0) } == 0 && killed.elapsed() < GONE_WAIT {
        std::thread::sleep(POLL);
    }
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    let cpu = time(usage.ru_utime) + time(usage.ru_stime);
    Ok((ExitStatus::from_raw(status), cpu))
}

/// The last [`CHECK_OUTPUT_TAIL`] bytes of what a check printed.
fn last_output(output: &Path) -> io::Result<String> {
    // `tail` cuts at the start of a character, so it gets a few bytes more.
    let some = CHECK_OUTPUT_TAIL as u64 + 4;
    let mut file = File::open(output)?;
    let from = file.metadata()?.len().saturating_sub(some);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(some).read_to_end(&mut bytes)?;
    Ok(tail(&bytes))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let name = format!("strata-timed-{}-{name}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        fn sh(&self, script: &str, limit: Duration, stop: &dyn Fn() -> bool) -> Option<CheckRun> {
            std::fs::write(self.0.join("check.sh"), script).unwrap();
            self.run("/bin/sh check.sh", limit, stop)
        }

        fn run(&self, line: &str, limit: Duration, stop: &dyn Fn() -> bool) -> Option<CheckRun> {
            let cfg: RepoConfig = serde_json::from_value(serde_json::json!({
                "path": self.0, "default_branch": "main",
                "publish": { "branch": "main", "push": false, "confirm": false },
            }))
            .unwrap();
            let output = self.0.join("+output");
            let site = Site {
                cwd: &self.0,
                tmp: &self.0,
                output: &output,
            };
            run(&cfg, line, &site, limit, stop).unwrap()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_check_that_passes_keeps_its_output_to_itself() {
        let run = Dir::new("pass").sh("echo fine", LONG, &|| false).unwrap();
        assert!(run.passed && !run.timed_out, "{run:?}");
        assert_eq!((run.exit_code, run.signal), (Some(0), None));
        assert_eq!((run.output_tail, run.spawn_error), (None, None));
    }

    #[test]
    fn a_check_that_fails_shows_the_end_of_both_streams_in_order() {
        let script = "yes 0123456789 | head -c 20000; echo out; echo err >&2; echo last; exit 3";
        let run = Dir::new("fail").sh(script, LONG, &|| false).unwrap();
        assert_eq!((run.passed, run.exit_code), (false, Some(3)));
        let shown = run.output_tail.unwrap();
        assert!(shown.ends_with("out\nerr\nlast\n"), "{shown}");
        assert_eq!(shown.len(), CHECK_OUTPUT_TAIL);
    }

    /// The start goes once a line more than the most is there. The check waits
    /// for that, and what it printed right before is still shown.
    #[test]
    fn a_check_cannot_fill_the_disk_with_what_it_prints() {
        let script = format!(
            "yes | head -c {OUTPUT_MAX}; echo before; \
             while [ \"$(head -c 1 +output)\" = y ]; do sleep 0.1; done; \
             echo last; exit 3"
        );
        let dir = Dir::new("much");
        let run = dir.sh(&script, LONG, &|| false).unwrap();
        assert_eq!(run.exit_code, Some(3), "{:?}", (run.timed_out, run.seconds));
        let shown = run.output_tail.unwrap();
        assert!(shown.ends_with("y\nbefore\nlast\n"), "{shown}");
        let on_disk = std::fs::metadata(dir.0.join("+output")).unwrap().blocks() * 512;
        assert!(on_disk <= 3 * OUTPUT_KEPT, "{on_disk}");
    }

    /// A helper that made itself a daemon is not ended with its check.
    #[test]
    fn what_an_earlier_check_left_behind_is_not_in_the_output() {
        let dir = Dir::new("behind");
        // The check ends once its helper is out of its group and has printed.
        let helper = r#"exec perl -MPOSIX -e '
            if (fork) { select undef, undef, undef, 0.05 until -e "beats"; exit }
            setsid;
            for (1 .. 400) {
                syswrite STDOUT, "noise\n" x 2000;
                open F, ">>", "beats"; syswrite F, "."; close F;
                exit if -e "stop";
                select undef, undef, undef, 0.05;
            }'"#;
        assert!(dir.sh(helper, LONG, &|| false).unwrap().passed);
        let script = "for i in 1 2; do rm -f beats; while [ ! -s beats ]; do sleep 0.05; done; done; echo mine; exit 1";
        let run = dir.sh(script, LONG, &|| false).unwrap();
        std::fs::write(dir.0.join("stop"), "").unwrap();
        assert_eq!(run.exit_code, Some(1), "{:?}", (run.timed_out, run.seconds));
        assert_eq!(run.output_tail.as_deref(), Some("mine\n"));
    }

    #[test]
    fn the_signal_that_ended_a_check_is_named() {
        let run = Dir::new("signal")
            .sh("kill -TERM $$", LONG, &|| false)
            .unwrap();
        assert_eq!((run.passed, run.exit_code), (false, None));
        assert_eq!(run.signal, Some(libc::SIGTERM));
    }

    #[test]
    fn a_check_that_cannot_start_says_why() {
        let run = Dir::new("spawn")
            .run("/nonexistent/check", LONG, &|| false)
            .unwrap();
        assert!(!run.passed && run.spawn_error.is_some(), "{run:?}");
        assert_eq!((run.exit_code, run.output_tail), (None, None));
    }

    #[test]
    fn processor_time_is_that_of_the_check_and_its_children() {
        let spin = "i=0; while [ $i -lt 60000 ]; do i=$((i+1)); done";
        let dir = Dir::new("cpu");
        let run = dir
            .sh(&format!("/bin/sh -c '{spin}'"), LONG, &|| false)
            .unwrap();
        assert!(run.passed && run.cpu_seconds > 0.01, "{run:?}");
        let idle = dir.sh("sleep 0.5", LONG, &|| false).unwrap();
        assert!(idle.seconds >= 0.5, "{idle:?}");
        assert!(idle.cpu_seconds < idle.seconds, "{idle:?}");
    }

    /// Whether the process whose id the script wrote still runs. A zombie that
    /// its new parent has not reaped yet does not.
    fn runs(dir: &Dir) -> bool {
        let pid = std::fs::read_to_string(dir.0.join("pid")).unwrap();
        let pid: libc::pid_t = pid.trim().parse().unwrap();
        // SAFETY: every bit pattern is a valid value of this plain C struct.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let into = (&raw mut info).cast();
        // SAFETY: `into` points to `size` bytes that may be written.
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, into, size) };
        got == size && info.pbi_status != libc::SZOMB
    }

    #[test]
    fn a_check_past_its_limit_is_ended_with_everything_it_started() {
        let dir = Dir::new("limit");
        let script = "sleep 300 & echo $! > pid; echo waiting; wait";
        let run = dir.sh(script, Duration::from_secs(2), &|| false).unwrap();
        assert!(run.timed_out && !run.passed, "{run:?}");
        assert_eq!(run.signal, Some(libc::SIGKILL));
        assert_eq!(run.output_tail.as_deref(), Some("waiting\n"));
        assert!(run.seconds < 60.0, "{run:?}");
        assert!(!runs(&dir));
    }

    #[test]
    fn nothing_a_check_left_running_outlives_it() {
        let dir = Dir::new("left");
        let run = dir
            .sh("sleep 300 & echo $! > pid", LONG, &|| false)
            .unwrap();
        assert!(run.passed, "{run:?}");
        assert!(!runs(&dir));
    }

    #[test]
    fn a_stopped_check_gives_no_result() {
        let dir = Dir::new("stop");
        let script = "echo $$ > pid; exec sleep 300";
        let began = Instant::now();
        let started = dir.0.join("pid");
        let stop = || {
            let started = std::fs::read_to_string(&started).is_ok_and(|s| !s.is_empty());
            assert!(!started || runs(&dir));
            started
        };
        assert_eq!(dir.sh(script, LONG, &stop), None);
        assert!(began.elapsed() < LONG);
        assert!(!runs(&dir));
    }
}
