//! One description for live refusals, stored rm attempts and auto-close marks.
//! Everything comes from the snapshot. A stored PID may since have been reused.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

const MAX_HOLDERS: usize = 10;
// Leave room for the auto-close header and the omitted count in a 2000-byte mark.
const MAX_BYTES: usize = 1800;

/// Read both current rows and older attempts with just pid/command/hold/path.
pub fn describe_open_files(open: &[Value]) -> String {
    describe(open, true)
}

/// Only removal checks the whole session. An orphan sweep checks a single
/// directory and a move guard can select just cwd or dependency holds.
pub(crate) fn holder_report(
    files: &[strata_deps::OpenFile],
    whole_session: bool,
) -> (String, Vec<Value>) {
    let open = strata_deps::open_file_details(files, whole_session);
    (describe(&open, whole_session), open)
}

fn describe(open: &[Value], advice: bool) -> String {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for row in open {
        if let Some(pid) = row["pid"]
            .as_i64()
            .filter(|&p| (1..=i32::MAX as i64).contains(&p))
        {
            groups.entry(pid).or_default().push(row);
        }
    }
    let mut shown = Vec::new();
    let mut bytes = 0;
    for (&pid, rows) in groups.iter().take(MAX_HOLDERS) {
        let item = description(pid, rows, advice);
        bytes += item.len() + 2;
        if bytes > MAX_BYTES {
            break;
        }
        shown.push(item);
    }
    if groups.len() > shown.len() {
        shown.push(format!("and {} more", groups.len() - shown.len()));
    }
    shown.join(", ")
}

fn kind(row: &Value) -> &'static str {
    if row["root"] == true {
        return "root";
    }
    match row["kind"].as_str().or_else(|| row["hold"].as_str()) {
        Some("cwd" | "Cwd") => "cwd",
        Some("root" | "Root") => "root",
        Some("fd" | "Fd") => "fd",
        Some("mmap" | "Mapped") => "mmap",
        _ => "path",
    }
}

fn bounded(text: String, max: usize) -> String {
    if text.len() <= max {
        text
    } else {
        let end = text.floor_char_boundary(max / 2);
        let start = text.ceil_char_boundary(text.len() - max / 2);
        format!("{}…{}", &text[..end], &text[start..])
    }
}

/// Display only. Keep argument boundaries visible and control codes inert.
fn word(s: &str) -> String {
    if s.is_empty()
        || s.contains(|c: char| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '"' | '`')
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        // Only the formatter's own advice should appear as inline commands.
        format!("{s:?}").replace('`', "\\x60")
    } else {
        s.to_owned()
    }
}

pub(crate) fn path_text(path: &str) -> String {
    bounded(word(path), 200)
}

fn description(pid: i64, rows: &[&Value], advice: bool) -> String {
    let first = rows[0];
    let Some(name) = first["command"].as_str() else {
        return format!("pid {pid}");
    };
    let argv: Vec<_> = first["argv"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let command = if argv.is_empty() {
        word(name)
    } else {
        argv.iter()
            .map(|arg| word(arg))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let ppid = first["ppid"].as_i64();
    let parent = ppid.map_or_else(|| "?".into(), |p| p.to_string());
    let mut paths = BTreeMap::<_, BTreeSet<_>>::new();
    for row in rows {
        if let Some(path) = row["path"].as_str() {
            paths.entry(kind(row)).or_default().insert(path);
        }
    }
    // Show at least one path per kind, even for a process with many fds.
    let mut holds = Vec::new();
    let mut remaining = 4.max(paths.len());
    for (n, (kind, paths_for_kind)) in paths.iter().enumerate() {
        let reserved = paths.len() - n - 1;
        let limit = (remaining - reserved).min(paths_for_kind.len());
        for path in paths_for_kind.iter().take(limit) {
            holds.push(format!("{kind} {}", path_text(path)));
        }
        remaining -= limit;
        if paths_for_kind.len() > limit {
            holds.push(format!(
                "and {} more ({kind})",
                paths_for_kind.len() - limit
            ));
        }
    }
    let mut text = format!(
        "pid {pid} (ppid {parent}) {} [{}]",
        bounded(command, 320),
        holds.join(", ")
    );
    if advice && rows.iter().all(|row| kind(row) == "cwd") {
        let program = argv
            .first()
            .copied()
            .unwrap_or(name)
            .rsplit('/')
            .next()
            .unwrap_or(name)
            .trim_start_matches('-');
        if !argv.is_empty()
            && matches!(
                program,
                "sh" | "bash" | "zsh" | "fish" | "ksh" | "csh" | "tcsh" | "dash" | "nu" | "pwsh"
            )
            && argv.iter().skip(1).all(|arg| {
                matches!(
                    *arg,
                    "-i" | "-l"
                        | "-il"
                        | "-li"
                        | "-f"
                        | "--login"
                        | "--interactive"
                        | "--norc"
                        | "--noprofile"
                )
            })
        {
            text.push_str(" (if interactive, leave the directory with `cd` in that shell)");
        }
        if ppid == Some(1) && pid > 1 {
            text.push_str(&daemon_hint(pid, program, &argv, &first["tcp_ports"]));
        }
    }
    text
}

fn daemon_hint(pid: i64, program: &str, argv: &[&str], listeners: &Value) -> String {
    let mut checks = vec![format!("`lsof -nP -p {pid}`")];
    let mut ports = BTreeSet::new();
    for port in listeners
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
    {
        if let Ok(port @ 1..) = u16::try_from(port) {
            ports.insert((false, Some(port)));
        }
    }
    if program == "ssh" {
        ssh_forwards(argv, &mut ports);
    }
    for (remote, port) in ports.into_iter().take(3) {
        let port = port.map_or_else(|| "<port>".into(), |p| p.to_string());
        let location = if remote { " on the remote host" } else { "" };
        checks.push(format!("`lsof -nP -iTCP:{port}`{location}"));
    }
    format!(
        ". Check {} first. A human must verify the PID and decide whether to run `kill {pid}`",
        checks.join(" and ")
    )
}

/// -L [bind:]port:host:port, -D [bind:]port and -R (remote listener).
/// Brackets keep the colons inside IPv6 addresses out of the field count.
fn ssh_forwards(argv: &[&str], ports: &mut BTreeSet<(bool, Option<u16>)>) {
    let mut args = argv.iter().copied().skip(1);
    let mut destination_seen = false;
    while let Some(arg) = args.next() {
        let Some(opts) = arg.strip_prefix('-') else {
            // OpenSSH accepts options on either side of the destination.
            // The next positional argument starts the remote command.
            if destination_seen {
                break;
            }
            destination_seen = true;
            continue;
        };
        let opts = opts.trim_start_matches(|c: char| "46AaCfGgKkMNnqsTtVvXxYy".contains(c));
        let Some(flag) = opts.chars().next() else {
            continue;
        };
        if flag == '-' {
            break;
        }
        let spec = if opts.len() == 1 {
            args.next().unwrap_or("")
        } else {
            &opts[flag.len_utf8()..]
        };
        if !matches!(flag, 'L' | 'R' | 'D') {
            continue;
        }
        let mut bracket = false;
        let fields: Vec<_> = spec
            .split(|c| match c {
                '[' => {
                    bracket = true;
                    false
                }
                ']' => {
                    bracket = false;
                    false
                }
                ':' => !bracket,
                _ => false,
            })
            .collect();
        // A socket on the listening end has no TCP port. A socket on the
        // target end still leaves a TCP listener, including -R port:/path.
        if fields[0].contains('/') {
            continue;
        }
        let listen = match fields.as_slice() {
            [port, socket] | [_, port, socket] if socket.contains('/') => Some(port),
            [port] | [_, port] if flag != 'L' => Some(port),
            [port, _, _] | [_, port, _, _] if flag != 'D' => Some(port),
            _ => None,
        };
        let port = listen
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|&p| p != 0);
        ports.insert((flag == 'R', port));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cwd(pid: i32) -> Value {
        json!({"pid": pid, "ppid": 1, "command": "ssh", "hold": "Cwd", "kind": "cwd",
               "path": "/sessions/S/tool", "argv": ["ssh", "-f", "-N", "-L",
               "127.0.0.1:13306:127.0.0.1:3306", "host"]})
    }

    #[test]
    fn daemonized_ssh_checks_the_local_port_before_any_human_decision() {
        let mut row = cwd(39366);
        let without_sockets = describe_open_files(std::slice::from_ref(&row));
        assert!(without_sockets.contains("lsof -nP -iTCP:13306"));
        row["tcp_ports"] = json!([13306]);
        let text = describe_open_files(&[row]);
        assert_eq!(text, without_sockets);
        assert!(
            text.contains("pid 39366 (ppid 1) ssh -f -N -L 127.0.0.1:13306:127.0.0.1:3306 host")
        );
        assert!(text.contains("cwd /sessions/S/tool"));
        assert_eq!(text.matches("lsof -nP -iTCP:13306").count(), 1);
        assert!(!text.contains("iTCP:3306"));
        let kill = text.find("kill 39366").unwrap();
        assert!(text.find("lsof -nP -p 39366").unwrap() < kill);
        assert!(text.find("lsof -nP -iTCP:13306").unwrap() < kill);
        assert!(text[..kill].contains("human"));
    }

    #[test]
    fn forwarding_hints_accept_attached_ports_ipv6_and_reverse_listeners() {
        for (args, port) in [
            (vec!["ssh", "-L13306:host:3306", "server"], "13306"),
            (
                vec!["/usr/bin/ssh", "-fNL[::1]:13306:[::1]:3306", "server"],
                "13306",
            ),
            (vec!["ssh", "-D", "127.0.0.1:1080", "server"], "1080"),
            (
                vec!["ssh", "-R", "9022:localhost:22", "server"],
                "9022` on the remote host",
            ),
            (vec!["ssh", "-L", "unknown", "server"], "<port>"),
        ] {
            let mut row = cwd(19);
            row["argv"] = json!(args);
            let text = describe_open_files(&[row]);
            assert!(text.contains(&format!("lsof -nP -iTCP:{port}")), "{text}");
        }
    }

    #[test]
    fn ssh_checks_only_the_listening_end_and_stops_at_the_remote_command() {
        for (args, expected) in [
            (
                vec!["ssh", "-R", "9022:/tmp/target", "host"],
                "9022` on the remote host",
            ),
            (
                vec!["ssh", "-R[::1]:9922:target:22", "host"],
                "9922` on the remote host",
            ),
            (
                vec!["ssh", "-R", "localhost:9876", "host"],
                "9876` on the remote host",
            ),
            (vec!["ssh", "-L", "1234:dir/socket", "host"], "1234`"),
            (vec!["ssh", "-p", "2222", "host", "-D1080"], "1080`"),
            (
                vec!["ssh", "-o", "BatchMode=yes", "-fND[::1]:1080", "host"],
                "1080`",
            ),
        ] {
            let mut row = cwd(19);
            row["argv"] = json!(args);
            let text = describe_open_files(&[row]);
            assert!(
                text.contains(&format!("lsof -nP -iTCP:{expected}")),
                "{text}"
            );
            assert_eq!(text.matches("iTCP:").count(), 1);
        }
    }

    #[test]
    fn unix_listeners_and_remote_command_arguments_are_not_tcp_listeners() {
        for args in [
            vec!["ssh", "-L/tmp/forward:host:4321", "server"],
            vec!["ssh", "-R", "/tmp/a:/tmp/b", "server"],
            vec!["ssh", "server", "curl", "-L", "5555:host:80"],
            vec!["ssh", "--", "server", "-D1080"],
            vec!["ssh", "-p", "22", "-i", "key", "server"],
        ] {
            let mut row = cwd(19);
            row["argv"] = json!(args);
            let text = describe_open_files(&[row]);
            assert!(text.contains("lsof -nP -p 19"));
            assert!(!text.contains("iTCP:"), "{text}");
        }
    }

    #[test]
    fn listening_daemon_uses_its_process_name_when_argv_is_unreadable() {
        let mut row = cwd(21);
        row["command"] = json!("server");
        row["argv"] = Value::Null;
        row["tcp_ports"] = json!([8123, 0, 8123]);
        let text = describe_open_files(&[row]);
        assert!(text.contains("pid 21 (ppid 1) server"));
        assert_eq!(text.matches("lsof -nP -iTCP:8123").count(), 1);
        assert!(!text.contains("iTCP:0"));
    }

    #[test]
    fn fd_or_other_non_cwd_hold_suppresses_daemon_advice_even_beyond_display_limit() {
        for kind in ["fd", "mmap", "root"] {
            let mut rows = vec![cwd(41)];
            for i in 0..8 {
                let mut row = cwd(41);
                row["path"] = json!(format!("/sessions/S/tool/{i}"));
                rows.push(row);
            }
            rows.push(json!({"pid":41,"kind":kind,"path":"/sessions/S/tool/log"}));
            let text = describe_open_files(&rows);
            assert_eq!(text.matches("pid 41 ").count(), 1);
            assert!(text.contains(&format!("{kind} /sessions/S/tool/log")));
            assert!(!text.contains("lsof") && !text.contains("kill"));
        }
    }

    #[test]
    fn interactive_shell_leaves_the_directory_but_scripts_get_no_shell_hint() {
        let mut row = cwd(17);
        row["command"] = json!("zsh");
        row["ppid"] = json!(15);
        row["argv"] = json!(["-zsh", "-i"]);
        let text = describe_open_files(std::slice::from_ref(&row));
        assert!(text.contains("leave the directory") && text.contains("`cd`"));
        assert!(!text.contains("kill"));
        row["argv"] = json!(["bash", "--noprofile", "--norc", "-i"]);
        assert!(describe_open_files(std::slice::from_ref(&row)).contains("`cd`"));
        row["argv"] = Value::Null;
        assert!(!describe_open_files(std::slice::from_ref(&row)).contains("`cd`"));
        row["argv"] = json!(["zsh", "-c", "sleep 60"]);
        assert!(!describe_open_files(&[row]).contains("`cd`"));
    }

    #[test]
    fn fd_alone_is_never_a_cwd_hint_and_partial_scans_give_no_stop_advice() {
        let mut fd = cwd(18);
        fd["kind"] = json!("fd");
        fd["hold"] = json!("Fd");
        let text = describe_open_files(&[fd]);
        assert!(text.contains("fd /sessions/S/tool"));
        assert!(!text.contains("lsof") && !text.contains("kill"));
        let text = describe(&[cwd(18)], false);
        assert!(text.contains("cwd /sessions/S/tool"));
        assert!(!text.contains("lsof") && !text.contains("kill"));
    }

    #[test]
    fn old_flat_rows_group_by_pid_and_keep_each_kind_and_path() {
        let text = describe_open_files(&[
            json!({"pid":45,"command":"node","hold":"Fd","path":"/session/dev.log"}),
            json!({"pid":11,"command":"editor","hold":"Fd","path":"/session/a"}),
            json!({"pid":45,"command":"node","hold":"Mapped","path":"/session/m.node"}),
            json!({"pid":45,"command":"node","hold":"Fd","path":"/session/dev.log"}),
            json!({"pid":45,"command":"node","hold":"Cwd","path":"/session"}),
            json!({"pid":45,"command":"node","hold":"Fd","path":"/session/other.log"}),
        ]);
        assert_eq!(text.matches("pid 45 ").count(), 1);
        assert_eq!(text.matches("fd /session/dev.log").count(), 1);
        assert!(text.starts_with("pid 11 (ppid ?) editor [fd /session/a]"));
        assert!(text.contains("node") && text.contains("mmap /session/m.node"));
        assert!(text.contains("cwd /session") && text.contains("fd /session/other.log"));
        assert!(!text.contains("more"));
        assert!(!text.contains("kill"));
    }

    #[test]
    fn cap_counts_processes_and_preserves_a_safe_single_line() {
        let mut rows: Vec<_> = (1..=12)
            .map(|pid| {
                json!({
                    "pid":pid, "ppid":99, "command":"app", "hold":"Fd", "path":"/a"
                })
            })
            .collect();
        rows.push(rows[0].clone());
        let text = describe_open_files(&rows);
        assert!(text.contains("pid 10 "));
        assert!(!text.contains("pid 11 "));
        assert!(text.ends_with("and 2 more"));
        for row in &mut rows {
            row["argv"] = json!(["app", "漢".repeat(2000)]);
            row["path"] = json!("/a\n\u{1b}b");
            row["argv"][0] = json!("app\u{202e}name");
        }
        let text = describe_open_files(&rows);
        assert!(text.contains('…') && text.ends_with(" more"));
        assert!(!text.contains(char::is_control));
        assert!(!text.contains('\u{202e}'));
        assert!(text.len() < 1850);
    }

    #[test]
    fn holder_text_cannot_format_its_own_advice_as_a_command() {
        let mut row = cwd(42);
        row["kind"] = json!("fd");
        row["hold"] = json!("Fd");
        row["argv"] = json!(["app", "`kill 42`"]);
        row["path"] = json!("/dir/`cd`");
        let text = describe_open_files(&[row]);
        assert!(!text.contains('`'));
    }
}
