//! The caller supplies the environment, including in tests.

use std::fs;
use std::path::Path;

fn scan(dir: &Path) -> usize {
    let mut scanned = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scanned += scan(&path);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            scanned += 1;
            let text = fs::read_to_string(&path).unwrap();
            for forbidden in ["std::env", "env::var", "var_os", "getenv"] {
                assert!(
                    !text.contains(forbidden),
                    "{} contains {forbidden}",
                    path.display()
                );
            }
        }
    }
    scanned
}

#[test]
fn notify_reads_no_environment() {
    assert!(scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) > 0);
}
