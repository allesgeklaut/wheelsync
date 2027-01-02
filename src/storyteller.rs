//! Storyteller v2 single-file audiobooks. Keep the last server timestamp and
//! corresponding device bookmark in the same iTunesDB write as the track.
//! Read-aloud positions are sentence references, not elapsed percentages.
use crate::ipod::{EpisodeTrack, Ipod, Marker, NewEpisode};
use crate::sync::{cache_dir, WorkDir};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

/// A refused password returns None. Only explicit refusals warrant a new prompt.
pub fn login(base: &str, username: &str, password: &str) -> Result<Option<String>> {
    #[derive(serde::Deserialize)]
    struct Session {
        access_token: String,
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut response = agent
        .post(format!("{}/api/v2/token", base.trim_end_matches('/')))
        .send_form([("usernameOrEmail", username), ("password", password)])
        .context("could not contact Storyteller")?;
    match response.status().as_u16() {
        401 => return Ok(None),
        200 => {}
        status => bail!("Storyteller login returned HTTP {status}; check the address and port"),
    }
    let session: Session = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_json()
        .map_err(|_| anyhow::anyhow!("invalid Storyteller login response"))?;
    if session.access_token.trim().is_empty() {
        bail!("Storyteller returned an empty token");
    }
    Ok(Some(session.access_token))
}

pub struct Client {
    agent: ureq::Agent,
    root: String,
    bearer: String,
    account: String,
}

#[derive(Deserialize)]
pub struct Book {
    pub title: String,
    uuid: String,
    #[serde(default)]
    authors: Vec<Author>,
    audiobook: Audio,
}

#[derive(Deserialize)]
struct Author {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Audio {
    uuid: String,
    duration: f64,
    file_size: u64,
    fingerprint: Option<String>,
}

#[derive(Deserialize)]
struct Chapter {
    href: String,
    duration: f64,
    #[serde(rename = "type")]
    mime: String,
}

struct Timeline {
    chapters: Vec<Chapter>,
    duration: f64,
}

impl Timeline {
    fn new(chapters: Vec<Chapter>, duration: f64) -> Result<Self> {
        let total: f64 = chapters.iter().map(|c| c.duration).sum();
        ensure!(
            duration > 0.
                && duration * 1000. < i32::MAX as f64
                && chapters.iter().all(|c| c.duration > 0.)
                && (total - duration).abs() < 1.,
            "Storyteller chapter durations do not match the audiobook"
        );
        Ok(Self { chapters, duration })
    }

    fn start(&self, index: usize) -> f64 {
        self.chapters[..index].iter().map(|c| c.duration).sum()
    }

    fn offset(&self, index: usize, seconds: f64) -> Result<u64> {
        let chapter = self.chapters.get(index).context("unknown audio chapter")?;
        ensure!(
            seconds >= 0. && seconds <= chapter.duration + 0.5,
            "invalid chapter time"
        );
        Ok(((self.start(index) + seconds).min(self.duration) * 1000.).round() as u64)
    }

    // In a single-file Storyteller alignment, 00001-00015.mp4 is chapter 15
    // of source file 1. The listen manifest instead numbers chapters from zero.
    fn clip(&self, audio: &str) -> Result<(u64, u64)> {
        let (file, range) = audio.split_once("#t=").context("missing clip time")?;
        let chapter: usize = file
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_prefix("00001-"))
            .and_then(|f| f.split_once('.'))
            .context("unsupported alignment filename")?
            .0
            .parse()?;
        let index = chapter.checked_sub(1).context("invalid chapter number")?;
        let (begin, end) = range.split_once(',').context("missing clip end")?;
        Ok((
            self.offset(index, begin.parse()?)?,
            self.offset(index, end.parse()?)?,
        ))
    }

    fn audio_locator(&self, ms: u64) -> Value {
        let seconds = (ms as f64 / 1000.).min(self.duration);
        let index = (0..self.chapters.len())
            .rev()
            .find(|&i| self.start(i) <= seconds)
            .unwrap_or(0);
        let chapter = &self.chapters[index];
        let local = seconds - self.start(index);
        json!({"href":chapter.href, "type":chapter.mime, "locations":{
            "fragments":[format!("t={local:.3}")], "progression":local/chapter.duration,
            "totalProgression":seconds/self.duration}})
    }
}

#[derive(Deserialize, Default, PartialEq)]
struct Position {
    timestamp: u64,
    locator: Value,
}

pub struct Plan {
    position: Position,
    action: Action,
}

enum Action {
    Add(u64),
    Pull(u64, u64),
    Push {
        dbid: u64,
        bookmark: u64,
        locator: Value,
    },
    Same,
}

impl Plan {
    pub(crate) fn download_bytes(&self, book: &Book) -> Option<u64> {
        matches!(self.action, Action::Add(_)).then_some(book.audiobook.file_size)
    }
    pub fn changed(&self) -> bool {
        !matches!(self.action, Action::Same)
    }
    pub fn description(&self) -> String {
        let (what, ms) = match self.action {
            Action::Add(ms) => ("copy to iPod and resume at", ms),
            Action::Pull(_, ms) => ("Storyteller → iPod", ms),
            Action::Push { bookmark, .. } => ("iPod → Storyteller", bookmark),
            Action::Same => return "already in sync".into(),
        };
        format!(
            "{what} {}:{:02}:{:02}",
            ms / 3600000,
            ms / 60000 % 60,
            ms / 1000 % 60
        )
    }
}

impl Client {
    pub fn new(base: &str, token: String, username: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(90)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Self {
            agent,
            root: format!("{}/api/v2/books", base.trim_end_matches('/')),
            bearer: format!("Bearer {token}"),
            account: username.replace('/', "%2F"),
        }
    }

    fn get(&self, path: &str) -> Result<ureq::http::Response<ureq::Body>> {
        Ok(self
            .agent
            .get(format!("{}{path}", self.root))
            .header("Authorization", &self.bearer)
            .call()?)
    }

    fn json(&self, path: &str) -> Result<Value> {
        let mut response = self.get(path)?;
        ensure!(
            response.status().is_success(),
            "Storyteller {path}: {}",
            response.status()
        );
        Ok(response
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_json()?)
    }

    pub fn books(&self) -> Result<Vec<Book>> {
        parse_books(&self.json("")?)
    }

    fn position(&self, book: &Book) -> Result<Position> {
        let mut response = self.get(&format!("/{}/positions", book.uuid))?;
        if response.status().as_u16() == 404 {
            let body: Value = response.body_mut().read_json()?;
            ensure!(
                body["message"] == "No position found",
                "cannot verify Storyteller position"
            );
            return Ok(Position::default());
        }
        ensure!(
            response.status().is_success(),
            "reading position: {}",
            response.status()
        );
        Ok(response.body_mut().read_json()?)
    }

    fn timeline(&self, book: &Book) -> Result<Timeline> {
        let mut manifest = self.json(&format!("/{}/listen/manifest.json", book.uuid))?;
        Timeline::new(
            serde_json::from_value(manifest["readingOrder"].take())?,
            book.audiobook.duration,
        )
    }

    fn guide(&self, book: &Book, href: &str) -> Result<Value> {
        let encoded: String = href
            .bytes()
            .map(|c| {
                if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
                    char::from(c).to_string()
                } else {
                    format!("%{c:02X}")
                }
            })
            .collect();
        self.json(&format!(
            "/{}/read/~readium/guided-navigation.json?ref={encoded}",
            book.uuid
        ))
    }

    fn bookmark(&self, book: &Book, timeline: &Timeline, locator: &Value) -> Result<u64> {
        if locator.is_null() {
            return Ok(0);
        }
        let href = locator["href"]
            .as_str()
            .context("position has no resource")?;
        let fragment = locator["locations"]["fragments"][0]
            .as_str()
            .context("no aligned sentence or audio time; refusing to guess")?;
        if let Some(time) = fragment.strip_prefix("t=") {
            let i = timeline
                .chapters
                .iter()
                .position(|c| c.href == href)
                .context("unknown audio resource")?;
            return timeline.offset(i, time.split(',').next().unwrap_or("").parse()?);
        }
        let guide = self.guide(book, href)?;
        let target = format!("{href}#{fragment}");
        let mut clips = Vec::new();
        collect_clips(&guide["guided"], &mut clips);
        let (_, audio) = clips
            .into_iter()
            .find(|(text, _)| *text == target)
            .context("saved sentence has no audio alignment")?;
        Ok(timeline.clip(audio)?.0)
    }

    fn locator(&self, book: &Book, timeline: &Timeline, old: &Value, ms: u64) -> Result<Value> {
        if old.is_null()
            || old["type"]
                .as_str()
                .is_some_and(|s| s.starts_with("audio/"))
        {
            return Ok(timeline.audio_locator(ms));
        }
        let manifest = self.json(&format!("/{}/read/manifest.json", book.uuid))?;
        let order = manifest["readingOrder"]
            .as_array()
            .context("missing reading order")?;
        // Check the previous chapter first. Crossing a chapter boundary requires
        // finding the next aligned XHTML document, which may skip front matter.
        let mut pages: Vec<_> = order.iter().filter(|p| p["alternate"].is_array()).collect();
        pages.sort_by_key(|p| p["href"] != old["href"]);
        for page in pages {
            let href = page["href"].as_str().context("invalid reading order")?;
            let guide = self.guide(book, href)?;
            let mut clips = Vec::new();
            collect_clips(&guide["guided"], &mut clips);
            for (i, (text, audio)) in clips.iter().enumerate() {
                let (start, end) = timeline.clip(audio)?;
                if ms >= start && ms < end {
                    let (doc, fragment) =
                        text.split_once('#').context("invalid sentence reference")?;
                    return Ok(json!({"href":doc,"type":page["type"],"locations":{
                        "fragments":[fragment],"progression":i as f64/clips.len() as f64,
                        "totalProgression":ms as f64/1000./timeline.duration}}));
                }
            }
        }
        bail!("no aligned sentence at this bookmark; leaving Storyteller unchanged")
    }

    fn identity(&self, book: &Book) -> String {
        format!("storyteller:{}:{}", self.account, book.uuid)
    }

    pub(crate) fn catalog(&self, ipod: &Ipod) -> Result<Vec<(Book, crate::selection::Choice)>> {
        let saved = crate::selection::Selection::load(&ipod.podcast_state_path()?)?;
        let tracks = ipod.books();
        let mut books = self.books()?;
        books.sort_by_cached_key(|book| book.title.to_lowercase());
        Ok(books.into_iter().map(|book| {
            let id = self.identity(&book);
            let linked = tracks.iter().any(|t| t.marker.as_ref().is_some_and(|m| m.item_id == id));
            let selected = saved.books.get(&id).copied().unwrap_or(linked);
            let detail = if linked {
                "On iPod".into()
            } else if check_new_title(&tracks, &book.title).is_err() {
                "Unlinked copy on iPod".into()
            } else {
                format!("{} MB", book.audiobook.file_size.div_ceil(1_000_000))
            };
            let choice = crate::selection::Choice { id, title: book.title.clone(), selected, detail };
            (book, choice)
        }).collect())
    }

    pub fn plan(&self, book: &Book, ipod: &Ipod) -> Result<Plan> {
        self.plan_with(book, ipod, &[], &mut Vec::new())
    }

    pub(crate) fn plan_with(&self, book: &Book, ipod: &Ipod,
        overrides: &[crate::selection::Bookmark], rows: &mut Vec<crate::selection::Bookmark>) -> Result<Plan> {
        use crate::selection::{Bookmark, Source};
        let audio = &book.audiobook;
        if let Some(fp) = &audio.fingerprint {
            ensure!(
                !fp.starts_with("d:") || fp.starts_with("d:1:"),
                "multi-file books are not supported yet"
            );
        }
        let position = self.position(book)?;
        let tracks = ipod.books();
        let identity = self.identity(book);
        let mut matching = tracks
            .iter()
            .filter(|t| t.marker.as_ref().is_some_and(|m| m.item_id == identity));
        let track = matching.next();
        ensure!(matching.next().is_none(), "duplicate audiobook on iPod");
        let action = if let Some(track) = track {
            let marker = track.marker.as_ref().unwrap();
            ensure!(
                !track.damaged && marker.episode_id == audio.uuid,
                "audio changed or damaged; leaving both copies alone"
            );
            ensure!(
                position.timestamp >= marker.written_ms,
                "server bookmark disappeared or went backwards in time"
            );
            let local = moved(track, marker);
            let remote = position.timestamp != marker.written_ms;
            let server_ms = if remote {
                self.bookmark(book, &self.timeline(book)?, &position.locator)?
            } else {
                marker.position_ms
            };
            let mut row = Bookmark {
                id: identity, title: book.title.clone(), local: track.bookmark_ms,
                remote: (!position.locator.is_null()).then_some(server_ms),
                timestamp: position.timestamp, conflict: local && remote,
                source: Source::Auto,
                auto: match (local, remote) {
                    (true, true) => "Choose",
                    (true, false) => "Auto ↑",
                    (false, true) => "Auto ↓",
                    _ => "Auto",
                },
            };
            if let Some(saved) = overrides.iter().find(|r| r.id == row.id) {
                row.source = saved.source;
                ensure!(saved == &row, "bookmark changed; refresh with r");
            }
            let source = row.source;
            rows.push(row);
            ensure!(
                source != Source::Auto || !(local && remote),
                "both bookmarks changed; leaving both untouched"
            );
            if source == Source::Server || (source == Source::Auto && remote) {
                ensure!(!position.locator.is_null(), "missing server bookmark");
                Action::Pull(track.dbid, server_ms)
            } else if local || source == Source::Ipod {
                let timeline = self.timeline(book)?;
                let ms = track.bookmark_ms;
                ensure!(
                    ms > 0 && ms as f64 <= timeline.duration * 1000.,
                    "invalid iPod bookmark"
                );
                Action::Push {
                    dbid: track.dbid,
                    bookmark: ms,
                    locator: self.locator(book, &timeline, &position.locator, ms)?,
                }
            } else {
                Action::Same
            }
        } else {
            check_new_title(&tracks, &book.title)?;
            ensure!(
                audio.file_size > 0 && audio.file_size <= u32::MAX as u64,
                "unsupported audiobook size"
            );
            Action::Add(self.bookmark(book, &self.timeline(book)?, &position.locator)?)
        };
        Ok(Plan { position, action })
    }

    pub fn apply(&self, book: &Book, ipod: &mut Ipod, plan: Plan, artwork: bool) -> Result<()> {
        self.apply_until(book, ipod, plan, artwork, &AtomicBool::new(false)).map(|_| ())
    }

    /// False means cancelled before any write. Once a write starts, finish
    /// recording it on both sides even if the user requests cancellation.
    pub(crate) fn apply_until(&self, book: &Book, ipod: &mut Ipod, plan: Plan, artwork: bool,
        cancel: &AtomicBool) -> Result<bool> {
        let cancelled = || cancel.load(Ordering::Relaxed);
        if cancelled() { return Ok(false); }
        ipod.check_writable()?;
        let mut timestamp = plan.position.timestamp;
        match plan.action {
            Action::Same => return Ok(true),
            Action::Add(ms) => {
                let audio = &book.audiobook;
                ensure!(
                    ipod.has_room_for(audio.file_size)?,
                    "insufficient iPod space"
                );
                let work = WorkDir::create(&cache_dir()?)?;
                let dir = work.0.as_path();
                let input = dir.join("book.m4b");
                let response = self.get(&format!("/{}/files?format=audiobook", book.uuid));
                if cancelled() { return Ok(false); }
                let mut response = response?;
                ensure!(
                    response.status().as_u16() == 200,
                    "audiobook download: {}",
                    response.status()
                );
                let bytes = download_until(
                    &mut response.body_mut().as_reader().take(audio.file_size + 1),
                    &mut std::fs::File::create(&input)?,
                    cancel,
                )?;
                if cancelled() { return Ok(false); }
                ensure!(
                    bytes == audio.file_size,
                    "incomplete or multi-file audiobook download"
                );
                let prepared = crate::transcode::prepare_spoken(&input, dir, cancel);
                if cancelled() { return Ok(false); }
                let (file, info) = prepared?;
                ensure!(
                    (info.duration_ms as f64 - audio.duration * 1000.).abs() < 2000.,
                    "download duration differs from Storyteller"
                );
                let cover = if artwork {
                    self.cover(book, dir).ok()
                } else {
                    None
                };
                if cancelled() { return Ok(false); }
                let current = self.position(book);
                if cancelled() { return Ok(false); }
                ensure!(current? == plan.position, "position changed during download; retry");
                ipod.add_book(&NewEpisode {
                    title: book.title.clone(),
                    podcast: book.title.clone(),
                    author: book
                        .authors
                        .first()
                        .map(|a| a.name.clone())
                        .unwrap_or_default(),
                    description: String::new(),
                    published_ms: 0,
                    bookmark_ms: ms,
                    marker: Marker {
                        item_id: self.identity(book),
                        episode_id: audio.uuid.clone(),
                        position_ms: ms,
                        play_count: 0,
                        written_ms: timestamp,
                    },
                    file,
                    audio: info,
                    artwork: cover,
                })?;
            }
            Action::Pull(id, ms) => {
                ensure!(
                    self.position(book)? == plan.position,
                    "position changed; retry"
                );
                if cancelled() { return Ok(false); }
                ipod.set_book_position(id, ms, timestamp)?;
            }
            Action::Push {
                dbid,
                bookmark,
                locator,
            } => {
                timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
                ensure!(
                    timestamp > plan.position.timestamp && self.position(book)? == plan.position,
                    "position changed or clock is behind; retry"
                );
                if cancelled() { return Ok(false); }
                let response = self
                    .agent
                    .post(format!("{}/{}/positions", self.root, book.uuid))
                    .header("Authorization", &self.bearer)
                    .send_json(json!({"timestamp":timestamp,"locator":locator}))?;
                ensure!(
                    response.status().is_success(),
                    "Storyteller refused position: {}",
                    response.status()
                );
                let saved = self.position(book)?;
                ensure!(
                    saved.timestamp == timestamp && same_place(&saved.locator, &locator),
                    "could not confirm saved position"
                );
                ipod.set_book_position(dbid, bookmark, timestamp)?;
            }
        }
        ipod.save()?;
        Ok(true)
    }

    fn cover(&self, book: &Book, dir: &std::path::Path) -> Result<std::path::PathBuf> {
        let mut r = self.get(&format!("/{}/cover?format=audiobook", book.uuid))?;
        ensure!(r.status().is_success(), "cover unavailable");
        let file = dir.join("cover.jpg");
        std::fs::write(
            &file,
            r.body_mut().with_config().limit(12 << 20).read_to_vec()?,
        )?;
        Ok(file)
    }
}

/// Skips books with incomplete details, unless that leaves none at all.
fn parse_books(list: &Value) -> Result<Vec<Book>> {
    let (books, bad): (Vec<_>, Vec<_>) = list
        .as_array()
        .context("unexpected Storyteller book list")?
        .iter()
        .filter(|b| b["audiobook"].is_object() && b["audiobook"]["missing"] != true)
        .map(|b| {
            let book = Book::deserialize(b)?;
            ensure!(
                !book.uuid.is_empty() && book.uuid.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'),
                "invalid book id"
            );
            Ok(book)
        })
        .partition(|book| book.is_ok());
    match bad.into_iter().next() {
        Some(Err(error)) if books.is_empty() => Err(error).context("cannot read Storyteller audiobooks"),
        _ => books.into_iter().collect(),
    }
}

/// Leaves out the calculated progress: its decimals can change slightly in JSON.
fn same_place(a: &Value, b: &Value) -> bool {
    a["href"] == b["href"] && a["locations"]["fragments"] == b["locations"]["fragments"]
}

fn check_new_title(tracks: &[EpisodeTrack], title: &str) -> Result<()> {
    let title = title.trim().to_lowercase();
    ensure!(
        !tracks
            .iter()
            .any(|t| t.title.trim().to_lowercase() == title),
        "an unmanaged copy with this title already exists"
    );
    Ok(())
}

fn download_until(input: &mut impl Read, output: &mut impl Write, cancel: &AtomicBool) -> Result<u64> {
    let mut buffer = vec![0; 128 * 1024];
    let mut total = 0;
    while !cancel.load(Ordering::Relaxed) {
        let read = input.read(&mut buffer);
        // A blocked read can time out after the user has already cancelled.
        if cancel.load(Ordering::Relaxed) { break; }
        let n = read?;
        if n == 0 { break; }
        output.write_all(&buffer[..n])?;
        total += n as u64;
    }
    Ok(total)
}

fn moved(track: &EpisodeTrack, marker: &Marker) -> bool {
    track.bookmark_ms != 0 && track.bookmark_ms.abs_diff(marker.position_ms) >= 2000
}

fn collect_clips<'a>(nodes: &'a Value, clips: &mut Vec<(&'a str, &'a str)>) {
    if let Some(nodes) = nodes.as_array() {
        for node in nodes {
            if let (Some(text), Some(audio)) = (node["textref"].as_str(), node["audioref"].as_str())
            {
                clips.push((text, audio));
            }
            collect_clips(&node["children"], clips);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn existing_books_are_protected_regardless_of_capitalization() {
        let tracks = [EpisodeTrack {
            title: "Stories of Water".into(),
            ..Default::default()
        }];
        assert!(check_new_title(&tracks, "Stories Of Water ").is_err());
        assert!(check_new_title(&tracks, "Stories of Fire").is_ok());
    }

    #[test]
    fn chapter_offsets_include_preceding_audio_and_reject_bad_references() {
        let chapters = ["intro", "body"]
            .into_iter()
            .map(|name| Chapter {
                href: name.into(),
                mime: "audio/mp4".into(),
                duration: 60.,
            })
            .collect();
        let timeline = Timeline::new(chapters, 120.).unwrap();
        assert_eq!(
            timeline.clip("Audio/00001-00002.mp4#t=0.25,4").unwrap(),
            (60250, 64000)
        );
        assert_eq!(timeline.audio_locator(60000)["href"], "body");
        for bad in [
            "00001-00000.mp4#t=0,4",
            "00002-00001.mp4#t=0,4",
            "00001-00003.mp4#t=0,4",
            "00001-00001.mp4#t=0,100",
        ] {
            assert!(timeline.clip(bad).is_err());
        }
    }

    #[test]
    fn cancelled_read_timeout_stops_without_hiding_real_timeouts() {
        struct Timeout<'a>(&'a AtomicBool);
        impl Read for Timeout<'_> {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.0.store(true, Ordering::Relaxed);
                Err(std::io::ErrorKind::TimedOut.into())
            }
        }
        let cancel = AtomicBool::new(false);
        let mut reader = Timeout(&cancel);
        assert!(download_until(&mut reader, &mut std::io::sink(), &AtomicBool::new(false)).is_err());
        cancel.store(false, Ordering::Relaxed);
        assert_eq!(download_until(&mut reader, &mut std::io::sink(), &cancel).unwrap(), 0);
    }

    #[test]
    fn stops_downloading_between_chunks() {
        let cancel = AtomicBool::new(false);
        let mut reads = 0;
        let mut input = std::io::repeat(1).take(4_000_000);
        let mut output = std::io::Cursor::new(Vec::new());
        struct Stop<'a>(&'a AtomicBool, &'a mut usize, &'a mut std::io::Cursor<Vec<u8>>);
        impl Write for Stop<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                *self.1 += 1;
                self.0.store(true, Ordering::Relaxed);
                self.2.write(data)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let n = download_until(&mut input, &mut Stop(&cancel, &mut reads, &mut output), &cancel).unwrap();
        assert_eq!(reads, 1);
        assert!(n > 0 && n < 4_000_000);
    }

    #[test]
    fn a_book_with_missing_details_does_not_hide_the_others() {
        let good = json!({"title":"Good","uuid":"abc","audiobook":{"uuid":"a","duration":1.0,"fileSize":1}});
        let bad = json!({"title":"Bad","uuid":"def","audiobook":{"uuid":"b","duration":null,"fileSize":1}});
        let books = parse_books(&json!([bad, good])).unwrap();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].title, "Good");
        assert!(parse_books(&json!([bad])).is_err());
        assert!(parse_books(&json!([])).unwrap().is_empty());
    }

    #[test]
    fn aligned_book_round_trip() -> Result<()> {
        aligned_round_trip(false)?;
        aligned_round_trip(true)
    }

    fn aligned_round_trip(manual: bool) -> Result<()> {
        use crate::ipod::testing;
        let dir = tempfile::tempdir()?;
        testing::init_fake_ipod(dir.path(), "MA446")?;
        let mut ipod = Ipod::open(dir.path(), None)?;
        let file = dir.path().join("test.m4b");
        std::fs::write(&file, [0; 4096])?;
        let marker = Marker {
            item_id: "storyteller:alice:abc".into(),
            episode_id: "audio".into(),
            position_ms: 75000,
            play_count: 0,
            written_ms: 123,
        };
        let id = ipod.add_book(&NewEpisode {
            title: "Test".into(),
            podcast: "Test".into(),
            author: "Alice".into(),
            description: String::new(),
            published_ms: 0,
            bookmark_ms: 75000,
            marker: marker.clone(),
            file,
            audio: crate::model::AudioInfo {
                codec: "aac".into(),
                duration_ms: 120000,
                sample_rate: 44100,
                bitrate_kbps: 128,
                channels: 2,
                bits_per_sample: None,
            },
            artwork: None,
        })?;
        ipod.save()?;
        drop(ipod);
        let mut ipod = Ipod::open(dir.path(), None)?;
        assert!(ipod.tracks().is_empty() && ipod.episodes().is_empty());
        assert_eq!(ipod.books()[0].marker, Some(marker));
        assert_eq!(ipod.books()[0].bookmark_ms, 75000);
        testing::set_int(&mut ipod, id, "bookmark_time", 85200);

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let client = Client::new(
            &format!("http://{}", listener.local_addr()?),
            "test".into(),
            "alice",
        );
        let book: Book = serde_json::from_value(json!({"title":"Test","uuid":"abc","audiobook":{
            "uuid":"audio","duration":120.0,"fileSize":4096}}))?;
        let server = std::thread::spawn(move || {
            let mut position = json!({"timestamp":123,"locator":{"href":"chapter.xhtml","type":"application/xhtml+xml","locations":{"fragments":["old"]}}});
            for _ in 0..if manual { 19 } else { 12 } {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&socket);
                let mut lines = reader.by_ref().lines().map(Result::unwrap);
                let request = lines.next().unwrap();
                let headers: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
                let reply = if request.starts_with("POST /api/v2/books/abc/positions ") {
                    let length = headers
                        .iter()
                        .find_map(|h| {
                            h.to_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse::<usize>()
                                .ok()
                        })
                        .unwrap();
                    let mut buf = vec![0; length];
                    reader.read_exact(&mut buf).unwrap();
                    position = serde_json::from_slice(&buf).unwrap();
                    assert_eq!(position["locator"]["locations"]["fragments"][0], "new");
                    // A server may write decimals differently, such as 0 for 0.0.
                    position["locator"]["locations"]["progression"] = json!(0);
                    Value::Null
                } else if request.starts_with("GET /api/v2/books ") {
                    json!([
                        {"title":"Test","uuid":"abc","audiobook":{"uuid":"audio","duration":120.0,"fileSize":4096}},
                        {"title":"Unselected","uuid":"def","audiobook":{"uuid":"other","duration":120.0,"fileSize":4096}}
                    ])
                } else if request.contains("/listen/manifest") {
                    json!({"readingOrder":[{"href":"a.mp4","duration":60,"type":"audio/mp4"},{"href":"b.mp4","duration":60,"type":"audio/mp4"}]})
                } else if request.contains("/read/manifest") {
                    json!({"readingOrder":[{"href":"chapter.xhtml","type":"application/xhtml+xml","alternate":[]}]})
                } else if request.contains("guided-navigation") {
                    json!({"guided":[{"children":[{"textref":"chapter.xhtml#start","audioref":"Audio/00001-00001.mp4#t=0,15"},
                        {"textref":"chapter.xhtml#old","audioref":"Audio/00001-00002.mp4#t=15,25"},
                        {"textref":"chapter.xhtml#new","audioref":"Audio/00001-00002.mp4#t=25,30"}]}]})
                } else {
                    position.clone()
                };
                let body = reply.to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                if request.starts_with("POST") {
                    // The client confirms its write before another device moves back.
                    continue;
                }
                if position["timestamp"] != 123
                    && request.contains("/positions")
                    && position["locator"]["locations"]["fragments"][0] == "new"
                {
                    position["timestamp"] = json!(position["timestamp"].as_u64().unwrap() + 1);
                    position["locator"]["locations"]["fragments"][0] = if manual { json!("start") } else { json!("old") };
                }
            }
        });
        let catalog = client.catalog(&ipod)?;
        assert_eq!(catalog.len(), 2);
        assert!(catalog[0].1.selected);
        assert!(!catalog[1].1.selected);
        let mut rows = Vec::new();
        let plan = client.plan_with(&book, &ipod, &[], &mut rows)?;
        assert!(matches!(plan.action, Action::Push { .. }));
        let plan = if manual {
            rows[0].cycle();
            client.plan_with(&book, &ipod, &rows, &mut Vec::new())?
        } else { plan };
        assert!(matches!(plan.action, Action::Push { .. }));
        client.apply(&book, &mut ipod, plan, false)?;
        assert_eq!(ipod.books()[0].marker.as_ref().unwrap().position_ms, 85200);
        let plan = if manual {
            testing::set_int(&mut ipod, id, "bookmark_time", 89000);
            let mut rows = Vec::new();
            assert!(client.plan_with(&book, &ipod, &[], &mut rows).is_err());
            assert!(rows[0].conflict);
            assert_eq!(rows[0].remote, Some(0));
            assert!(rows[0].detail().contains("Server 0:00:00"));
            rows[0].cycle();
            rows[0].cycle();
            assert_eq!(rows[0].source, crate::selection::Source::Server);
            client.plan_with(&book, &ipod, &rows, &mut Vec::new())?
        } else { client.plan(&book, &ipod)? };
        let expected = if manual { 0 } else { 75000 };
        assert!(matches!(plan.action, Action::Pull(_, ms) if ms == expected));
        client.apply(&book, &mut ipod, plan, false)?;
        drop(ipod);
        let mut ipod = Ipod::open(dir.path(), None)?;
        assert_eq!(ipod.books()[0].bookmark_ms, expected);
        assert_eq!(ipod.books()[0].marker.as_ref().unwrap().position_ms, expected);
        server.join().unwrap();
        ipod.remove(id)?;
        ipod.save()?;
        drop(ipod);
        let empty = Ipod::open(dir.path(), None)?;
        assert!(empty.books().is_empty());
        Ok(())
    }

    fn attempt(status: u16, body: &'static str) -> Result<Option<String>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut lines = reader.by_ref().lines().map(Result::unwrap);
            assert_eq!(lines.next().unwrap(), "POST /api/v2/token HTTP/1.1");
            let length = lines
                .take_while(|line| !line.is_empty())
                .filter_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                })
                .last()
                .unwrap();
            let mut form = vec![0; length];
            reader.read_exact(&mut form).unwrap();
            assert_eq!(form, b"usernameOrEmail=alice&password=a%26b");
            write!(
                socket,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let result = login(&base, "alice", "a&b");
        server.join().unwrap();
        result
    }

    #[test]
    fn requires_valid_session_before_remembering() {
        assert_eq!(
            attempt(200, r#"{"access_token":"abc"}"#)
                .unwrap()
                .as_deref(),
            Some("abc")
        );
        assert_eq!(attempt(401, "").unwrap(), None);
        assert!(attempt(200, r#"{"access_token":""}"#).is_err());
        assert!(attempt(503, "").is_err());
        assert!(
            !format!("{:#}", attempt(200, "private response").unwrap_err()).contains("private")
        );
    }
}
