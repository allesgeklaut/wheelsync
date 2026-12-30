//! Runs a plan: download, convert, copy, save.
use crate::config::{Lossless, SyncOptions};
use crate::ipod::Ipod;
use crate::model::{AudioInfo, PreparedTrack, ServerTrack};
use crate::plan::Plan;
use crate::subsonic::Client;
use crate::transcode;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// An interruption loses at most this many copied tracks.
const SAVE_EVERY: usize = 50;
/// The same for covers added to songs already there; saving takes seconds.
const SAVE_COVERS_EVERY: usize = 200;
/// This many failures in a row mean something is wrong beyond the individual track.
const MAX_CONSECUTIVE: usize = 5;
const COVER_SIZE: u32 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Downloading,
    Converting,
    Copying,
    /// Adding covers to songs that are already on the iPod; comes after all songs.
    Covers,
    Saving,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub stage: Stage,
    /// "Artist - Title", empty while saving.
    pub track: String,
    /// Songs finished, including failed ones.
    pub done: usize,
    pub total: usize,
    /// The same for covers added to songs already on the iPod.
    pub covers_done: usize,
    pub covers_total: usize,
    /// Server-side bytes, over all tracks to add.
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Includes `replaced`.
    pub added: usize,
    /// Damaged songs replaced by a good copy.
    pub replaced: usize,
    /// Covers added to songs that were already on the iPod.
    pub covers: usize,
    pub removed: usize,
    pub cancelled: bool,
    /// (track description, error)
    pub failed: Vec<(String, String)>,
}

/// Where tracks come from; the server, or a fake in tests.
trait Source {
    fn download(&self, track: &ServerTrack, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()>;
    fn cover_art(&self, id: &str, size: u32, dest: &Path) -> Result<bool>;
}

/// Where tracks go; the iPod, or a fake in tests.
trait Target {
    fn supports_artwork(&self) -> bool;
    fn add(&mut self, track: &PreparedTrack) -> Result<u64>;
    fn remove(&mut self, dbid: u64) -> Result<()>;
    fn replace(&mut self, old: u64, new: u64) -> Result<()>;
    fn set_cover(&mut self, dbid: u64, image: &Path) -> Result<bool>;
    fn save(&mut self) -> Result<()>;
}

impl Source for Client {
    fn download(&self, track: &ServerTrack, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()> {
        Client::download(self, track, dest, on_bytes)
    }
    fn cover_art(&self, id: &str, size: u32, dest: &Path) -> Result<bool> {
        Client::cover_art(self, id, size, dest)
    }
}

impl Target for Ipod {
    fn supports_artwork(&self) -> bool {
        Ipod::supports_artwork(self)
    }
    fn add(&mut self, track: &PreparedTrack) -> Result<u64> {
        Ipod::add(self, track)
    }
    fn remove(&mut self, dbid: u64) -> Result<()> {
        Ipod::remove(self, dbid)
    }
    fn replace(&mut self, old: u64, new: u64) -> Result<()> {
        Ipod::replace(self, old, new)
    }
    fn set_cover(&mut self, dbid: u64, image: &Path) -> Result<bool> {
        Ipod::set_cover(self, dbid, image)
    }
    fn save(&mut self) -> Result<()> {
        Ipod::save(self)
    }
}

type Prepare = dyn Fn(&Path, &Path, Lossless) -> Result<(PathBuf, AudioInfo)>;

/// Adds `plan.to_add`; with `delete`, also removes `plan.only_on_ipod`; then adds
/// `plan.missing_covers`. A damaged copy named in `plan.replace` is removed once its
/// replacement has been added, and only then.
/// Setting `cancel` stops after the current step and still saves what was copied.
///
/// With `delete`, the removal happens after adding, or earlier if the iPod fills up.
/// If the sync has to stop early, the reason is the last entry of `Report::failed`.
pub fn run(
    plan: &Plan,
    delete: bool,
    client: &Client,
    ipod: &mut Ipod,
    opts: &SyncOptions,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(Progress),
) -> Result<Report> {
    let work = WorkDir::create(&cache_dir()?)?;
    let job = Job { plan, delete, source: client, opts, cancel, prepare: &transcode::prepare, work: &work.0 };
    job.run(ipod, on_progress)
}

pub(crate) fn cache_dir() -> Result<PathBuf> {
    let absolute = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".cache")))
        .ok_or_else(|| anyhow!("neither XDG_CACHE_HOME nor HOME is set"))?;
    Ok(base.join("wheelsync"))
}

/// A private scratch directory, emptied when created and removed when dropped.
pub(crate) struct WorkDir(pub(crate) PathBuf);

impl WorkDir {
    pub(crate) fn create(cache: &Path) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let path = cache.join("work");
        let make = || -> std::io::Result<()> {
            match fs::remove_dir_all(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&path)?;
            fs::set_permissions(cache, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
        };
        make().with_context(|| format!("cannot prepare {}", path.display()))?;
        Ok(WorkDir(path))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Broken {
    Full,
    Unusable,
}

/// Does this error mean that no further track can be written to the iPod?
pub(crate) fn broken(error: &anyhow::Error) -> Option<Broken> {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::StorageFull => return Some(Broken::Full),
                ErrorKind::ReadOnlyFilesystem => return Some(Broken::Unusable),
                _ => {}
            }
        }
    }
    // Errors from libgpod only carry text.
    let text = format!("{error:#}").to_lowercase();
    let says = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if says(&["no space left", "not enough space", "disk full"]) {
        Some(Broken::Full)
    } else if says(&["read-only file system", "input/output error", "no such device", "transport endpoint"]) {
        Some(Broken::Unusable)
    } else {
        None
    }
}

struct Job<'a> {
    plan: &'a Plan,
    delete: bool,
    source: &'a dyn Source,
    opts: &'a SyncOptions,
    cancel: &'a AtomicBool,
    prepare: &'a Prepare,
    work: &'a Path,
}

enum Failure {
    Download(anyhow::Error),
    Convert(anyhow::Error),
    Copy(anyhow::Error),
    Cancelled,
}

struct State<'a> {
    report: Report,
    progress: Progress,
    on_progress: &'a mut dyn FnMut(Progress),
    /// Changes not yet saved, and how many of them are added tracks and covers.
    dirty: bool,
    unsaved_adds: usize,
    unsaved_covers: usize,
    removal_done: bool,
    covers: HashMap<String, Option<PathBuf>>,
}

impl State<'_> {
    fn emit(&mut self, stage: Stage) {
        self.progress.stage = stage;
        if stage == Stage::Saving {
            self.progress.track.clear();
        }
        (self.on_progress)(self.progress.clone());
    }

    fn save(&mut self, ipod: &mut dyn Target) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.emit(Stage::Saving);
        ipod.save().with_context(|| {
            format!(
                "saving the iPod database failed; the last {} copied tracks, {} added covers \
                 and any removals are not recorded",
                self.unsaved_adds, self.unsaved_covers
            )
        })?;
        self.dirty = false;
        self.unsaved_adds = 0;
        self.unsaved_covers = 0;
        Ok(())
    }
}

impl Job<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn run(&self, ipod: &mut dyn Target, on_progress: &mut dyn FnMut(Progress)) -> Result<Report> {
        let plan = self.plan;
        if self.delete && plan.to_add.is_empty() && plan.matched.is_empty() {
            bail!("the server returned no tracks; refusing to remove anything from the iPod");
        }
        let add_covers = self.opts.artwork && ipod.supports_artwork();
        let replaces: HashMap<&str, u64> =
            plan.replace.iter().map(|(id, dbid)| (id.as_str(), *dbid)).collect();
        let mut st = State {
            report: Report::default(),
            progress: Progress {
                stage: Stage::Downloading,
                track: String::new(),
                done: 0,
                total: plan.to_add.len(),
                covers_done: 0,
                covers_total: if add_covers { plan.missing_covers.len() } else { 0 },
                bytes_done: 0,
                bytes_total: plan.to_add.iter().map(|t| t.size_bytes).sum(),
            },
            on_progress,
            dirty: false,
            unsaved_adds: 0,
            unsaved_covers: 0,
            removal_done: !self.delete || plan.only_on_ipod.is_empty(),
            covers: HashMap::new(),
        };
        let (mut failed_downloads, mut failed_copies) = (0, 0);
        let mut stopped = None;
        let mut bytes_before = 0;

        for (index, track) in plan.to_add.iter().enumerate() {
            if self.cancelled() {
                st.report.cancelled = true;
                break;
            }
            let name = format!("{} - {}", track.artist, track.title);
            st.progress.track.clone_from(&name);
            let mut result = self.one_track(track, ipod, &mut st, bytes_before, &mut failed_downloads);
            // Make room by doing the requested removal now, then try this track once more.
            if let Err(Failure::Copy(e)) = &result {
                if broken(e) == Some(Broken::Full) && !st.removal_done {
                    self.remove(ipod, &mut st);
                    st.save(ipod)?;
                    st.progress.track.clone_from(&name);
                    result = self.one_track(track, ipod, &mut st, bytes_before, &mut failed_downloads);
                }
            }
            match result {
                Ok(new) => {
                    failed_copies = 0;
                    st.report.added += 1;
                    st.dirty = true;
                    st.unsaved_adds += 1;
                    if let Some(&old) = replaces.get(track.id.as_str()) {
                        match ipod.replace(old, new) {
                            Ok(()) => st.report.replaced += 1,
                            Err(e) => st
                                .report
                                .failed
                                .push((name, format!("remove the damaged copy: {e:#}"))),
                        }
                    }
                }
                Err(Failure::Cancelled) => {
                    st.report.cancelled = true;
                    break;
                }
                Err(Failure::Download(e)) => {
                    st.report.failed.push((name, format!("download: {e:#}")));
                    if failed_downloads >= MAX_CONSECUTIVE {
                        stopped = Some(format!("{MAX_CONSECUTIVE} downloads in a row failed"));
                    }
                }
                Err(Failure::Convert(e)) => st.report.failed.push((name, format!("convert: {e:#}"))),
                Err(Failure::Copy(e)) => {
                    failed_copies += 1;
                    match broken(&e) {
                        Some(Broken::Full) => stopped = Some("the iPod is full".into()),
                        Some(Broken::Unusable) => {
                            stopped = Some("the iPod is gone or read-only".into())
                        }
                        None if failed_copies >= MAX_CONSECUTIVE => {
                            stopped = Some(format!("{MAX_CONSECUTIVE} copies in a row failed"))
                        }
                        None => {}
                    }
                    st.report.failed.push((name, format!("copy: {e:#}")));
                }
            }
            bytes_before += track.size_bytes;
            st.progress.done = index + 1;
            st.progress.bytes_done = bytes_before;
            st.emit(Stage::Copying);
            if let Some(reason) = &stopped {
                let left = plan.to_add.len() - index - 1;
                st.report.failed.push((
                    "Sync stopped early".into(),
                    format!("{reason}; {left} tracks were not attempted"),
                ));
                break;
            }
            if st.unsaved_adds >= SAVE_EVERY {
                st.save(ipod)?;
            }
        }

        if self.cancelled() {
            st.report.cancelled = true;
        }
        if !st.removal_done && !st.report.cancelled && stopped.is_none() {
            self.remove(ipod, &mut st);
        }
        if add_covers && !st.report.cancelled && stopped.is_none() {
            self.covers(ipod, &mut st)?;
        }
        st.save(ipod)?;
        Ok(st.report)
    }

    fn remove(&self, ipod: &mut dyn Target, st: &mut State) {
        st.removal_done = true;
        for track in &self.plan.only_on_ipod {
            if self.cancelled() {
                st.report.cancelled = true;
                break;
            }
            match ipod.remove(track.dbid) {
                Ok(()) => {
                    st.report.removed += 1;
                    st.dirty = true;
                }
                Err(e) => st
                    .report
                    .failed
                    .push((format!("{} - {}", track.artist, track.title), format!("remove: {e:#}"))),
            }
        }
    }

    /// Give songs already on the iPod their missing covers, fetching each image once.
    /// Only a failed save is an error; other problems end up in the report.
    fn covers(&self, ipod: &mut dyn Target, st: &mut State) -> Result<()> {
        // By cover id, in the order in which the ids first appear.
        let mut albums: Vec<(&str, Vec<(&ServerTrack, u64)>)> = Vec::new();
        let mut position = HashMap::new();
        for (track, dbid) in &self.plan.missing_covers {
            let id = track.cover_art.as_deref().unwrap_or_default();
            let at = *position.entry(id).or_insert_with(|| {
                albums.push((id, Vec::new()));
                albums.len() - 1
            });
            albums[at].1.push((track, *dbid));
        }

        let (mut failed_downloads, mut failed_writes) = (0, 0);
        let mut stopped = None;
        'albums: for (id, songs) in albums {
            if self.cancelled() {
                st.report.cancelled = true;
                return Ok(());
            }
            let first = songs[0].0;
            let artist = first.album_artist.as_deref().unwrap_or(&first.artist);
            let name = format!("{artist} - {}", first.album);
            st.progress.track.clone_from(&name);
            st.emit(Stage::Covers);
            let image = match self.fetch_cover(id, st) {
                Ok(image) => {
                    failed_downloads = 0;
                    image
                }
                Err(e) => {
                    failed_downloads += 1;
                    st.report.failed.push((name.clone(), format!("cover: {e:#}")));
                    None
                }
            };
            // Songs for which there turns out to be nothing to do count as done.
            let mut left = songs.len();
            if let Some(image) = &image {
                for (track, dbid) in songs {
                    if self.cancelled() {
                        st.report.cancelled = true;
                        return Ok(());
                    }
                    match ipod.set_cover(dbid, image) {
                        Ok(true) => {
                            failed_writes = 0;
                            st.report.covers += 1;
                            st.dirty = true;
                            st.unsaved_covers += 1;
                        }
                        // The image cannot be decoded.
                        Ok(false) => break,
                        Err(e) => {
                            failed_writes += 1;
                            stopped = match broken(&e) {
                                Some(Broken::Full) => Some("the iPod is full".into()),
                                Some(Broken::Unusable) => Some("the iPod is gone or read-only".into()),
                                None => (failed_writes >= MAX_CONSECUTIVE)
                                    .then(|| format!("{MAX_CONSECUTIVE} covers in a row failed")),
                            };
                            let song = format!("{} - {}", track.artist, track.title);
                            st.report.failed.push((song, format!("cover: {e:#}")));
                        }
                    }
                    left -= 1;
                    st.progress.covers_done += 1;
                    st.emit(Stage::Covers);
                    if stopped.is_some() {
                        break 'albums;
                    }
                    if st.unsaved_covers >= SAVE_COVERS_EVERY {
                        st.save(ipod)?;
                        st.progress.track.clone_from(&name);
                    }
                }
                // Each id is handled once, so the file is not needed again.
                let _ = fs::remove_file(image);
            }
            if left > 0 {
                st.progress.covers_done += left;
                st.emit(Stage::Covers);
            }
            if failed_downloads >= MAX_CONSECUTIVE {
                stopped = Some(format!("{MAX_CONSECUTIVE} cover downloads in a row failed"));
                break;
            }
        }
        if let Some(reason) = stopped {
            let left = st.progress.covers_total - st.progress.covers_done;
            st.report.failed.push((
                "Sync stopped early".into(),
                format!("{reason}; {left} covers were not attempted"),
            ));
        }
        Ok(())
    }

    /// Download, convert and copy one track; its files are gone again afterwards.
    fn one_track(
        &self,
        track: &ServerTrack,
        ipod: &mut dyn Target,
        st: &mut State,
        bytes_before: u64,
        failed_downloads: &mut usize,
    ) -> Result<u64, Failure> {
        let dir = self.work.join("track");
        let _ = fs::remove_dir_all(&dir);
        let result = self.transfer(track, &dir, ipod, st, bytes_before, failed_downloads);
        let _ = fs::remove_dir_all(&dir);
        result
    }

    fn transfer(
        &self,
        track: &ServerTrack,
        dir: &Path,
        ipod: &mut dyn Target,
        st: &mut State,
        bytes_before: u64,
        failed_downloads: &mut usize,
    ) -> Result<u64, Failure> {
        let check = || if self.cancelled() { Err(Failure::Cancelled) } else { Ok(()) };

        fs::create_dir(dir).map_err(|e| Failure::Download(e.into()))?;
        let suffix: String = track.suffix.chars().filter(char::is_ascii_alphanumeric).collect();
        let file = dir.join(format!("track.{}", if suffix.is_empty() { "bin" } else { &suffix }));
        st.emit(Stage::Downloading);
        let downloaded = self.source.download(track, &file, &mut |bytes| {
            let now = bytes_before + bytes.min(track.size_bytes);
            // Never backwards, also when a track is fetched a second time.
            st.progress.bytes_done = st.progress.bytes_done.max(now);
            st.emit(Stage::Downloading);
            !self.cancelled()
        });
        check()?;
        if let Err(e) = downloaded {
            *failed_downloads += 1;
            return Err(Failure::Download(e));
        }
        *failed_downloads = 0;
        st.progress.bytes_done = st.progress.bytes_done.max(bytes_before + track.size_bytes);

        st.emit(Stage::Converting);
        let (file, audio) =
            (self.prepare)(&file, dir, self.opts.lossless).map_err(Failure::Convert)?;
        check()?;

        let artwork = self.cover(track, ipod, st);
        check()?;

        st.emit(Stage::Copying);
        let prepared = PreparedTrack { source: track.clone(), file, audio, artwork };
        ipod.add(&prepared).map_err(Failure::Copy)
    }

    /// The cover as a local JPEG or PNG, fetched once per id. Problems only mean no cover.
    fn cover(&self, track: &ServerTrack, ipod: &dyn Target, st: &mut State) -> Option<PathBuf> {
        if !self.opts.artwork || !ipod.supports_artwork() {
            return None;
        }
        self.fetch_cover(track.cover_art.as_ref()?, st).ok().flatten()
    }

    /// `Ok(None)` if the server has no usable image; errors are not remembered.
    fn fetch_cover(&self, id: &str, st: &mut State) -> Result<Option<PathBuf>> {
        if let Some(known) = st.covers.get(id) {
            return Ok(known.clone());
        }
        let base = self.work.join(format!("cover-{}", st.covers.len()));
        let raw = base.with_extension("img");
        let found = self.source.cover_art(id, COVER_SIZE, &raw)?;
        let path = found.then(|| image_file(&raw, &base)).flatten();
        st.covers.insert(id.to_owned(), path.clone());
        Ok(path)
    }
}

/// Give a downloaded image the extension matching its content, if it is JPEG or PNG.
pub(crate) fn image_file(raw: &Path, base: &Path) -> Option<PathBuf> {
    let mut magic = [0u8; 4];
    fs::File::open(raw).ok()?.read_exact(&mut magic).ok()?;
    let ext = match magic {
        [0xff, 0xd8, 0xff, _] => "jpg",
        [0x89, b'P', b'N', b'G'] => "png",
        _ => return None,
    };
    let dest = base.with_extension(ext);
    fs::rename(raw, &dest).ok()?;
    Some(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::IpodTrack;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct FakeSource {
        fail: Vec<&'static str>,
        /// Cover requests made. Ids starting with "error" fail, "none" do not
        /// exist, "text" are not images and "corrupt" cannot be decoded.
        covers: Cell<usize>,
    }
    impl Source for FakeSource {
        fn download(&self, t: &ServerTrack, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()> {
            if self.fail.contains(&t.id.as_str()) {
                on_bytes(10);
                bail!("connection reset");
            }
            for n in [40, 100] {
                if !on_bytes(n) {
                    bail!("aborted");
                }
            }
            fs::write(dest, b"audio")?;
            Ok(())
        }
        fn cover_art(&self, id: &str, _: u32, dest: &Path) -> Result<bool> {
            self.covers.set(self.covers.get() + 1);
            if id.starts_with("error") {
                bail!("timed out");
            }
            if id.starts_with("none") {
                return Ok(false);
            }
            let last = if id.starts_with("corrupt") { 0 } else { 0xe0 };
            let jpeg = [0xff, 0xd8, 0xff, last];
            fs::write(dest, if id.starts_with("text") { *b"<svg" } else { jpeg })?;
            Ok(true)
        }
    }

    #[derive(Default)]
    struct FakeIpod {
        log: RefCell<Vec<String>>,
        /// Room for this many more tracks; a removal frees one.
        room: Option<usize>,
        add_error: Option<&'static str>,
        cover_error: Option<&'static str>,
        replace_fails: bool,
        no_artwork: bool,
        save_fails: bool,
    }
    impl FakeIpod {
        fn count(&self, prefix: &str) -> usize {
            self.log.borrow().iter().filter(|l| l.starts_with(prefix)).count()
        }
    }
    impl Target for FakeIpod {
        fn supports_artwork(&self) -> bool {
            !self.no_artwork
        }
        fn add(&mut self, t: &PreparedTrack) -> Result<u64> {
            assert!(t.file.exists());
            assert!(t.artwork.as_ref().is_none_or(|a| a.exists() && a.extension().unwrap() == "jpg"));
            if let Some(e) = self.add_error {
                bail!(e);
            }
            if let Some(room) = &mut self.room {
                if *room == 0 {
                    return Err(std::io::Error::from(ErrorKind::StorageFull)).context("copying");
                }
                *room -= 1;
            }
            self.log.borrow_mut().push(format!("add {}", t.source.id));
            Ok(100 + self.count("add") as u64)
        }
        fn replace(&mut self, old: u64, new: u64) -> Result<()> {
            if self.replace_fails {
                bail!("no such track");
            }
            self.log.borrow_mut().push(format!("replace {old} {new}"));
            Ok(())
        }
        fn set_cover(&mut self, dbid: u64, image: &Path) -> Result<bool> {
            if let Some(e) = self.cover_error {
                bail!(e);
            }
            if fs::read(image)?[3] == 0 {
                return Ok(false);
            }
            self.log.borrow_mut().push(format!("cover {dbid}"));
            Ok(true)
        }
        fn remove(&mut self, dbid: u64) -> Result<()> {
            if let Some(room) = &mut self.room {
                *room += 1;
            }
            self.log.borrow_mut().push(format!("remove {dbid}"));
            Ok(())
        }
        fn save(&mut self) -> Result<()> {
            if self.save_fails {
                bail!("cannot write");
            }
            self.log.borrow_mut().push("save".into());
            Ok(())
        }
    }

    fn plan(adds: usize, removals: u64) -> Plan {
        Plan {
            replace: Vec::new(),
            missing_covers: Vec::new(),
            to_add: (0..adds)
                .map(|i| ServerTrack {
                    id: i.to_string(),
                    title: format!("t{i}"),
                    size_bytes: 100,
                    suffix: "mp3".into(),
                    cover_art: Some("album".into()),
                    ..Default::default()
                })
                .collect(),
            matched: Vec::new(),
            only_on_ipod: (0..removals).map(|i| IpodTrack { dbid: i, ..Default::default() }).collect(),
        }
    }

    fn fake_prepare(input: &Path, _: &Path, _: Lossless) -> Result<(PathBuf, AudioInfo)> {
        Ok((input.to_path_buf(), AudioInfo::default()))
    }

    struct Outcome {
        result: Result<Report>,
        progress: Vec<Progress>,
    }

    fn sync(plan: &Plan, delete: bool, source: &FakeSource, ipod: &mut FakeIpod, cancel_after: Option<usize>) -> Outcome {
        let cancel_at = |p: &Progress| cancel_after.is_some_and(|n| p.done >= n);
        sync_with(plan, delete, source, ipod, &SyncOptions::default(), &cancel_at)
    }

    fn sync_with(
        plan: &Plan,
        delete: bool,
        source: &FakeSource,
        ipod: &mut FakeIpod,
        opts: &SyncOptions,
        cancel_at: &dyn Fn(&Progress) -> bool,
    ) -> Outcome {
        let cache = tempfile::tempdir().unwrap();
        let work = WorkDir::create(&cache.path().join("wheelsync")).unwrap();
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let job = Job {
            plan,
            delete,
            source,
            opts,
            cancel: &cancel,
            prepare: &fake_prepare,
            work: &work.0,
        };
        let result = job.run(ipod, &mut |p: Progress| {
            if cancel_at(&p) {
                cancel.store(true, Ordering::Relaxed);
            }
            progress.push(p);
        });
        for w in progress.windows(2) {
            assert!(w[0].done <= w[1].done && w[0].bytes_done <= w[1].bytes_done, "{w:?}");
            assert!(w[1].bytes_done <= w[1].bytes_total);
            assert!(w[0].covers_done <= w[1].covers_done, "{w:?}");
            assert!(w[1].covers_done <= w[1].covers_total, "{w:?}");
        }
        // Only covers may remain between tracks.
        assert!(!work.0.join("track").exists());
        Outcome { result, progress }
    }

    #[test]
    fn happy_path() {
        let (source, mut ipod) = (FakeSource::default(), FakeIpod::default());
        let o = sync(&plan(3, 2), false, &source, &mut ipod, None);
        let report = o.result.unwrap();
        assert_eq!((report.added, report.removed, report.failed.len()), (3, 0, 0));
        assert_eq!(*ipod.log.borrow(), ["add 0", "add 1", "add 2", "save"]);
        assert_eq!(source.covers.get(), 1);
        let last = o.progress.last().unwrap();
        assert_eq!((last.done, last.bytes_done, last.bytes_total), (3, 300, 300));
    }

    #[test]
    fn one_bad_track() {
        let source = FakeSource { fail: vec!["2"], ..Default::default() };
        let mut ipod = FakeIpod::default();
        let o = sync(&plan(3, 0), false, &source, &mut ipod, None);
        let report = o.result.unwrap();
        assert_eq!((report.added, report.failed.len()), (2, 1));
        assert_eq!(o.progress.last().unwrap().bytes_done, 300);
    }

    #[test]
    fn five_download_failures_stop_but_save() {
        let source = FakeSource { fail: vec!["1", "2", "3", "4", "5"], ..Default::default() };
        let mut ipod = FakeIpod::default();
        let report = sync(&plan(20, 1), true, &source, &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.removed, report.failed.len()), (1, 0, 6));
        assert_eq!(*ipod.log.borrow(), ["add 0", "save"]);
    }

    #[test]
    fn cancel_saves_and_never_removes() {
        let mut ipod = FakeIpod::default();
        let o = sync(&plan(10, 2), true, &FakeSource::default(), &mut ipod, Some(2));
        let report = o.result.unwrap();
        assert!(report.cancelled);
        assert_eq!((report.added, report.removed, report.failed.len()), (2, 0, 0));
        assert_eq!(*ipod.log.borrow(), ["add 0", "add 1", "save"]);
    }

    #[test]
    fn save_interval_and_failure() {
        let mut ipod = FakeIpod::default();
        sync(&plan(120, 0), false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        let log = ipod.log.borrow();
        let saves: Vec<_> = log.iter().enumerate().filter(|(_, l)| *l == "save").map(|(i, _)| i).collect();
        assert_eq!(saves, [50, 101, 122]);

        let mut ipod = FakeIpod { save_fails: true, ..Default::default() };
        let error = sync(&plan(60, 0), false, &FakeSource::default(), &mut ipod, None).result.unwrap_err();
        assert!(error.to_string().contains("saving the iPod database failed"), "{error:#}");
        assert_eq!(ipod.count("add"), 50);
    }

    #[test]
    fn full_disk_stops_at_once() {
        let mut ipod = FakeIpod { room: Some(2), ..Default::default() };
        let report = sync(&plan(10, 3), false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.failed.len()), (2, 2));
        assert!(report.failed[1].1.contains("full"));
        assert_eq!(*ipod.log.borrow(), ["add 0", "add 1", "save"]);
    }

    #[test]
    fn full_disk_removes_first_when_asked() {
        let mut ipod = FakeIpod { room: Some(1), ..Default::default() };
        let report = sync(&plan(3, 2), true, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.removed, report.failed.len()), (3, 2, 0));
        assert_eq!(*ipod.log.borrow(), ["add 0", "remove 0", "remove 1", "save", "add 1", "add 2", "save"]);
    }

    #[test]
    fn unusable_ipod_and_repeated_copy_errors() {
        for (error, attempts) in [("Read-only file system", 1), ("odd libgpod error", 5)] {
            let mut ipod = FakeIpod { add_error: Some(error), ..Default::default() };
            let report = sync(&plan(10, 1), true, &FakeSource::default(), &mut ipod, None).result.unwrap();
            assert_eq!(report.failed.len(), attempts + 1);
            assert!(ipod.log.borrow().is_empty());
        }
    }

    #[test]
    fn delete_after_adding() {
        let mut ipod = FakeIpod::default();
        let report = sync(&plan(1, 2), true, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!(report.removed, 2);
        assert_eq!(*ipod.log.borrow(), ["add 0", "remove 0", "remove 1", "save"]);
    }

    #[test]
    fn empty_server_list_removes_nothing() {
        let mut ipod = FakeIpod::default();
        assert!(sync(&plan(0, 3), true, &FakeSource::default(), &mut ipod, None).result.is_err());
        assert!(ipod.log.borrow().is_empty());
    }

    /// Songs on the iPod without a cover: (cover id, dbid).
    fn coverless(songs: &[(&str, u64)]) -> Vec<(ServerTrack, u64)> {
        songs
            .iter()
            .map(|&(id, dbid)| {
                let track = ServerTrack {
                    title: format!("s{dbid}"),
                    artist: "Artist".into(),
                    album: id.into(),
                    cover_art: Some(id.into()),
                    ..Default::default()
                };
                (track, dbid)
            })
            .collect()
    }

    fn lacking(songs: &[(&str, u64)]) -> Plan {
        Plan { missing_covers: coverless(songs), ..Plan::default() }
    }

    fn many(albums: u64, each: u64) -> Plan {
        let ids: Vec<String> = (0..albums).map(|a| format!("al{a}")).collect();
        let songs: Vec<_> =
            (0..albums * each).map(|i| (ids[(i / each) as usize].as_str(), i)).collect();
        lacking(&songs)
    }

    #[test]
    fn damaged_copies_go_only_once_the_new_one_is_there() {
        let mut p = plan(4, 0);
        p.replace = vec![("1".into(), 71), ("2".into(), 72)];
        let source = FakeSource { fail: vec!["2"], ..Default::default() };
        let mut ipod = FakeIpod::default();
        let report = sync(&p, false, &source, &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.replaced, report.removed, report.failed.len()), (3, 1, 0, 1));
        assert_eq!(*ipod.log.borrow(), ["add 0", "add 1", "replace 71 102", "add 3", "save"]);

        // Not copied: kept.
        let mut ipod = FakeIpod { add_error: Some("odd libgpod error"), ..Default::default() };
        let report = sync(&p, false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.replaced), (0, 0));
        assert!(ipod.log.borrow().is_empty());

        let mut ipod = FakeIpod { replace_fails: true, ..Default::default() };
        let report = sync(&p, false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.replaced, report.failed.len()), (4, 0, 2));
        assert!(report.failed[0].1.contains("damaged copy"), "{:?}", report.failed);
    }

    #[test]
    fn covers_come_after_songs_and_each_image_once() {
        let mut p = plan(2, 1);
        p.missing_covers = coverless(&[("x", 1), ("y", 2), ("x", 3), ("y", 4), ("z", 5)]);
        let source = FakeSource::default();
        let mut ipod = FakeIpod::default();
        let o = sync(&p, true, &source, &mut ipod, None);
        let report = o.result.unwrap();
        assert_eq!((report.added, report.removed, report.covers, report.failed.len()), (2, 1, 5, 0));
        // One cover for the new songs' album, one for each of the three others.
        assert_eq!(source.covers.get(), 4);
        assert_eq!(
            *ipod.log.borrow(),
            ["add 0", "add 1", "remove 0", "cover 1", "cover 3", "cover 2", "cover 4", "cover 5", "save"]
        );
        let first = o.progress.iter().find(|p| p.stage == Stage::Covers).unwrap();
        assert_eq!((first.track.as_str(), first.done, first.covers_done), ("Artist - x", 2, 0));
        let last = o.progress.last().unwrap();
        assert_eq!((last.covers_done, last.covers_total), (5, 5));
        assert_eq!((last.bytes_done, last.bytes_total), (200, 200));
    }

    #[test]
    fn unusable_images_are_not_failures() {
        let p = lacking(&[("none", 1), ("text", 2), ("corrupt", 3), ("corrupt", 4), ("ok", 5)]);
        let mut ipod = FakeIpod::default();
        let o = sync(&p, false, &FakeSource::default(), &mut ipod, None);
        let report = o.result.unwrap();
        assert_eq!((report.covers, report.failed.len()), (1, 0));
        assert_eq!(o.progress.last().unwrap().covers_done, 5);
        assert_eq!(*ipod.log.borrow(), ["cover 5", "save"]);
    }

    #[test]
    fn cover_download_errors() {
        // Recorded once per image; a success in between starts the count again.
        let p = lacking(&[
            ("error1", 1), ("error1", 2), ("error2", 3), ("error3", 4), ("error4", 5),
            ("ok", 6), ("error5", 7), ("ok2", 8),
        ]);
        let mut ipod = FakeIpod::default();
        let report = sync(&p, false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!((report.covers, report.failed.len()), (2, 5));
        assert_eq!(report.failed[0], ("Artist - error1".into(), "cover: timed out".into()));

        let p = lacking(&[
            ("error1", 1), ("error2", 2), ("error3", 3), ("error4", 4), ("error5", 5),
            ("error5", 6), ("ok", 7),
        ]);
        let source = FakeSource::default();
        let mut ipod = FakeIpod::default();
        let o = sync(&p, false, &source, &mut ipod, None);
        let report = o.result.unwrap();
        assert_eq!((report.covers, report.failed.len(), source.covers.get()), (0, 6, 5));
        assert!(report.failed[5].1.contains("1 covers were not attempted"), "{:?}", report.failed);
        assert_eq!(o.progress.last().unwrap().covers_done, 6);
        assert!(ipod.log.borrow().is_empty());
    }

    #[test]
    fn cancel_during_covers_saves_and_can_be_resumed() {
        let p = many(3, 4);
        let mut ipod = FakeIpod::default();
        let opts = SyncOptions::default();
        let stop = |p: &Progress| p.covers_done >= 6;
        let report =
            sync_with(&p, false, &FakeSource::default(), &mut ipod, &opts, &stop).result.unwrap();
        assert!(report.cancelled);
        assert_eq!((report.covers, report.failed.len()), (6, 0));
        assert_eq!((ipod.count("cover"), ipod.log.borrow().last().unwrap().as_str()), (6, "save"));

        // The next plan has only what is left.
        let rest = Plan { missing_covers: p.missing_covers[6..].to_vec(), ..Plan::default() };
        let report = sync(&rest, false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert!(!report.cancelled);
        assert_eq!((report.covers, ipod.count("cover")), (6, 12));
    }

    #[test]
    fn cancel_during_songs_skips_covers() {
        let mut p = plan(3, 0);
        p.missing_covers = coverless(&[("x", 1)]);
        let mut ipod = FakeIpod::default();
        let report = sync(&p, false, &FakeSource::default(), &mut ipod, Some(3)).result.unwrap();
        assert!(report.cancelled);
        assert_eq!((report.added, report.covers), (3, 0));
    }

    #[test]
    fn covers_are_saved_every_200() {
        let mut ipod = FakeIpod::default();
        sync(&many(45, 10), false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        let log = ipod.log.borrow();
        let saves: Vec<_> = log.iter().enumerate().filter(|(_, l)| *l == "save").map(|(i, _)| i).collect();
        assert_eq!(saves, [200, 401, 452]);

        let mut ipod = FakeIpod { save_fails: true, ..Default::default() };
        let error = sync(&many(30, 10), false, &FakeSource::default(), &mut ipod, None)
            .result
            .unwrap_err();
        assert!(format!("{error:#}").contains("200 added covers"), "{error:#}");
        assert_eq!(ipod.count("cover"), 200);
    }

    #[test]
    fn no_covers_without_artwork() {
        let p = many(2, 2);
        let off = SyncOptions { artwork: false, ..Default::default() };
        for (opts, no_artwork) in [(off, false), (SyncOptions::default(), true)] {
            let source = FakeSource::default();
            let mut ipod = FakeIpod { no_artwork, ..Default::default() };
            let o = sync_with(&p, false, &source, &mut ipod, &opts, &|_| false);
            assert_eq!(o.result.unwrap().covers, 0);
            assert!(o.progress.iter().all(|p| p.covers_total == 0));
            assert_eq!(source.covers.get(), 0);
            assert!(ipod.log.borrow().is_empty());
        }
    }

    #[test]
    fn ipod_errors_stop_before_or_during_covers() {
        // The songs stop early: no covers at all.
        let mut p = plan(3, 0);
        p.missing_covers = coverless(&[("x", 1)]);
        let mut ipod = FakeIpod { room: Some(1), ..Default::default() };
        let report = sync(&p, false, &FakeSource::default(), &mut ipod, None).result.unwrap();
        assert_eq!((report.added, report.covers, report.failed.len()), (1, 0, 2));
        assert_eq!(ipod.count("cover"), 0);

        for (error, attempts) in [
            ("not enough space left on the iPod", 1),
            ("Read-only file system", 1),
            ("odd libgpod error", 5),
        ] {
            let mut ipod = FakeIpod { cover_error: Some(error), ..Default::default() };
            let o = sync(&many(3, 4), false, &FakeSource::default(), &mut ipod, None);
            let report = o.result.unwrap();
            assert_eq!(report.failed.len(), attempts + 1, "{error}");
            assert_eq!(report.failed[attempts].0, "Sync stopped early");
            let left = format!("{} covers were not attempted", 12 - attempts);
            assert!(report.failed[attempts].1.contains(&left), "{:?}", report.failed);
        }
    }

    #[test]
    fn work_dir_is_private_and_cleaned() {
        use std::os::unix::fs::PermissionsExt;
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("wheelsync");
        fs::create_dir_all(root.join("work")).unwrap();
        fs::write(root.join("work/leftover"), "x").unwrap();
        let work = WorkDir::create(&root).unwrap();
        let path = work.0.clone();
        assert!(!path.join("leftover").exists());
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o700);
        drop(work);
        assert!(!path.exists());
    }
}
