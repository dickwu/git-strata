//! What a store file holds, for the migration tests.
use std::collections::BTreeMap;

use super::*;

pub type Rows = BTreeMap<String, Vec<String>>;

/// Every row of every table, by table.
pub fn dump(env: &Env) -> Rows {
    let c = bare(&env.db());
    let names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    names
        .into_iter()
        .map(|table| {
            let mut q = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = q.column_count().unwrap();
            let mut rows: Vec<String> = q
                .query_map([], |r| {
                    (0..columns)
                        .map(|i| r.get::<_, Value>(i).map(|v| format!("{v:?}")))
                        .collect::<Result<Vec<_>, _>>()
                        .map(|v| v.join("|"))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            rows.sort();
            (table, rows)
        })
        .collect()
}

pub fn schema(env: &Env) -> Vec<(String, String, Option<String>)> {
    bare(&env.db())
        .prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY type, name")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub fn version(env: &Env) -> i64 {
    let c = bare(&env.db());
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}
