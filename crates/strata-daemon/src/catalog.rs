//! The catalog published atomically by reload and config relax.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use crate::{PinnedFlags, Result, memory::Binding};
use strata_gitio::Git;
use strata_session::catalog::CatalogSource;
use strata_store::DevPortsPolicy;
use strata_types::{Config, RepoName};

/// A reload clones the existing handles and inserts only newly opened ones.
/// Carry the original binding (including a failed sample) through those
/// clones. Re-sampling at every publication would trust a replacement at
/// the same path on an unrelated reload or pin change.
#[derive(Clone)]
pub struct GitHandles {
    handles: BTreeMap<RepoName, Git>,
    bindings: BTreeMap<RepoName, Option<Binding>>,
}

impl From<BTreeMap<RepoName, Git>> for GitHandles {
    fn from(handles: BTreeMap<RepoName, Git>) -> Self {
        let bindings = handles
            .iter()
            .map(|(name, git)| (name.clone(), Binding::capture(git)))
            .collect();
        Self { handles, bindings }
    }
}

impl GitHandles {
    pub(crate) fn insert(&mut self, name: RepoName, git: Git) {
        self.bindings.insert(name.clone(), Binding::capture(&git));
        self.handles.insert(name, git);
    }

    pub(crate) fn binding(&self, name: &RepoName) -> Option<&Binding> {
        self.bindings.get(name)?.as_ref()
    }
}

// Keep the map read-only so a handle cannot change without its binding.
impl std::ops::Deref for GitHandles {
    type Target = BTreeMap<RepoName, Git>;

    fn deref(&self) -> &Self::Target {
        &self.handles
    }
}

impl<'a> IntoIterator for &'a GitHandles {
    type Item = (&'a RepoName, &'a Git);
    type IntoIter = std::collections::btree_map::Iter<'a, RepoName, Git>;

    fn into_iter(self) -> Self::IntoIter {
        self.handles.iter()
    }
}

#[derive(Clone)]
pub struct Catalog {
    pub source: Config,
    pub config: Config,
    pub gits: GitHandles,
    pub pins: BTreeMap<RepoName, PinnedFlags>,
    pub file_flags: BTreeMap<RepoName, PinnedFlags>,
    pub pending_relax: Vec<RepoName>,
    pub dev_ports: Arc<DevPortsPolicy>,
    pub generation: u64,
    pub hash: String,
    pub loaded_at: SystemTime,
}

impl Catalog {
    pub fn build(
        source: Config,
        gits: impl Into<GitHandles>,
        pins: BTreeMap<RepoName, PinnedFlags>,
        generation: u64,
        hash: String,
    ) -> Result<Self> {
        let file_flags: BTreeMap<_, _> = source
            .repos
            .iter()
            .map(|(n, r)| (n.clone(), crate::confirm_flow::flags_of(r)))
            .collect();
        let pending_relax = file_flags
            .iter()
            .filter(|(n, f)| crate::confirm_flow::relaxes(&pins[*n], f))
            .map(|(n, _)| n.clone())
            .collect();
        let dev_ports = Arc::new(DevPortsPolicy::probing(source.dev_ports.blocks()?));
        let mut config = source.clone();
        for (n, r) in &mut config.repos {
            crate::confirm_flow::apply(r, &pins[n]);
        }
        Ok(Self {
            source,
            config,
            gits: gits.into(),
            pins,
            file_flags,
            pending_relax,
            dev_ports,
            generation,
            hash,
            loaded_at: SystemTime::now(),
        })
    }
}

impl CatalogSource for crate::startup::Core {
    fn config(&self) -> Result<&Config> {
        Ok(&self.snapshot()?.config)
    }
    fn gits(&self) -> Result<&BTreeMap<RepoName, Git>> {
        Ok(&self.snapshot()?.gits)
    }
    fn dev_ports(&self) -> Result<Option<&DevPortsPolicy>> {
        Ok(Some(&self.snapshot()?.dev_ports))
    }
}
