//! What the interface knows, and how events and keys change it. No drawing, no I/O.
use super::podcasts::{Link, Pod, PodPlan, CONVERTED_PER_SECOND};
use super::text::{self, clean};
use crate::app::{Command, Event, Login, Outcome, Scope};
use crate::device::Space;
use crate::model::{IpodTrack, ServerTrack};
use crate::podcast_sync;
use crate::selection::{Bookmark, Choice};
use crate::sync::{Progress, Report, Stage};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest password, in bytes. The buffer is allocated once so no copies are left behind.
pub const MAX_PASSWORD: usize = 1024;
const MAX_LOG: usize = 2000;
const SPEED_WINDOW: Duration = Duration::from_secs(30);
const SPEED_MIN: Duration = Duration::from_secs(5);
const MAX_RECENT: usize = 50;
/// An Enter this soon after the last one, or after the screen changed under the user,
/// is a double press or key repeat and starts nothing. Longer than the usual repeat delay.
pub const ENTER_GAP: Duration = Duration::from_millis(700);
/// A second click this soon after a question opened was meant for the button before it.
const CLICK_GAP: Duration = Duration::from_millis(400);
/// Lines moved by one notch of the mouse wheel.
const WHEEL: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Sync,
    /// Only if podcasts are configured.
    Podcasts,
    Books,
    Ipod,
    Log,
}

/// A command the worker has not finished yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    OpenIpod,
    Connect,
    Podcasts,
    Sync,
    Remove,
    Select,
    Eject,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Server {
    Unknown,
    Connecting,
    PasswordNeeded,
    Connected(usize),
    Failed,
}

pub struct IpodInfo {
    pub name: String,
    pub model: String,
    pub space: Space,
}

pub struct Row {
    pub dbid: u64,
    pub artist: String,
    pub album: String,
    pub title: String,
    pub duration_ms: u32,
    pub damaged: bool,
    pub no_cover: bool,
    pub book_size: Option<u64>,
    search: String,
}

pub struct NewSong {
    pub title: String,
    pub size: u64,
}

pub struct Album {
    pub artist: String,
    pub name: String,
    pub songs: Vec<NewSong>,
    pub bytes: u64,
    pub open: bool,
}

/// One line of the list of new songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRow {
    Album(usize),
    Song(usize, usize),
}

pub struct PlanInfo {
    pub albums: Vec<Album>,
    /// The lines of the list: every album, followed by its songs while it is open.
    pub lines: Vec<ListRow>,
    /// Songs to copy, replacements for damaged ones included.
    pub count: usize,
    pub bytes: u64,
    pub damaged: usize,
    pub matched: usize,
    pub missing_covers: usize,
    pub only: HashSet<u64>,
}

impl PlanInfo {
    pub fn has_work(&self) -> bool {
        self.count > 0 || self.missing_covers > 0
    }

    fn list(&mut self) {
        self.lines.clear();
        for (a, album) in self.albums.iter().enumerate() {
            self.lines.push(ListRow::Album(a));
            if album.open {
                self.lines
                    .extend((0..album.songs.len()).map(|s| ListRow::Song(a, s)));
            }
        }
    }
}

/// Where the Sync view stands; decides what it says and what Enter does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    Stopped,
    Quitting,
    Ejecting,
    Removing,
    Working,
    Ejected,
    NoIpod,
    NoServer,
    NotSignedIn,
    Comparing,
    Ready,
    InSync,
}

/// The name a sync gives the entry that says why it gave up.
pub const STOPPED_EARLY: &str = "Sync stopped early";
/// What the podcast sync calls the episodes that found no room.
pub const NO_ROOM: &str = "Not enough space on the iPod";

/// Why a sync gave up before the end, which decides what to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Full,
    Gone,
    Other,
}

/// How a sync went, put together for the screen.
#[derive(Default)]
pub struct Summary {
    pub books_added: usize,
    pub books_synced: usize,
    pub music: Report,
    pub podcasts: podcast_sync::Report,
    /// Which parts were run.
    pub had_music: bool,
    pub had_podcasts: bool,
    pub cancelled: bool,
    /// Why the sync gave up, if it did.
    pub stopped: Option<Stop>,
    /// What went wrong and why; the reason the sync gave up comes first.
    pub failed: Vec<Failure>,
    /// Songs were to be copied too, and were not.
    pub music_skipped: bool,
}

pub struct Failure {
    pub name: String,
    pub why: String,
    pub podcast: bool,
}

/// Names for a whole part that could not be run.
pub const PODCASTS_PART: &str = "Podcasts";
pub const MUSIC_PART: &str = "Music";
pub const BOOKS_PART: &str = "Audiobooks";

impl Summary {
    fn new(outcome: Outcome, music_planned: bool) -> Self {
        let mut s = Summary::default();
        let mut add = |name: &str, why: &str, podcast: bool| {
            s.failed.push(Failure {
                name: clean(name),
                why: clean(why),
                podcast,
            });
        };
        s.books_synced = outcome.books.synced;
        s.books_added = outcome.books.added;
        if let Some(error) = &outcome.books.error {
            add(BOOKS_PART, error, false);
        }
        match &outcome.podcasts {
            Some(Ok(report)) => report
                .failed
                .iter()
                .for_each(|(name, why)| add(name, why, true)),
            Some(Err(why)) => add(PODCASTS_PART, why, true),
            None => {}
        }
        match &outcome.music {
            Some(Ok(report)) => report
                .failed
                .iter()
                .for_each(|(name, why)| add(name, why, false)),
            Some(Err(why)) => add(MUSIC_PART, why, false),
            None => {}
        }
        s.had_podcasts = outcome.podcasts.is_some();
        s.had_music = outcome.music.is_some();
        s.music_skipped = music_planned && !s.had_music;
        if let Some(Ok(report)) = outcome.podcasts {
            s.podcasts = report;
        }
        if let Some(Ok(report)) = outcome.music {
            s.music = report;
        }
        s.cancelled = outcome.books.cancelled || s.music.cancelled || s.podcasts.cancelled;
        s.failed.sort_by_key(|f| f.name != STOPPED_EARLY);
        // A full or vanished iPod matters more than too many failures in a row.
        s.stopped = s
            .failed
            .iter()
            .filter_map(|f| {
                if f.name == NO_ROOM || (f.name == STOPPED_EARLY && f.why.contains("full")) {
                    Some(Stop::Full)
                } else if f.name != STOPPED_EARLY {
                    None
                } else if f.why.contains("gone or read-only") {
                    Some(Stop::Gone)
                } else {
                    Some(Stop::Other)
                }
            })
            .min_by_key(|s| match s {
                Stop::Gone => 0,
                Stop::Full => 1,
                Stop::Other => 2,
            });
        s
    }

    /// Songs and episodes that did not make it, if that is all that went wrong.
    pub fn missed(&self) -> (usize, usize, bool) {
        let mut songs = 0;
        let mut episodes = 0;
        let mut other = false;
        for f in &self.failed {
            let item = ["download: ", "convert: ", "copy: ", "cover: ", "remove: "]
                .iter()
                .any(|p| f.why.starts_with(p));
            if f.name == STOPPED_EARLY {
            } else if matches!(f.name.as_str(), PODCASTS_PART | MUSIC_PART | BOOKS_PART) {
                other = true;
            } else if !f.podcast {
                songs += 1;
            } else if item {
                episodes += 1;
            } else {
                other = true;
            }
        }
        (songs, episodes, other)
    }
}

/// What the progress bar and the remaining time are measured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    Bytes,
    Songs,
    Covers,
}

/// The measure in use, how far it is and how far it goes.
pub fn measure(p: &Progress) -> (Measure, u64, u64) {
    if p.stage == Stage::Covers || (p.stage == Stage::Saving && p.covers_done > 0) {
        (Measure::Covers, p.covers_done as u64, p.covers_total as u64)
    } else if p.bytes_total > 0 {
        (Measure::Bytes, p.bytes_done, p.bytes_total)
    } else {
        (Measure::Songs, p.done as u64, p.total as u64)
    }
}

/// Something on screen that a click does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The same as pressing the key.
    Key(KeyCode),
    /// A line of the list in the current view.
    Line(usize),
    Answer(bool),
    Remember,
}

/// Selection and scroll position of a list. `height` is set by drawing.
#[derive(Default)]
pub struct Scroll {
    pub selected: usize,
    pub offset: usize,
    pub height: usize,
}

#[derive(Default)]
pub struct Picker {
    pub rows: Vec<Choice>,
    original: Vec<bool>,
    pub scroll: Scroll,
}

impl Picker {
    fn update(&mut self, mut rows: Vec<Choice>) {
        for row in &mut rows {
            row.title = clean(&row.title);
            row.detail = clean(&row.detail);
        }
        self.original = rows.iter().map(|c| c.selected).collect();
        self.rows = rows;
        self.scroll.follow(self.rows.len(), self.scroll.height);
    }

    pub fn dirty(&self) -> bool {
        !self.rows.iter().map(|c| c.selected).eq(self.original.iter().copied())
    }

    fn reset(&mut self) {
        for (row, selected) in self.rows.iter_mut().zip(&self.original) {
            row.selected = *selected;
        }
    }
}

impl Scroll {
    fn step(&mut self, key: KeyCode, len: usize) -> bool {
        let last = len.saturating_sub(1);
        let page = self.height.saturating_sub(1).max(1);
        self.selected = match key {
            KeyCode::Up | KeyCode::Char('k') => self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (self.selected + 1).min(last),
            KeyCode::PageUp => self.selected.saturating_sub(page),
            KeyCode::PageDown => (self.selected + page).min(last),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => last,
            _ => return false,
        };
        true
    }

    /// Keep the selection inside the visible rows.
    pub fn follow(&mut self, len: usize, height: usize) {
        self.height = height;
        self.selected = self.selected.min(len.saturating_sub(1));
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if height > 0 && self.selected >= self.offset + height {
            self.offset = self.selected + 1 - height;
        }
        self.offset = self.offset.min(len.saturating_sub(height));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    Sync(Scope),
    Remove { dbids: Vec<u64>, hidden: usize },
    /// Episodes that are not from Audiobookshelf.
    RemoveOthers(Vec<u64>),
    Eject,
    Quit,
}

pub struct Confirm {
    pub question: Question,
    pub yes: bool,
}

pub struct Prompt {
    pub which: Login,
    pub retry: bool,
    pub value: String,
    pub remember: bool,
    pub on_checkbox: bool,
}

impl Drop for Prompt {
    fn drop(&mut self) {
        text::wipe(&mut self.value);
    }
}

pub struct LogLine {
    pub at: Duration,
    pub error: bool,
    pub text: String,
}

pub struct State {
    cancel: Arc<AtomicBool>,
    start: Instant,
    pub view: View,
    pub pending: VecDeque<Op>,
    pub dead: bool,
    pub quitting: bool,
    quit: bool,
    pub too_small: bool,
    pub help: bool,

    pub ipod: Option<IpodInfo>,
    pub server: Server,
    pub plan: Option<PlanInfo>,
    pub new_scroll: Scroll,
    /// The list of new songs has the keyboard, not the start button.
    pub list_focus: bool,
    pub ejected: bool,
    /// The latest word on what is being done.
    pub status: Option<String>,
    pub ipod_problem: Option<String>,
    pub server_problem: Option<String>,
    pub sync_problem: Option<String>,

    pub rows: Vec<Row>,
    pub showing_books: bool,
    pub other_rows: Vec<Row>,
    /// Indices into `rows` that match the filter.
    pub filtered: Vec<usize>,
    pub filter: String,
    pub editing_filter: bool,
    pub marks: HashSet<u64>,
    pub ipod_scroll: Scroll,
    /// Some song has something to say in the note column.
    pub any_note: bool,

    pub progress: Option<Progress>,
    samples: VecDeque<(Instant, u64)>,
    /// Songs finished during this sync, newest first.
    pub recent: VecDeque<String>,
    /// The current song got as far as being copied.
    copying: bool,
    /// Bytes per second of the last sync, for a better guess next time.
    pub last_speed: Option<f64>,
    pub cancelling: bool,
    pub summary: Option<Summary>,
    pub failed_scroll: Scroll,

    pub log: VecDeque<LogLine>,
    /// Entries scrolled up from the newest.
    pub log_scroll: usize,
    pub message: Option<(bool, String)>,

    pub confirm: Option<Confirm>,
    pub prompt: Option<Prompt>,
    /// Passwords asked for while another box was open, with `retry`.
    waiting: VecDeque<(Login, bool)>,

    /// `None` without an `[audiobookshelf]` section.
    pub pod: Option<Pod>,
    pub checking_books: bool,
    pub books_configured: bool,
    pub book_picker: Picker,
    pub show_picker: Picker,
    pub choosing_shows: bool,
    pub choosing_positions: bool,
    pub episode_picker: Picker,
    pub book_positions: Vec<Bookmark>,
    episode_positions: Vec<Bookmark>,
    pub books: Option<crate::app::BookPreview>,
    /// What the running sync was asked for.
    pub scope: Scope,
    /// The podcast step under way; `None` once the music has its turn.
    pub pod_progress: Option<podcast_sync::Progress>,
    /// The podcasts of the running sync are over.
    pub pods_done: bool,
    /// When the current podcast step began, to show that a long one is alive.
    stage_since: Instant,

    /// False honours NO_COLOR.
    pub color: bool,
    /// What can be clicked, as last drawn; later entries are on top.
    pub hits: Vec<(Rect, Hit)>,
    /// Time of the input being handled.
    now: Instant,
    last_enter: Option<Instant>,
    /// The Enter being handled is not a repeat of an earlier one.
    fresh_enter: bool,
    asked_at: Option<Instant>,
    summary_at: Option<Instant>,
}

fn password_name(which: &Login) -> &'static str {
    match which {
        Login::Navidrome => "music server password",
        Login::Ssh => "SSH password",
        Login::Audiobookshelf { user: Some(_) } => "Audiobookshelf password",
        Login::Audiobookshelf { user: None } => "Audiobookshelf API key",
    }
}

/// The line under the screen while a password box is open.
fn wanted(which: &Login, retry: bool) -> String {
    let name = password_name(which);
    if retry {
        format!("The {name} was refused.")
    } else {
        format!("The {name} is needed.")
    }
}

fn new_prompt(which: Login, retry: bool) -> Prompt {
    Prompt {
        which,
        retry,
        value: String::with_capacity(MAX_PASSWORD),
        remember: false,
        on_checkbox: false,
    }
}

const STOPPED: &str = "wheelsync ran into a problem. Press q to quit, then start it again.";

impl State {
    pub fn new(cancel: Arc<AtomicBool>) -> Self {
        State {
            cancel,
            start: Instant::now(),
            view: View::Sync,
            pending: VecDeque::new(),
            dead: false,
            quitting: false,
            quit: false,
            too_small: false,
            help: false,
            ipod: None,
            server: Server::Unknown,
            plan: None,
            new_scroll: Scroll::default(),
            list_focus: false,
            ejected: false,
            status: None,
            ipod_problem: None,
            server_problem: None,
            sync_problem: None,
            rows: Vec::new(),
            showing_books: false,
            other_rows: Vec::new(),
            filtered: Vec::new(),
            filter: String::new(),
            editing_filter: false,
            marks: HashSet::new(),
            ipod_scroll: Scroll::default(),
            any_note: false,
            progress: None,
            samples: VecDeque::new(),
            recent: VecDeque::new(),
            copying: false,
            last_speed: None,
            cancelling: false,
            summary: None,
            failed_scroll: Scroll::default(),
            log: VecDeque::new(),
            log_scroll: 0,
            message: None,
            confirm: None,
            prompt: None,
            waiting: VecDeque::new(),
            pod: None,
            checking_books: false,
            books_configured: false,
            book_picker: Picker::default(),
            show_picker: Picker::default(),
            choosing_shows: false,
            choosing_positions: false,
            episode_picker: Picker::default(),
            book_positions: Vec::new(),
            episode_positions: Vec::new(),
            books: None,
            scope: Scope::Everything,
            pod_progress: None,
            pods_done: false,
            stage_since: Instant::now(),
            color: true,
            hits: Vec::new(),
            now: Instant::now(),
            last_enter: None,
            fresh_enter: true,
            asked_at: None,
            summary_at: None,
        }
    }

    /// The commands to send when the interface opens.
    pub fn start(&mut self) -> Vec<Command> {
        self.refresh()
    }

    pub fn should_quit(&self) -> bool {
        self.quit
    }

    pub fn busy(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn running(&self, op: Op) -> bool {
        self.pending.contains(&op)
    }

    /// Something on screen moves by itself.
    pub fn animating(&self) -> bool {
        // The other spinners are on screens that wait for the iPod or the podcasts.
        let spinning = self.view == View::Sync
            || (self.view == View::Ipod && self.ipod.is_none() && self.running(Op::OpenIpod))
            || (self.view == View::Podcasts
                && self.pod.as_ref().is_some_and(|p| p.plan.is_none())
                && (self.running(Op::Podcasts) || self.running(Op::OpenIpod)));
        self.busy() && spinning && !self.dead && !self.too_small && self.prompt.is_none()
    }

    /// Time since the interface opened.
    pub fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.start)
    }

    pub fn home(&self) -> Home {
        if self.dead {
            Home::Stopped
        } else if self.quitting {
            Home::Quitting
        } else if self.running(Op::Eject) {
            Home::Ejecting
        } else if self.running(Op::Remove) {
            Home::Removing
        } else if self.running(Op::OpenIpod)
            || self.running(Op::Connect)
            || self.running(Op::Podcasts)
        {
            Home::Working
        } else if self.ejected {
            Home::Ejected
        } else if self.ipod.is_none() {
            Home::NoIpod
        } else if self.has_work(Scope::Everything) {
            // Either side is enough: trouble with one never holds up the other.
            Home::Ready
        } else {
            match self.server {
                Server::Failed if self.server_problem.is_none() => Home::NotSignedIn,
                Server::PasswordNeeded => Home::NotSignedIn,
                Server::Unknown | Server::Failed => Home::NoServer,
                Server::Connecting => Home::Working,
                Server::Connected(_) => match &self.plan {
                    None => Home::Comparing,
                    Some(_) => Home::InSync,
                },
            }
        }
    }

    /// The songs that can be copied now: compared, and the server is there.
    pub fn music_plan(&self) -> Option<&PlanInfo> {
        self.plan
            .as_ref()
            .filter(|_| matches!(self.server, Server::Connected(_)))
    }

    /// The podcasts that can be synced now.
    pub fn pod_plan(&self) -> Option<&PodPlan> {
        let pod = self.pod.as_ref().filter(|p| p.link == Link::SignedIn)?;
        pod.plan.as_ref()
    }

    /// What of the music a sync of this scope would copy.
    pub fn songs_for(&self, scope: Scope) -> Option<&PlanInfo> {
        self.music_plan()
            .filter(|p| matches!(scope, Scope::Everything | Scope::Music) && p.has_work())
    }

    /// What of the podcasts a sync of this scope would do.
    pub fn pods_for(&self, scope: Scope) -> Option<&PodPlan> {
        self.pod_plan()
            .filter(|p| matches!(scope, Scope::Everything | Scope::Podcasts) && p.has_work())
    }

    pub fn book_changes(&self, scope: Scope) -> usize {
        if matches!(scope, Scope::Everything | Scope::Books) {
            self.books.as_ref().map_or(0, |b| b.changes.len())
        } else {
            0
        }
    }

    pub fn has_work(&self, scope: Scope) -> bool {
        self.ipod.is_some() && (self.songs_for(scope).is_some() || self.pods_for(scope).is_some()
            || self.book_changes(scope) > 0)
    }

    /// Roughly what a sync of this scope puts on the iPod.
    pub fn bytes_for(&self, scope: Scope) -> u64 {
        let books = if self.book_changes(scope) > 0 { self.books.as_ref().map_or(0, |b| b.bytes) } else { 0 };
        books.saturating_add(self.songs_for(scope).map_or(0, |p| p.bytes))
            .saturating_add(self.pods_for(scope).map_or(0, |p| p.bytes))
    }

    /// A guess at how long it takes.
    pub fn time_for(&self, scope: Scope, speed: f64) -> Duration {
        let moving = self.bytes_for(scope) as f64 / speed.max(1.0);
        let converting = self
            .pods_for(scope)
            .map_or(0, |p| p.convert_ms / CONVERTED_PER_SECOND / 1000);
        Duration::from_secs_f64((moving + converting as f64).min(1e7))
    }

    pub fn views(&self) -> &'static [View] {
        match (self.pod.is_some(), self.books_configured) {
            (true, true) => &[View::Sync, View::Podcasts, View::Books, View::Ipod, View::Log],
            (true, false) => &[View::Sync, View::Podcasts, View::Ipod, View::Log],
            (false, true) => &[View::Sync, View::Books, View::Ipod, View::Log],
            (false, false) => &[View::Sync, View::Ipod, View::Log],
        }
    }

    /// The number key of a view.
    pub fn number(&self, view: View) -> char {
        let at = self.views().iter().position(|&v| v == view).unwrap_or(0);
        char::from(b'1' + at as u8)
    }

    fn turn(&mut self, back: bool) {
        let views = self.views();
        let at = views.iter().position(|&v| v == self.view).unwrap_or(0);
        let step = if back { views.len() - 1 } else { 1 };
        self.view = views[(at + step) % views.len()];
    }

    /// What is to be copied needs more room than the iPod has.
    pub fn short_of_space(&self, scope: Scope) -> bool {
        self.ipod
            .as_ref()
            .is_some_and(|i| self.bytes_for(scope) > i.space.free)
    }

    /// Something that writes to the iPod or unmounts it is under way.
    fn writing(&self) -> bool {
        self.pending
            .iter()
            .any(|op| matches!(op, Op::Sync | Op::Remove | Op::Eject | Op::Select))
    }

    fn push_log(&mut self, error: bool, text: String, now: Instant) {
        self.log.push_back(LogLine {
            at: now.saturating_duration_since(self.start),
            error,
            text,
        });
        if self.log.len() > MAX_LOG {
            self.log.pop_front();
        } else if self.log_scroll > 0 {
            self.log_scroll += 1; // keep the same lines on screen
        }
    }

    fn note(&mut self, error: bool, text: impl Into<String>) {
        let text = text.into();
        self.message = Some((error, text.clone()));
        self.push_log(error, text, Instant::now());
    }

    pub fn log_error(&mut self, text: String) {
        self.note(true, clean(&text));
    }

    pub fn disconnected(&mut self) {
        if self.dead {
            return;
        }
        self.dead = true;
        self.pending.clear();
        self.waiting.clear();
        self.prompt = None;
        self.confirm = None;
        self.server = Server::Failed;
        self.end_sync();
        self.note(true, STOPPED);
        if self.quitting {
            self.quit = true;
        }
    }

    /// Remove the oldest pending command if it is `op`.
    fn finish(&mut self, op: Op) {
        if self.pending.front() == Some(&op) {
            self.pending.pop_front();
        }
    }

    /// The podcasts answer for themselves, wherever they are in the queue.
    fn finish_podcasts(&mut self) {
        self.pending.retain(|&op| op != Op::Podcasts);
    }

    fn podcasts_failed(&mut self, why: String) {
        self.finish_podcasts();
        if let Some(pod) = &mut self.pod {
            pod.link = Link::Failed;
            pod.problem = Some(why);
            pod.plan = None;
        }
    }

    /// The password box is closed: open the next one, if one is waiting.
    fn next_prompt(&mut self) {
        if let Some((which, retry)) = self.waiting.pop_front() {
            self.message = Some((retry, wanted(&which, retry)));
            self.prompt = Some(new_prompt(which, retry));
        }
    }

    pub fn handle_event(&mut self, event: Event) {
        self.handle_event_at(event, Instant::now());
    }

    pub fn handle_event_at(&mut self, event: Event, now: Instant) {
        match event {
            Event::Status(s) => {
                let s = clean(&s);
                self.status = Some(s.clone());
                self.message = Some((false, s.clone()));
                self.push_log(false, s, now);
            }
            Event::NeedPassword { which, retry } => {
                self.confirm = None;
                self.help = false;
                self.editing_filter = false;
                if which != Login::Navidrome {
                    if let Some(pod) = &mut self.pod {
                        pod.link = Link::NotSignedIn;
                    }
                }
                if !matches!(which, Login::Audiobookshelf { .. }) {
                    self.server = Server::PasswordNeeded;
                }
                // What is half typed for one server is not thrown away for another.
                if self.prompt.as_ref().is_some_and(|p| p.which != which) {
                    let wanted = wanted(&which, retry);
                    self.push_log(retry, wanted, now);
                    self.waiting.retain(|w| w.0 != which);
                    self.waiting.push_back((which, retry));
                } else {
                    self.note(retry, wanted(&which, retry));
                    self.prompt = Some(new_prompt(which, retry));
                }
            }
            Event::Connected { server_tracks } => {
                self.server = Server::Connected(server_tracks);
                self.server_problem = None;
                self.finish(Op::Connect);
                self.message = None;
                self.push_log(
                    false,
                    format!("Connected to the server: {}.", text::songs(server_tracks)),
                    now,
                );
            }
            Event::Ipod {
                name,
                model,
                space,
                tracks,
                books,
            } => {
                self.ipod = Some(IpodInfo {
                    name: clean(&name),
                    model: clean(&model),
                    space,
                });
                self.ipod_problem = None;
                self.ejected = false;
                self.set_tracks(tracks, books);
                self.finish(Op::OpenIpod);
            }
            Event::Plan {
                to_add,
                damaged,
                matched,
                missing_covers,
                only_on_ipod,
            } => self.set_plan(to_add, damaged, matched, missing_covers, only_on_ipod),
            Event::BooksChecking => {
                self.books_configured = true;
                self.checking_books = true;
            }
            Event::Shows(choices) => self.show_picker.update(choices),
            Event::Bookmarks(Scope::Books, rows) => self.book_positions = rows,
            Event::Bookmarks(_, rows) => {
                self.episode_picker.update(rows.iter().map(|r| Choice {
                    id: r.id.clone(), title: r.title.clone(), selected: false, detail: r.detail(),
                }).collect());
                if rows.is_empty() { self.choosing_positions = false; }
                self.episode_positions = rows;
            }
            Event::BookmarkPreviewed => {
                self.finish(Op::Select);
                self.summary = None;
            }
            Event::SelectionSaved => {
                self.finish(Op::Select);
                self.choosing_shows = false;
                self.summary = None;
                self.note(false, "Selection saved. No media changed.");
            }
            Event::Books(mut preview) => {
                self.books_configured = true;
                self.book_picker.update(std::mem::take(&mut preview.choices));
                self.checking_books = false;
                for change in &mut preview.changes {
                    *change = clean(change);
                    self.push_log(false, format!("Audiobooks: {change}"), now);
                }
                for problem in &mut preview.problems {
                    *problem = clean(problem);
                    self.push_log(true, format!("Audiobooks: {problem}"), now);
                }
                self.books = Some(preview);
            }
            Event::PodcastsConfigured => {
                self.pod.get_or_insert_with(Pod::default);
                if self.running(Op::Connect) && !self.running(Op::Podcasts) {
                    self.pending.push_back(Op::Podcasts);
                }
            }
            Event::PodcastsChecking => {
                if self.pod.is_some() && !self.running(Op::Podcasts) {
                    self.pending.push_back(Op::Podcasts);
                }
            }
            Event::Podcasts(preview) => {
                self.finish_podcasts();
                if self.message.as_ref().is_some_and(|m| !m.0) {
                    self.message = None;
                }
                if let Some(pod) = &mut self.pod {
                    pod.link = Link::SignedIn;
                    pod.problem = None;
                    pod.plan = preview.as_ref().map(PodPlan::new);
                }
            }
            Event::PodcastsFailed(why) => {
                self.choosing_positions = false;
                self.episode_picker = Picker::default();
                self.show_picker = Picker::default();
                self.choosing_shows = false;
                let why = clean(&why);
                self.note(true, format!("Podcasts: {why}"));
                self.podcasts_failed(why);
            }
            Event::PodcastProgress(mut p) => {
                if self.running(Op::Sync) {
                    p.episode = clean(&p.episode);
                    self.set_pod_progress(p, now);
                }
            }
            Event::Progress(mut p) => {
                if self.running(Op::Sync) {
                    p.track = clean(&p.track);
                    // The music has its turn.
                    if self.pod_progress.take().is_some() {
                        self.pods_done = true;
                        self.recent.clear();
                        self.samples.clear();
                        self.copying = false;
                    }
                    self.set_progress(p, now);
                }
            }
            Event::SyncDone(outcome) => {
                let music_planned = self.songs_for(self.scope).is_some();
                let summary = Summary::new(outcome, music_planned);
                let what = if summary.cancelled {
                    "Sync cancelled"
                } else {
                    "Sync finished"
                };
                for f in &summary.failed {
                    self.push_log(true, format!("Failed: {}: {}", f.name, f.why), now);
                }
                self.message = None;
                if summary.books_synced + summary.books_added > 0 {
                    self.push_log(false, format!("Audiobooks: {} added, {} positions synced.", summary.books_added, summary.books_synced), now);
                }
                if summary.had_podcasts {
                    let p = &summary.podcasts;
                    for episode in &p.unsaved_positions {
                        self.push_log(true, format!("Removed without confirming listening progress: {}", clean(episode)), now);
                    }
                    self.push_log(
                        false,
                        format!(
                            "Podcasts: {} added, {} removed, {} positions sent, {} received.",
                            text::count(p.added),
                            text::count(p.removed),
                            text::count(p.updated_on_server),
                            text::count(p.updated_on_ipod)
                        ),
                        now,
                    );
                }
                self.push_log(
                    false,
                    format!(
                        "{what}: {} added, {} failed.",
                        text::plural(summary.music.added, "song"),
                        text::count(summary.failed.len())
                    ),
                    now,
                );
                self.end_sync();
                if matches!(
                    self.confirm,
                    Some(Confirm {
                        question: Question::Quit,
                        ..
                    })
                ) {
                    self.confirm = None; // there is no sync left to cancel
                }
                self.summary = Some(summary);
                self.summary_at = Some(now);
                self.failed_scroll = Scroll::default();
                self.finish(Op::Sync);
            }
            Event::Removed(n) => {
                self.finish(Op::Remove);
                self.note(false, format!("Removed {} from the iPod.", text::plural(n, "item")));
            }
            Event::Ejected => {
                self.finish(Op::Eject);
                self.forget_ipod();
                self.summary = None;
                self.ejected = true;
                self.note(false, "Ejected. It is safe to unplug the iPod.");
            }
            Event::Error(e) => {
                let e = clean(&e);
                self.note(true, e.clone());
                match self.pending.pop_front() {
                    Some(Op::OpenIpod) => {
                        self.forget_ipod();
                        self.ipod_problem = Some(e);
                    }
                    Some(Op::Connect) => {
                        self.server = Server::Failed;
                        self.server_problem = Some(e);
                    }
                    Some(Op::Podcasts) => self.podcasts_failed(e),
                    Some(Op::Sync) => {
                        self.end_sync();
                        self.sync_problem = Some(e);
                    }
                    _ => {}
                }
            }
        }
        if self.quitting && !self.writing() {
            self.quit = true;
        }
    }

    fn set_progress(&mut self, p: Progress, now: Instant) {
        let (kind, done, _) = measure(&p);
        match &self.progress {
            Some(old) => {
                if measure(old).0 != kind {
                    self.samples.clear();
                }
                if p.done > old.done {
                    // The count does not say whether it worked, so only songs that got
                    // as far as the copy are listed.
                    if self.copying && !old.track.is_empty() {
                        self.recent.push_front(old.track.clone());
                        self.recent.truncate(MAX_RECENT);
                    }
                    self.copying = false;
                } else if p.stage == Stage::Copying {
                    self.copying = true;
                }
            }
            None => self.copying = p.stage == Stage::Copying,
        }
        if self.samples.back().is_none_or(|s| s.1 != done) {
            self.samples.push_back((now, done));
        }
        while self.samples.len() > 2
            && now.saturating_duration_since(self.samples[1].0) > SPEED_WINDOW
        {
            self.samples.pop_front();
        }
        self.progress = Some(p);
        if kind == Measure::Bytes {
            if let Some((speed, _)) = self.rate(now) {
                self.last_speed = Some(speed);
            }
        }
    }

    fn set_pod_progress(&mut self, p: podcast_sync::Progress, now: Instant) {
        match &self.pod_progress {
            Some(old) => {
                if old.stage != p.stage || old.episode != p.episode {
                    self.stage_since = now;
                }
                if p.done > old.done {
                    // As for songs: only what got as far as the copy.
                    if self.copying && !old.episode.is_empty() {
                        self.recent.push_front(old.episode.clone());
                        self.recent.truncate(MAX_RECENT);
                    }
                    self.copying = false;
                } else if p.stage == podcast_sync::Stage::Copying {
                    self.copying = true;
                }
            }
            None => self.stage_since = now,
        }
        self.pod_progress = Some(p);
    }

    /// How long the current podcast step has been going.
    pub fn step_time(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.stage_since)
    }

    fn end_sync(&mut self) {
        self.pod_progress = None;
        self.pods_done = false;
        self.progress = None;
        self.samples.clear();
        self.recent.clear();
        self.copying = false;
        self.cancelling = false;
    }

    fn forget_ipod(&mut self) {
        self.clear_pickers();
        self.books = None;
        self.ipod = None;
        self.plan = None;
        if let Some(pod) = &mut self.pod {
            pod.plan = None;
        }
        self.showing_books = false;
        self.set_tracks(Vec::new(), Vec::new());
    }

    fn set_tracks(&mut self, tracks: Vec<IpodTrack>, books: Vec<crate::ipod::EpisodeTrack>) {
        let mut keyed: Vec<_> = tracks
            .into_iter()
            .map(|t| {
                let (artist, album, title) = (clean(&t.artist), clean(&t.album), clean(&t.title));
                let key = (
                    artist.to_lowercase(),
                    album.to_lowercase(),
                    t.disc_no,
                    t.track_no,
                    title.to_lowercase(),
                    t.dbid,
                );
                let search = format!("{}\n{}\n{}", key.0, key.1, key.4);
                (
                    key,
                    Row {
                        dbid: t.dbid,
                        artist,
                        album,
                        title,
                        duration_ms: t.duration_ms,
                        damaged: t.damaged,
                        no_cover: !t.has_cover,
                        book_size: None,
                        search,
                    },
                )
            })
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        let songs: Vec<Row> = keyed.into_iter().map(|k| k.1).collect();
        let mut books: Vec<Row> = books.into_iter().map(|book| {
            let title = clean(&book.title);
            Row {
                dbid: book.dbid,
                search: title.to_lowercase(),
                title,
                artist: String::new(),
                album: String::new(),
                duration_ms: book.bookmark_ms as u32,
                book_size: Some(book.size_bytes),
                damaged: book.damaged,
                no_cover: false,
            }
        }).collect();
        books.sort_by(|a, b| a.search.cmp(&b.search));
        let (rows, other) = if self.showing_books { (books, songs) } else { (songs, books) };
        self.other_rows = other;
        let changed = !rows
            .iter()
            .map(|r| r.dbid)
            .eq(self.rows.iter().map(|r| r.dbid));
        self.rows = rows;
        if changed {
            self.marks.clear();
            if matches!(
                self.confirm,
                Some(Confirm {
                    question: Question::Remove { .. } | Question::RemoveOthers(_),
                    ..
                })
            ) {
                self.confirm = None;
            }
        }
        self.apply_filter();
        self.find_notes();
    }

    fn find_notes(&mut self) {
        self.any_note = (!self.showing_books && self.plan.as_ref().is_some_and(|p| !p.only.is_empty()))
            || self.rows.iter().any(|r| r.damaged || r.no_cover);
    }

    fn set_plan(
        &mut self,
        to_add: Vec<ServerTrack>,
        damaged: usize,
        matched: usize,
        missing_covers: usize,
        only: Vec<IpodTrack>,
    ) {
        let count = to_add.len();
        let bytes = to_add.iter().map(|t| t.size_bytes).sum();
        let mut keyed: Vec<_> = to_add
            .into_iter()
            .map(|t| {
                let various = if t.compilation { "Various artists" } else { "" };
                let artist = [
                    t.album_artist.as_deref().unwrap_or_default(),
                    various,
                    &t.artist,
                ]
                .into_iter()
                .map(clean)
                .find(|a| !a.trim().is_empty())
                .unwrap_or_else(|| "Unknown artist".into());
                let mut album = clean(&t.album);
                if album.trim().is_empty() {
                    album = "Unknown album".into();
                }
                let title = clean(&t.title);
                let key = (
                    artist.to_lowercase(),
                    album.to_lowercase(),
                    t.disc_no,
                    t.track_no,
                    title.to_lowercase(),
                );
                let size = t.size_bytes;
                (key, artist, album, NewSong { title, size })
            })
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        // Albums the user opened stay open when the list is compared again.
        let open: HashSet<(String, String)> = self
            .plan
            .iter()
            .flat_map(|p| &p.albums)
            .filter(|a| a.open)
            .map(|a| (a.artist.clone(), a.name.clone()))
            .collect();
        let mut albums: Vec<Album> = Vec::new();
        for (_, artist, name, song) in keyed {
            if albums
                .last()
                .is_none_or(|a| a.artist != artist || a.name != name)
            {
                let open = open.contains(&(artist.clone(), name.clone()));
                albums.push(Album {
                    artist,
                    name,
                    songs: Vec::new(),
                    bytes: 0,
                    open,
                });
            }
            if let Some(album) = albums.last_mut() {
                album.bytes += song.size;
                album.songs.push(song);
            }
        }
        let mut plan = PlanInfo {
            albums,
            lines: Vec::new(),
            count,
            bytes,
            damaged,
            matched,
            missing_covers,
            only: only.iter().map(|t| t.dbid).collect(),
        };
        plan.list();
        if plan.lines.is_empty() {
            self.list_focus = false;
        }
        self.plan = Some(plan);
        self.find_notes();
    }

    fn apply_filter(&mut self) {
        let filter = self.filter.to_lowercase();
        let words: Vec<&str> = filter.split_whitespace().collect();
        self.filtered = (0..self.rows.len())
            .filter(|&i| words.iter().all(|w| self.rows[i].search.contains(w)))
            .collect();
        self.ipod_scroll.selected = self
            .ipod_scroll
            .selected
            .min(self.filtered.len().saturating_sub(1));
    }

    /// Speed (in the current `measure` per second) and time left, once there is enough
    /// to go by.
    pub fn rate(&self, now: Instant) -> Option<(f64, Duration)> {
        let (_, done, total) = measure(self.progress.as_ref()?);
        let (first, last) = (self.samples.front()?, self.samples.back()?);
        let time = now.saturating_duration_since(first.0);
        let moved = last.1.saturating_sub(first.1);
        if time < SPEED_MIN || moved == 0 {
            return None;
        }
        let speed = moved as f64 / time.as_secs_f64();
        let left = total.saturating_sub(done) as f64 / speed;
        Some((speed, Duration::from_secs_f64(left.min(1e7))))
    }

    fn send(&mut self, op: Op, command: Command) -> Vec<Command> {
        self.pending.push_back(op);
        vec![command]
    }

    fn clear_pickers(&mut self) {
        self.choosing_positions = false;
        self.episode_picker = Picker::default();
        self.book_positions.clear();
        self.episode_positions.clear();
        self.book_picker = Picker::default();
        self.show_picker = Picker::default();
        self.choosing_shows = false;
    }

    fn refresh(&mut self) -> Vec<Command> {
        self.clear_pickers();
        self.checking_books |= self.books.take().is_some();
        self.server = Server::Connecting;
        self.ejected = false;
        self.list_focus = false;
        self.status = None;
        self.ipod_problem = None;
        self.server_problem = None;
        self.sync_problem = None;
        self.pending.extend([Op::OpenIpod, Op::Connect]);
        if let Some(pod) = &mut self.pod {
            *pod = Pod::default();
            self.pending.push_back(Op::Podcasts);
        }
        self.waiting.clear();
        vec![Command::OpenIpod, Command::Connect]
    }

    /// False, with a message, if no new work may be started now.
    fn idle(&mut self) -> bool {
        if self.dead {
            self.note(true, STOPPED);
        } else if self.busy() {
            self.message = Some((
                false,
                "Busy. Try again when the current step is done.".into(),
            ));
        }
        !self.dead && !self.busy()
    }

    fn ask(&mut self, question: Question) {
        self.asked_at = Some(self.now);
        self.confirm = Some(Confirm {
            question,
            yes: false,
        });
    }

    fn request_quit(&mut self) {
        if self.quitting {
        } else if self.running(Op::Sync) {
            self.ask(Question::Quit);
        } else {
            self.start_quit();
        }
    }

    fn start_quit(&mut self) {
        self.quitting = true;
        if self.running(Op::Sync) {
            self.cancel_sync();
        }
        if self.writing() {
            self.note(false, "Quitting when the current step is done.");
        } else {
            self.quit = true;
        }
    }

    fn cancel_sync(&mut self) {
        if !self.cancelling {
            self.cancelling = true;
            self.cancel.store(true, Ordering::SeqCst);
            self.note(false, "Cancelling: finishing the current step.");
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Command> {
        self.handle_key_at(key, Instant::now())
    }

    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Vec<Command> {
        if key.kind != KeyEventKind::Press {
            return Vec::new();
        }
        self.now = now;
        if key.code == KeyCode::Enter {
            let recent = |t: Option<Instant>| {
                t.is_some_and(|t| now.saturating_duration_since(t) < ENTER_GAP)
            };
            self.fresh_enter = !recent(self.last_enter) && !recent(self.summary_at);
            self.last_enter = Some(now);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            if self
                .confirm
                .as_ref()
                .is_none_or(|c| c.question != Question::Quit)
            {
                self.help = false;
                // The question must be reachable, so a password prompt gives way.
                self.prompt = None;
                self.waiting.clear();
                self.request_quit();
            }
            return Vec::new();
        }
        // Nothing hidden may be operated while the screen only says "too small".
        if self.too_small {
            match (&self.confirm, key.code) {
                (
                    Some(Confirm {
                        question: Question::Quit,
                        ..
                    }),
                    KeyCode::Char('y'),
                ) => return self.answer(true),
                (
                    Some(Confirm {
                        question: Question::Quit,
                        ..
                    }),
                    KeyCode::Char('n') | KeyCode::Esc,
                ) => self.confirm = None,
                (_, KeyCode::Char('q')) if self.prompt.is_none() => self.request_quit(),
                _ => {}
            }
            return Vec::new();
        }
        if self.prompt.is_some() {
            return self.prompt_key(key);
        }
        // Control and Alt combinations are not commands.
        if ctrl || key.modifiers.contains(KeyModifiers::ALT) {
            if ctrl && key.code == KeyCode::Char('u') && self.editing_filter {
                self.filter.clear();
                self.apply_filter();
            }
            return Vec::new();
        }
        if self.confirm.is_some() {
            return self.confirm_key(key.code);
        }
        if self.help {
            self.help = false;
            return Vec::new();
        }
        if self.editing_filter {
            return self.filter_key(key.code);
        }
        if self.picking() && !self.busy() && !self.dead && self.picker().dirty() {
            return self.picker_key(key.code);
        }
        match key.code {
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Char(c @ '1'..='9') => {
                if let Some(&view) = self.views().get(c as usize - '1' as usize) {
                    self.view = view;
                }
            }
            KeyCode::Tab => self.turn(false),
            KeyCode::BackTab => self.turn(true),
            KeyCode::Char('r') => {
                if self.idle() {
                    self.summary = None;
                    return self.refresh();
                }
            }
            KeyCode::Char('e') => {
                if !self.idle() {
                } else if self.ipod.is_none() {
                    self.note(false, "There is no iPod to eject.");
                } else {
                    self.ask(Question::Eject);
                }
            }
            code if self.picking() && !self.busy() && !self.dead => return self.picker_key(code),
            code => match self.view {
                View::Sync => return self.sync_key(code),
                View::Podcasts => return self.podcasts_key(code),
                View::Books if self.running(Op::Sync) && matches!(code, KeyCode::Char('c') | KeyCode::Esc) => self.cancel_sync(),
                View::Books => {}
                View::Ipod => self.ipod_key(code),
                View::Log => self.log_key(code),
            },
        }
        Vec::new()
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Vec<Command> {
        self.handle_mouse_at(mouse, Instant::now())
    }

    /// A click does what the key it stands for does, with the same checks.
    pub fn handle_mouse_at(&mut self, mouse: MouseEvent, now: Instant) -> Vec<Command> {
        if self.too_small {
            return Vec::new();
        }
        self.now = now;
        let overlay = self.help || self.confirm.is_some() || self.prompt.is_some();
        match mouse.kind {
            MouseEventKind::ScrollUp if !overlay => self.wheel(false),
            MouseEventKind::ScrollDown if !overlay => self.wheel(true),
            MouseEventKind::Down(MouseButton::Left) => {
                if self.help {
                    self.help = false;
                    return Vec::new();
                }
                let at = Position::new(mouse.column, mouse.row);
                let Some(hit) = self
                    .hits
                    .iter()
                    .rev()
                    .find(|h| h.0.contains(at))
                    .map(|h| h.1)
                else {
                    return Vec::new();
                };
                let just = |t: Option<Instant>, gap: Duration| {
                    t.is_some_and(|t| now.saturating_duration_since(t) < gap)
                };
                if just(self.summary_at, ENTER_GAP) {
                    return Vec::new();
                }
                match hit {
                    Hit::Key(code) => {
                        return self.handle_key_at(KeyEvent::new(code, KeyModifiers::NONE), now)
                    }
                    Hit::Answer(yes) if !just(self.asked_at, CLICK_GAP) => return self.answer(yes),
                    Hit::Answer(_) => {}
                    Hit::Remember => {
                        if let Some(prompt) = &mut self.prompt {
                            prompt.remember = !prompt.remember;
                        }
                    }
                    Hit::Line(i) if !overlay => self.click_line(i, mouse.column),
                    Hit::Line(_) => {}
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Select a line; a second click opens an album or marks a song.
    fn click_line(&mut self, i: usize, column: u16) {
        if self.picking() && !self.busy() {
            let positions = self.view == View::Podcasts && self.choosing_positions;
            let picker = self.picker_mut();
            if let Some(row) = picker.rows.get_mut(i) {
                picker.scroll.selected = i;
                if !positions { row.selected = !row.selected; }
            }
            return;
        }
        match self.view {
            View::Sync => {
                if self.list_focus && self.new_scroll.selected == i {
                    self.fold(None);
                } else {
                    self.list_focus = true;
                    self.new_scroll.selected = i;
                }
            }
            View::Ipod => {
                let again = self.ipod_scroll.selected == i;
                self.editing_filter = false;
                self.ipod_scroll.selected = i;
                // The box at the start of the line marks at once.
                let on_box = self
                    .hits
                    .iter()
                    .any(|h| h.1 == Hit::Line(i) && column < h.0.x + 6);
                if again || on_box {
                    self.toggle_mark();
                }
            }
            View::Books | View::Podcasts | View::Log => {}
        }
    }

    fn wheel(&mut self, down: bool) {
        let step = |at: usize, len: usize| {
            if down {
                (at + WHEEL).min(len.saturating_sub(1))
            } else {
                at.saturating_sub(WHEEL)
            }
        };
        if self.picking() {
            let picker = self.picker_mut();
            picker.scroll.selected = step(picker.scroll.selected, picker.rows.len());
            return;
        }
        match self.view {
            View::Books => {}
            View::Ipod => {
                self.ipod_scroll.selected = step(self.ipod_scroll.selected, self.filtered.len());
            }
            View::Podcasts => {
                if let Some(pod) = &mut self.pod {
                    let len = pod.plan.as_ref().map_or(0, |p| p.lines.len());
                    pod.offset = step(pod.offset, len.saturating_sub(pod.height) + 1);
                }
            }
            View::Log => {
                // Down is towards the newest, which counts as zero.
                self.log_scroll = if down {
                    self.log_scroll.saturating_sub(WHEEL)
                } else {
                    (self.log_scroll + WHEEL).min(self.log.len().saturating_sub(1))
                };
            }
            View::Sync => {
                if let Some(report) = &self.summary {
                    let s = &mut self.failed_scroll;
                    s.selected = if down {
                        (s.selected + 1).min(report.failed.len().saturating_sub(1))
                    } else {
                        s.selected.saturating_sub(1)
                    };
                } else if let Some(plan) = self.plan.as_ref().filter(|_| !self.running(Op::Sync)) {
                    let len = plan.lines.len();
                    let s = &mut self.new_scroll;
                    if self.list_focus {
                        s.selected = step(s.selected, len);
                    } else {
                        s.offset = step(s.offset, len.saturating_sub(s.height) + 1);
                    }
                }
            }
        }
    }

    fn sync_key(&mut self, code: KeyCode) -> Vec<Command> {
        if self.running(Op::Sync) {
            if matches!(code, KeyCode::Char('c') | KeyCode::Esc) {
                self.cancel_sync();
            }
            return Vec::new();
        }
        if code == KeyCode::Char('s') {
            // On the done screen it means again, with what was tried.
            let scope = if self.summary.is_some() {
                self.scope
            } else {
                Scope::Everything
            };
            return self.request_sync(scope);
        }
        if let Some(report) = &self.summary {
            match code {
                KeyCode::Enter if !self.fresh_enter => {}
                KeyCode::Enter | KeyCode::Esc => self.summary = None,
                _ => {
                    self.failed_scroll.step(code, report.failed.len());
                }
            }
            return Vec::new();
        }
        let listed = self.music_plan().map_or(0, |p| p.lines.len());
        if self.list_focus && self.home() == Home::Ready {
            match code {
                KeyCode::Esc => self.list_focus = false,
                KeyCode::Up | KeyCode::Char('k') if self.new_scroll.selected == 0 => {
                    self.list_focus = false
                }
                KeyCode::Enter | KeyCode::Char(' ') => self.fold(None),
                KeyCode::Right | KeyCode::Char('l') => self.fold(Some(true)),
                KeyCode::Left | KeyCode::Char('h') => self.fold(Some(false)),
                _ => {
                    self.new_scroll.step(code, listed);
                }
            }
            return Vec::new();
        }
        match code {
            KeyCode::Enter if self.fresh_enter => return self.suggested(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown | KeyCode::Right
                if listed > 0 && self.home() == Home::Ready =>
            {
                self.list_focus = true;
                self.new_scroll.selected = self.new_scroll.offset;
            }
            _ => {}
        }
        Vec::new()
    }

    pub fn picking(&self) -> bool {
        self.view == View::Books || (self.view == View::Podcasts && (self.choosing_shows || self.choosing_positions))
    }

    pub fn picker(&self) -> &Picker {
        if self.view == View::Books { &self.book_picker }
        else if self.choosing_positions { &self.episode_picker } else { &self.show_picker }
    }

    pub fn picker_mut(&mut self) -> &mut Picker {
        if self.view == View::Books { &mut self.book_picker }
        else if self.choosing_positions { &mut self.episode_picker } else { &mut self.show_picker }
    }

    fn picker_key(&mut self, code: KeyCode) -> Vec<Command> {
        let books = self.view == View::Books;
        let scope = if books { Scope::Books } else { Scope::Podcasts };
        let positions = !books && self.choosing_positions;
        if (books || positions) && code == KeyCode::Char('b') && !self.picker().dirty() {
            let picker = self.picker();
            let rows = if books { &self.book_positions } else { &self.episode_positions };
            if let Some(mut row) = picker.rows.get(picker.scroll.selected)
                .and_then(|c| rows.iter().find(|r| r.id == c.id)).cloned() {
                if Some(row.local) == row.remote && !row.conflict {
                    self.note(false, "Both positions already match.");
                    return Vec::new();
                }
                row.cycle();
                return self.send(Op::Select, Command::Bookmark(scope, row));
            }
            self.note(false, "Select a linked book and save first.");
            return Vec::new();
        }
        let picker = self.picker_mut();
        if picker.scroll.step(code, picker.rows.len()) { return Vec::new(); }
        if positions {
            if matches!(code, KeyCode::Esc | KeyCode::Enter) { self.choosing_positions = false; }
            return Vec::new();
        }
        match code {
            KeyCode::Char(' ') => {
                if let Some(row) = picker.rows.get_mut(picker.scroll.selected) {
                    row.selected = !row.selected;
                }
            }
            KeyCode::Char('a' | 'u') => {
                for row in &mut picker.rows { row.selected = code == KeyCode::Char('a'); }
            }
            KeyCode::Esc => {
                picker.reset();
                self.choosing_shows = false;
                self.message = None;
            }
            KeyCode::Enter if picker.dirty() => {
                // Save checked defaults too, but only a checked → unchecked
                // transition authorizes removing a podcast from the iPod.
                let choices = picker.rows.iter().zip(picker.original.iter().copied())
                    .filter(|(row, was_checked)| books || row.selected || *was_checked)
                    .map(|(row, _)| row.clone())
                    .collect();
                return self.send(Op::Select, Command::Select { scope, choices });
            }
            _ if picker.dirty() => self.message = Some((false, "Enter to save your choices or Esc to discard.".into())),
            KeyCode::Enter | KeyCode::Char('p') if !books => self.choosing_shows = false,
            KeyCode::Enter | KeyCode::Char('s') if books && (code != KeyCode::Enter || self.fresh_enter) => return self.request_sync(scope),
            _ => {}
        }
        Vec::new()
    }

    fn podcasts_key(&mut self, code: KeyCode) -> Vec<Command> {
        if self.running(Op::Sync) {
            if matches!(code, KeyCode::Char('c') | KeyCode::Esc) {
                self.cancel_sync();
            }
            return Vec::new();
        }
        let link = self.pod.as_ref().map(|p| p.link);
        let commands = match code {
            KeyCode::Char('b') if !self.busy() && !self.episode_picker.rows.is_empty() => {
                self.choosing_positions = true;
                Vec::new()
            }
            KeyCode::Char('p') if !self.busy() && !self.show_picker.rows.is_empty() => {
                self.choosing_shows = true;
                Vec::new()
            }
            KeyCode::Char('s') => self.request_sync(Scope::Podcasts),
            KeyCode::Char('d') => {
                let others = self.pod_plan().map(|p| p.others.clone()).unwrap_or_default();
                if self.idle() && self.ipod.is_some() && !others.is_empty() {
                    self.ask(Question::RemoveOthers(others));
                }
                Vec::new()
            }
            KeyCode::Enter if !self.fresh_enter => Vec::new(),
            KeyCode::Enter => {
                if self.busy() || self.dead {
                    Vec::new()
                } else if self.ipod.is_none() || link != Some(Link::SignedIn) {
                    self.refresh()
                } else if self.has_work(Scope::Podcasts) {
                    self.request_sync(Scope::Podcasts)
                } else {
                    self.ask(Question::Eject);
                    Vec::new()
                }
            }
            _ => {
                if let Some(pod) = &mut self.pod {
                    let len = pod.plan.as_ref().map_or(0, |p| p.lines.len());
                    let last = len.saturating_sub(pod.height);
                    let page = pod.height.saturating_sub(1).max(1);
                    pod.offset = match code {
                        KeyCode::Up | KeyCode::Char('k') => pod.offset.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => pod.offset + 1,
                        KeyCode::PageUp => pod.offset.saturating_sub(page),
                        KeyCode::PageDown => pod.offset + page,
                        KeyCode::Home | KeyCode::Char('g') => 0,
                        KeyCode::End | KeyCode::Char('G') => last,
                        _ => pod.offset,
                    }
                    .min(last);
                }
                Vec::new()
            }
        };
        // What is under way is shown in one place.
        if self.running(Op::Sync) {
            self.view = View::Sync;
        }
        commands
    }

    /// What Enter does: the next step the screen suggests.
    fn suggested(&mut self) -> Vec<Command> {
        match self.home() {
            Home::Ready => return self.request_sync(Scope::Everything),
            Home::InSync => self.ask(Question::Eject),
            Home::NoIpod | Home::NoServer | Home::NotSignedIn => {
                if self.idle() {
                    return self.refresh();
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// The preview includes finished, outdated and deselected episodes.
    fn request_sync(&mut self, scope: Scope) -> Vec<Command> {
        let compared = (matches!(scope, Scope::Music | Scope::Everything) && self.music_plan().is_some())
            || (matches!(scope, Scope::Books | Scope::Everything) && self.books.is_some())
            || (matches!(scope, Scope::Podcasts | Scope::Everything) && self.pod_plan().is_some());
        if !self.idle() {
        } else if self.ipod.is_none() {
            self.note(true, "No iPod. Connect it and press r.");
        } else if !compared {
            self.note(true, "Not compared with the server yet. Press r.");
        } else if !self.has_work(scope) {
            self.note(false, "Nothing new to sync.");
        } else if self.short_of_space(scope) {
            self.ask(Question::Sync(scope));
        } else {
            return self.start_sync(scope);
        }
        Vec::new()
    }

    fn start_sync(&mut self, scope: Scope) -> Vec<Command> {
        self.view = View::Sync;
        self.cancel.store(false, Ordering::SeqCst);
        self.end_sync();
        self.scope = scope;
        self.summary = None;
        self.sync_problem = None;
        self.list_focus = false;
        self.message = None;
        self.send(Op::Sync, Command::Sync(scope))
    }

    /// Open (`Some(true)`), close or toggle the selected album.
    fn fold(&mut self, open: Option<bool>) {
        let Some(plan) = &mut self.plan else { return };
        let (a, on_song) = match plan.lines.get(self.new_scroll.selected) {
            Some(&ListRow::Album(a)) => (a, false),
            Some(&ListRow::Song(a, _)) => (a, true),
            None => return,
        };
        // On a song only "close" means something: it closes the song's album.
        if on_song && open != Some(false) {
            return;
        }
        let album = &mut plan.albums[a];
        album.open = open.unwrap_or(!album.open);
        plan.list();
        if let Some(line) = plan.lines.iter().position(|&l| l == ListRow::Album(a)) {
            self.new_scroll.selected = line;
        }
    }

    fn toggle_mark(&mut self) {
        if let Some(&i) = self.filtered.get(self.ipod_scroll.selected) {
            let dbid = self.rows[i].dbid;
            if !self.marks.remove(&dbid) {
                self.marks.insert(dbid);
            }
        }
    }

    fn ipod_key(&mut self, code: KeyCode) {
        if self.ipod_scroll.step(code, self.filtered.len()) {
            return;
        }
        match code {
            KeyCode::Char('b') if self.ipod.is_some() && (self.showing_books || !self.other_rows.is_empty()) => {
                self.showing_books = !self.showing_books;
                std::mem::swap(&mut self.rows, &mut self.other_rows);
                self.marks.clear();
                self.filter.clear();
                self.ipod_scroll = Scroll::default();
                self.apply_filter();
                self.find_notes();
            }
            KeyCode::Char('/') => self.editing_filter = true,
            KeyCode::Esc => {
                self.filter.clear();
                self.apply_filter();
            }
            KeyCode::Char(' ') => {
                self.toggle_mark();
                self.ipod_scroll.step(KeyCode::Down, self.filtered.len());
            }
            KeyCode::Char('a') => self
                .marks
                .extend(self.filtered.iter().map(|&i| self.rows[i].dbid)),
            KeyCode::Char('o') if !self.showing_books => self.mark_only_here(),
            KeyCode::Char('u') => self.marks.clear(),
            KeyCode::Char('d') | KeyCode::Delete => {
                if !self.idle() {
                    return;
                }
                let dbids: Vec<u64> = if self.marks.is_empty() {
                    self.filtered
                        .get(self.ipod_scroll.selected)
                        .map(|&i| self.rows[i].dbid)
                        .into_iter()
                        .collect()
                } else {
                    self.rows
                        .iter()
                        .map(|r| r.dbid)
                        .filter(|d| self.marks.contains(d))
                        .collect()
                };
                if dbids.is_empty() {
                    return;
                }
                let shown = self
                    .filtered
                    .iter()
                    .filter(|&&i| self.marks.contains(&self.rows[i].dbid))
                    .count();
                let hidden = self.marks.len().saturating_sub(shown);
                self.ask(Question::Remove { dbids, hidden });
            }
            _ => {}
        }
    }

    /// Mark the shown songs that the server does not have.
    fn mark_only_here(&mut self) {
        let Some(plan) = &self.plan else {
            self.note(false, "Not compared with the server yet.");
            return;
        };
        let found: Vec<u64> = self
            .filtered
            .iter()
            .map(|&i| self.rows[i].dbid)
            .filter(|d| plan.only.contains(d))
            .collect();
        let n = found.len();
        self.marks.extend(found);
        let text = match n {
            0 => "Every song shown is also on your server.".into(),
            1 => "Marked 1 song that is only on this iPod.".into(),
            _ => format!("Marked {} that are only on this iPod.", text::songs(n)),
        };
        self.message = Some((false, text));
    }

    fn filter_key(&mut self, code: KeyCode) -> Vec<Command> {
        match code {
            KeyCode::Enter => self.editing_filter = false,
            KeyCode::Tab | KeyCode::BackTab => {
                self.editing_filter = false;
                self.turn(code == KeyCode::BackTab);
            }
            KeyCode::Esc => {
                self.editing_filter = false;
                self.filter.clear();
                self.apply_filter();
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.apply_filter();
            }
            KeyCode::Char(c) if !c.is_control() && self.filter.len() < 100 => {
                self.filter.push(c);
                self.ipod_scroll.selected = 0;
                self.apply_filter();
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                self.ipod_scroll.step(code, self.filtered.len());
            }
            _ => {}
        }
        Vec::new()
    }

    fn log_key(&mut self, code: KeyCode) {
        let last = self.log.len().saturating_sub(1);
        self.log_scroll = match code {
            KeyCode::Up | KeyCode::Char('k') => self.log_scroll + 1,
            KeyCode::Down | KeyCode::Char('j') => self.log_scroll.saturating_sub(1),
            KeyCode::PageUp => self.log_scroll + 10,
            KeyCode::PageDown => self.log_scroll.saturating_sub(10),
            KeyCode::Home | KeyCode::Char('g') => last,
            KeyCode::End | KeyCode::Char('G') => 0,
            _ => self.log_scroll,
        }
        .min(last);
    }

    fn confirm_key(&mut self, code: KeyCode) -> Vec<Command> {
        let Some(confirm) = &mut self.confirm else {
            return Vec::new();
        };
        match code {
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                confirm.yes = !confirm.yes
            }
            KeyCode::Enter if self.fresh_enter => {
                let yes = confirm.yes;
                return self.answer(yes);
            }
            KeyCode::Char('y') => return self.answer(true),
            KeyCode::Char('n') | KeyCode::Esc => self.confirm = None,
            _ => {}
        }
        Vec::new()
    }

    fn answer(&mut self, yes: bool) -> Vec<Command> {
        let Some(confirm) = self.confirm.take() else {
            return Vec::new();
        };
        if !yes {
            return Vec::new();
        }
        match confirm.question {
            Question::Quit => self.start_quit(),
            _ if !self.idle() => {}
            Question::Sync(scope) => return self.start_sync(scope),
            Question::Remove { dbids, .. } | Question::RemoveOthers(dbids) => {
                return self.send(Op::Remove, Command::Remove(dbids))
            }
            Question::Eject => return self.send(Op::Eject, Command::Eject),
        }
        Vec::new()
    }

    fn prompt_key(&mut self, key: KeyEvent) -> Vec<Command> {
        let Some(prompt) = &mut self.prompt else {
            return Vec::new();
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                prompt.on_checkbox = !prompt.on_checkbox
            }
            KeyCode::Char('u') if ctrl => prompt.value.clear(),
            KeyCode::Char(' ') if prompt.on_checkbox => prompt.remember = !prompt.remember,
            // AltGr may be reported as Control+Alt; either one alone is a shortcut.
            KeyCode::Char(c) if !prompt.on_checkbox && ctrl == alt && !c.is_control() => {
                if prompt.value.len() + c.len_utf8() <= MAX_PASSWORD {
                    prompt.value.push(c);
                }
            }
            KeyCode::Backspace if !prompt.on_checkbox => {
                prompt.value.pop();
            }
            // An empty one can only be a stray Enter.
            KeyCode::Enter if !prompt.value.is_empty() => {
                let which = prompt.which.clone();
                let command = Command::Password {
                    which: which.clone(),
                    value: std::mem::take(&mut prompt.value),
                    remember: prompt.remember,
                };
                self.prompt = None;
                if !matches!(which, Login::Audiobookshelf { .. }) {
                    self.server = Server::Connecting;
                }
                if which != Login::Navidrome {
                    if let Some(pod) = &mut self.pod {
                        pod.link = Link::Connecting;
                    }
                }
                self.next_prompt();
                return vec![command];
            }
            KeyCode::Esc => {
                let which = prompt.which.clone();
                self.prompt = None;
                // Without the tunnel there is neither; otherwise only one side waits.
                if !matches!(which, Login::Audiobookshelf { .. }) {
                    self.server = Server::Failed;
                    self.server_problem = None;
                    self.pending.retain(|&op| op != Op::Connect);
                }
                if which != Login::Navidrome {
                    self.finish_podcasts();
                    if let Some(pod) = &mut self.pod {
                        pod.link = Link::NotSignedIn;
                    }
                }
                self.note(false, "No password entered. Press r to try again.");
                self.next_prompt();
            }
            _ => {}
        }
        Vec::new()
    }
}
