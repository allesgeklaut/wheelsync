//! Syncs podcast episodes from Audiobookshelf to the iPod, and listening progress both
//! ways. What to do is decided in `podcasts`; this carries it out, in this order:
//!
//! 1. If the iPod has noted plays or positions (`Play Counts`), save its database, so
//!    that they are in it before anything else happens.
//! 2. Send positions to the server (reading each again just before) and set bookmarks.
//! 3. Remove what `podcasts::Reconciled::select` allows, save the database, then the
//!    state.
//! 4. Copy new episodes, saving database and state every few.
//!
//! Stopping anywhere is safe: the database is always saved before the state, and each
//! track carries a marker (`ipod::Marker`) from which a missing or older state is
//! made good. Nothing here prints; `run` reports through its callback.
use crate::audiobookshelf::{Client, WrongLogin};
use crate::config::Audiobookshelf;
use crate::ipod::{EpisodeTrack, Ipod, Marker, NewEpisode};
use crate::model::AudioInfo;
use crate::selection::{Bookmark, Source};
use crate::podcasts::{
    self, Action, Episode, IpodEpisode, Listing, Podcast, ProgressUpdate, Reconciled, Record, Side, State,
};
use crate::sync::{self, Broken, WorkDir};
use crate::transcode;
use anyhow::{anyhow, Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// An interruption loses at most this many copied episodes.
const SAVE_EVERY: usize = 3;
/// This many failures in a row mean something is wrong beyond the individual episode.
const MAX_CONSECUTIVE: usize = 5;
const COVER_SIZE: u32 = 600;

#[derive(Debug, Clone)]
pub struct Options {
    /// Newest unfinished episodes per podcast.
    pub per_podcast: u32,
    /// Podcast titles, any case; empty: all.
    pub only: Vec<String>,
    /// Copy at most this many episodes, and remove nothing.
    pub limit: Option<usize>,
    pub artwork: bool,
}

impl Options {
    pub fn new(config: &Audiobookshelf, artwork: bool) -> Self {
        Self {
            per_podcast: config.episodes,
            only: config.podcasts.clone(),
            limit: None,
            artwork,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Sending positions to the server and setting bookmarks.
    Positions,
    Removing,
    Downloading,
    Converting,
    Copying,
    Saving,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub stage: Stage,
    /// "Podcast - Title", empty while saving.
    pub episode: String,
    /// Episodes to copy that are finished with, including failed ones.
    pub done: usize,
    pub total: usize,
    /// Server-side bytes, over all episodes to copy.
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub updated_on_server: usize,
    pub updated_on_ipod: usize,
    /// Includes `replaced`.
    pub added: usize,
    /// Damaged episodes replaced by a good copy.
    pub replaced: usize,
    pub removed: usize,
    /// Deselected episodes removed without confirming their iPod position.
    pub unsaved_positions: Vec<String>,
    /// (episode or step, error)
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

/// A position that is going to travel.
#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    pub podcast: String,
    pub title: String,
    pub position_ms: u64,
    pub finished: bool,
}

/// An episode that is on the iPod but was not put there by wheelsync.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub dbid: u64,
    pub podcast: String,
    pub title: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Deselected,
    Finished,
    /// The server no longer has the episode.
    Gone,
    /// Not begun, and no longer among the newest.
    Superseded,
    /// The same episode twice.
    Duplicate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Removal {
    pub podcast: String,
    pub title: String,
    pub why: Why,
}

/// What `run` is going to do, as far as can be told beforehand.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Preview {
    pub to_server: Vec<Position>,
    pub to_ipod: Vec<Position>,
    /// New episodes, in the order in which they are copied.
    pub to_add: Vec<Episode>,
    /// Damaged episodes to copy again.
    pub to_replace: Vec<Episode>,
    pub to_remove: Vec<Removal>,
    /// (podcast, why nothing can be said about it)
    pub unreadable: Vec<(String, String)>,
    /// Episodes wheelsync did not add. A sync leaves them alone.
    pub others: Vec<Other>,
    /// The notes on the iPod are out of date, even if nothing else is to be done.
    pub bookkeeping: bool,
}

impl Preview {
    /// Nothing for the user to agree to. With `bookkeeping`, `run` is still worth it.
    pub fn is_empty(&self) -> bool {
        self.to_server.is_empty()
            && self.to_ipod.is_empty()
            && self.to_add.is_empty()
            && self.to_replace.is_empty()
            && self.to_remove.is_empty()
    }
}

/// What `check` found out; `run` carries it out.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub(crate) bookmarks: Vec<Bookmark>,
    excluded: HashSet<String>,
    pub choices: Vec<crate::selection::Choice>,
    options: Options,
    podcasts: Vec<Podcast>,
    listings: Vec<Listing>,
    pub preview: Preview,
}

/// Read both sides and work out what a sync would do. Changes nothing anywhere. A
/// refused login is an `audiobookshelf::WrongLogin`.
pub fn check(client: &Client, ipod: &Ipod, options: &Options) -> Result<Prepared> {
    check_with(client, ipod, options, now_ms())
}

/// Carry out what `check` found. Setting `cancel` stops after the current step and keeps
/// what was done. The iPod should be the one `check` looked at. Problems with single
/// episodes, and why a sync had to stop early, are in `Report::failed`; an `Err` means
/// that the login was refused, the iPod may not be written or its podcast state cannot
/// be read.
pub fn run(
    prepared: &Prepared,
    client: &Client,
    ipod: &mut Ipod,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(Progress),
) -> Result<Report> {
    let cache = sync::cache_dir()?;
    let job = Job {
        prepared,
        server: client,
        cancel,
        prepare: &transcode::prepare_spoken,
        cache: &cache,
        now_ms: now_ms(),
    };
    job.run(ipod, on_progress)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Audiobookshelf, or a fake in tests.
trait Server {
    fn podcasts(&self) -> Result<Vec<Podcast>>;
    fn listings(&self, podcasts: &[Podcast]) -> Result<Vec<Listing>>;
    fn progress(&self, item: &str, episode: &str) -> Result<Option<podcasts::Progress>>;
    fn set_progress(&self, item: &str, episode: &str, update: &ProgressUpdate) -> Result<()>;
    fn download(&self, episode: &Episode, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()>;
    fn cover(&self, podcast: &str, size: u32, dest: &Path) -> Result<bool>;
}

/// The iPod, or a fake in tests.
trait Target {
    fn check_writable(&self) -> Result<()>;
    fn supports_artwork(&self) -> bool;
    fn episodes(&self) -> Vec<EpisodeTrack>;
    fn has_play_counts(&self) -> bool;
    fn state_path(&self) -> Result<PathBuf>;
    fn has_room_for(&self, bytes: u64) -> Result<bool>;
    fn add_episode(&mut self, episode: &NewEpisode) -> Result<u64>;
    fn set_bookmark(&mut self, dbid: u64, position_ms: u64, now_ms: u64) -> Result<()>;
    fn remove(&mut self, dbid: u64) -> Result<()>;
    fn replace(&mut self, old: u64, new: u64) -> Result<()>;
    fn save(&mut self) -> Result<()>;
}

impl Server for Client {
    fn podcasts(&self) -> Result<Vec<Podcast>> {
        Client::podcasts(self)
    }
    fn listings(&self, podcasts: &[Podcast]) -> Result<Vec<Listing>> {
        Client::listings(self, podcasts)
    }
    fn progress(&self, item: &str, episode: &str) -> Result<Option<podcasts::Progress>> {
        Client::progress(self, item, episode)
    }
    fn set_progress(&self, item: &str, episode: &str, update: &ProgressUpdate) -> Result<()> {
        Client::set_progress(self, item, episode, update)
    }
    fn download(&self, episode: &Episode, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()> {
        Client::download(self, episode, dest, on_bytes)
    }
    fn cover(&self, podcast: &str, size: u32, dest: &Path) -> Result<bool> {
        Client::cover(self, podcast, size, dest)
    }
}

impl Target for Ipod {
    fn check_writable(&self) -> Result<()> {
        Ipod::check_writable(self)
    }
    fn supports_artwork(&self) -> bool {
        Ipod::supports_artwork(self)
    }
    fn episodes(&self) -> Vec<EpisodeTrack> {
        Ipod::episodes(self)
    }
    fn has_play_counts(&self) -> bool {
        Ipod::has_play_counts(self)
    }
    fn state_path(&self) -> Result<PathBuf> {
        Ipod::podcast_state_path(self)
    }
    fn has_room_for(&self, bytes: u64) -> Result<bool> {
        Ipod::has_room_for(self, bytes)
    }
    fn add_episode(&mut self, episode: &NewEpisode) -> Result<u64> {
        Ipod::add_episode(self, episode)
    }
    fn set_bookmark(&mut self, dbid: u64, position_ms: u64, now_ms: u64) -> Result<()> {
        Ipod::set_bookmark(self, dbid, position_ms, now_ms)
    }
    fn remove(&mut self, dbid: u64) -> Result<()> {
        Ipod::remove(self, dbid)
    }
    fn replace(&mut self, old: u64, new: u64) -> Result<()> {
        Ipod::replace(self, old, new)
    }
    fn save(&mut self) -> Result<()> {
        Ipod::save(self)
    }
}

/// The records to work from: those of the state file, brought up to date from the
/// markers where the database is newer, and one for every episode of ours that the
/// file does not know.
fn records(state: &State, tracks: &[EpisodeTrack]) -> Vec<Record> {
    let by_dbid: HashMap<u64, &EpisodeTrack> = tracks.iter().map(|t| (t.dbid, t)).collect();
    let mut records = state.records.clone();
    for record in &mut records {
        let marker = by_dbid.get(&record.dbid).and_then(|t| t.marker.as_ref());
        let newer = marker.filter(|m| {
            m.written_ms > record.synced_ms
                && m.item_id == record.item_id
                && m.episode_id == record.episode_id
        });
        // The database was saved and the state was not.
        if let Some(marker) = newer {
            record.position_ms = marker.position_ms;
            record.bookmark_ms = marker.position_ms;
            record.play_count = marker.play_count;
            record.finished = false;
            record.synced_ms = marker.written_ms;
        }
    }
    let known: HashSet<u64> = records.iter().map(|r| r.dbid).collect();
    for track in tracks.iter().filter(|t| !known.contains(&t.dbid)) {
        let Some(marker) = &track.marker else { continue };
        records.push(Record {
            dbid: track.dbid,
            item_id: marker.item_id.clone(),
            episode_id: marker.episode_id.clone(),
            title: track.title.clone(),
            position_ms: marker.position_ms,
            bookmark_ms: marker.position_ms,
            finished: false,
            play_count: marker.play_count,
            server_last_update_ms: 0,
            synced_ms: marker.written_ms,
        });
    }
    records
}

fn ipod_side(tracks: &[EpisodeTrack]) -> Vec<IpodEpisode> {
    tracks
        .iter()
        .map(|t| IpodEpisode {
            dbid: t.dbid,
            play_count: t.play_count,
            bookmark_ms: t.bookmark_ms,
            played_at_ms: t.played_at_ms,
        })
        .collect()
}

/// Roughly what the episode will take on the iPod. MP3 and AAC are copied as they
/// are; the rest becomes AAC 128 kbit/s, which is 16 bytes a millisecond.
fn expected_size(episode: &Episode) -> u64 {
    let codec = episode.file.as_ref().map_or("", |f| f.codec.as_str());
    match codec {
        "mp3" | "aac" | "" => episode.size,
        _ => episode.size.max(episode.duration_ms.saturating_mul(16)),
    }
}

/// Do the two states differ in more than when they were looked at?
fn differs(old: &State, new: &State) -> bool {
    let facts = |state: &State| {
        let mut all: Vec<_> = state
            .records
            .iter()
            .map(|r| {
                (
                    r.dbid,
                    r.item_id.clone(),
                    r.episode_id.clone(),
                    r.position_ms,
                    r.bookmark_ms,
                    r.finished,
                    r.play_count,
                )
            })
            .collect();
        all.sort();
        all
    };
    facts(old) != facts(new)
}

fn find<'a>(listings: &'a [Listing], item: &str, episode: &str) -> Option<&'a Episode> {
    let listing = listings.iter().find(|l| l.item_id == item)?;
    listing
        .episodes
        .as_ref()
        .ok()?
        .iter()
        .find(|e| e.episode_id == episode)
}

fn podcast_title(listings: &[Listing], item: &str) -> String {
    listings
        .iter()
        .find(|l| l.item_id == item)
        .map_or_else(|| "Unknown Podcast".into(), |l| l.title.clone())
}

/// Every podcast's next episode before any podcast's one after that; newest first
/// within each round. `episodes` has each podcast's newest first.
fn round_robin(episodes: Vec<Episode>) -> Vec<Episode> {
    let mut taken: HashMap<String, usize> = HashMap::new();
    let mut ranked: Vec<(usize, Episode)> = episodes
        .into_iter()
        .map(|e| {
            let count = taken.entry(e.item_id.clone()).or_default();
            *count += 1;
            (*count, e)
        })
        .collect();
    ranked.sort_by(|(a, x), (b, y)| a.cmp(b).then(y.published_ms.cmp(&x.published_ms)));
    ranked.into_iter().map(|(_, e)| e).collect()
}

/// What is to be copied: (episode, the damaged track it replaces).
fn queue(
    run: &Reconciled,
    excluded: &HashSet<String>,
    listings: &[Listing],
    tracks: &[EpisodeTrack],
    options: &Options,
) -> (Vec<(Episode, Option<u64>)>, Vec<Record>) {
    let selection = run.select_excluding(options.per_podcast, &options.only, excluded);
    let damaged: HashSet<u64> = tracks.iter().filter(|t| t.damaged).map(|t| t.dbid).collect();
    let mut queue: Vec<(Episode, Option<u64>)> = selection
        .keep
        .iter()
        .filter(|r| damaged.contains(&r.dbid) && !excluded.contains(&r.item_id))
        .filter_map(|r| {
            let episode = find(listings, &r.item_id, &r.episode_id)?;
            episode.file.as_ref()?;
            Some((episode.clone(), Some(r.dbid)))
        })
        .collect();
    queue.extend(round_robin(selection.to_add).into_iter().map(|e| (e, None)));
    let mut to_remove = selection.to_remove;
    if let Some(limit) = options.limit {
        queue.truncate(limit);
        to_remove.clear();
    }
    (queue, to_remove)
}

fn check_with(server: &dyn Server, ipod: &dyn Target, options: &Options, now_ms: u64) -> Result<Prepared> {
    check_sources(server, ipod, options, now_ms, &[])
}

pub(crate) fn check_overrides(client: &Client, ipod: &Ipod, options: &Options, overrides: &[Bookmark]) -> Result<Prepared> {
    check_sources(client, ipod, options, now_ms(), overrides)
}

fn check_sources(server: &dyn Server, ipod: &dyn Target, options: &Options, now_ms: u64, overrides: &[Bookmark]) -> Result<Prepared> {
    let saved = crate::selection::Selection::load(&ipod.state_path()?)?;
    let selected = saved.podcasts;
    let mut options = options.clone();
    if selected.is_some() {
        options.only.clear();
    }
    let state = State::load(&ipod.state_path()?)?;
    let tracks = ipod.episodes();
    let records = records(&state, &tracks);

    let all = server.podcasts()?;
    // Missing from a partial catalog or an older selection file is not consent
    // to delete. Leave unlisted shows alone until the user saves their choice.
    let excluded: HashSet<_> = saved.deselected.into_iter()
        .filter(|id| selected.as_ref().is_some_and(|ids| !ids.contains(id)))
        .collect();
    let managed: HashSet<_> = records.iter().map(|r| r.item_id.as_str()).collect();
    let key = |title: &str| title.trim().to_lowercase();
    let only: HashSet<String> = options.only.iter().map(|t| key(t)).collect();
    let mut choices: Vec<_> = all.iter().map(|p| crate::selection::Choice {
        id: p.id.clone(),
        title: p.title.clone(),
        selected: selected.as_ref().map_or_else(
            || only.is_empty() || only.contains(&key(&p.title)),
            |ids| ids.contains(&p.id),
        ),
        detail: String::new(),
    }).collect();
    choices.sort_by_cached_key(|c| key(&c.title));
    // Keep listings for deselected shows until their last bookmark has synced.
    let podcasts: Vec<Podcast> = all
        .into_iter()
        .filter(|p| {
            if let Some(ids) = &selected {
                return ids.contains(&p.id) || (excluded.contains(&p.id) && managed.contains(p.id.as_str()));
            }
            only.is_empty() || only.contains(&key(&p.title)) || managed.contains(p.id.as_str())
        })
        .collect();
    let listings = server.listings(&podcasts)?;

    let mut preview = Preview {
        others: tracks
            .iter()
            .filter(|t| t.marker.is_none() && !records.iter().any(|r| r.dbid == t.dbid))
            .map(|t| Other {
                dbid: t.dbid,
                podcast: t.podcast.clone(),
                title: t.title.clone(),
                size: t.size_bytes,
            })
            .collect(),
        ..Preview::default()
    };
    for title in &options.only {
        if !podcasts.iter().any(|p| key(&p.title) == key(title)) {
            preview
                .unreadable
                .push((title.clone(), "the server has no podcast of that name".into()));
        }
    }
    for listing in &listings {
        if let Err(error) = &listing.episodes {
            preview.unreadable.push((listing.title.clone(), error.clone()));
        }
    }

    // As `run` does it, taking it that every change works out.
    let mut run = podcasts::reconcile_with(&records, &ipod_side(&tracks), &listings, now_ms, overrides);
    anyhow::ensure!(overrides.iter().all(|r| run.bookmarks.contains(r)), "Podcast progress changed. Refresh with r before syncing.");
    for change in run.changes() {
        let position = |position_ms, finished| Position {
            podcast: podcast_title(&listings, &change.item_id),
            title: change.title.clone(),
            position_ms,
            finished,
        };
        let action = match change.side {
            Side::Ipod { position_ms } => Some(Action::SetBookmark { position_ms }),
            Side::Server => {
                let fresh = find(&listings, &change.item_id, &change.episode_id).and_then(|e| e.progress);
                run.recheck(change.dbid, fresh.as_ref())
            }
        };
        match action {
            Some(Action::UpdateServer(u)) => preview.to_server.push(position(u.position_ms, u.finished)),
            Some(Action::SetBookmark { position_ms }) => preview.to_ipod.push(position(position_ms, false)),
            None => continue,
        }
        run.confirm(change.dbid);
    }

    let (queue, to_remove) = queue(&run, &excluded, &listings, &tracks, &options);
    for (episode, replaces) in queue {
        match replaces {
            Some(_) => preview.to_replace.push(episode),
            None => preview.to_add.push(episode),
        }
    }
    let after = run.state();
    for record in &to_remove {
        let episode = find(&listings, &record.item_id, &record.episode_id);
        let why = if excluded.contains(&record.item_id) {
            Why::Deselected
        } else if record.finished || episode.is_some_and(|e| e.progress.is_some_and(|p| p.finished)) {
            Why::Finished
        } else if episode.is_none() {
            Why::Gone
        } else if after.records.iter().any(|r| {
            r.dbid != record.dbid && r.item_id == record.item_id && r.episode_id == record.episode_id
        }) {
            Why::Duplicate
        } else {
            Why::Superseded
        };
        preview.to_remove.push(Removal {
            podcast: podcast_title(&listings, &record.item_id),
            title: record.title.clone(),
            why,
        });
    }
    preview.bookkeeping = differs(&state, &after);
    Ok(Prepared {
        bookmarks: run.bookmarks,
        excluded,
        choices,
        options,
        podcasts,
        listings,
        preview,
    })
}

type Prepare = dyn Fn(&Path, &Path, &AtomicBool) -> Result<(PathBuf, AudioInfo)>;

struct Job<'a> {
    prepared: &'a Prepared,
    server: &'a dyn Server,
    cancel: &'a AtomicBool,
    prepare: &'a Prepare,
    /// Where the work directory goes; only made if there is something to copy.
    cache: &'a Path,
    now_ms: u64,
}

enum Failure {
    Download(anyhow::Error),
    Convert(anyhow::Error),
    Copy(anyhow::Error),
    Cancelled,
}

struct Run<'a> {
    report: Report,
    progress: Progress,
    on_progress: &'a mut dyn FnMut(Progress),
    path: PathBuf,
    /// The state as it is on the iPod.
    saved: State,
    /// Tracks added and removed since the database was last saved.
    unsaved_adds: usize,
    unsaved_replaced: usize,
    unsaved_removals: usize,
    unsaved_bookmarks: usize,
    covers: HashMap<String, Option<PathBuf>>,
}

impl Run<'_> {
    fn emit(&mut self, stage: Stage) {
        self.progress.stage = stage;
        if stage == Stage::Saving {
            self.progress.episode.clear();
        }
        (self.on_progress)(self.progress.clone());
    }

    /// Save the database if it has changed, then the state if it has. False: that
    /// failed, it is in the report, and nothing more must be done.
    fn commit(&mut self, ipod: &mut dyn Target, state: &State) -> bool {
        let dirty = self.unsaved_adds + self.unsaved_removals + self.unsaved_bookmarks > 0;
        if dirty {
            self.emit(Stage::Saving);
            if let Err(e) = ipod.save() {
                let report = &mut self.report;
                report.added -= self.unsaved_adds;
                report.replaced -= self.unsaved_replaced;
                report.removed -= self.unsaved_removals;
                report.updated_on_ipod -= self.unsaved_bookmarks;
                report.failed.push((
                    "Saving the iPod database".into(),
                    format!(
                        "{e:#}; the last {} added episodes, {} removals and {} positions are not \
                         recorded",
                        self.unsaved_adds, self.unsaved_removals, self.unsaved_bookmarks
                    ),
                ));
                return false;
            }
            (self.unsaved_adds, self.unsaved_replaced) = (0, 0);
            (self.unsaved_removals, self.unsaved_bookmarks) = (0, 0);
        }
        if differs(&self.saved, state) {
            if let Err(e) = state.save(&self.path) {
                self.report
                    .failed
                    .push(("Saving the podcast state".into(), format!("{e:#}")));
                return false;
            }
            self.saved = state.clone();
        }
        true
    }
}

impl Job<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn run(&self, ipod: &mut dyn Target, on_progress: &mut dyn FnMut(Progress)) -> Result<Report> {
        let Prepared {
            options, listings, ..
        } = self.prepared;
        ipod.check_writable()?;
        // Before anything is written: the state must never get ahead of the database.
        if self.cancelled() {
            return Ok(Report {
                cancelled: true,
                ..Report::default()
            });
        }
        let path = ipod.state_path()?;
        let saved = State::load(&path)?;
        let tracks = ipod.episodes();
        let records = records(&saved, &tracks);
        let overrides: Vec<_> = self.prepared.bookmarks.iter().filter(|r| r.source != Source::Auto).cloned().collect();
        let mut run = podcasts::reconcile_with(&records, &ipod_side(&tracks), listings, self.now_ms, &overrides);
        anyhow::ensure!(overrides.iter().all(|r| run.bookmarks.contains(r)), "iPod progress changed. Refresh before syncing.");
        let mut st = Run {
            report: Report::default(),
            progress: Progress {
                stage: Stage::Positions,
                episode: String::new(),
                done: 0,
                total: 0,
                bytes_done: 0,
                bytes_total: 0,
            },
            on_progress,
            path,
            saved,
            unsaved_adds: 0,
            unsaved_replaced: 0,
            unsaved_removals: 0,
            unsaved_bookmarks: 0,
            covers: HashMap::new(),
        };
        for (podcast, error) in &self.prepared.preview.unreadable {
            st.report.failed.push((podcast.clone(), error.clone()));
        }

        // What the iPod noted goes into its database first, while the tracks are still
        // the ones its notes are about. Otherwise it could be lost, for example when
        // the iPod is unplugged and throws the notes away.
        let mut usable = true;
        if ipod.has_play_counts() {
            st.emit(Stage::Saving);
            if let Err(e) = ipod.save() {
                usable = false;
                st.report.failed.push((
                    "Saving the iPod database".into(),
                    format!("{e:#}; nothing on the iPod was changed, positions are still sent"),
                ));
            }
        }

        let mut sent = HashSet::new();
        let mut refused = false;
        if let Err(error) = self.positions(&mut run, ipod, usable, &mut st, &mut sent) {
            let deliberate = self.prepared.preview.to_remove.iter().any(|r| r.why == Why::Deselected);
            if !error.is::<WrongLogin>() || !usable || !deliberate {
                return Err(error);
            }
            // No more server requests. Only carry out removals already authorized.
            refused = true;
            st.report.failed.push(("Audiobookshelf login".into(), format!("{error:#}")));
        }
        if !usable {
            st.report.cancelled = self.cancelled();
            return Ok(st.report);
        }

        let (queue, to_remove) = queue(&run, &self.prepared.excluded, listings, &tracks, options);
        let pending: HashSet<_> = run.changes().into_iter().map(|c| c.dbid).collect();
        let mut warnings = Vec::new();
        let mut state = run.state();
        for record in &to_remove {
            if refused && !self.prepared.excluded.contains(&record.item_id) {
                continue;
            }
            if self.cancelled() {
                break;
            }
            st.progress.episode = format!("{} - {}", podcast_title(listings, &record.item_id), record.title);
            st.emit(Stage::Removing);
            match ipod.remove(record.dbid) {
                Ok(()) => {
                    if self.prepared.excluded.contains(&record.item_id) && !sent.contains(&record.dbid) {
                        let remote = find(listings, &record.item_id, &record.episode_id).and_then(|e| e.progress);
                        let local = tracks.iter().find(|t| t.dbid == record.dbid);
                        let unconfirmed = local.is_some_and(|t| t.bookmark_ms > 0 || t.play_count > record.play_count)
                            && !remote.is_some_and(|p| p.finished || p.position_ms > 0);
                        if pending.contains(&record.dbid) || unconfirmed {
                            warnings.push(st.progress.episode.clone());
                        }
                    }
                    state.remove(record.dbid);
                    st.report.removed += 1;
                    st.unsaved_removals += 1;
                }
                Err(e) => {
                    let name = st.progress.episode.clone();
                    st.report.failed.push((name, format!("remove: {e:#}")));
                }
            }
        }
        // Also makes room before copying.
        let committed = st.commit(ipod, &state);
        if st.unsaved_removals == 0 {
            st.report.unsaved_positions = warnings;
        }
        if committed && !refused {
            self.copy(queue, ipod, &mut state, &mut st)?;
        }
        st.report.cancelled = self.cancelled();
        Ok(st.report)
    }

    /// Send positions to the server and set bookmarks on the iPod. What fails is not
    /// confirmed. Only explicitly deselected shows can leave with pending progress.
    fn positions(
        &self,
        run: &mut Reconciled,
        ipod: &mut dyn Target,
        usable: bool,
        st: &mut Run,
        sent: &mut HashSet<u64>,
    ) -> Result<()> {
        let mut failures = 0;
        for change in run.changes() {
            if self.cancelled() {
                break;
            }
            let name = format!(
                "{} - {}",
                podcast_title(&self.prepared.listings, &change.item_id),
                change.title
            );
            st.progress.episode.clone_from(&name);
            st.emit(Stage::Positions);
            let leaving = self.prepared.excluded.contains(&change.item_id) && self.prepared.options.limit.is_none() && usable;
            let action = match change.side {
                Side::Ipod { position_ms } => Some(Action::SetBookmark { position_ms }),
                Side::Server if failures >= MAX_CONSECUTIVE => continue,
                Side::Server => match self.server.progress(&change.item_id, &change.episode_id) {
                    Ok(fresh) => {
                        let action = run.recheck(change.dbid, fresh.as_ref());
                        if action.is_none() && run.bookmarks.iter().any(|r| r.source != Source::Auto && r.id == change.dbid.to_string()) {
                            if !leaving { st.report.failed.push((name, "Progress changed; review again.".into())); }
                            continue;
                        }
                        action
                    }
                    Err(e) if e.is::<WrongLogin>() => return Err(e),
                    Err(e) => {
                        failures += 1;
                        if !leaving { st.report.failed.push((name, format!("read the position: {e:#}"))); }
                        continue;
                    }
                },
            };
            match action {
                Some(Action::UpdateServer(update)) => {
                    match self
                        .server
                        .set_progress(&change.item_id, &change.episode_id, &update)
                    {
                        Ok(()) => {
                            failures = 0;
                            run.confirm(change.dbid);
                            sent.insert(change.dbid);
                            st.report.updated_on_server += 1;
                        }
                        Err(e) if e.is::<WrongLogin>() => return Err(e),
                        Err(e) => {
                            failures += 1;
                            if !leaving { st.report.failed.push((name, format!("send the position: {e:#}"))); }
                        }
                    }
                }
                Some(Action::SetBookmark { position_ms }) if usable => {
                    match ipod.set_bookmark(change.dbid, position_ms, self.now_ms) {
                        Ok(()) => {
                            run.confirm(change.dbid);
                            st.report.updated_on_ipod += 1;
                            st.unsaved_bookmarks += 1;
                        }
                        Err(e) => st.report.failed.push((name, format!("set the position: {e:#}"))),
                    }
                }
                _ => {}
            }
        }
        if failures >= MAX_CONSECUTIVE {
            st.report.failed.push((
                "Sending positions stopped".into(),
                format!("the server failed {MAX_CONSECUTIVE} times in a row"),
            ));
        }
        Ok(())
    }

    /// Copy the queued episodes, saving every few.
    fn copy(
        &self,
        queue: Vec<(Episode, Option<u64>)>,
        ipod: &mut dyn Target,
        state: &mut State,
        st: &mut Run,
    ) -> Result<()> {
        if queue.is_empty() || self.cancelled() {
            return Ok(());
        }
        let work = match WorkDir::create(self.cache) {
            Ok(work) => work,
            Err(e) => {
                st.report
                    .failed
                    .push(("Copying episodes".into(), format!("{e:#}")));
                return Ok(());
            }
        };
        st.progress.total = queue.len();
        st.progress.bytes_total = queue.iter().map(|(e, _)| e.size).sum();
        let (mut failed_downloads, mut failed_copies) = (0, 0);
        let mut no_room: Vec<String> = Vec::new();
        let mut stopped = None;
        let mut bytes_before = 0;

        for (index, (mut episode, replaces)) in queue.into_iter().enumerate() {
            if self.cancelled() {
                break;
            }
            let name = format!("{} - {}", episode.podcast, episode.title);
            st.progress.episode.clone_from(&name);
            let size = episode.size;
            // The record this episode gets; a replacement keeps that of the old copy.
            let kept = replaces.and_then(|old| state.records.iter().find(|r| r.dbid == old).cloned());
            let result = match ipod.has_room_for(expected_size(&episode)) {
                Ok(false) => {
                    no_room.push(name.clone());
                    None
                }
                Err(e) => Some(Err(Failure::Copy(e))),
                Ok(true) => {
                    // The listing may be old by now; the bookmark should not be.
                    match self.server.progress(&episode.item_id, &episode.episode_id) {
                        Ok(fresh) => episode.progress = fresh,
                        Err(e) if e.is::<WrongLogin>() => {
                            if st.report.removed == 0 && st.report.added == 0 {
                                return Err(e);
                            }
                            // Keep the committed removal report and flush any earlier copies.
                            st.report.failed.push(("Audiobookshelf login".into(), format!("{e:#}")));
                            break;
                        }
                        Err(_) => {}
                    }
                    if kept.is_none() && episode.progress.is_some_and(|p| p.finished) {
                        None
                    } else {
                        let record = kept
                            .clone()
                            .unwrap_or_else(|| Record::added(0, &episode, 0, self.now_ms));
                        let dir = work.0.join("episode");
                        let _ = fs::remove_dir_all(&dir);
                        let result = self.transfer(&episode, record, &dir, &work.0, ipod, st, bytes_before);
                        let _ = fs::remove_dir_all(&dir);
                        Some(result)
                    }
                }
            };
            match result {
                None => {}
                Some(Ok(record)) => {
                    (failed_downloads, failed_copies) = (0, 0);
                    st.report.added += 1;
                    st.unsaved_adds += 1;
                    if let Some(old) = replaces {
                        match ipod.replace(old, record.dbid) {
                            Ok(()) => {
                                state.remove(old);
                                st.report.replaced += 1;
                                st.unsaved_replaced += 1;
                            }
                            Err(e) => st
                                .report
                                .failed
                                .push((name.clone(), format!("remove the damaged copy: {e:#}"))),
                        }
                    }
                    state.add(record);
                }
                Some(Err(Failure::Cancelled)) => break,
                Some(Err(Failure::Download(e))) => {
                    failed_downloads += 1;
                    st.report.failed.push((name, format!("download: {e:#}")));
                    if failed_downloads >= MAX_CONSECUTIVE {
                        stopped = Some(format!("{MAX_CONSECUTIVE} downloads in a row failed"));
                    }
                }
                Some(Err(Failure::Convert(e))) => st.report.failed.push((name, format!("convert: {e:#}"))),
                Some(Err(Failure::Copy(e))) => {
                    failed_copies += 1;
                    match sync::broken(&e) {
                        Some(Broken::Full) => stopped = Some("the iPod is full".into()),
                        Some(Broken::Unusable) => stopped = Some("the iPod is gone or read-only".into()),
                        None if failed_copies >= MAX_CONSECUTIVE => {
                            stopped = Some(format!("{MAX_CONSECUTIVE} copies in a row failed"))
                        }
                        None => {}
                    }
                    st.report.failed.push((name, format!("copy: {e:#}")));
                }
            }
            bytes_before += size;
            st.progress.done = index + 1;
            st.progress.bytes_done = bytes_before;
            st.emit(Stage::Copying);
            if let Some(reason) = &stopped {
                let left = st.progress.total - index - 1;
                st.report.failed.push((
                    "Sync stopped early".into(),
                    format!("{reason}; {left} episodes were not attempted"),
                ));
                break;
            }
            if st.unsaved_adds >= SAVE_EVERY && !st.commit(ipod, state) {
                return Ok(());
            }
        }
        if let Some(first) = no_room.first() {
            let count = no_room.len();
            st.report.failed.push((
                "Not enough space on the iPod".into(),
                format!(
                    "{count} episodes were not copied, the first being \"{first}\". Nothing \
                     unfinished was removed to make room: free some space, or lower \
                     audiobookshelf.episodes"
                ),
            ));
        }
        st.commit(ipod, state);
        Ok(())
    }

    /// Download, convert and copy one episode. `record` is what is to be kept about it,
    /// but for the dbid.
    #[allow(clippy::too_many_arguments)]
    fn transfer(
        &self,
        episode: &Episode,
        mut record: Record,
        dir: &Path,
        work: &Path,
        ipod: &mut dyn Target,
        st: &mut Run,
        bytes_before: u64,
    ) -> Result<Record, Failure> {
        let check = || {
            if self.cancelled() {
                Err(Failure::Cancelled)
            } else {
                Ok(())
            }
        };
        fs::create_dir(dir).map_err(|e| Failure::Download(e.into()))?;
        let extension: String = episode
            .file
            .iter()
            .flat_map(|f| f.extension.chars())
            .filter(char::is_ascii_alphanumeric)
            .collect();
        let extension = if extension.is_empty() { "bin" } else { &extension };
        let file = dir.join(format!("episode.{extension}"));
        st.emit(Stage::Downloading);
        let downloaded = self.server.download(episode, &file, &mut |bytes| {
            st.progress.bytes_done = st.progress.bytes_done.max(bytes_before + bytes.min(episode.size));
            st.emit(Stage::Downloading);
            !self.cancelled()
        });
        check()?;
        downloaded.map_err(Failure::Download)?;

        st.emit(Stage::Converting);
        let prepared = (self.prepare)(&file, dir, self.cancel);
        check()?;
        let (file, mut audio) = prepared
            .context("the episode cannot be made playable")
            .map_err(Failure::Convert)?;
        if audio.duration_ms == 0 {
            audio.duration_ms = u32::try_from(episode.duration_ms).unwrap_or(0);
        }

        let artwork = self.cover(&episode.item_id, work, ipod, st);
        check()?;

        st.emit(Stage::Copying);
        let new = NewEpisode {
            title: episode.title.clone(),
            podcast: episode.podcast.clone(),
            author: self
                .prepared
                .podcasts
                .iter()
                .find(|p| p.id == episode.item_id)
                .map(|p| p.author.clone())
                .unwrap_or_default(),
            description: episode.description.clone(),
            published_ms: episode.published_ms,
            bookmark_ms: record.bookmark_ms,
            marker: Marker {
                item_id: episode.item_id.clone(),
                episode_id: episode.episode_id.clone(),
                position_ms: record.position_ms,
                play_count: record.play_count,
                written_ms: record.synced_ms,
            },
            file,
            audio,
            artwork,
        };
        record.dbid = ipod.add_episode(&new).map_err(Failure::Copy)?;
        if record.dbid == 0 {
            return Err(Failure::Copy(anyhow!("the iPod gave the episode no id")));
        }
        Ok(record)
    }

    /// The podcast's cover, fetched once per podcast. Problems only mean no cover.
    fn cover(&self, item: &str, work: &Path, ipod: &dyn Target, st: &mut Run) -> Option<PathBuf> {
        if !self.prepared.options.artwork || !ipod.supports_artwork() {
            return None;
        }
        if let Some(known) = st.covers.get(item) {
            return known.clone();
        }
        if !self.prepared.podcasts.iter().any(|p| p.id == item && p.has_cover) {
            return None;
        }
        let base = work.join(format!("cover-{}", st.covers.len()));
        let raw = base.with_extension("img");
        let found = self.server.cover(item, COVER_SIZE, &raw).ok()?;
        let path = found.then(|| sync::image_file(&raw, &base)).flatten();
        st.covers.insert(item.to_owned(), path.clone());
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::podcasts::{AudioFile, Progress as Listened};
    use std::cell::{Cell, RefCell};

    const MIN: u64 = 60_000;
    const NOW: u64 = 1_700_000_000_000;
    const DURATION: u64 = 60 * MIN;

    #[derive(Default)]
    struct FakeServer {
        /// (podcast id, episode id, published)
        episodes: Vec<(&'static str, String, u64)>,
        progress: RefCell<HashMap<String, Listened>>,
        sent: RefCell<Vec<(String, ProgressUpdate)>>,
        /// Episode ids whose download, or progress update, fails.
        bad_downloads: Vec<String>,
        bad_updates: Vec<String>,
        /// The login is refused from this progress request on.
        refused_after: Option<usize>,
        reads: Cell<usize>,
    }

    impl FakeServer {
        /// `count` episodes for each podcast, "a0" the oldest.
        fn new(count: u64, podcasts: &[&'static str]) -> Self {
            let mut server = Self::default();
            for (p, &podcast) in podcasts.iter().enumerate() {
                for n in 0..count {
                    server
                        .episodes
                        .push((podcast, format!("{podcast}{n}"), 100 * n + p as u64 + 1));
                }
            }
            server
        }
        fn hear(&self, id: &str, position_ms: u64, finished: bool, at: u64) {
            let value = Listened {
                position_ms,
                finished,
                last_update_ms: at,
            };
            self.progress.borrow_mut().insert(id.into(), value);
        }
    }

    impl Server for FakeServer {
        fn podcasts(&self) -> Result<Vec<Podcast>> {
            let mut ids: Vec<&str> = self.episodes.iter().map(|e| e.0).collect();
            ids.dedup();
            Ok(ids
                .into_iter()
                .map(|id| Podcast {
                    id: id.into(),
                    title: id.to_uppercase(),
                    ..Default::default()
                })
                .collect())
        }
        fn listings(&self, podcasts: &[Podcast]) -> Result<Vec<Listing>> {
            Ok(podcasts
                .iter()
                .map(|p| Listing {
                    item_id: p.id.clone(),
                    title: p.title.clone(),
                    episodes: Ok(self
                        .episodes
                        .iter()
                        .filter(|e| e.0 == p.id)
                        .map(|(item, id, published)| Episode {
                            item_id: item.to_string(),
                            episode_id: id.clone(),
                            podcast: p.title.clone(),
                            title: id.clone(),
                            published_ms: *published,
                            duration_ms: DURATION,
                            size: 100,
                            file: Some(AudioFile {
                                ino: "1".into(),
                                extension: "mp3".into(),
                                ..Default::default()
                            }),
                            progress: self.progress.borrow().get(id).copied(),
                            ..Default::default()
                        })
                        .collect()),
                })
                .collect())
        }
        fn progress(&self, _: &str, episode: &str) -> Result<Option<Listened>> {
            self.reads.set(self.reads.get() + 1);
            if self.refused_after.is_some_and(|n| self.reads.get() > n) {
                return Err(WrongLogin { api_key: true }.into());
            }
            Ok(self.progress.borrow().get(episode).copied())
        }
        fn set_progress(&self, _: &str, episode: &str, update: &ProgressUpdate) -> Result<()> {
            if self.bad_updates.iter().any(|b| b == episode) {
                anyhow::bail!("status 500");
            }
            self.sent.borrow_mut().push((episode.into(), *update));
            self.hear(
                episode,
                update.position_ms,
                update.finished,
                update.last_update_ms,
            );
            Ok(())
        }
        fn download(
            &self,
            episode: &Episode,
            dest: &Path,
            on_bytes: &mut dyn FnMut(u64) -> bool,
        ) -> Result<()> {
            if self.bad_downloads.contains(&episode.episode_id) {
                anyhow::bail!("connection reset");
            }
            if !on_bytes(50) {
                anyhow::bail!("cancelled");
            }
            fs::write(dest, b"audio")?;
            Ok(())
        }
        fn cover(&self, _: &str, _: u32, _: &Path) -> Result<bool> {
            Ok(false)
        }
    }

    struct FakeIpod {
        dir: tempfile::TempDir,
        tracks: Vec<EpisodeTrack>,
        log: Vec<String>,
        next: u64,
        play_counts: bool,
        /// Room for this many episodes.
        room: usize,
        save_fails: bool,
    }

    impl FakeIpod {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                tracks: Vec::new(),
                log: Vec::new(),
                next: 0,
                play_counts: false,
                room: usize::MAX,
                save_fails: false,
            }
        }
        fn on(&mut self, id: &str) -> &mut EpisodeTrack {
            self.tracks.iter_mut().find(|t| t.title == id).unwrap()
        }
        fn titles(&self) -> Vec<String> {
            let mut titles: Vec<String> = self.tracks.iter().map(|t| t.title.clone()).collect();
            titles.sort();
            titles
        }
        fn state(&self) -> Vec<u8> {
            fs::read(self.state_path().unwrap()).unwrap_or_default()
        }
    }

    impl Target for FakeIpod {
        fn check_writable(&self) -> Result<()> {
            Ok(())
        }
        fn supports_artwork(&self) -> bool {
            true
        }
        fn episodes(&self) -> Vec<EpisodeTrack> {
            self.tracks.clone()
        }
        fn has_play_counts(&self) -> bool {
            self.play_counts
        }
        fn state_path(&self) -> Result<PathBuf> {
            Ok(self.dir.path().join("podcasts.json"))
        }
        fn has_room_for(&self, _: u64) -> Result<bool> {
            Ok(self.tracks.len() < self.room)
        }
        fn add_episode(&mut self, e: &NewEpisode) -> Result<u64> {
            assert!(e.file.exists());
            self.next += 1;
            self.log.push(format!("add {}", e.title));
            self.tracks.push(EpisodeTrack {
                dbid: self.next,
                title: e.title.clone(),
                podcast: e.podcast.clone(),
                bookmark_ms: e.bookmark_ms,
                marker: Some(e.marker.clone()),
                ..Default::default()
            });
            Ok(self.next)
        }
        fn set_bookmark(&mut self, dbid: u64, position_ms: u64, now_ms: u64) -> Result<()> {
            let track = self.tracks.iter_mut().find(|t| t.dbid == dbid).unwrap();
            track.bookmark_ms = position_ms;
            let marker = track.marker.as_mut().unwrap();
            (marker.position_ms, marker.written_ms) = (position_ms, now_ms);
            self.log
                .push(format!("bookmark {} {}", track.title, position_ms / MIN));
            Ok(())
        }
        fn remove(&mut self, dbid: u64) -> Result<()> {
            let at = self.tracks.iter().position(|t| t.dbid == dbid).unwrap();
            let track = self.tracks.remove(at);
            self.log.push(format!("remove {}", track.title));
            Ok(())
        }
        fn replace(&mut self, old: u64, new: u64) -> Result<()> {
            let at = self.tracks.iter().position(|t| t.dbid == old).unwrap();
            let track = self.tracks.remove(at);
            let copy = self.tracks.iter_mut().find(|t| t.dbid == new).unwrap();
            (copy.bookmark_ms, copy.play_count) = (track.bookmark_ms, track.play_count);
            self.log.push(format!("replace {}", track.title));
            Ok(())
        }
        fn save(&mut self) -> Result<()> {
            if self.save_fails {
                anyhow::bail!("No space left on device");
            }
            self.play_counts = false;
            self.log.push("save".into());
            Ok(())
        }
    }

    fn options() -> Options {
        Options {
            per_podcast: 2,
            only: Vec::new(),
            limit: None,
            artwork: true,
        }
    }

    fn fake_prepare(input: &Path, _: &Path, _: &AtomicBool) -> Result<(PathBuf, AudioInfo)> {
        let audio = AudioInfo {
            codec: "mp3".into(),
            ..Default::default()
        };
        Ok((input.to_path_buf(), audio))
    }

    fn sync_until(
        server: &FakeServer,
        ipod: &mut FakeIpod,
        options: &Options,
        now: u64,
        stop: &dyn Fn(&Progress) -> bool,
    ) -> Result<Report> {
        let prepared = check_with(server, ipod, options, now)?;
        let cache = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let job = Job {
            prepared: &prepared,
            server,
            cancel: &cancel,
            prepare: &fake_prepare,
            cache: cache.path(),
            now_ms: now,
        };
        let mut last = (0, 0);
        job.run(ipod, &mut |p| {
            assert!(p.done >= last.0 && p.bytes_done >= last.1 && p.bytes_done <= p.bytes_total);
            last = (p.done, p.bytes_done);
            if stop(&p) {
                cancel.store(true, Ordering::Relaxed);
            }
        })
    }

    fn sync(server: &FakeServer, ipod: &mut FakeIpod, now: u64) -> Result<Report> {
        sync_until(server, ipod, &options(), now, &|_| false)
    }

    #[test]
    fn episode_sources_can_rewind_either_side_and_reject_stale_progress() {
        let server = FakeServer::new(3, &["a"]);
        let mut ipod = FakeIpod::new();
        let mut opts = options();
        opts.per_podcast = 3;
        sync_until(&server, &mut ipod, &opts, NOW, &|_| false).unwrap();
        for (id, local, remote) in [("a0", 2, 4), ("a1", 5, 3), ("a2", 1, 3)] {
            ipod.on(id).bookmark_ms = local * MIN;
            server.hear(id, remote * MIN, false, NOW + MIN);
        }
        let now = NOW + 2 * MIN;
        let mut rows = check_with(&server, &ipod, &opts, now).unwrap().bookmarks;
        assert_eq!(rows.len(), 3);
        for row in &mut rows {
            assert!(row.conflict);
            row.cycle();
            if row.title.ends_with("a1") { row.cycle(); }
        }
        let plan = check_sources(&server, &ipod, &opts, now, &rows).unwrap();
        assert_eq!((plan.preview.to_server.len(), plan.preview.to_ipod.len()), (2, 1));
        server.hear("a2", 7 * MIN, false, now);
        assert!(check_sources(&server, &ipod, &opts, now, &rows).is_err());
        let cache = tempfile::tempdir().unwrap();
        let job = Job {
            prepared: &plan, server: &server, cancel: &AtomicBool::new(false),
            prepare: &fake_prepare, cache: cache.path(), now_ms: now,
        };
        let report = job.run(&mut ipod, &mut |_| {}).unwrap();
        assert_eq!(report.failed.len(), 1);
        assert_eq!(server.progress.borrow()["a0"].position_ms, 2 * MIN);
        assert_eq!(ipod.on("a1").bookmark_ms, 3 * MIN);
        assert_eq!(server.progress.borrow()["a2"].position_ms, 7 * MIN);
        let next = check_with(&server, &ipod, &opts, now + MIN).unwrap();
        assert_eq!(next.bookmarks.len(), 1);
        assert_eq!(next.bookmarks[0].source, Source::Auto);
    }

    #[test]
    fn legacy_missing_show_is_neither_removed_nor_automatically_reenabled() {
        let server = FakeServer::new(1, &["a", "b"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        let path = ipod.state_path().unwrap().with_file_name("selections.json");
        fs::write(path, r#"{"podcasts":["a"],"books":{}}"#).unwrap();
        ipod.on("b0").bookmark_ms = MIN;
        let plan = check_with(&server, &ipod, &options(), NOW + MIN).unwrap();
        assert!(plan.preview.to_remove.is_empty() && plan.preview.to_server.is_empty());
        assert!(plan.choices.iter().any(|c| c.id == "b" && !c.selected));
    }

    #[test]
    fn partial_catalog_preserves_both_selected_and_deselected_shows() {
        let server = FakeServer::new(1, &["a", "b", "c"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        let path = ipod.state_path().unwrap();
        let mut saved = crate::selection::Selection::default();
        let mut rows = check_with(&server, &ipod, &options(), NOW).unwrap().choices;
        rows.iter_mut().find(|r| r.id == "c").unwrap().selected = false;
        saved.update_shows(rows);
        saved.save(&path).unwrap();

        let partial = FakeServer::new(1, &["a"]);
        let mut rows = check_with(&partial, &ipod, &options(), NOW).unwrap().choices;
        rows[0].selected = false;
        saved.update_shows(rows);
        saved.save(&path).unwrap();
        assert!(saved.podcasts.unwrap().contains("b"));
        let report = sync(&partial, &mut ipod, NOW + MIN).unwrap();
        assert_eq!(report.removed, 2);
        assert_eq!(ipod.titles(), ["b0"]);
        let plan = check_with(&server, &ipod, &options(), NOW + MIN).unwrap();
        assert!(plan.preview.to_remove.is_empty() && plan.preview.to_add.is_empty());
        assert!(plan.choices.iter().all(|r| r.selected == (r.id == "b")));
    }

    #[test]
    fn login_refusal_keeps_removal_warnings_and_stops_server_work() {
        for during_positions in [true, false] {
            let mut server = FakeServer::new(1, &["a", "b"]);
            let mut ipod = FakeIpod::new();
            sync(&server, &mut ipod, NOW).unwrap();
            let mut rows = check_with(&server, &ipod, &options(), NOW).unwrap().choices;
            rows.iter_mut().find(|r| r.id == "b").unwrap().selected = false;
            let mut saved = crate::selection::Selection::default();
            saved.update_shows(rows);
            saved.save(&ipod.state_path().unwrap()).unwrap();
            server.episodes.push(("a", "a1".into(), 200));
            ipod.on("b0").bookmark_ms = if during_positions { MIN } else { 2000 };
            if during_positions {
                server.hear("a0", DURATION, true, NOW + MIN);
            }
            let reads = server.reads.get();
            server.refused_after = Some(reads);
            let report = sync(&server, &mut ipod, NOW + 2 * MIN).unwrap();
            assert_eq!(server.reads.get(), reads + 1);
            assert_eq!(report.removed, 1);
            assert_eq!(report.unsaved_positions, ["B - b0"]);
            assert_eq!(report.failed[0].0, "Audiobookshelf login");
            assert_eq!(ipod.titles(), ["a0"]);
            assert!(server.sent.borrow().is_empty());
        }
    }

    #[test]
    fn deselection_removes_episodes_even_when_progress_sync_fails() {
        let mut server = FakeServer::new(2, &["a", "b"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        let path = ipod.state_path().unwrap();
        let mut saved = crate::selection::Selection {
            podcasts: Some(["a".to_string()].into()),
            deselected: ["b".to_string()].into(),
            ..Default::default()
        };
        saved.save(&path).unwrap();
        server.hear("a1", MIN, false, NOW + MIN);
        server.hear("b1", DURATION, true, NOW + MIN);
        ipod.on("b0").bookmark_ms = 2 * MIN;
        let plan = check_with(&server, &ipod, &options(), NOW + 2 * MIN).unwrap();
        assert_eq!(plan.choices.len(), 2);
        assert!(plan.choices[0].selected && !plan.choices[1].selected);
        assert_eq!(plan.preview.to_remove.len(), 2);
        assert!(plan.preview.to_remove.iter().all(|r| r.why == Why::Deselected));
        assert_eq!(plan.preview.to_server.len(), 1);
        assert_eq!(ipod.tracks.len(), 4);
        server.bad_updates.push("b0".into());
        let report = sync(&server, &mut ipod, NOW + 2 * MIN).unwrap();
        assert_eq!(ipod.on("a1").bookmark_ms, MIN);
        assert_eq!(report.removed, 2);
        assert_eq!(report.unsaved_positions, ["B - b0"]);
        assert!(report.failed.is_empty());
        assert!(server.sent.borrow().is_empty());
        assert!(server.progress.borrow()["b1"].finished);
        assert_eq!(ipod.tracks.len(), 2);
        saved.podcasts = Some(Default::default());
        saved.deselected.insert("a".into());
        saved.save(&path).unwrap();
        server.hear("a1", DURATION, true, NOW + 3 * MIN);
        ipod.on("a0").bookmark_ms = 2 * MIN;
        let none = check_with(&server, &ipod, &options(), NOW + 4 * MIN).unwrap();
        assert_eq!(none.preview.to_remove.len(), 2);
        assert!(none.choices.iter().all(|c| !c.selected));
        let report = sync(&server, &mut ipod, NOW + 4 * MIN).unwrap();
        assert_eq!(report.removed, 2);
        assert!(report.unsaved_positions.is_empty());
        assert_eq!(server.progress.borrow()["a0"].position_ms, 2 * MIN);
        assert!(ipod.tracks.is_empty());
        assert!(check_with(&server, &ipod, &options(), NOW + 5 * MIN).unwrap().preview.is_empty());
    }

    #[test]
    fn deselection_warns_when_auto_has_no_position_to_send() {
        let server = FakeServer::new(2, &["a"]);
        server.hear("a0", 3 * MIN, false, NOW - MIN);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        server.progress.borrow_mut().remove("a0");
        ipod.on("a1").bookmark_ms = 2_000;
        crate::selection::Selection {
            podcasts: Some(Default::default()), deselected: ["a".to_string()].into(), ..Default::default()
        }.save(&ipod.state_path().unwrap()).unwrap();
        let report = sync(&server, &mut ipod, NOW + MIN).unwrap();
        assert_eq!(report.removed, 2);
        assert_eq!(report.unsaved_positions.len(), 2);
        assert!(server.sent.borrow().is_empty());
        assert!(ipod.tracks.is_empty());
    }

    #[test]
    fn newest_first_round_robin_and_a_second_sync_writes_nothing() {
        let server = FakeServer::new(3, &["a", "b"]);
        server.hear("b2", 5 * MIN, false, NOW - MIN);
        let mut ipod = FakeIpod::new();
        let preview = check_with(&server, &ipod, &options(), NOW).unwrap().preview;
        assert!(ipod.log.is_empty() && ipod.state().is_empty() && server.sent.borrow().is_empty());
        assert_eq!(
            preview
                .to_add
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["b2", "a2", "b1", "a1"]
        );

        let report = sync(&server, &mut ipod, NOW).unwrap();
        assert_eq!(
            (report.added, report.failed.len(), report.cancelled),
            (4, 0, false)
        );
        // Saved every three, and at the end.
        assert_eq!(ipod.log, ["add b2", "add a2", "add b1", "save", "add a1", "save"]);
        assert_eq!(ipod.on("b2").bookmark_ms, 5 * MIN);

        let state = ipod.state();
        ipod.log.clear();
        let prepared = check_with(&server, &ipod, &options(), NOW + MIN).unwrap();
        assert!(
            prepared.preview.is_empty() && !prepared.preview.bookkeeping,
            "{:?}",
            prepared.preview
        );
        assert_eq!(sync(&server, &mut ipod, NOW + MIN).unwrap(), Report::default());
        assert!(ipod.log.is_empty() && server.sent.borrow().is_empty());
        assert_eq!(ipod.state(), state);
    }

    #[test]
    fn a_failed_update_keeps_the_episode_and_the_rest_goes_on() {
        let mut server = FakeServer::new(3, &["a"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        ipod.on("a2").play_count = 1;
        ipod.on("a1").bookmark_ms = 7 * MIN;
        ipod.play_counts = true;
        ipod.log.clear();
        server.bad_updates = vec!["a2".into()];
        let report = sync(&server, &mut ipod, NOW + MIN).unwrap();
        assert_eq!(
            (
                report.updated_on_server,
                report.removed,
                report.added,
                report.failed.len()
            ),
            (1, 0, 0, 1)
        );
        // The notes went into the database before anything else; nothing left the iPod.
        assert_eq!(ipod.log, ["save"]);
        assert_eq!(server.sent.borrow()[0].0, "a1");

        server.bad_updates.clear();
        ipod.log.clear();
        let report = sync(&server, &mut ipod, NOW + 2 * MIN).unwrap();
        assert_eq!(
            (report.updated_on_server, report.removed, report.added),
            (1, 1, 1)
        );
        assert!(server.sent.borrow()[1].1.finished);
        assert_eq!(ipod.log, ["remove a2", "save", "add a0", "save"]);
    }

    #[test]
    fn positions_travel_to_a_full_ipod_and_nothing_unfinished_makes_room() {
        let server = FakeServer::new(2, &["a"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        let server = FakeServer {
            progress: server.progress,
            ..FakeServer::new(4, &["a"])
        };
        server.hear("a0", 3 * MIN, false, NOW + MIN);
        ipod.on("a1").bookmark_ms = 9 * MIN;
        ipod.room = 0;
        ipod.log.clear();
        let report = sync(&server, &mut ipod, NOW + 2 * MIN).unwrap();
        assert_eq!(
            (report.updated_on_server, report.updated_on_ipod, report.added),
            (1, 1, 0)
        );
        // a1 and a0 are begun, so they stay although a3 and a2 are newer.
        assert_eq!(
            (report.removed, ipod.titles()),
            (0, vec!["a0".to_string(), "a1".into()])
        );
        assert!(
            report.failed[0].1.contains("2 episodes were not copied"),
            "{:?}",
            report.failed
        );

        // Also when the database cannot be saved at all.
        ipod.save_fails = true;
        ipod.play_counts = true;
        ipod.on("a1").bookmark_ms = 20 * MIN;
        let state = ipod.state();
        server.hear("a0", 4 * MIN, false, NOW + 3 * MIN);
        let report = sync(&server, &mut ipod, NOW + 4 * MIN).unwrap();
        assert_eq!(
            (
                report.updated_on_server,
                report.updated_on_ipod,
                report.failed.len()
            ),
            (1, 0, 1)
        );
        assert_eq!(server.sent.borrow().last().unwrap().1.position_ms, 20 * MIN);
        assert_eq!(ipod.state(), state);
    }

    #[test]
    fn a_refused_login_stops_everything() {
        let mut server = FakeServer::new(3, &["a"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        ipod.on("a2").bookmark_ms = MIN;
        ipod.on("a1").bookmark_ms = MIN;
        ipod.log.clear();
        let state = ipod.state();
        server.refused_after = Some(server.reads.get());
        let error = sync(&server, &mut ipod, NOW + MIN).unwrap_err();
        assert!(error.is::<WrongLogin>());
        assert!(ipod.log.is_empty() && server.sent.borrow().is_empty());
        assert_eq!(ipod.state(), state);
    }

    #[test]
    fn limit_copies_only_that_many_and_removes_nothing() {
        let server = FakeServer::new(2, &["a"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        let server = FakeServer::new(6, &["a"]);
        server.hear("a0", DURATION, true, NOW);
        ipod.log.clear();
        let limited = Options {
            limit: Some(1),
            ..options()
        };
        let report = sync_until(&server, &mut ipod, &limited, NOW + MIN, &|_| false).unwrap();
        assert_eq!((report.added, report.removed), (1, 0));
        assert_eq!(ipod.log, ["add a5", "save"]);
    }

    #[test]
    fn cancel_keeps_what_is_done() {
        let server = FakeServer::new(2, &["a", "b"]);
        let mut ipod = FakeIpod::new();
        let report = sync_until(&server, &mut ipod, &options(), NOW, &|p| p.done >= 2).unwrap();
        assert!(report.cancelled);
        assert_eq!((report.added, ipod.log.last().unwrap().as_str()), (2, "save"));
        let report = sync(&server, &mut ipod, NOW + MIN).unwrap();
        assert_eq!((report.added, report.removed), (2, 0));
        assert_eq!(ipod.titles(), ["a0", "a1", "b0", "b1"]);
    }

    #[test]
    fn five_failed_downloads_stop_the_copying() {
        let mut server = FakeServer::new(8, &["a"]);
        server.bad_downloads = (0..8).map(|n| format!("a{n}")).collect();
        let mut ipod = FakeIpod::new();
        let many = Options {
            per_podcast: 8,
            ..options()
        };
        let report = sync_until(&server, &mut ipod, &many, NOW, &|_| false).unwrap();
        assert_eq!((report.added, report.failed.len()), (0, 6));
        assert!(
            report.failed[5].1.contains("3 episodes were not attempted"),
            "{:?}",
            report.failed
        );
    }

    #[test]
    fn a_damaged_episode_is_copied_again_with_its_progress() {
        let server = FakeServer::new(2, &["a"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        let old = ipod.on("a1").dbid;
        ipod.on("a1").damaged = true;
        ipod.on("a1").bookmark_ms = 11 * MIN;
        ipod.log.clear();
        let report = sync(&server, &mut ipod, NOW + MIN).unwrap();
        assert_eq!(
            (
                report.added,
                report.replaced,
                report.removed,
                report.updated_on_server
            ),
            (1, 1, 0, 1)
        );
        assert_eq!(ipod.log, ["add a1", "replace a1", "save"]);
        assert!(ipod.on("a1").dbid != old);
        assert_eq!(ipod.on("a1").bookmark_ms, 11 * MIN);
        ipod.log.clear();
        assert_eq!(
            sync(&server, &mut ipod, NOW + 2 * MIN).unwrap(),
            Report::default()
        );
        assert!(ipod.log.is_empty());
    }

    #[test]
    fn a_cancel_before_the_start_writes_nothing() {
        let server = FakeServer::new(2, &["a"]);
        let mut ipod = FakeIpod::new();
        sync(&server, &mut ipod, NOW).unwrap();
        ipod.on("a1").bookmark_ms = 9 * MIN;
        ipod.play_counts = true;
        ipod.log.clear();
        let state = ipod.state();
        let prepared = check_with(&server, &ipod, &options(), NOW + MIN).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(true);
        let job = Job {
            prepared: &prepared,
            server: &server,
            cancel: &cancel,
            prepare: &fake_prepare,
            cache: cache.path(),
            now_ms: NOW + MIN,
        };
        assert!(job.run(&mut ipod, &mut |_| {}).unwrap().cancelled);
        assert!(ipod.log.is_empty() && server.sent.borrow().is_empty());
        assert_eq!(ipod.state(), state);
    }

    #[test]
    fn a_newer_marker_wins_over_an_older_record() {
        let marker = |position, written| {
            Some(Marker {
                item_id: "a".into(),
                episode_id: "a1".into(),
                position_ms: position,
                play_count: 0,
                written_ms: written,
            })
        };
        let record = Record {
            dbid: 1,
            item_id: "a".into(),
            episode_id: "a1".into(),
            position_ms: 10,
            bookmark_ms: 10,
            synced_ms: 500,
            ..Default::default()
        };
        let state = State {
            records: vec![record.clone()],
        };
        let track = |marker| EpisodeTrack {
            dbid: 1,
            marker,
            ..Default::default()
        };
        assert_eq!(
            records(&state, &[track(marker(30, 500))]),
            std::slice::from_ref(&record)
        );
        assert_eq!(records(&state, &[track(None)]), std::slice::from_ref(&record));
        let newer = records(&state, &[track(marker(30, 501))]);
        assert_eq!(
            (newer[0].position_ms, newer[0].bookmark_ms, newer[0].synced_ms),
            (30, 30, 501)
        );
        let fresh = records(&State::default(), &[track(marker(30, 501))]);
        assert_eq!(
            (fresh[0].dbid, fresh[0].episode_id.as_str(), fresh[0].position_ms),
            (1, "a1", 30)
        );
    }
}
