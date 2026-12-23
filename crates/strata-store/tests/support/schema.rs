//! What a store file holds, for the migration tests.
use std::collections::BTreeMap;

use super::*;

fn texts(env: &Env, query: &str) -> Vec<String> {
    ro(&env.db())
        .prepare(query)
        .unwrap()
        .query_map([], |r| Ok(format!("{r:?}")))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Every row of every table, by table.
pub fn dump(env: &Env) -> BTreeMap<String, Vec<String>> {
    let names: Vec<String> = ro(&env.db())
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let rows = |t: &String| texts(env, &format!("SELECT rowid, * FROM {t} ORDER BY rowid"));
    names.iter().map(|t| (t.clone(), rows(t))).collect()
}

pub fn schema(env: &Env) -> Vec<String> {
    let q = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name";
    texts(env, q)
}

pub fn number(env: &Env, query: &str) -> i64 {
    ro(&env.db()).query_row(query, (), |r| r.get(0)).unwrap()
}

pub fn version(env: &Env) -> i64 {
    number(env, "PRAGMA user_version")
}
