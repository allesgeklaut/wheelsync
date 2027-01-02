//! Access to the iPod's song database through libgpod (see csrc/shim.c).
use crate::model::{AudioInfo, IpodTrack, PreparedTrack};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Write;
use std::os::raw::c_char;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};

const BACKUP_NAME: &str = "iTunesDB.wheelsync-backup";
/// Kept free for the database, which is written after the music.
const RESERVED_SPACE: u64 = 16 * 1024 * 1024;
/// Also written by `save`: a 100x100 and a 200x200 16-bit thumbnail per track.
/// libgpod does not share them between the songs of an album.
const ARTWORK_SPACE: u64 = 100 * 100 * 2 + 200 * 200 * 2;
/// Starts both marker strings of the episodes wheelsync added.
const MARKER: &str = "wheelsync:";

/// What an episode's track carries, so that it is recognised without the state file
/// (podcasts.json), and so that the file being behind the database does no harm. It is
/// saved together with the database, in the track's podcast URL and RSS URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub item_id: String,
    pub episode_id: String,
    /// The bookmark wheelsync last wrote, which was the position on the server then.
    pub position_ms: u64,
    /// The track's play count then.
    pub play_count: u32,
    /// When that was, by this computer's clock.
    pub written_ms: u64,
}

impl Marker {
    fn url(&self) -> String {
        format!("{MARKER}{}/{}", self.item_id, self.episode_id)
    }

    fn rss(&self) -> String {
        format!(
            "{MARKER}{}/{}/{}",
            self.position_ms, self.play_count, self.written_ms
        )
    }

    /// `None` for anything wheelsync did not write. If only the second part is
    /// unreadable, the values are zero.
    fn parse(url: &str, rss: &str) -> Option<Self> {
        let (item, episode) = url.strip_prefix(MARKER)?.split_once('/')?;
        if item.is_empty() || episode.is_empty() || episode.contains('/') {
            return None;
        }
        let values = || {
            let mut parts = rss.strip_prefix(MARKER)?.split('/');
            let position = parts.next()?.parse().ok()?;
            let plays = parts.next()?.parse().ok()?;
            let written = parts.next()?.parse().ok()?;
            Some((position, plays, written))
        };
        let (position_ms, play_count, written_ms) = values().unwrap_or_default();
        Some(Marker {
            item_id: item.into(),
            episode_id: episode.into(),
            position_ms,
            play_count,
            written_ms,
        })
    }
}

/// A podcast episode to copy onto the iPod.
#[derive(Debug, Clone)]
pub struct NewEpisode {
    pub title: String,
    /// Title of the podcast; the Podcasts menu groups by it.
    pub podcast: String,
    pub author: String,
    pub description: String,
    /// Unix milliseconds, 0 if unknown.
    pub published_ms: u64,
    /// Where to resume.
    pub bookmark_ms: u64,
    pub marker: Marker,
    /// A local file the iPod can play.
    pub file: PathBuf,
    pub audio: AudioInfo,
    /// Local JPEG or PNG.
    pub artwork: Option<PathBuf>,
}

/// A podcast episode on the iPod.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EpisodeTrack {
    pub dbid: u64,
    pub size_bytes: u64,
    pub title: String,
    pub podcast: String,
    /// Cumulative, with what the iPod's `Play Counts` file added.
    pub play_count: u32,
    pub bookmark_ms: u64,
    /// Unix milliseconds by the iPod's clock and time zone.
    pub played_at_ms: Option<u64>,
    /// The audio file is missing or shorter than the database says.
    pub damaged: bool,
    /// `None`: wheelsync did not add it.
    pub marker: Option<Marker>,
}

/// What `add` and `add_episode` check before copying a file.
struct Checked {
    filetype: &'static str,
    /// For the name on the iPod; fits the codec.
    extension: String,
    artwork_space: u64,
}

/// An open iPod database. Nothing on disk changes until `add`, `remove` or `save`.
pub struct Ipod {
    handle: NonNull<ffi::Handle>,
    mount: PathBuf,
    /// Why the database must not be changed, if it must not.
    read_only: Option<String>,
    backed_up: bool,
    /// Files of removed tracks, deleted after the next successful `save`.
    pending_delete: Vec<PathBuf>,
    /// Files no saved database refers to yet; deleted if we are dropped unsaved.
    unsaved: Vec<PathBuf>,
    /// Space the next `save` needs for new covers.
    artwork_pending: u64,
    /// Songs whose audio file is missing or cut short. Checked once, at `open`.
    damaged: HashSet<u64>,
}

impl Ipod {
    /// `model` is the config value, used only if the iPod does not identify itself.
    pub fn open(mount: &Path, model: Option<&str>) -> Result<Self> {
        let second = match model {
            None => None,
            Some("video-5g") => Some(false),
            Some("video-5.5g") => Some(true),
            Some(other) => bail!(
                "unknown ipod.model \"{other}\"; accepted values are \"video-5g\" and \"video-5.5g\""
            ),
        };
        let mount = fs::canonicalize(mount)
            .with_context(|| format!("cannot open the iPod at {}", mount.display()))?;
        let c_mount = c_path(&mount)?;
        // SAFETY (all blocks below): arguments are valid NUL-terminated strings
        // that outlive the call, and returned pointers are checked.
        let database = take_path(unsafe { ffi::ws_itunesdb_path(c_mount.as_ptr()) });
        let Some(database) = database.filter(|p| p.is_file()) else {
            bail!(
                "{} has no iPod_Control/iTunes/iTunesDB; is this an iPod that has been set up?",
                mount.display()
            );
        };

        check_readable(&database)?;
        for name in ["Play Counts", "iTunesPrefs"] {
            check_readable(&database.with_file_name(name))?;
        }
        if let Some(dir) = take_path(unsafe { ffi::ws_artwork_dir(c_mount.as_ptr()) }) {
            check_readable(&dir.join("ArtworkDB"))?;
        }

        let detected = unsafe { ffi::ws_detect(c_mount.as_ptr()) };
        let model_number = match second {
            Some(second) if detected == ffi::UNKNOWN => Some(
                take_string(unsafe { ffi::ws_video_model_number(second.into()) })
                    .context("libgpod does not know the video iPod")?,
            ),
            _ => None,
        };
        // libgpod only reads cover art if it knows the model while parsing, and
        // saving without having read it would delete it. So parse through a
        // temporary directory that has a SysInfo naming the model.
        let shadow = match &model_number {
            Some(number) => Some(shadow_mount(&c_mount, number)?),
            None => None,
        };
        let parse_mount = match &shadow {
            Some(dir) => c_path(dir.path())?,
            None => c_mount.clone(),
        };
        let c_number = model_number.as_deref().map(c_string);
        let mut err = ptr::null_mut();
        let handle = unsafe {
            ffi::ws_open(
                parse_mount.as_ptr(),
                c_mount.as_ptr(),
                c_number.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                &mut err,
            )
        };
        let handle = NonNull::new(handle).ok_or_else(|| error(err))?;
        drop(shadow);

        let mut ipod = Ipod {
            handle,
            mount,
            read_only: None,
            backed_up: false,
            pending_delete: Vec::new(),
            unsaved: Vec::new(),
            artwork_pending: 0,
            damaged: HashSet::new(),
        };
        ipod.read_only = ipod.why_read_only(&database);
        ipod.damaged = ipod
            .read_tracks(true)
            .into_iter()
            .filter(|t| t.damaged)
            .map(|t| t.dbid)
            .collect();
        Ok(ipod)
    }

    fn why_read_only(&self, database: &Path) -> Option<String> {
        let compressed = database.with_file_name("iTunesCDB");
        let class = unsafe { ffi::ws_class(self.handle.as_ptr()) };
        if class == ffi::UNSUPPORTED || fs::metadata(compressed).is_ok_and(|m| m.len() > 0) {
            return Some(format!(
                "{} is not supported: wheelsync can only write 5th and 5.5th generation \
                 (video) iPods and older models",
                self.model_name()
            ));
        }
        if class != ffi::SUPPORTED {
            return Some(
                "the iPod does not say what model it is; set ipod.model to \"video-5g\" or \
                 \"video-5.5g\" in the config file"
                    .into(),
            );
        }
        let (mut flagged, mut loaded) = (0, 0);
        unsafe { ffi::ws_artwork_counts(self.handle.as_ptr(), &mut flagged, &mut loaded) };
        if self.supports_artwork_model() && flagged > 0 && loaded == 0 && self.has_thumbnail_data()
        {
            return Some(
                "the existing cover art on the iPod cannot be read, and saving would delete it"
                    .into(),
            );
        }
        None
    }

    fn supports_artwork_model(&self) -> bool {
        unsafe { ffi::ws_supports_artwork(self.handle.as_ptr()) != 0 }
    }

    fn has_thumbnail_data(&self) -> bool {
        let Ok(mount) = c_path(&self.mount) else {
            return false;
        };
        let Some(dir) = take_path(unsafe { ffi::ws_artwork_dir(mount.as_ptr()) }) else {
            return false;
        };
        fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.path()
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("ithmb"))
                    && e.metadata().is_ok_and(|m| m.len() > 0)
            })
        })
    }

    /// An error that says why the database must not be changed, if it must not.
    pub fn check_writable(&self) -> Result<()> {
        match &self.read_only {
            Some(reason) => Err(anyhow!("the iPod is read-only: {reason}")),
            None => Ok(()),
        }
    }

    pub fn model_name(&self) -> String {
        take_string(unsafe { ffi::ws_model_name(self.handle.as_ptr()) })
            .unwrap_or_else(|| "Unknown iPod".into())
    }

    pub fn supports_artwork(&self) -> bool {
        self.read_only.is_none() && self.supports_artwork_model()
    }

    /// The songs on the iPod. Videos, podcasts and audiobooks are left out, so
    /// that they are never offered for removal.
    pub fn tracks(&self) -> Vec<IpodTrack> {
        // Where no cover can be written, none counts as missing.
        let artwork = self.supports_artwork();
        let mut tracks = self.read_tracks(false);
        for t in &mut tracks {
            t.damaged = self.damaged.contains(&t.dbid);
            t.has_cover |= !artwork;
        }
        tracks
    }

    /// The songs as the database has them; `damaged` is only set with `check_files`.
    fn read_tracks(&self, check_files: bool) -> Vec<IpodTrack> {
        let mut count = 0;
        let array = unsafe { ffi::ws_tracks(self.handle.as_ptr(), check_files.into(), &mut count) };
        if array.is_null() {
            return Vec::new();
        }
        // SAFETY: the shim returns `count` initialised entries whose strings
        // live as long as the database, which we do not touch meanwhile.
        let tracks = unsafe { std::slice::from_raw_parts(array, count) }
            .iter()
            .map(|t| IpodTrack {
                dbid: t.dbid,
                title: borrow_string(t.title),
                artist: borrow_string(t.artist),
                album: borrow_string(t.album),
                track_no: u32::try_from(t.track_no).ok().filter(|&n| n > 0),
                disc_no: u32::try_from(t.disc_no).ok().filter(|&n| n > 0),
                duration_ms: u32::try_from(t.duration_ms).unwrap_or(0),
                size_bytes: t.size,
                damaged: t.damaged != 0,
                has_cover: t.has_cover != 0,
            })
            .collect();
        unsafe { ffi::ws_tracks_free(array) };
        tracks
    }

    /// Copy the file onto the iPod and add it to the in-memory database.
    pub fn add(&mut self, track: &PreparedTrack) -> Result<u64> {
        let checked = self.check_file(&track.file, &track.audio, track.artwork.as_deref())?;
        let s = &track.source;
        let title = c_string(&s.title);
        let artist = c_string(&s.artist);
        let album = c_string(&s.album);
        let album_artist = s.album_artist.as_deref().map(c_string);
        let genre = s.genre.as_deref().map(c_string);
        let filetype = c_string(checked.filetype);
        let duration_ms = match track.audio.duration_ms {
            0 => s.duration_secs.saturating_mul(1000),
            ms => ms,
        };
        let new = ffi::NewTrack {
            title: title.as_ptr(),
            artist: artist.as_ptr(),
            album: album.as_ptr(),
            albumartist: optional(&album_artist),
            genre: optional(&genre),
            filetype: filetype.as_ptr(),
            track_no: int(s.track_no.unwrap_or(0)),
            disc_no: int(s.disc_no.unwrap_or(0)),
            year: int(s.year.unwrap_or(0)),
            duration_ms: int(duration_ms),
            bitrate_kbps: int(track.audio.bitrate_kbps),
            samplerate: int(track.audio.sample_rate),
            compilation: s.compilation.into(),
            is_mp3: (track.audio.codec == "mp3").into(),
        };
        let handle = self.handle.as_ptr();
        // SAFETY: `new` points into CStrings that live until the end of this function.
        self.copy_in(
            &checked,
            &track.file,
            track.artwork.as_deref(),
            |source, suffix, artwork, dbid, dest, err| unsafe {
                ffi::ws_add(handle, &new, source, suffix, artwork, dbid, dest, err)
            },
        )
    }

    /// Copy a podcast episode onto the iPod and add it to the in-memory database, under
    /// Podcasts.
    pub fn add_episode(&mut self, episode: &NewEpisode) -> Result<u64> {
        self.add_spoken(episode, false)
    }

    /// Audiobooks use the same spoken audio metadata but no Podcasts playlist.
    pub fn add_book(&mut self, book: &NewEpisode) -> Result<u64> {
        self.add_spoken(book, true)
    }

    fn add_spoken(&mut self, episode: &NewEpisode, book: bool) -> Result<u64> {
        let artwork = episode.artwork.as_deref();
        let checked = self.check_file(&episode.file, &episode.audio, artwork)?;
        let title = c_string(&episode.title);
        let podcast = c_string(&episode.podcast);
        let author = episode.author.trim();
        let artist = c_string(if author.is_empty() {
            &episode.podcast
        } else {
            author
        });
        let description = (!episode.description.is_empty()).then(|| c_string(&episode.description));
        let filetype = c_string(checked.filetype);
        let url = c_string(&episode.marker.url());
        let rss = c_string(&episode.marker.rss());
        let new = ffi::NewEpisode {
            title: title.as_ptr(),
            podcast: podcast.as_ptr(),
            artist: artist.as_ptr(),
            description: optional(&description),
            filetype: filetype.as_ptr(),
            marker_url: url.as_ptr(),
            marker_rss: rss.as_ptr(),
            released: i64::try_from(episode.published_ms / 1000).unwrap_or(0),
            bookmark_ms: u32::try_from(episode.bookmark_ms).unwrap_or(u32::MAX),
            duration_ms: int(episode.audio.duration_ms),
            bitrate_kbps: int(episode.audio.bitrate_kbps),
            samplerate: int(episode.audio.sample_rate),
            is_mp3: (episode.audio.codec == "mp3").into(),
        };
        let handle = self.handle.as_ptr();
        // SAFETY: `new` points into CStrings that live until the end of this function.
        self.copy_in(
            &checked,
            &episode.file,
            artwork,
            |source, suffix, artwork, dbid, dest, err| unsafe {
                ffi::ws_add_episode(handle, &new, book.into(), source, suffix, artwork, dbid, dest, err)
            },
        )
    }

    /// Everything that must hold before a file is copied.
    fn check_file(
        &self,
        file: &Path,
        audio: &AudioInfo,
        artwork: Option<&Path>,
    ) -> Result<Checked> {
        self.check_writable()?;
        let meta = fs::metadata(file).with_context(|| format!("cannot read {}", file.display()))?;
        ensure!(meta.is_file(), "{} is not a file", file.display());
        ensure!(meta.len() > 0, "{} is empty", file.display());
        ensure!(
            meta.len() <= u64::from(u32::MAX),
            "{} is too large for an iPod",
            file.display()
        );
        let artwork_space = match artwork {
            Some(_) if self.supports_artwork() => ARTWORK_SPACE,
            _ => 0,
        };
        self.check_space(meta.len() + artwork_space)?;

        let (filetype, extensions): (&str, &[&str]) = match audio.codec.as_str() {
            "alac" => ("Apple Lossless audio file", &["m4a", "m4b", "mp4"]),
            "aac" => ("AAC audio file", &["m4a", "m4b", "mp4"]),
            "mp3" => ("MPEG audio file", &["mp3"]),
            c if c.starts_with("pcm_") && c.ends_with("be") => {
                ("AIFF audio file", &["aif", "aiff"])
            }
            c if c.starts_with("pcm_") => ("WAV audio file", &["wav"]),
            other => bail!("the iPod cannot play {other} files"),
        };
        // The iPod goes by the extension, so give it one that fits the codec.
        let extension = file
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .filter(|e| extensions.contains(&e.as_str()))
            .unwrap_or_else(|| extensions[0].into());
        Ok(Checked {
            filetype,
            extension,
            artwork_space,
        })
    }

    /// Run one of the shim's adding functions and note what it put on the disk.
    fn copy_in(
        &mut self,
        checked: &Checked,
        file: &Path,
        artwork: Option<&Path>,
        call: impl FnOnce(
            *const c_char,
            *const c_char,
            *const c_char,
            *mut u64,
            *mut *mut c_char,
            *mut *mut c_char,
        ) -> i32,
    ) -> Result<u64> {
        let source = c_path(file)?;
        let suffix_name = c_string(&format!("track.{}", checked.extension));
        let artwork = match artwork {
            Some(path) => Some(c_path(path)?),
            None => None,
        };
        let (mut dbid, mut dest, mut err) = (0, ptr::null_mut(), ptr::null_mut());
        let ok = call(
            source.as_ptr(),
            suffix_name.as_ptr(),
            optional(&artwork),
            &mut dbid,
            &mut dest,
            &mut err,
        );
        if ok == 0 {
            return Err(error(err));
        }
        self.unsaved.extend(take_path(dest));
        self.artwork_pending += checked.artwork_space;
        self.damaged.remove(&dbid);
        Ok(dbid)
    }

    /// Every podcast episode on the iPod, whoever put it there. Looks at each file to
    /// say whether it is damaged.
    pub fn episodes(&self) -> Vec<EpisodeTrack> {
        self.read_spoken(true, false)
    }

    pub fn books(&self) -> Vec<EpisodeTrack> {
        self.read_spoken(true, true)
    }

    fn read_spoken(&self, check_files: bool, books: bool) -> Vec<EpisodeTrack> {
        let mut count = 0;
        let array =
            unsafe { ffi::ws_episodes(self.handle.as_ptr(), check_files.into(), books.into(), &mut count) };
        if array.is_null() {
            return Vec::new();
        }
        // SAFETY: the shim returns `count` initialised entries whose strings
        // live as long as the database, which we do not touch meanwhile.
        let episodes = unsafe { std::slice::from_raw_parts(array, count) }
            .iter()
            .map(|e| EpisodeTrack {
                dbid: e.dbid,
                size_bytes: e.size,
                title: borrow_string(e.title),
                podcast: borrow_string(e.podcast),
                play_count: e.play_count,
                bookmark_ms: e.bookmark_ms.into(),
                played_at_ms: u64::try_from(e.played_at)
                    .ok()
                    .filter(|&t| t > 0)
                    .map(|t| t.saturating_mul(1000)),
                damaged: e.damaged != 0,
                marker: Marker::parse(&borrow_string(e.marker_url), &borrow_string(e.marker_rss)),
            })
            .collect();
        unsafe { ffi::ws_episodes_free(array) };
        episodes
    }

    /// Set where an episode resumes, and note that in its marker.
    pub fn set_bookmark(&mut self, dbid: u64, position_ms: u64, now_ms: u64) -> Result<()> {
        self.set_resume(dbid, position_ms, now_ms, false)
    }

    pub fn set_book_position(&mut self, dbid: u64, position_ms: u64, timestamp: u64) -> Result<()> {
        self.set_resume(dbid, position_ms, timestamp, true)
    }

    fn set_resume(&mut self, dbid: u64, position_ms: u64, now_ms: u64, book: bool) -> Result<()> {
        self.check_writable()?;
        let track = self
            .read_spoken(false, book)
            .into_iter()
            .find(|t| t.dbid == dbid)
            .context("no such spoken audio track on the iPod")?;
        let mut marker = track
            .marker
            .context("wheelsync did not put this track on the iPod")?;
        marker.position_ms = position_ms;
        marker.play_count = track.play_count;
        marker.written_ms = now_ms;
        let rss = c_string(&marker.rss());
        let position = u32::try_from(position_ms).unwrap_or(u32::MAX);
        let mut err = ptr::null_mut();
        // SAFETY: a valid handle and string; `err` is taken below.
        if unsafe {
            ffi::ws_set_bookmark(self.handle.as_ptr(), dbid, position, rss.as_ptr(), &mut err)
        } == 0
        {
            return Err(error(err));
        }
        Ok(())
    }

    /// Has the iPod noted plays or resume positions that are not in the database yet?
    /// They are read at `open` and go into the database at the next `save`.
    pub fn has_play_counts(&self) -> bool {
        let Ok(mount) = c_path(&self.mount) else {
            return false;
        };
        take_path(unsafe { ffi::ws_itunesdb_path(mount.as_ptr()) })
            .is_some_and(|db| db.with_file_name("Play Counts").exists())
    }

    /// Where the podcast state of this iPod is kept.
    pub fn podcast_state_path(&self) -> Result<PathBuf> {
        let mount = c_path(&self.mount)?;
        let control = take_path(unsafe { ffi::ws_control_dir(mount.as_ptr()) })
            .context("the iPod has no iPod_Control directory")?;
        Ok(control.join("wheelsync").join("podcasts.json"))
    }

    /// Is there room for a file of `bytes`, with its cover?
    pub fn has_room_for(&self, bytes: u64) -> Result<bool> {
        let free = crate::device::space(&self.mount)?.free;
        Ok(free >= bytes.saturating_add(ARTWORK_SPACE + RESERVED_SPACE + self.artwork_pending))
    }

    /// Is there room for `bytes` more, besides what the next `save` will write?
    fn check_space(&self, bytes: u64) -> Result<()> {
        let free = crate::device::space(&self.mount)?.free;
        ensure!(
            free >= bytes + RESERVED_SPACE + self.artwork_pending,
            "not enough space left on the iPod"
        );
        Ok(())
    }

    /// Give a song a cover, leaving everything else about it alone. `Ok(false)` if
    /// the image cannot be decoded. Nothing is written before `save`.
    pub fn set_cover(&mut self, dbid: u64, image: &Path) -> Result<bool> {
        self.check_writable()?;
        ensure!(self.supports_artwork(), "this iPod does not show cover art");
        self.check_space(ARTWORK_SPACE)?;
        let image = c_path(image)?;
        let mut err = ptr::null_mut();
        // SAFETY: a valid handle and string; `err` is taken below.
        match unsafe { ffi::ws_set_cover(self.handle.as_ptr(), dbid, image.as_ptr(), &mut err) } {
            0 => Ok(false),
            1 => {
                self.artwork_pending += ARTWORK_SPACE;
                Ok(true)
            }
            _ => Err(error(err)),
        }
    }

    /// Remove `old`, of which `new` is a fresh copy: the new one takes over its
    /// rating, play counts, resume position, date added and places in the playlists.
    pub fn replace(&mut self, old: u64, new: u64) -> Result<()> {
        self.check_writable()?;
        ensure!(old != new, "a track cannot replace itself");
        let mut err = ptr::null_mut();
        // SAFETY: a valid handle; `err` is taken below.
        if unsafe { ffi::ws_inherit(self.handle.as_ptr(), old, new, &mut err) } == 0 {
            return Err(error(err));
        }
        self.remove(old)
    }

    /// Drop from the in-memory database. The audio file is deleted by the next successful `save`.
    pub fn remove(&mut self, dbid: u64) -> Result<()> {
        self.check_writable()?;
        let (mut path, mut err) = (ptr::null_mut(), ptr::null_mut());
        let ok = unsafe { ffi::ws_remove(self.handle.as_ptr(), dbid, &mut path, &mut err) };
        if ok == 0 {
            return Err(error(err));
        }
        self.pending_delete.extend(take_path(path));
        self.damaged.remove(&dbid);
        Ok(())
    }

    /// Copy the current database to iTunesDB.wheelsync-backup (once per open), then write.
    pub fn save(&mut self) -> Result<()> {
        self.check_writable()?;
        if !self.backed_up {
            self.backup()
                .context("cannot back up the iPod database; nothing was saved")?;
            self.backed_up = true;
        }
        let mut err = ptr::null_mut();
        let result = unsafe { ffi::ws_write(self.handle.as_ptr(), &mut err) };
        if result == 0 {
            return Err(error(err));
        }
        // The new database refers to the added files, flushed or not.
        self.unsaved.clear();
        self.artwork_pending = 0;
        if result != 1 {
            return Err(error(err));
        }
        if !self.pending_delete.is_empty() {
            for file in std::mem::take(&mut self.pending_delete) {
                self.delete_music_file(&file);
            }
            let mount = c_path(&self.mount)?;
            if unsafe { ffi::ws_syncfs(mount.as_ptr(), &mut err) } == 0 {
                return Err(error(err));
            }
        }
        Ok(())
    }

    fn backup(&self) -> Result<()> {
        let mount = c_path(&self.mount)?;
        let database = take_path(unsafe { ffi::ws_itunesdb_path(mount.as_ptr()) })
            .context("the iTunesDB has disappeared")?;
        let temporary = database.with_file_name(format!("{BACKUP_NAME}.tmp"));
        let copy = || -> std::io::Result<()> {
            let mut from = fs::File::open(&database)?;
            let mut to = fs::File::create(&temporary)?;
            std::io::copy(&mut from, &mut to)?;
            to.flush()?;
            to.sync_all()?;
            fs::rename(&temporary, database.with_file_name(BACKUP_NAME))
        };
        copy().inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })?;
        Ok(())
    }

    /// Delete `file` if it really is a file inside iPod_Control/Music. A failure
    /// only leaves an unused file behind, so it is not reported.
    fn delete_music_file(&self, file: &Path) {
        let Ok(mount) = c_path(&self.mount) else {
            return;
        };
        let music = take_path(unsafe { ffi::ws_music_dir(mount.as_ptr()) })
            .and_then(|dir| fs::canonicalize(dir).ok());
        if let (Some(music), Ok(real)) = (music, fs::canonicalize(file)) {
            if real.starts_with(&music) && real.is_file() {
                let _ = fs::remove_file(real);
            }
        }
    }
}

impl Drop for Ipod {
    fn drop(&mut self) {
        for file in std::mem::take(&mut self.unsaved) {
            self.delete_music_file(&file);
        }
        // SAFETY: the handle came from ws_open and is freed exactly once.
        unsafe { ffi::ws_free(self.handle.as_ptr()) };
    }
}

/// Read a file to its end. libgpod maps these files into memory, where an unreadable
/// block would kill the process instead of returning an error.
fn check_readable(file: &Path) -> Result<()> {
    let result = fs::File::open(file).and_then(|mut f| std::io::copy(&mut f, &mut std::io::sink()));
    match result {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| {
            format!(
                "cannot read {}. The iPod's file system may be damaged: unmount it and repair it \
                 with fsck.vfat before syncing",
                file.display()
            )
        }),
    }
}

/// A directory that looks like the iPod, except that its SysInfo names the model.
/// Everything else is symlinked, so nothing is written to the iPod.
fn shadow_mount(mount: &CStr, model_number: &str) -> Result<tempfile::TempDir> {
    let control = take_path(unsafe { ffi::ws_control_dir(mount.as_ptr()) })
        .context("the iPod has no iPod_Control directory")?;
    let shadow = tempfile::Builder::new().prefix("wheelsync-").tempdir()?;
    let shadow_control = shadow.path().join("iPod_Control");
    let shadow_device = shadow_control.join("Device");
    fs::create_dir_all(&shadow_device)?;
    let mut sysinfo = Vec::new();
    for entry in fs::read_dir(&control)? {
        let entry = entry?;
        if !entry.file_name().eq_ignore_ascii_case("Device") {
            std::os::unix::fs::symlink(entry.path(), shadow_control.join(entry.file_name()))?;
            continue;
        }
        for entry in fs::read_dir(entry.path())? {
            let entry = entry?;
            let name = entry.file_name();
            if name.eq_ignore_ascii_case("SysInfo") {
                sysinfo = fs::read(entry.path()).unwrap_or_default();
            } else if !name.eq_ignore_ascii_case("SysInfoExtended") {
                std::os::unix::fs::symlink(entry.path(), shadow_device.join(name))?;
            }
        }
    }
    sysinfo.extend_from_slice(format!("\nModelNumStr: {model_number}\n").as_bytes());
    fs::write(shadow_device.join("SysInfo"), sysinfo)?;
    Ok(shadow)
}

fn optional(s: &Option<CString>) -> *const c_char {
    s.as_ref().map_or(ptr::null(), |s| s.as_ptr())
}

fn int(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn c_string(s: &str) -> CString {
    let bytes: Vec<u8> = s.bytes().filter(|&b| b != 0).collect();
    CString::new(bytes).unwrap_or_default()
}

fn c_path(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("path contains a NUL byte: {}", path.display()))
}

fn borrow_string(s: *const c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: non-null strings from the shim are NUL-terminated.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}

/// Copy the bytes of a string owned by us and free it.
fn take_bytes(s: *mut c_char) -> Option<Vec<u8>> {
    if s.is_null() {
        return None;
    }
    // SAFETY: the shim hands over a NUL-terminated string that we free once.
    unsafe {
        let bytes = CStr::from_ptr(s).to_bytes().to_vec();
        ffi::ws_string_free(s);
        Some(bytes)
    }
}

fn take_string(s: *mut c_char) -> Option<String> {
    take_bytes(s).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn take_path(s: *mut c_char) -> Option<PathBuf> {
    take_bytes(s).map(|b| std::ffi::OsString::from_vec(b).into())
}

fn error(message: *mut c_char) -> anyhow::Error {
    anyhow!(take_string(message).unwrap_or_else(|| "unknown libgpod error".into()))
}

pub(crate) mod ffi {
    use std::os::raw::c_char;

    pub const UNKNOWN: i32 = 0;
    pub const SUPPORTED: i32 = 1;
    pub const UNSUPPORTED: i32 = 2;

    #[repr(C)]
    pub struct Handle {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct Track {
        pub dbid: u64,
        pub size: u64,
        pub title: *const c_char,
        pub artist: *const c_char,
        pub album: *const c_char,
        pub track_no: i32,
        pub disc_no: i32,
        pub duration_ms: i32,
        pub damaged: i32,
        pub has_cover: i32,
    }

    #[repr(C)]
    pub struct NewTrack {
        pub title: *const c_char,
        pub artist: *const c_char,
        pub album: *const c_char,
        pub albumartist: *const c_char,
        pub genre: *const c_char,
        pub filetype: *const c_char,
        pub track_no: i32,
        pub disc_no: i32,
        pub year: i32,
        pub duration_ms: i32,
        pub bitrate_kbps: i32,
        pub samplerate: i32,
        pub compilation: i32,
        pub is_mp3: i32,
    }

    #[repr(C)]
    pub struct NewEpisode {
        pub title: *const c_char,
        pub podcast: *const c_char,
        pub artist: *const c_char,
        pub description: *const c_char,
        pub filetype: *const c_char,
        pub marker_url: *const c_char,
        pub marker_rss: *const c_char,
        pub released: i64,
        pub bookmark_ms: u32,
        pub duration_ms: i32,
        pub bitrate_kbps: i32,
        pub samplerate: i32,
        pub is_mp3: i32,
    }

    #[repr(C)]
    pub struct Episode {
        pub dbid: u64,
        pub size: u64,
        pub title: *const c_char,
        pub podcast: *const c_char,
        pub marker_url: *const c_char,
        pub marker_rss: *const c_char,
        pub play_count: u32,
        pub bookmark_ms: u32,
        pub played_at: i64,
        pub damaged: i32,
    }

    // The shim decodes cover art with gdk-pixbuf (a dependency of libgpod).
    #[link(name = "gdk_pixbuf-2.0")]
    extern "C" {}

    extern "C" {
        pub fn ws_string_free(s: *mut c_char);
        pub fn ws_itunesdb_path(mount: *const c_char) -> *mut c_char;
        pub fn ws_control_dir(mount: *const c_char) -> *mut c_char;
        pub fn ws_music_dir(mount: *const c_char) -> *mut c_char;
        pub fn ws_artwork_dir(mount: *const c_char) -> *mut c_char;
        pub fn ws_detect(mount: *const c_char) -> i32;
        pub fn ws_video_model_number(second: i32) -> *mut c_char;
        pub fn ws_open(
            parse_mount: *const c_char,
            mount: *const c_char,
            model_number: *const c_char,
            err: *mut *mut c_char,
        ) -> *mut Handle;
        pub fn ws_free(h: *mut Handle);
        pub fn ws_class(h: *const Handle) -> i32;
        pub fn ws_model_name(h: *const Handle) -> *mut c_char;
        pub fn ws_supports_artwork(h: *const Handle) -> i32;
        pub fn ws_artwork_counts(h: *const Handle, flagged: *mut u32, loaded: *mut u32);
        pub fn ws_tracks(h: *const Handle, check_files: i32, count: *mut usize) -> *mut Track;
        pub fn ws_tracks_free(tracks: *mut Track);
        pub fn ws_add(
            h: *mut Handle,
            track: *const NewTrack,
            source: *const c_char,
            suffix_name: *const c_char,
            artwork: *const c_char,
            dbid: *mut u64,
            dest: *mut *mut c_char,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_add_episode(
            h: *mut Handle,
            episode: *const NewEpisode,
            book: i32,
            source: *const c_char,
            suffix_name: *const c_char,
            artwork: *const c_char,
            dbid: *mut u64,
            dest: *mut *mut c_char,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_episodes(h: *const Handle, check_files: i32, books: i32, count: *mut usize) -> *mut Episode;
        pub fn ws_episodes_free(episodes: *mut Episode);
        pub fn ws_set_bookmark(
            h: *mut Handle,
            dbid: u64,
            bookmark_ms: u32,
            marker_rss: *const c_char,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_set_cover(
            h: *mut Handle,
            dbid: u64,
            artwork: *const c_char,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_inherit(h: *mut Handle, from: u64, to: u64, err: *mut *mut c_char) -> i32;
        pub fn ws_remove(
            h: *mut Handle,
            dbid: u64,
            path: *mut *mut c_char,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_write(h: *mut Handle, err: *mut *mut c_char) -> i32;
        pub fn ws_statvfs(
            path: *const c_char,
            total: *mut u64,
            avail: *mut u64,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_syncfs(path: *const c_char, err: *mut *mut c_char) -> i32;

        pub fn ws_test_init(
            mount: *const c_char,
            model_number: *const c_char,
            err: *mut *mut c_char,
        ) -> i32;
        pub fn ws_test_add_playlist(
            h: *mut Handle,
            name: *const c_char,
            dbids: *const u64,
            n: usize,
        ) -> i32;
        pub fn ws_test_playlist(
            h: *const Handle,
            name: *const c_char,
            dbids: *mut u64,
            cap: usize,
        ) -> i64;
        pub fn ws_test_set_podcasts(h: *mut Handle, name: *const c_char) -> i32;
        pub fn ws_test_order(h: *const Handle, dbids: *mut u64, cap: usize) -> usize;
        pub fn ws_test_set_int(h: *mut Handle, dbid: u64, field: *const c_char, value: i64) -> i32;
        pub fn ws_test_get_int(h: *const Handle, dbid: u64, field: *const c_char) -> i64;
        pub fn ws_test_get_string(h: *const Handle, dbid: u64, field: *const c_char)
            -> *mut c_char;
        pub fn ws_test_cover(
            h: *const Handle,
            dbid: u64,
            size: i32,
            width: *mut i32,
            height: *mut i32,
            top: *mut u8,
            bottom: *mut u8,
        ) -> i32;
    }
}

/// Test support: build a fake iPod and look at what libgpod stored.
#[doc(hidden)]
pub mod testing {
    use super::*;

    /// Create an empty iPod of the given model number (e.g. "MA002") in `dir`.
    pub fn init_fake_ipod(dir: &Path, model_number: &str) -> Result<()> {
        let dir = c_path(dir)?;
        let number = c_string(model_number);
        let mut err = ptr::null_mut();
        let ok = unsafe { ffi::ws_test_init(dir.as_ptr(), number.as_ptr(), &mut err) };
        ensure!(ok != 0, error(err));
        Ok(())
    }

    pub fn add_playlist(ipod: &mut Ipod, name: &str, dbids: &[u64]) {
        let name = c_string(name);
        let ok = unsafe {
            ffi::ws_test_add_playlist(
                ipod.handle.as_ptr(),
                name.as_ptr(),
                dbids.as_ptr(),
                dbids.len(),
            )
        };
        assert!(ok != 0, "cannot add playlist");
    }

    pub fn playlist(ipod: &Ipod, name: &str) -> Option<Vec<u64>> {
        let name = c_string(name);
        let mut dbids = vec![0; 4096];
        let count = unsafe {
            ffi::ws_test_playlist(
                ipod.handle.as_ptr(),
                name.as_ptr(),
                dbids.as_mut_ptr(),
                dbids.len(),
            )
        };
        dbids.truncate(usize::try_from(count).ok()?);
        Some(dbids)
    }

    /// Turn the playlist of that name into the Podcasts playlist.
    pub fn set_podcasts(ipod: &mut Ipod, name: &str) {
        let name = c_string(name);
        let ok = unsafe { ffi::ws_test_set_podcasts(ipod.handle.as_ptr(), name.as_ptr()) };
        assert!(ok != 0, "no such playlist");
    }

    /// The tracks in database order, which is the order of a Play Counts file.
    pub fn order(ipod: &Ipod) -> Vec<u64> {
        let mut dbids = vec![0; 4096];
        let count =
            unsafe { ffi::ws_test_order(ipod.handle.as_ptr(), dbids.as_mut_ptr(), dbids.len()) };
        dbids.truncate(count);
        dbids
    }

    pub fn set_int(ipod: &mut Ipod, dbid: u64, field: &str, value: i64) {
        let field = c_string(field);
        let ok = unsafe { ffi::ws_test_set_int(ipod.handle.as_ptr(), dbid, field.as_ptr(), value) };
        assert!(ok != 0, "cannot set field");
    }

    pub fn get_int(ipod: &Ipod, dbid: u64, field: &str) -> i64 {
        let field = c_string(field);
        unsafe { ffi::ws_test_get_int(ipod.handle.as_ptr(), dbid, field.as_ptr()) }
    }

    pub fn get_string(ipod: &Ipod, dbid: u64, field: &str) -> Option<String> {
        let field = c_string(field);
        take_string(unsafe { ffi::ws_test_get_string(ipod.handle.as_ptr(), dbid, field.as_ptr()) })
    }

    /// A stored thumbnail: its size and the pixels a quarter and three quarters down.
    #[derive(Debug, Clone, Copy)]
    pub struct Cover {
        pub width: i32,
        pub height: i32,
        pub top: [u8; 3],
        pub bottom: [u8; 3],
    }

    /// Read back from the .ithmb files the thumbnail nearest to `size` pixels.
    pub fn cover(ipod: &Ipod, dbid: u64, size: i32) -> Option<Cover> {
        let mut c = Cover {
            width: 0,
            height: 0,
            top: [0; 3],
            bottom: [0; 3],
        };
        let ok = unsafe {
            ffi::ws_test_cover(
                ipod.handle.as_ptr(),
                dbid,
                size,
                &mut c.width,
                &mut c.height,
                c.top.as_mut_ptr(),
                c.bottom.as_mut_ptr(),
            )
        };
        (ok != 0).then_some(c)
    }
}
