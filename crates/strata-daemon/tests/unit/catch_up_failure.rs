//! Which error of a background pass its run ends with.
use strata_publish::pending::CatchUp;

use super::*;

fn rn(repo: &str) -> RepoName {
    RepoName::try_from(repo.to_owned()).unwrap()
}

fn sid(session: &str) -> SessionId {
    SessionId::try_from(session.to_owned()).unwrap()
}

fn e(code: Code) -> StrataError {
    StrataError::new(code, "why")
}

/// Where the first failure of `pass` was, and its code.
fn told(pass: &[(RepoName, RepoCatchUp)]) -> Option<(Option<String>, String, Code)> {
    let (at, e) = first_failure(pass)?;
    let session = at.session.map(|s| s.to_string());
    Some((session, at.repo.unwrap().to_string(), e.code))
}

/// The pass before a move can have waited for it, and the session of the next
/// one can be gone by then.
#[test]
fn what_was_busy_or_is_gone_did_not_fail() {
    let rows = vec![
        (sid("s-aaaaaaaa"), Ok(CatchUp::Idle)),
        (sid("s-bbbbbbbb"), Err(e(Code::Busy))),
        (sid("s-cccccccc"), Err(e(Code::NoSuchSession))),
    ];
    let quiet = vec![(rn("tool"), Ok(rows)), (rn("web"), Err(e(Code::Busy)))];
    assert_eq!(told(&quiet), None);
}

#[test]
fn the_first_failure_says_where_it_was() {
    let row = |s: &str, code| (sid(s), Err(e(code)));
    let of_a_session = Ok(vec![
        row("s-bbbbbbbb", Code::Busy),
        row("s-cccccccc", Code::Conflict),
        row("s-dddddddd", Code::Corrupt),
    ]);
    let session = (Some("s-cccccccc".to_owned()), "web".to_owned());
    let pass = vec![(rn("tool"), Ok(Vec::new())), (rn("web"), of_a_session)];
    assert_eq!(told(&pass), Some((session.0, session.1, Code::Conflict)));

    // Before it came to any session.
    let pass = vec![(rn("tool"), Err(e(Code::Corrupt)))];
    assert_eq!(told(&pass), Some((None, "tool".to_owned(), Code::Corrupt)));
}
