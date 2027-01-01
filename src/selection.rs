//! Per-device sync choices. Missing preferences preserve the original defaults.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Auto,
    Ipod,
    Server,
}

/// One preview only. Never serialize a direction into the device preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub id: String,
    pub title: String,
    pub local: u64,
    pub remote: Option<u64>,
    pub timestamp: u64,
    pub conflict: bool,
    pub source: Source,
    pub auto: &'static str,
}

impl Bookmark {
    pub fn cycle(&mut self) {
        self.source = match self.source {
            Source::Auto if self.local > 0 => Source::Ipod,
            Source::Auto | Source::Ipod if self.remote.is_some() => Source::Server,
            _ => Source::Auto,
        };
    }

    pub fn detail(&self) -> String {
        let time = |ms: u64| {
            format!("{}:{:02}:{:02}", ms / 3600000, ms / 60000 % 60, ms / 1000 % 60)
        };
        let mode = match self.source {
            Source::Auto => self.auto,
            Source::Ipod => "iPod ↑",
            Source::Server => "Server ↓",
        };
        let flag = if self.conflict { "⚠ " } else { "" };
        let local = if self.local == 0 { "—".into() } else { time(self.local) };
        let remote = self.remote.map(time).unwrap_or_else(|| "—".into());
        format!("{flag}{mode}  iPod {local}  Server {remote}")
    }
}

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
    /// Only an explicit unchecked row authorizes removing a managed show.
    #[serde(default)]
    pub deselected: BTreeSet<String>,
    /// Account-qualified Storyteller identities. Unlisted titles follow the iPod.
    pub books: BTreeMap<String, bool>,
}

impl Selection {
    pub fn update_shows(&mut self, choices: Vec<Choice>) {
        let selected = self.podcasts.get_or_insert_with(BTreeSet::new);
        for choice in choices {
            if choice.selected {
                self.deselected.remove(&choice.id);
                selected.insert(choice.id);
            } else {
                selected.remove(&choice.id);
                self.deselected.insert(choice.id);
            }
        }
    }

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
