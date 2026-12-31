//! Per-device sync choices. Missing preferences preserve the original defaults.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct Choice {
    pub id: String,
    pub title: String,
    pub selected: bool,
    pub detail: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    /// None follows the config. Some(empty) means no shows.
    pub podcasts: Option<BTreeSet<String>>,
    /// Account-qualified Storyteller identities. Unlisted titles follow the iPod.
    pub books: BTreeMap<String, bool>,
}

impl Selection {
    pub fn load(state: &Path) -> Result<Self> {
        let path = state.with_file_name("selections.json");
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context("cannot read sync selections"),
        };
        let mut bytes = Vec::new();
        file.take(4_194_305).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4_194_304, "sync selections are too large");
        serde_json::from_slice(&bytes).context("cannot read selections.json; leaving it untouched")
    }

    pub fn save(&self, state: &Path) -> Result<()> {
        let path = state.with_file_name("selections.json");
        let dir = path.parent().context("missing selection directory")?;
        let data = serde_json::to_vec_pretty(self)?;
        ensure!(data.len() <= 4_194_304, "sync selections are too large");
        std::fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(&data)?;
        temp.as_file().sync_all()?;
        temp.persist(&path).context("cannot save sync selections")?;
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}
