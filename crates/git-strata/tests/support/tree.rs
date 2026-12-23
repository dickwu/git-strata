//! What a directory holds, to prove that a command wrote nothing there.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Mode, size, modification time and content.
type Entry = (u32, u64, (i64, i64), Vec<u8>);

pub struct Tree(BTreeMap<PathBuf, Entry>);

impl Tree {
    /// Every entry under `dir`. Any write, even one undone, shows in the
    /// modification time of its directory.
    pub fn of(dir: &Path) -> Tree {
        let mut out = BTreeMap::new();
        walk(&dir.canonicalize().unwrap(), &mut out);
        Tree(out)
    }

    /// `dir` is still what it was.
    #[track_caller]
    pub fn assert_same(&self, dir: &Path) {
        assert_eq!(self.changed(dir), [] as [PathBuf; 0]);
    }

    /// The same, but for the content of the file `may`.
    #[track_caller]
    pub fn assert_same_but(&self, dir: &Path, may: &Path) {
        let may = may.canonicalize().unwrap();
        let changed = self.changed(dir);
        assert!(changed.iter().all(|p| *p == may), "{changed:#?}");
    }

    fn changed(&self, dir: &Path) -> Vec<PathBuf> {
        let after = Tree::of(dir).0;
        let was = self.0.iter().filter(|(p, row)| after.get(*p) != Some(row));
        let new = after.keys().filter(|p| !self.0.contains_key(*p));
        was.map(|(p, _)| p).chain(new).cloned().collect()
    }
}

fn walk(p: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
    let m = fs::symlink_metadata(p).unwrap();
    let body = if m.is_file() {
        fs::read(p).unwrap()
    } else {
        Vec::new()
    };
    let row = (m.mode(), m.len(), (m.mtime(), m.mtime_nsec()), body);
    out.insert(p.to_path_buf(), row);
    if m.is_dir() {
        for e in fs::read_dir(p).unwrap() {
            walk(&e.unwrap().path(), out);
        }
    }
}
