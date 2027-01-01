//! Try the interface with a made-up iPod and server: `cargo run --example tui_demo`.
//! Nothing is read or written. Any password is accepted except "wrong", and none is stored.
//!
//! Switches, after `--`: `--no-ipod`, `--no-server`, `--in-sync`, `--full`,
//! `--no-podcasts` (not configured), `--podcasts-fail` (Audiobookshelf answers with an
//! error).
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use wheelsync::app::{Command, Event, Login, Outcome, Scope};
use wheelsync::device::Space;
use wheelsync::model::{IpodTrack, ServerTrack};
use wheelsync::podcast_sync::{self, Position, Preview, Removal, Why};
use wheelsync::podcasts::{AudioFile, Episode};
use wheelsync::sync::{Progress, Report, Stage};

const ARTISTS: [&str; 14] = [
    "The Paper Lanterns",
    "Marta Lind",
    "Low Tide Society",
    "Ostrava Nine",
    "Juniper & the Fox",
    "Nils Aker",
    "Café Meridian",
    "白川ゆき",
    "Sunday Orchards",
    "Velvet Harbour",
    "DJ Kestrel",
    "Ólöf Brim",
    "The Night Ferries",
    "Aunt Margo",
];
const ALBUMS: [&str; 16] = [
    "Harbour Lights",
    "Small Hours",
    "The Long Way Round",
    "Glass Gardens",
    "Northbound",
    "Postcards",
    "Low Sun",
    "Tin Roof Weather",
    "Second Summer",
    "Maps of Nowhere",
    "Quiet Engines",
    "Salt & Cedar",
    "夜の地図",
    "Orchard Radio",
    "Field Notes",
    "Lantern Season",
];
const FIRST: [&str; 13] = [
    "Paper", "Morning", "Silver", "Winter", "Hollow", "Amber", "Distant", "Slow", "Little",
    "Copper", "Blue", "Open", "Second",
];
const LAST: [&str; 11] = [
    "Boats", "Light", "Road", "Letters", "Station", "Fields", "Weather", "Signal", "River",
    "Window", "Parade",
];
const SONGS_PER_ALBUM: u64 = 10;
/// The library, and how it differs from the iPod in the usual demo.
const SERVER: u64 = 2_800;
const NEW: u64 = 124;
const DAMAGED: u64 = 7;
const NO_COVER: u64 = 2_666;

fn server_track(n: u64) -> ServerTrack {
    let album = n / SONGS_PER_ALBUM;
    let title = match n {
        // Tags are not always tidy.
        2_679 => {
            "A Very Long Title That Goes On And On Until No Column Could Possibly Hold It".into()
        }
        2_681 => "Hostile \u{1b}[2J tag".into(),
        _ => format!(
            "{} {}",
            FIRST[(n * 7 % FIRST.len() as u64) as usize],
            LAST[(n * 5 % LAST.len() as u64) as usize]
        ),
    };
    ServerTrack {
        id: n.to_string(),
        title,
        artist: ARTISTS[(album % ARTISTS.len() as u64) as usize].into(),
        album: ALBUMS[(album % ALBUMS.len() as u64) as usize].into(),
        track_no: Some((n % SONGS_PER_ALBUM) as u32 + 1),
        duration_secs: 150 + (n % 200) as u32,
        size_bytes: 30_000_000 + (n % 13) * 2_200_000,
        cover_art: Some(format!("album-{album}")),
        ..Default::default()
    }
}

fn number(t: &ServerTrack) -> u64 {
    t.id.parse().unwrap_or(0)
}

fn ipod_track(t: &ServerTrack) -> IpodTrack {
    IpodTrack {
        dbid: number(t) + 1,
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone(),
        track_no: t.track_no,
        duration_ms: t.duration_secs * 1000,
        size_bytes: t.size_bytes,
        has_cover: true,
        ..Default::default()
    }
}

/// A made-up podcast: title, and for each new episode its title, minutes and format.
type Podcast = (&'static str, &'static [(&'static str, u64, &'static str)]);

const PODCASTS: [Podcast; 3] = [
    (
        "Harbour Tales",
        &[
            ("The Lighthouse Keeper's Log", 48, "mp3"),
            ("Fog on the Estuary", 52, "mp3"),
            ("What the Tide Left Behind", 45, "mp3"),
        ],
    ),
    (
        "Slow Science",
        &[
            ("Why Rivers Meander", 112, "opus"),
            ("A Short History of Lichen", 36, "mp3"),
            ("Counting Clouds", 41, "aac"),
        ],
    ),
    (
        "Night Shift Radio",
        &[
            ("Signals from the Ring Road", 58, "mp3"),
            ("The 4 a.m. Bakery", 33, "mp3"),
        ],
    ),
];

fn episode(podcast: &str, title: &str, minutes: u64, codec: &str) -> Episode {
    Episode {
        item_id: podcast.into(),
        episode_id: title.into(),
        podcast: podcast.into(),
        title: title.into(),
        duration_ms: minutes * 60_000,
        // 96 kbit/s.
        size: minutes * 720_000,
        file: Some(AudioFile {
            codec: codec.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn preview() -> Preview {
    let position = |podcast: &str, title: &str, minutes: u64, finished| Position {
        podcast: podcast.into(),
        title: title.into(),
        position_ms: minutes * 60_000 + 34_000,
        finished,
    };
    let removal = |podcast: &str, title: &str, why| Removal {
        podcast: podcast.into(),
        title: title.into(),
        why,
    };
    Preview {
        to_server: vec![
            position("Night Shift Radio", "Lost Property", 12, false),
            position("Harbour Tales", "The Ferry That Waited", 0, true),
        ],
        to_ipod: vec![position("Slow Science", "How Moss Drinks", 63, false)],
        to_add: PODCASTS
            .iter()
            .flat_map(|(podcast, episodes)| {
                episodes
                    .iter()
                    .map(|&(title, minutes, codec)| episode(podcast, title, minutes, codec))
            })
            .collect(),
        to_remove: vec![
            removal("Harbour Tales", "The Ferry That Waited", Why::Finished),
            removal("Harbour Tales", "Rope and Salt", Why::Finished),
            removal("Slow Science", "The Weight of Snow", Why::Finished),
            removal("Night Shift Radio", "Last Bus Home", Why::Superseded),
        ],
        ..Default::default()
    }
}

#[derive(Default, Clone, Copy)]
struct Switches {
    no_podcasts: bool,
    podcasts_fail: bool,
    no_ipod: bool,
    no_server: bool,
    in_sync: bool,
    full: bool,
}

struct Fake {
    switches: Switches,
    server: Vec<ServerTrack>,
    ipod: Vec<IpodTrack>,
    free: u64,
    events: Sender<Event>,
    opened: bool,
    connected: bool,
    signed_in: bool,
    /// Signed in to the made-up Audiobookshelf.
    podcasts_signed_in: bool,
    /// What is left for the podcasts to do.
    podcasts: Preview,
    /// The made-up failures happen once, so that trying again works.
    failed_once: bool,
}

impl Fake {
    fn new(switches: Switches, events: Sender<Event>) -> Self {
        let server: Vec<ServerTrack> = (0..SERVER).map(server_track).collect();
        let present = if switches.in_sync {
            SERVER
        } else {
            SERVER - NEW
        };
        let mut ipod: Vec<IpodTrack> = server[..present as usize].iter().map(ipod_track).collect();
        if !switches.in_sync {
            // The last few are broken copies; most of the rest came without a cover.
            for track in ipod.iter_mut().rev().take(DAMAGED as usize) {
                track.damaged = true;
            }
            for track in ipod.iter_mut().take(NO_COVER as usize) {
                track.has_cover = false;
            }
            // And a few songs the server no longer has.
            ipod.extend((5_000..5_040).map(|n| ipod_track(&server_track(n))));
        }
        Fake {
            switches,
            server,
            ipod,
            free: if switches.full {
                2_100_000_000
            } else {
                34_000_000_000
            },
            events,
            opened: false,
            connected: false,
            signed_in: false,
            podcasts_signed_in: false,
            podcasts: if switches.in_sync {
                Preview::default()
            } else {
                preview()
            },
            failed_once: false,
        }
    }

    fn send(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn pause(ms: u64) {
        thread::sleep(Duration::from_millis(ms));
    }

    /// New songs and replacements, how many are replacements, and songs lacking a cover.
    fn compare(&self) -> (Vec<ServerTrack>, usize, Vec<u64>) {
        let have: HashMap<u64, &IpodTrack> = self.ipod.iter().map(|t| (t.dbid, t)).collect();
        let (mut to_add, mut damaged, mut covers) = (Vec::new(), 0, Vec::new());
        for song in &self.server {
            let dbid = number(song) + 1;
            match have.get(&dbid) {
                None => to_add.push(song.clone()),
                Some(t) if t.damaged => {
                    damaged += 1;
                    to_add.push(song.clone());
                }
                Some(t) if !t.has_cover => covers.push(dbid),
                Some(_) => {}
            }
        }
        (to_add, damaged, covers)
    }

    fn state(&self) {
        if !self.opened {
            return;
        }
        self.send(Event::Ipod {
            name: "Demo iPod".into(),
            model: "iPod Video 5.5G".into(),
            space: Space {
                total: 80_000_000_000,
                free: self.free,
            },
            tracks: self.ipod.clone(),
            books: Vec::new(),
        });
        if self.connected {
            let (to_add, damaged, covers) = self.compare();
            let ids: HashSet<u64> = self.server.iter().map(|s| number(s) + 1).collect();
            let only: Vec<IpodTrack> = self
                .ipod
                .iter()
                .filter(|t| !ids.contains(&t.dbid))
                .cloned()
                .collect();
            let matched = self.ipod.len() - only.len() - damaged;
            self.send(Event::Plan {
                to_add,
                damaged,
                matched,
                missing_covers: covers.len(),
                only_on_ipod: only,
            });
        }
    }

    fn connect(&mut self) {
        self.send(Event::Status("Opening tunnel to demo-server".into()));
        Self::pause(700);
        if self.switches.no_server {
            let why = "ssh: connect to host demo-server port 22: No route to host";
            if !self.switches.no_podcasts {
                self.send(Event::PodcastsFailed(why.into()));
            }
            self.send(Event::Error(why.into()));
            return;
        }
        if self.signed_in {
            self.connect_music();
        } else {
            self.send(Event::NeedPassword {
                which: Login::Navidrome,
                retry: false,
            });
        }
        self.connect_podcasts();
    }

    fn connect_music(&mut self) {
        self.send(Event::Status("Reading the server's library".into()));
        Self::pause(900);
        self.connected = true;
        self.send(Event::Connected {
            server_tracks: self.server.len(),
        });
        self.state();
    }

    fn connect_podcasts(&mut self) {
        if self.switches.no_podcasts {
            return;
        }
        if self.podcasts_signed_in {
            self.check_podcasts();
        } else {
            self.send(Event::NeedPassword {
                which: Login::Audiobookshelf {
                    user: Some("demo".into()),
                },
                retry: false,
            });
        }
    }

    fn check_podcasts(&mut self) {
        if self.switches.no_podcasts || !self.podcasts_signed_in {
            return;
        }
        self.send(Event::Status("Reading the podcasts".into()));
        Self::pause(700);
        if self.switches.podcasts_fail {
            self.send(Event::PodcastsFailed(
                "Audiobookshelf answered the list of libraries with HTTP status 500".into(),
            ));
        } else if self.opened {
            self.send(Event::Podcasts(Some(self.podcasts.clone())));
        } else {
            self.send(Event::Podcasts(None));
        }
    }

    /// As the real one does it: positions, removals, then the episodes one by one.
    fn sync_podcasts(&mut self, cancel: &AtomicBool) -> podcast_sync::Report {
        use podcast_sync::Stage;
        let todo = std::mem::take(&mut self.podcasts);
        let mut report = podcast_sync::Report::default();
        let mut left = Preview::default();
        let mut progress = podcast_sync::Progress {
            stage: Stage::Positions,
            episode: String::new(),
            done: 0,
            total: 0,
            bytes_done: 0,
            bytes_total: 0,
        };
        let cancelled = || cancel.load(Ordering::SeqCst);
        let events = self.events.clone();
        let emit = move |progress: &podcast_sync::Progress| {
            let _ = events.send(Event::PodcastProgress(progress.clone()));
        };
        for (positions, to_server) in [(&todo.to_server, true), (&todo.to_ipod, false)] {
            for p in positions {
                if cancelled() {
                    break;
                }
                progress.episode = format!("{} - {}", p.podcast, p.title);
                emit(&progress);
                Self::pause(350);
                if to_server {
                    report.updated_on_server += 1;
                } else {
                    report.updated_on_ipod += 1;
                }
            }
        }
        for r in &todo.to_remove {
            if cancelled() {
                break;
            }
            progress.stage = Stage::Removing;
            progress.episode = format!("{} - {}", r.podcast, r.title);
            emit(&progress);
            Self::pause(250);
            report.removed += 1;
        }
        progress.total = todo.to_add.len();
        progress.bytes_total = todo.to_add.iter().map(|e| e.size).sum();
        let mut before = 0;
        for (index, episode) in todo.to_add.iter().enumerate() {
            if cancelled() {
                break;
            }
            progress.episode = format!("{} - {}", episode.podcast, episode.title);
            for part in 0..=4 {
                progress.stage = Stage::Downloading;
                progress.bytes_done = before + episode.size * part / 4;
                emit(&progress);
                Self::pause(60);
            }
            progress.stage = Stage::Converting;
            emit(&progress);
            // The long one shows what a real conversion feels like.
            let long = episode.file.as_ref().is_some_and(|f| f.codec == "opus");
            for _ in 0..if long { 60 } else { 1 } {
                if cancelled() {
                    break;
                }
                Self::pause(100);
            }
            if cancelled() {
                left.to_add.extend(todo.to_add[index..].iter().cloned());
                break;
            }
            progress.stage = Stage::Copying;
            emit(&progress);
            Self::pause(120);
            self.free = self.free.saturating_sub(episode.size);
            report.added += 1;
            before += episode.size;
            progress.done = index + 1;
            emit(&progress);
        }
        report.cancelled = cancelled();
        progress.stage = Stage::Saving;
        progress.episode.clear();
        emit(&progress);
        Self::pause(700);
        self.podcasts = left;
        report
    }

    fn sync(&mut self, scope: Scope, cancel: &AtomicBool) {
        let mut outcome = Outcome::default();
        let podcasts = scope != Scope::Music
            && self.podcasts_signed_in
            && !self.switches.podcasts_fail;
        if podcasts {
            outcome.podcasts = Some(Ok(self.sync_podcasts(cancel)));
        }
        if scope != Scope::Podcasts && self.connected && !cancel.load(Ordering::SeqCst) {
            outcome.music = Some(Ok(self.sync_music(cancel)));
        }
        self.state();
        self.check_podcasts();
        self.send(Event::SyncDone(outcome));
    }

    fn sync_music(&mut self, cancel: &AtomicBool) -> Report {
        let (todo, _, covers) = self.compare();
        let mut progress = Progress {
            stage: Stage::Downloading,
            track: String::new(),
            done: 0,
            total: todo.len(),
            covers_done: 0,
            covers_total: covers.len(),
            bytes_done: 0,
            bytes_total: todo.iter().map(|t| t.size_bytes).sum(),
        };
        let mut report = Report::default();
        let fail = !std::mem::replace(&mut self.failed_once, true);
        let mut before = 0;
        for (index, song) in todo.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                report.cancelled = true;
                break;
            }
            let name = format!("{} - {}", song.artist, song.title);
            progress.track.clone_from(&name);
            for quarter in 0..4 {
                progress.stage = Stage::Downloading;
                progress.bytes_done = before + song.size_bytes * quarter / 4;
                self.send(Event::Progress(progress.clone()));
                Self::pause(20);
            }
            before += song.size_bytes;
            progress.bytes_done = before;
            let problem = match index {
                3 if fail => Some("convert: ffmpeg could not read the file (made-up failure)"),
                11 if fail => Some("download: incomplete download (made-up failure)"),
                _ => None,
            };
            if problem.is_none() {
                for stage in [Stage::Converting, Stage::Copying] {
                    progress.stage = stage;
                    self.send(Event::Progress(progress.clone()));
                    Self::pause(20);
                }
            }
            let copy = ipod_track(song);
            if let Some(problem) = problem {
                report.failed.push((name, problem.into()));
            } else if copy.size_bytes > self.free {
                report
                    .failed
                    .push((name, "copy: not enough space left on the iPod".into()));
                report.failed.push((
                    "Sync stopped early".into(),
                    format!(
                        "the iPod is full; {} tracks were not attempted",
                        todo.len() - index - 1
                    ),
                ));
                break;
            } else {
                self.free -= copy.size_bytes;
                match self.ipod.iter_mut().find(|t| t.dbid == copy.dbid) {
                    Some(broken) => {
                        self.free += broken.size_bytes;
                        *broken = copy;
                        report.replaced += 1;
                    }
                    None => self.ipod.push(copy),
                }
                report.added += 1;
            }
            progress.done = index + 1;
            progress.stage = Stage::Copying;
            self.send(Event::Progress(progress.clone()));
        }

        let full = report.failed.iter().any(|f| f.0 == "Sync stopped early");
        if !report.cancelled && !full {
            let at: HashMap<u64, usize> = self
                .ipod
                .iter()
                .enumerate()
                .map(|(i, t)| (t.dbid, i))
                .collect();
            for (index, dbid) in covers.iter().enumerate() {
                if cancel.load(Ordering::SeqCst) {
                    report.cancelled = true;
                    break;
                }
                let track = &mut self.ipod[at[dbid]];
                track.has_cover = true;
                progress.stage = Stage::Covers;
                progress.track = format!("{} - {}", track.artist, track.title);
                progress.covers_done = index;
                self.send(Event::Progress(progress.clone()));
                Self::pause(3);
                progress.covers_done = index + 1;
                self.send(Event::Progress(progress.clone()));
                report.covers += 1;
            }
        }
        progress.stage = Stage::Saving;
        progress.track.clear();
        self.send(Event::Progress(progress));
        Self::pause(900);
        report
    }

    fn work(mut self, commands: Receiver<Command>, cancel: Arc<AtomicBool>) {
        if !self.switches.no_podcasts {
            self.send(Event::PodcastsConfigured);
        }
        for command in commands {
            match command {
                Command::OpenIpod => {
                    self.send(Event::Status("Looking for the iPod".into()));
                    Self::pause(600);
                    if self.switches.no_ipod {
                        self.send(Event::Error("no iPod found: is it plugged in?".into()));
                    } else {
                        self.opened = true;
                        self.state();
                    }
                }
                Command::Connect => self.connect(),
                Command::Password { which, value, .. } => {
                    Self::pause(500);
                    if value == "wrong" {
                        self.send(Event::NeedPassword { which, retry: true });
                    } else if which == Login::Navidrome {
                        self.signed_in = true;
                        self.connect_music();
                    } else {
                        self.podcasts_signed_in = true;
                        self.check_podcasts();
                    }
                }
                Command::Sync(scope) => self.sync(scope, &cancel),
                Command::Select { .. } => self.send(Event::SelectionSaved),
                Command::Bookmark(..) => self.send(Event::BookmarkPreviewed),
                Command::Remove(dbids) => {
                    Self::pause(1_200);
                    let before = self.ipod.len();
                    let gone: HashSet<u64> = dbids.into_iter().collect();
                    let free = &mut self.free;
                    self.ipod.retain(|t| {
                        let keep = !gone.contains(&t.dbid);
                        if !keep {
                            *free += t.size_bytes;
                        }
                        keep
                    });
                    if self.podcasts_signed_in {
                        self.send(Event::PodcastsChecking);
                    }
                    self.send(Event::Removed(before - self.ipod.len()));
                    self.state();
                    self.check_podcasts();
                }
                Command::Eject => {
                    Self::pause(900);
                    self.opened = false;
                    self.send(Event::Ejected);
                }
                Command::Quit => break,
            }
        }
    }
}

fn main() -> Result<()> {
    let mut switches = Switches::default();
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--no-ipod" => switches.no_ipod = true,
            "--no-server" => switches.no_server = true,
            "--in-sync" => switches.in_sync = true,
            "--full" => switches.full = true,
            "--no-podcasts" => switches.no_podcasts = true,
            "--podcasts-fail" => switches.podcasts_fail = true,
            _ => bail!(
                "switches: --no-ipod, --no-server, --in-sync, --full, --no-podcasts, \
                 --podcasts-fail"
            ),
        }
    }
    let (command_tx, command_rx) = channel();
    let (event_tx, event_rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let fake = Fake::new(switches, event_tx);
    let worker_cancel = cancel.clone();
    let worker = thread::spawn(move || fake.work(command_rx, worker_cancel));
    wheelsync::tui::run(command_tx, event_rx, cancel)?;
    let _ = worker.join();
    Ok(())
}
