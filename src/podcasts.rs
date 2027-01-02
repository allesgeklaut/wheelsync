//! Which podcast episodes belong on the iPod, and how listening progress travels
//! between the iPod and the server. Pure logic: the only I/O is the state file.
//!
//! One sync goes like this:
//! 1. `State::load`, list the podcasts on the server, read the iPod's tracks.
//! 2. `reconcile` compares them. For every entry of `Reconciled::changes`:
//!    - server side: read the progress again, pass it to `recheck`, do what it
//!      returns, and `confirm` only if that worked;
//!    - iPod side: set the bookmark, then `confirm`.
//! 3. `Reconciled::select` says what to add and remove. It never removes an episode
//!    whose change was not confirmed, except when explicitly deselected in the TUI.
//! 4. Start from `Reconciled::state`, drop what was removed, `add` what was copied
//!    (`Record::added`), and `State::save`.
//!
//! All times are Unix milliseconds.

use crate::selection::{Bookmark, Source};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::Path;

/// Smaller differences between two positions are not a change.
const MOVED_MS: u64 = 2_000;
/// Audiobookshelf counts an episode as finished when less than this remains.
const END_MS: u64 = 10_000;
/// An iPod time further ahead of this computer's clock than this is wrong.
const FUTURE_MS: u64 = 5 * 60 * 1_000;
const STATE_VERSION: u32 = 1;
const MAX_STATE: u64 = 16 << 20;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Podcast {
    /// Library item id.
    pub id: String,
    pub title: String,
    pub author: String,
    pub has_cover: bool,
}

/// The user's listening progress on the server.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Progress {
    pub position_ms: u64,
    pub finished: bool,
    pub last_update_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioFile {
    /// Names the file in the download request.
    pub ino: String,
    /// Lower case, without a dot.
    pub extension: String,
    pub mime: String,
    pub codec: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Episode {
    pub item_id: String,
    pub episode_id: String,
    /// Title of the podcast.
    pub podcast: String,
    pub title: String,
    /// Plain text.
    pub description: String,
    /// When published, else when the server added it, else 0.
    pub published_ms: u64,
    /// 0 if unknown.
    pub duration_ms: u64,
    /// 0 if unknown.
    pub size: u64,
    /// `None`: there is nothing to download.
    pub file: Option<AudioFile>,
    pub progress: Option<Progress>,
}

/// What the server said about one podcast. An `Err`, or no episodes at all, means
/// nothing is known; only explicitly deselected shows can leave the iPod.
#[derive(Debug, Clone)]
pub struct Listing {
    pub item_id: String,
    pub title: String,
    pub episodes: Result<Vec<Episode>, String>,
}

/// What the iPod knows about one of its tracks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IpodEpisode {
    pub dbid: u64,
    /// Cumulative; goes up when the episode is played to its end.
    pub play_count: u32,
    /// Resume position; 0 if there is none.
    pub bookmark_ms: u64,
    /// By the iPod's clock, which may be wrong.
    pub played_at_ms: Option<u64>,
}

/// New progress for the server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgressUpdate {
    /// Ignored if `finished`.
    pub position_ms: u64,
    /// 0 if unknown.
    pub duration_ms: u64,
    /// Only `true` is ever sent: nothing gets un-finished.
    pub finished: bool,
    /// When the listening happened.
    pub last_update_ms: u64,
}

/// An episode wheelsync put on the iPod, as of the last sync.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub dbid: u64,
    pub item_id: String,
    pub episode_id: String,
    pub title: String,
    /// The position both sides last agreed on.
    pub position_ms: u64,
    /// The bookmark the iPod had then. Differs from `position_ms` when an old one
    /// stays behind after finishing.
    pub bookmark_ms: u64,
    /// The server has it as finished.
    pub finished: bool,
    pub play_count: u32,
    pub server_last_update_ms: u64,
    /// When this was last brought up to date, by this computer's clock.
    pub synced_ms: u64,
}

impl Record {
    /// For an episode just copied. The caller sets the track's bookmark to
    /// `bookmark_ms` of the result (where the server says the user is).
    pub fn added(dbid: u64, episode: &Episode, play_count: u32, now_ms: u64) -> Self {
        let progress = episode.progress.unwrap_or_default();
        let position = if progress.finished {
            0
        } else {
            clamp(progress.position_ms, episode.duration_ms)
        };
        Self {
            dbid,
            item_id: episode.item_id.clone(),
            episode_id: episode.episode_id.clone(),
            title: episode.title.clone(),
            position_ms: position,
            bookmark_ms: position,
            finished: false,
            play_count,
            server_last_update_ms: progress.last_update_ms,
            synced_ms: now_ms,
        }
    }
}

/// The records, stored on the iPod so that any computer can sync it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub records: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
struct StateFile {
    version: u32,
    episodes: Vec<Record>,
}

impl State {
    /// A missing file is an empty state.
    pub fn load(path: &Path) -> Result<Self> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let unreadable = |why: String| {
            anyhow!(
                "the podcast state {} is unreadable ({why}). It is left as it is; if you move it \
                 away, what was noted is taken from the episodes on the iPod instead",
                path.display()
            )
        };
        let mut data = Vec::new();
        file.take(MAX_STATE + 1)
            .read_to_end(&mut data)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if data.len() as u64 > MAX_STATE {
            return Err(unreadable("it is far too large".into()));
        }
        let value: serde_json::Value =
            serde_json::from_slice(&data).map_err(|e| unreadable(e.to_string()))?;
        match value["version"].as_u64() {
            Some(v) if v > u64::from(STATE_VERSION) => bail!(
                "the podcast state {} was written by a newer wheelsync (version {v}): update \
                 wheelsync on this computer",
                path.display()
            ),
            Some(v) if v == u64::from(STATE_VERSION) => {}
            _ => return Err(unreadable("no known version number".into())),
        }
        let file: StateFile = serde_json::from_value(value).map_err(|e| unreadable(e.to_string()))?;
        Ok(Self { records: file.episodes })
    }

    /// Replace the file atomically. A file that `load` would refuse is not replaced.
    pub fn save(&self, path: &Path) -> Result<()> {
        Self::load(path)?;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let data = serde_json::to_vec_pretty(&StateFile {
            version: STATE_VERSION,
            episodes: self.records.clone(),
        })?;
        let failed = || format!("cannot save {}", path.display());
        let mut file = tempfile::Builder::new()
            .prefix(".wheelsync-")
            .suffix(".part")
            .tempfile_in(dir)
            .with_context(failed)?;
        file.write_all(&data).with_context(failed)?;
        file.as_file().sync_all().with_context(failed)?;
        file.persist(path).map_err(|e| e.error).with_context(failed)?;
        // The rename itself; not every file system can do this.
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Takes the place of any record for the same track.
    pub fn add(&mut self, record: Record) {
        self.remove(record.dbid);
        self.records.push(record);
    }

    pub fn remove(&mut self, dbid: u64) {
        self.records.retain(|r| r.dbid != dbid);
    }
}

fn clamp(position: u64, duration: u64) -> u64 {
    if duration > 0 {
        position.min(duration)
    } else {
        position
    }
}

#[derive(Debug, Clone)]
enum Decision {
    /// Nothing to do but to note what was seen.
    Keep(Record),
    Server(ProgressUpdate, Record),
    Ipod(u64, Record),
}

/// What one episode needs. The records inside are what to keep once it is done.
fn decide(
    record: &Record,
    ipod: &IpodEpisode,
    server: Option<&Progress>,
    duration: u64,
    now: u64,
) -> Decision {
    let at = clamp(ipod.bookmark_ms, duration);
    // A bookmark of 0 is missing data, not a wish to start over.
    let moved = at > 0 && at.abs_diff(record.bookmark_ms) > MOVED_MS;
    let ipod_finished =
        ipod.play_count > record.play_count || (moved && duration > 0 && duration - at < END_MS);
    let ipod_changed = moved || ipod_finished;

    // The record with everything the iPod and server show taken in.
    let mut seen = record.clone();
    seen.play_count = ipod.play_count;
    if at > 0 {
        seen.bookmark_ms = at;
    }
    seen.synced_ms = now;
    if let Some(server) = server {
        seen.server_last_update_ms = server.last_update_ms;
    }
    let theirs = server.map(|p| clamp(p.position_ms, duration)).filter(|&p| p > 0);

    // Finished on the server stays finished, whatever the iPod says.
    if server.is_some_and(|p| p.finished) || (server.is_none() && record.finished) {
        seen.finished = true;
        seen.position_ms = theirs.unwrap_or(record.position_ms);
        return Decision::Keep(seen);
    }
    seen.finished = false;
    let server_changed = server.is_some()
        && (record.finished || theirs.is_some_and(|p| p.abs_diff(record.position_ms) > MOVED_MS));

    if !ipod_changed && !server_changed {
        // The positions stay, so that small steps add up.
        let mut same = record.clone();
        same.play_count = seen.play_count;
        same.server_last_update_ms = seen.server_last_update_ms;
        same.synced_ms = now;
        return Decision::Keep(same);
    }
    if let Some(theirs) = theirs {
        if !ipod_finished && at > 0 && at.abs_diff(theirs) <= MOVED_MS {
            seen.position_ms = theirs;
            return Decision::Keep(seen);
        }
    }

    // When the iPod's time can be believed: not ahead of us, not before the last sync.
    let listened = ipod
        .played_at_ms
        .filter(|&t| t <= now.saturating_add(FUTURE_MS) && t >= record.synced_ms)
        .map(|t| t.min(now));
    let ipod_wins = match (ipod_changed, server_changed) {
        (true, true) => match listened {
            Some(time) => time > server.map_or(0, |p| p.last_update_ms),
            None => ipod_finished || at >= theirs.unwrap_or(0),
        },
        (ipod, _) => ipod,
    };
    if ipod_wins {
        let position = match (ipod_finished, duration) {
            (true, 0) => record.position_ms,
            (true, duration) => duration,
            (false, _) => at,
        };
        let update = ProgressUpdate {
            position_ms: position,
            duration_ms: duration,
            finished: ipod_finished,
            last_update_ms: listened.unwrap_or(now),
        };
        seen.position_ms = position;
        seen.finished = ipod_finished;
        seen.server_last_update_ms = update.last_update_ms;
        return Decision::Server(update, seen);
    }
    match theirs {
        Some(theirs) => {
            seen.position_ms = theirs;
            if at > 0 && at.abs_diff(theirs) <= MOVED_MS {
                Decision::Keep(seen)
            } else {
                seen.bookmark_ms = theirs;
                Decision::Ipod(theirs, seen)
            }
        }
        None => Decision::Keep(seen),
    }
}

/// What to do about a pending change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    UpdateServer(ProgressUpdate),
    SetBookmark { position_ms: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Side {
    /// Read the progress again and call `recheck`.
    Server,
    /// Set this bookmark on the iPod and call `confirm`.
    Ipod { position_ms: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub dbid: u64,
    pub item_id: String,
    pub episode_id: String,
    pub title: String,
    pub side: Side,
}

struct Item {
    record: Record,
    ipod: IpodEpisode,
    duration_ms: u64,
    pending: Option<Pending>,
}

enum Pending {
    Chosen { action: Action, then: Record, checked: bool },
    /// `checked` holds the update once the server has been asked again.
    Server { checked: Option<(ProgressUpdate, Record)> },
    Ipod { position_ms: u64, then: Record },
}

/// The outcome of `reconcile`: the records, and the changes still to be made.
pub struct Reconciled {
    pub(crate) bookmarks: Vec<Bookmark>,
    server: Vec<Listing>,
    items: Vec<Item>,
    dropped: Vec<Record>,
    now_ms: u64,
}

enum Found<'a> {
    Present(&'a Episode),
    Gone,
    Unknown,
}

fn find<'a>(listings: &'a [Listing], item_id: &str, episode_id: &str) -> Found<'a> {
    let episodes = listings.iter().find(|l| l.item_id == item_id).map(|l| &l.episodes);
    match episodes {
        Some(Ok(episodes)) if !episodes.is_empty() => episodes
            .iter()
            .find(|e| e.episode_id == episode_id)
            .map_or(Found::Gone, Found::Present),
        _ => Found::Unknown,
    }
}

/// Compare what the iPod and the server say with what was true at the last sync.
/// Only tracks with a record are looked at. A record whose track is no longer on the
/// iPod is dropped; that does not make its episode finished.
pub fn reconcile(records: &[Record], ipod: &[IpodEpisode], server: &[Listing], now_ms: u64) -> Reconciled {
    reconcile_with(records, ipod, server, now_ms, &[])
}

pub(crate) fn reconcile_with(records: &[Record], ipod: &[IpodEpisode], server: &[Listing],
    now_ms: u64, overrides: &[Bookmark]) -> Reconciled {
    let mut bookmarks = Vec::new();
    let mut items = Vec::new();
    let mut dropped = Vec::new();
    for record in records {
        let Some(track) = ipod.iter().find(|t| t.dbid == record.dbid) else {
            dropped.push(record.clone());
            continue;
        };
        let mut item = Item { record: record.clone(), ipod: *track, duration_ms: 0, pending: None };
        if let Found::Present(episode) = find(server, &record.item_id, &record.episode_id) {
            item.duration_ms = episode.duration_ms;
            let decision = decide(record, track, episode.progress.as_ref(), episode.duration_ms, now_ms);
            let remote = episode.progress.unwrap_or_default();
            let local = clamp(track.bookmark_ms, episode.duration_ms);
            let theirs = clamp(remote.position_ms, episode.duration_ms);
            let ended = track.play_count > record.play_count || (episode.duration_ms > 0
                && episode.duration_ms - local < END_MS && local.abs_diff(record.bookmark_ms) > MOVED_MS);
            if !ended && !remote.finished && !record.finished && local != theirs {
                let mut row = Bookmark {
                    id: record.dbid.to_string(),
                    title: format!("{} · {}", episode.podcast, record.title),
                    local, remote: (theirs > 0).then_some(theirs), timestamp: remote.last_update_ms,
                    conflict: local > 0 && theirs > 0 && local.abs_diff(theirs) > MOVED_MS
                        && local.abs_diff(record.bookmark_ms) > MOVED_MS
                        && theirs.abs_diff(record.position_ms) > MOVED_MS,
                    source: Source::Auto,
                    auto: match decision {
                        Decision::Server(..) => "Auto ↑",
                        Decision::Ipod(..) => "Auto ↓",
                        Decision::Keep(..) => "Auto",
                    },
                };
                if let Some(saved) = overrides.iter().find(|r| r.id == row.id) {
                    row.source = saved.source;
                    if saved != &row { row.source = Source::Auto; }
                }
                let source = row.source;
                bookmarks.push(row);
                let position = match source {
                    Source::Ipod => local,
                    Source::Server => theirs,
                    Source::Auto => 0,
                };
                if position > 0 {
                    let mut then = record.clone();
                    then.position_ms = position;
                    then.bookmark_ms = position;
                    then.synced_ms = now_ms;
                    then.play_count = track.play_count;
                    then.server_last_update_ms = remote.last_update_ms;
                    let action = if source == Source::Ipod {
                        then.server_last_update_ms = now_ms;
                        Action::UpdateServer(ProgressUpdate {
                            position_ms: position, duration_ms: episode.duration_ms,
                            finished: false, last_update_ms: now_ms,
                        })
                    } else { Action::SetBookmark { position_ms: position } };
                    item.pending = Some(Pending::Chosen { action, then, checked: false });
                    items.push(item);
                    continue;
                }
            }
            match decision {
                Decision::Keep(record) => item.record = record,
                Decision::Server(..) => item.pending = Some(Pending::Server { checked: None }),
                Decision::Ipod(position_ms, then) => {
                    item.pending = Some(Pending::Ipod { position_ms, then })
                }
            }
        }
        items.push(item);
    }
    Reconciled { server: server.to_vec(), items, dropped, now_ms, bookmarks }
}

impl Reconciled {
    /// Changes not confirmed yet.
    pub fn changes(&self) -> Vec<Change> {
        self.items
            .iter()
            .filter_map(|item| {
                let side = match item.pending.as_ref()? {
                    Pending::Server { .. } | Pending::Chosen { .. } => Side::Server,
                    Pending::Ipod { position_ms, .. } => Side::Ipod { position_ms: *position_ms },
                };
                Some(Change {
                    dbid: item.record.dbid,
                    item_id: item.record.item_id.clone(),
                    episode_id: item.record.episode_id.clone(),
                    title: item.record.title.clone(),
                    side,
                })
            })
            .collect()
    }

    /// Decide again with the server's progress as it is right now (`None`: it has
    /// none). If it could not be read, do not call this and do not confirm.
    /// `None` back: there is nothing to do any more.
    pub fn recheck(&mut self, dbid: u64, fresh: Option<&Progress>) -> Option<Action> {
        let now = self.now_ms;
        let item = self.items.iter_mut().find(|i| i.record.dbid == dbid)?;
        match item.pending.as_mut()? {
            Pending::Chosen { action, checked, .. } => {
                let Found::Present(episode) = find(&self.server, &item.record.item_id, &item.record.episode_id)
                    else { return None };
                *checked = episode.progress.as_ref() == fresh;
                return checked.then_some(*action);
            }
            Pending::Ipod { position_ms, .. } => {
                return Some(Action::SetBookmark { position_ms: *position_ms })
            }
            Pending::Server { .. } => {}
        }
        match decide(&item.record, &item.ipod, fresh, item.duration_ms, now) {
            Decision::Keep(record) => {
                item.record = record;
                item.pending = None;
                None
            }
            Decision::Server(update, then) => {
                item.pending = Some(Pending::Server { checked: Some((update, then)) });
                Some(Action::UpdateServer(update))
            }
            Decision::Ipod(position_ms, then) => {
                item.pending = Some(Pending::Ipod { position_ms, then });
                Some(Action::SetBookmark { position_ms })
            }
        }
    }

    /// The action for this track was carried out. Returns false if there was none, or
    /// if it is a server update that was never rechecked.
    pub fn confirm(&mut self, dbid: u64) -> bool {
        let Some(item) = self.items.iter_mut().find(|i| i.record.dbid == dbid) else {
            return false;
        };
        let then = match &item.pending {
            Some(Pending::Chosen { then, checked: true, .. }) => then,
            Some(Pending::Ipod { then, .. }) => then,
            Some(Pending::Server { checked: Some((_, then)) }) => then,
            _ => return false,
        };
        item.record = then.clone();
        item.pending = None;
        true
    }

    /// The records to save. Unconfirmed ones are as before, so that the next sync
    /// tries again.
    pub fn state(&self) -> State {
        State { records: self.items.iter().map(|i| i.record.clone()).collect() }
    }

    /// Records dropped because their track is gone from the iPod.
    pub fn dropped(&self) -> &[Record] {
        &self.dropped
    }

    /// What belongs on the iPod: the newest `per_podcast` unfinished episodes of each
    /// podcast in `only` (titles, any case; empty: all). Partly heard ones stay until
    /// finished. It goes by the listings given to `reconcile`, so those have to cover
    /// every podcast that is wanted or has a record.
    pub fn select(&self, per_podcast: u32, only: &[String]) -> Selection {
        self.select_excluding(per_podcast, only, &HashSet::new())
    }

    pub(crate) fn select_excluding(&self, per_podcast: u32, only: &[String], excluded: &HashSet<String>) -> Selection {
        let server = &self.server;
        let mut selection = Selection::default();
        let only: HashSet<String> = only.iter().map(|t| t.trim().to_lowercase()).collect();
        let finished = |episode: &Episode| {
            episode.progress.is_some_and(|p| p.finished)
                || self.items.iter().any(|i| {
                    i.record.finished
                        && i.record.item_id == episode.item_id
                        && i.record.episode_id == episode.episode_id
                })
        };

        // The wanted episodes, newest first within each podcast.
        let mut wanted: Vec<&Episode> = Vec::new();
        for listing in server {
            let Ok(episodes) = &listing.episodes else { continue };
            if excluded.contains(&listing.item_id)
                || (!only.is_empty() && !only.contains(&listing.title.trim().to_lowercase())) {
                continue;
            }
            let mut unfinished: Vec<&Episode> =
                episodes.iter().filter(|e| e.file.is_some() && !finished(e)).collect();
            unfinished.sort_by(|a, b| {
                b.published_ms.cmp(&a.published_ms).then_with(|| a.episode_id.cmp(&b.episode_id))
            });
            wanted.extend(unfinished.into_iter().take(per_podcast as usize));
        }

        let same = |e: &Episode, r: &Record| e.item_id == r.item_id && e.episode_id == r.episode_id;
        let mut present: HashSet<(&str, &str)> = HashSet::new();
        for item in &self.items {
            let record = &item.record;
            let first = present.insert((&record.item_id, &record.episode_id));
            let remove = excluded.contains(&record.item_id) || item.pending.is_none()
                && match find(server, &record.item_id, &record.episode_id) {
                    Found::Unknown => false,
                    Found::Gone => true,
                    Found::Present(episode) => {
                        let heard = episode.progress.is_some_and(|p| p.position_ms > 0)
                            || record.position_ms > 0
                            || record.bookmark_ms > 0
                            || item.ipod.bookmark_ms > 0;
                        // A second copy of an episode goes too.
                        !first
                            || finished(episode)
                            || !(heard || wanted.iter().any(|e| same(e, record)))
                    }
                };
            if remove {
                selection.to_remove.push(record.clone());
            } else {
                selection.keep.push(record.clone());
            }
        }
        selection.to_add = wanted
            .into_iter()
            .filter(|e| !present.contains(&(e.item_id.as_str(), e.episode_id.as_str())))
            .cloned()
            .collect();
        selection
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Selection {
    pub to_add: Vec<Episode>,
    /// Tracks to delete from the iPod.
    pub to_remove: Vec<Record>,
    pub keep: Vec<Record>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60_000;
    /// The last sync and the present one.
    const THEN: u64 = 1_700_000_000_000;
    const NOW: u64 = THEN + 1_000 * MIN;
    const DURATION: u64 = 60 * MIN;

    fn progress(position_ms: u64, finished: bool, last_update_ms: u64) -> Progress {
        Progress { position_ms, finished, last_update_ms }
    }

    fn episode(id: &str, published_ms: u64, progress: Option<Progress>) -> Episode {
        Episode {
            item_id: "show".into(),
            episode_id: id.into(),
            podcast: "The Show".into(),
            title: format!("title {id}"),
            published_ms,
            duration_ms: DURATION,
            size: 100,
            file: Some(AudioFile { ino: "1".into(), ..Default::default() }),
            progress,
            ..Default::default()
        }
    }

    fn listing(episodes: Vec<Episode>) -> Listing {
        Listing { item_id: "show".into(), title: "The Show".into(), episodes: Ok(episodes) }
    }

    fn record(dbid: u64, id: &str, position: u64) -> Record {
        Record {
            dbid,
            item_id: "show".into(),
            episode_id: id.into(),
            title: format!("title {id}"),
            position_ms: position,
            bookmark_ms: position,
            finished: false,
            play_count: 0,
            server_last_update_ms: THEN - MIN,
            synced_ms: THEN,
        }
    }

    fn track(dbid: u64, bookmark_ms: u64, play_count: u32, played_at_ms: Option<u64>) -> IpodEpisode {
        IpodEpisode { dbid, bookmark_ms, play_count, played_at_ms }
    }

    fn update(position_ms: u64, finished: bool, last_update_ms: u64) -> ProgressUpdate {
        ProgressUpdate { position_ms, duration_ms: DURATION, finished, last_update_ms }
    }

    #[derive(Debug, PartialEq, Clone, Copy)]
    enum Want {
        Nothing,
        /// Position, finished, time.
        Server(u64, bool, u64),
        Ipod(u64),
    }
    use Want::{Ipod, Nothing, Server};

    struct Case {
        name: &'static str,
        record: Record,
        ipod: IpodEpisode,
        server: Option<Progress>,
        want: Want,
        /// The record afterwards: position and finished.
        then: (u64, bool),
    }

    /// The iPod as it is once the change has been carried out.
    fn after_ipod(mut ipod: IpodEpisode, want: Want) -> IpodEpisode {
        if let Ipod(position) = want {
            ipod.bookmark_ms = position;
        }
        ipod
    }

    /// The server likewise.
    fn after_server(server: Option<Progress>, want: Want) -> Option<Progress> {
        match want {
            Server(position, finished, at) => Some(progress(position, finished, at)),
            _ => server,
        }
    }

    fn check(case: Case) {
        let name = case.name;
        let server = [listing(vec![episode("a", 1, case.server)])];
        let records = [case.record.clone()];
        let mut run = reconcile(&records, &[case.ipod], &server, NOW);
        let changes = run.changes();
        let got = match changes.first().map(|c| c.side) {
            None => Nothing,
            Some(Side::Ipod { position_ms }) => {
                // Not confirmed: the record must not move.
                assert_eq!(run.state().records, records, "{name}");
                assert!(run.confirm(1), "{name}");
                Ipod(position_ms)
            }
            Some(Side::Server) => {
                assert!(!run.confirm(1), "{name}: confirmed without a recheck");
                assert_eq!(run.state().records, records, "{name}");
                match run.recheck(1, case.server.as_ref()) {
                    Some(Action::UpdateServer(u)) => {
                        assert_eq!(u.duration_ms, DURATION, "{name}");
                        assert!(u.last_update_ms <= NOW, "{name}");
                        assert!(u.position_ms > 0, "{name}");
                        assert!(run.confirm(1), "{name}");
                        Server(u.position_ms, u.finished, u.last_update_ms)
                    }
                    other => panic!("{name}: {other:?}"),
                }
            }
        };
        assert_eq!(got, case.want, "{name}");
        assert!(run.changes().is_empty(), "{name}");
        let state = run.state();
        let kept = &state.records[0];
        assert_eq!((kept.position_ms, kept.finished), case.then, "{name}");
        // The next sync, right away, does nothing.
        let server = [listing(vec![episode("a", 1, after_server(case.server, got))])];
        let again = reconcile(&state.records, &[after_ipod(case.ipod, got)], &server, NOW + 1);
        assert_eq!(again.changes(), [], "{name}: second sync");
        let next = &again.state().records[0];
        assert_eq!((next.position_ms, next.finished), case.then, "{name}: second sync");
    }

    #[test]
    fn reconcile_rules() {
        let r = || record(1, "a", 10 * MIN);
        let idle = || track(1, 10 * MIN, 0, None);
        let same = Some(progress(10 * MIN, false, THEN - MIN));
        let at = |minute: u64| THEN + minute * MIN;
        let server = |position, finished, time| Some(progress(position, finished, time));
        let mut finished_record = record(1, "a", DURATION);
        finished_record.bookmark_ms = 50 * MIN;
        finished_record.finished = true;
        finished_record.play_count = 1;

        #[rustfmt::skip]
        let cases = [
            // Neither side.
            ("nothing changed", r(), idle(), same, Nothing, (10 * MIN, false)),
            ("within tolerance", r(), track(1, 10 * MIN + 2_000, 0, None), server(10 * MIN - 2_000, false, at(5)), Nothing, (10 * MIN, false)),
            ("no progress anywhere", record(1, "a", 0), track(1, 0, 0, None), None, Nothing, (0, false)),
            ("server progress deleted", r(), idle(), None, Nothing, (10 * MIN, false)),
            ("server reset to 0", r(), idle(), server(0, false, at(5)), Nothing, (10 * MIN, false)),
            ("iPod reset to 0", r(), track(1, 0, 0, Some(at(5))), same, Nothing, (10 * MIN, false)),
            // Only the iPod.
            ("iPod moved", r(), track(1, 20 * MIN, 0, Some(at(5))), same, Server(20 * MIN, false, at(5)), (20 * MIN, false)),
            ("iPod rewound", r(), track(1, 3 * MIN, 0, Some(at(5))), same, Server(3 * MIN, false, at(5)), (3 * MIN, false)),
            ("iPod first listen", record(1, "a", 0), track(1, MIN, 0, Some(at(5))), None, Server(MIN, false, at(5)), (MIN, false)),
            ("iPod finished", r(), track(1, 10 * MIN, 1, Some(at(5))), same, Server(DURATION, true, at(5)), (DURATION, true)),
            ("iPod finished, stale bookmark 0", r(), track(1, 0, 1, Some(at(5))), None, Server(DURATION, true, at(5)), (DURATION, true)),
            ("nearly at the end", r(), track(1, DURATION - 9_000, 0, Some(at(5))), same, Server(DURATION, true, at(5)), (DURATION, true)),
            ("ten seconds left is not the end", r(), track(1, DURATION - 10_000, 0, Some(at(5))), same, Server(DURATION - 10_000, false, at(5)), (DURATION - 10_000, false)),
            ("bookmark past the end", r(), track(1, DURATION + MIN, 0, Some(at(5))), same, Server(DURATION, true, at(5)), (DURATION, true)),
            ("server reset, iPod moved", r(), track(1, 20 * MIN, 0, Some(at(5))), server(0, false, at(2)), Server(20 * MIN, false, at(5)), (20 * MIN, false)),
            // Only the server.
            ("server moved", r(), idle(), server(30 * MIN, false, at(5)), Ipod(30 * MIN), (30 * MIN, false)),
            ("server rewound", r(), idle(), server(MIN, false, at(5)), Ipod(MIN), (MIN, false)),
            ("server started it", record(1, "a", 0), track(1, 0, 0, None), server(MIN, false, at(5)), Ipod(MIN), (MIN, false)),
            ("server past the end", r(), idle(), server(DURATION + MIN, false, at(5)), Ipod(DURATION), (DURATION, false)),
            ("server finished", r(), idle(), server(DURATION, true, at(5)), Nothing, (DURATION, true)),
            // Both.
            ("same on both", r(), track(1, 20 * MIN, 0, Some(at(5))), server(20 * MIN + 1_000, false, at(7)), Nothing, (20 * MIN + 1_000, false)),
            ("iPod later", r(), track(1, 20 * MIN, 0, Some(at(9))), server(30 * MIN, false, at(5)), Server(20 * MIN, false, at(9)), (20 * MIN, false)),
            ("server later", r(), track(1, 20 * MIN, 0, Some(at(5))), server(15 * MIN, false, at(9)), Ipod(15 * MIN), (15 * MIN, false)),
            ("server later than a finish", r(), track(1, 20 * MIN, 1, Some(at(5))), server(15 * MIN, false, at(9)), Ipod(15 * MIN), (15 * MIN, false)),
            ("finish later than server", r(), track(1, 20 * MIN, 1, Some(at(9))), server(15 * MIN, false, at(5)), Server(DURATION, true, at(9)), (DURATION, true)),
            ("server finished, iPod later", r(), track(1, 20 * MIN, 0, Some(at(9))), server(DURATION, true, at(5)), Nothing, (DURATION, true)),
            ("finished on both", r(), track(1, 20 * MIN, 1, Some(at(9))), server(DURATION, true, at(5)), Nothing, (DURATION, true)),
            // The iPod's clock cannot be used: further wins, finished beats unfinished.
            ("no time, iPod further", r(), track(1, 40 * MIN, 0, None), server(30 * MIN, false, at(5)), Server(40 * MIN, false, NOW), (40 * MIN, false)),
            ("no time, server further", r(), track(1, 20 * MIN, 0, None), server(30 * MIN, false, at(5)), Ipod(30 * MIN), (30 * MIN, false)),
            ("no time, finished", r(), track(1, 20 * MIN, 1, None), server(30 * MIN, false, at(5)), Server(DURATION, true, NOW), (DURATION, true)),
            ("future, iPod further", r(), track(1, 40 * MIN, 0, Some(NOW + 6 * MIN)), server(30 * MIN, false, at(5)), Server(40 * MIN, false, NOW), (40 * MIN, false)),
            ("future, server further", r(), track(1, 20 * MIN, 0, Some(NOW + 6 * MIN)), server(30 * MIN, false, at(5)), Ipod(30 * MIN), (30 * MIN, false)),
            ("before last sync, server older", r(), track(1, 20 * MIN, 0, Some(THEN - 1)), server(30 * MIN, false, THEN - 5 * MIN), Ipod(30 * MIN), (30 * MIN, false)),
            ("clock at 1970, iPod further", r(), track(1, 40 * MIN, 0, Some(0)), server(30 * MIN, false, at(5)), Server(40 * MIN, false, NOW), (40 * MIN, false)),
            ("slightly ahead is fine, sent as now", r(), track(1, 20 * MIN, 0, Some(NOW + 4 * MIN)), server(30 * MIN, false, at(5)), Server(20 * MIN, false, NOW), (20 * MIN, false)),
            ("only iPod, no time", r(), track(1, 20 * MIN, 0, None), same, Server(20 * MIN, false, NOW), (20 * MIN, false)),
            ("only iPod, clock ahead", r(), track(1, 20 * MIN, 0, Some(NOW + 60 * MIN)), same, Server(20 * MIN, false, NOW), (20 * MIN, false)),
            // A finish the server has, whatever stays behind on the iPod.
            ("finished, stale bookmark", finished_record.clone(), track(1, 50 * MIN, 1, None), server(DURATION, true, at(5)), Nothing, (DURATION, true)),
            ("finished, progress deleted", finished_record.clone(), track(1, 55 * MIN, 1, Some(at(5))), None, Nothing, (DURATION, true)),
            ("un-finished on the server", finished_record.clone(), track(1, 50 * MIN, 1, None), server(0, false, at(5)), Nothing, (DURATION, false)),
            ("restarted on the server", finished_record, track(1, 50 * MIN, 1, None), server(MIN, false, at(5)), Ipod(MIN), (MIN, false)),
        ];
        for (name, record, ipod, server, want, then) in cases {
            check(Case { name, record, ipod, server, want, then });
        }
    }

    #[test]
    fn recheck_decides_with_the_fresh_value() {
        let records = [record(1, "a", 10 * MIN)];
        let old = Some(progress(10 * MIN, false, THEN - MIN));
        let server = [listing(vec![episode("a", 1, old)])];
        let ipod = [track(1, 20 * MIN, 0, Some(THEN + 5 * MIN))];
        let run = || reconcile(&records, &ipod, &server, NOW);
        for (fresh, want, position) in [
            (old, Some(Action::UpdateServer(update(20 * MIN, false, THEN + 5 * MIN))), 10 * MIN),
            (None, Some(Action::UpdateServer(update(20 * MIN, false, THEN + 5 * MIN))), 10 * MIN),
            // Listened elsewhere meanwhile, and later than on the iPod.
            (
                Some(progress(30 * MIN, false, THEN + 9 * MIN)),
                Some(Action::SetBookmark { position_ms: 30 * MIN }),
                10 * MIN,
            ),
            (Some(progress(DURATION, true, THEN + MIN)), None, DURATION),
            (Some(progress(20 * MIN, false, THEN + MIN)), None, 20 * MIN),
        ] {
            let mut run = run();
            assert_eq!(run.recheck(1, fresh.as_ref()), want, "{fresh:?}");
            assert_eq!(run.changes().is_empty(), want.is_none(), "{fresh:?}");
            assert_eq!(run.state().records[0].position_ms, position, "{fresh:?}");
        }
        assert_eq!(run().recheck(99, None), None);
        assert!(!run().confirm(99));
    }

    #[test]
    fn unknown_gone_and_dropped() {
        let records = [record(1, "a", 10 * MIN), record(2, "b", 0), record(3, "c", 0)];
        // Track 3 is gone from the iPod; track 9 is not ours.
        let ipod = [track(1, 20 * MIN, 0, None), track(2, 0, 1, None), track(9, MIN, 1, None)];
        let unreadable = Listing { episodes: Err("boom".into()), ..listing(Vec::new()) };
        for server in [vec![], vec![listing(vec![])], vec![unreadable]] {
            let run = reconcile(&records, &ipod, &server, NOW);
            assert!(run.changes().is_empty());
            assert_eq!(run.state().records, records[..2]);
            assert_eq!(run.dropped(), &records[2..]);
            let selection = run.select(1, &[]);
            assert!(selection.to_add.is_empty() && selection.to_remove.is_empty(), "{selection:?}");
            assert_eq!(selection.keep, records[..2]);
        }
        // "b" is gone from the server although the iPod finished it.
        let run = reconcile(&records, &ipod, &[listing(vec![episode("a", 1, None)])], NOW);
        assert_eq!(run.changes().iter().map(|c| c.dbid).collect::<Vec<_>>(), [1]);
        let selection = run.select(1, &[]);
        assert_eq!(selection.to_remove, records[1..2]);
        assert!(selection.to_add.is_empty(), "{selection:?}");
    }

    #[test]
    fn a_dropped_record_is_copied_again_only_if_wanted() {
        let records = [record(1, "old", 10 * MIN), record(2, "new", DURATION - MIN)];
        let server = [listing(vec![
            episode("new", 2, Some(progress(10 * MIN, false, THEN))),
            episode("old", 1, Some(progress(10 * MIN, false, THEN))),
        ])];
        let run = reconcile(&records, &[], &server, NOW);
        assert!(run.changes().is_empty() && run.state().records.is_empty());
        let selection = run.select(1, &[]);
        assert_eq!(ids(&selection.to_add), ["new"]);
        // Not finished, and copied with the server's position.
        let added = Record::added(5, &selection.to_add[0], 0, NOW);
        assert_eq!((added.bookmark_ms, added.position_ms, added.finished), (10 * MIN, 10 * MIN, false));
    }

    fn ids(episodes: &[Episode]) -> Vec<&str> {
        episodes.iter().map(|e| e.episode_id.as_str()).collect()
    }

    fn names(records: &[Record]) -> Vec<&str> {
        records.iter().map(|r| r.episode_id.as_str()).collect()
    }

    #[test]
    fn selection_rules() {
        let heard = Some(progress(MIN, false, THEN));
        let done = Some(progress(DURATION, true, THEN));
        let mut no_file = episode("nofile", 100, None);
        no_file.file = None;
        let server = [listing(vec![
            no_file,
            episode("done", 90, done),
            episode("n1", 80, None),
            // The same date: the id decides.
            episode("n3", 70, None),
            episode("n2", 70, None),
            episode("heard-server", 60, heard),
            episode("heard-ipod", 50, None),
            episode("unstarted", 40, None),
            episode("heard-absent", 30, heard),
            episode("done-old", 20, done),
        ])];
        let mut records = vec![
            record(1, "n3", 0),
            record(2, "heard-server", MIN),
            record(3, "heard-ipod", MIN),
            record(4, "unstarted", 0),
            record(5, "done-old", 0),
        ];
        let ipod: Vec<IpodEpisode> =
            records.iter().map(|r| track(r.dbid, r.bookmark_ms, 0, None)).collect();
        let selection = reconcile(&records, &ipod, &server, NOW).select(3, &[]);
        assert_eq!(ids(&selection.to_add), ["n1", "n2"]);
        assert_eq!(names(&selection.to_remove), ["unstarted", "done-old"]);
        assert_eq!(names(&selection.keep), ["n3", "heard-server", "heard-ipod"]);

        // The filter, without regard to case. Excluded podcasts lose what was not begun.
        let run = reconcile(&records, &ipod, &server, NOW);
        assert_eq!(run.select(3, &["the SHOW".into()]), selection);
        let other = run.select(3, &["Another".into()]);
        assert!(other.to_add.is_empty());
        assert_eq!(names(&other.to_remove), ["n3", "unstarted", "done-old"]);

        // A second copy of an episode goes.
        records.push(record(6, "heard-ipod", MIN));
        let mut ipod = ipod;
        ipod.push(track(6, MIN, 0, None));
        let selection = reconcile(&records, &ipod, &server, NOW).select(3, &[]);
        assert_eq!(selection.to_remove.iter().map(|r| r.dbid).collect::<Vec<_>>(), [4, 5, 6]);
    }

    #[test]
    fn nothing_finished_leaves_before_the_server_has_it() {
        // Unstarted on the server and outside the newest one, but finished on the iPod.
        let records = [record(1, "old", 0)];
        let server = [listing(vec![episode("new", 2, None), episode("old", 1, None)])];
        let ipod = [track(1, 0, 1, Some(THEN + MIN))];
        let mut run = reconcile(&records, &ipod, &server, NOW);
        let kept = |run: &Reconciled| {
            assert!(run.select(1, &[]).to_remove.is_empty());
            assert_eq!(run.state().records, records);
        };
        kept(&run);
        assert!(!run.confirm(1));
        kept(&run);
        assert!(matches!(run.recheck(1, None), Some(Action::UpdateServer(u)) if u.finished));
        // The update failed: still there, and tried again next time.
        kept(&run);
        assert_eq!(reconcile(&run.state().records, &ipod, &server, NOW + 1).changes().len(), 1);

        assert!(run.confirm(1));
        assert_eq!(names(&run.select(1, &[]).to_remove), ["old"]);
        // Not removed yet at the next sync: no further update, still to be removed.
        let server = [listing(vec![
            episode("new", 2, None),
            episode("old", 1, Some(progress(DURATION, true, THEN + MIN))),
        ])];
        let again = reconcile(&run.state().records, &ipod, &server, NOW + 1);
        assert!(again.changes().is_empty());
        assert_eq!(names(&again.select(1, &[]).to_remove), ["old"]);
    }

    #[test]
    fn a_second_sync_adds_and_removes_nothing() {
        let done = Some(progress(DURATION, true, THEN));
        let server = [listing(vec![
            episode("a", 5, done),
            episode("b", 4, Some(progress(MIN, false, THEN))),
            episode("c", 3, None),
            episode("d", 2, None),
        ])];
        let first = reconcile(&[], &[], &server, NOW).select(2, &[]);
        assert_eq!(ids(&first.to_add), ["b", "c"]);
        let mut state = State::default();
        for (i, e) in first.to_add.iter().enumerate() {
            state.add(Record::added(i as u64 + 1, e, 0, NOW));
        }
        let ipod: Vec<IpodEpisode> =
            state.records.iter().map(|r| track(r.dbid, r.bookmark_ms, 0, None)).collect();
        let second = reconcile(&state.records, &ipod, &server, NOW + 1);
        assert!(second.changes().is_empty());
        let selection = second.select(2, &[]);
        assert!(selection.to_add.is_empty() && selection.to_remove.is_empty(), "{selection:?}");
        // Only the time of the sync has moved on.
        let synced: Vec<Record> =
            state.records.iter().map(|r| Record { synced_ms: NOW + 1, ..r.clone() }).collect();
        assert_eq!(selection.keep, synced);
    }

    #[test]
    fn state_file_round_trip_and_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iPod_Control/wheelsync/podcasts.json");
        assert_eq!(State::load(&path).unwrap(), State::default());
        let mut state = State::default();
        state.add(record(u64::MAX, "a", 1));
        state.add(record(2, "b \"é\"", 2));
        state.save(&path).unwrap();
        assert_eq!(State::load(&path).unwrap(), state);
        state.remove(2);
        state.save(&path).unwrap();
        assert_eq!(State::load(&path).unwrap(), state);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

        for (content, needle) in [
            ("", "unreadable"),
            ("{\"version\":1,\"episodes\":[", "unreadable"),
            ("[]", "unreadable"),
            ("{\"episodes\":[]}", "unreadable"),
            ("{\"version\":0,\"episodes\":[]}", "unreadable"),
            ("{\"version\":1,\"episodes\":[{}]}", "unreadable"),
            ("{\"version\":2,\"episodes\":{}}", "newer wheelsync"),
        ] {
            std::fs::write(&path, content).unwrap();
            let e = State::load(&path).unwrap_err().to_string();
            assert!(e.contains(needle), "{content}: {e}");
            let e = state.save(&path).unwrap_err().to_string();
            assert!(e.contains(needle), "{content}: {e}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
    }
}
