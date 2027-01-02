//! Background worker behind the TUI. It alone owns the tunnel, the clients and the iPod.
//!
//! Navidrome, Audiobookshelf and Storyteller share the SSH connection and the
//! open iPod. Each has its own login and reports its own failures.
use crate::audiobookshelf;
use crate::config::{Audiobookshelf, Config};
use crate::device::{self, Device, Space};
use crate::ipod::Ipod;
use crate::model::{IpodTrack, ServerTrack};
use crate::plan::{self, Plan};
use crate::podcast_sync;
use crate::secrets::{self, Secret};
use crate::selection::{Bookmark, Choice, Selection, Source};
use crate::storyteller;
use crate::subsonic::{Client, WrongLogin};
use crate::sync::{self, Progress, Report};
use crate::tunnel::{self, Auth, Routes, TunnelError};
use anyhow::{anyhow, bail, Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

/// A password, or an API key, that the worker may ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Login {
    Ssh,
    Navidrome,
    /// `user` is `None` when an API key is wanted.
    Audiobookshelf { user: Option<String> },
}

/// What a sync copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Everything,
    Books,
    Podcasts,
    Music,
}

/// TUI to worker.
#[derive(Debug, Clone)]
pub enum Command {
    /// Connect to the servers and compare. Also used to retry.
    Connect,
    /// Answer to `Event::NeedPassword`.
    Password { which: Login, value: String, remember: bool },
    /// Look for the iPod, mount it if necessary, read its tracks.
    OpenIpod,
    /// Bookmarks, podcasts (positions, removals, episodes), then new songs, damaged ones
    /// and missing covers. Removes no songs.
    Sync(Scope),
    Bookmark(Scope, Bookmark),
    Select { scope: Scope, choices: Vec<Choice> },
    /// Remove these tracks (by dbid) from the iPod. The TUI has already confirmed.
    Remove(Vec<u64>),
    Eject,
    Quit,
}

/// How a sync went. `None`: that part was not run.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub books: BookReport,
    pub podcasts: Option<Result<podcast_sync::Report, String>>,
    pub music: Option<Result<Report, String>>,
}

#[derive(Debug, Clone, Default)]
pub struct BookReport {
    pub cancelled: bool,
    pub synced: usize,
    pub added: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BookPreview {
    pub choices: Vec<Choice>,
    pub bytes: u64,
    pub downloads: usize,
    pub linked: usize,
    pub changes: Vec<String>,
    pub problems: Vec<String>,
}

/// Worker to TUI.
#[derive(Debug, Clone)]
pub enum Event {
    /// Short status line, e.g. "Opening tunnel to musicbox".
    Status(String),
    /// `retry` is true if the previous password was refused.
    NeedPassword { which: Login, retry: bool },
    Connected { server_tracks: usize },
    Ipod {
        name: String,
        model: String,
        space: Space,
        tracks: Vec<IpodTrack>,
        books: Vec<crate::ipod::EpisodeTrack>,
    },
    /// Sent whenever server and iPod are both known, and again after changes.
    Plan {
        /// New songs and replacements for damaged ones.
        to_add: Vec<ServerTrack>,
        /// How many of `to_add` replace a damaged copy.
        damaged: usize,
        matched: usize,
        /// Songs on the iPod that a sync will give their missing cover.
        missing_covers: usize,
        only_on_ipod: Vec<IpodTrack>,
    },
    /// Sent first of all, and only if the config has an `[audiobookshelf]` section.
    PodcastsConfigured,
    BooksChecking,
    Books(BookPreview),
    Shows(Vec<Choice>),
    SelectionSaved,
    Bookmarks(Scope, Vec<Bookmark>),
    BookmarkPreviewed,
    /// The podcasts are being looked at again; `Podcasts` or `PodcastsFailed` follows.
    PodcastsChecking,
    /// What a podcast sync would do. `None`: signed in, but there is no iPod to compare.
    Podcasts(Option<podcast_sync::Preview>),
    /// The podcast server cannot be used; the music is not affected.
    PodcastsFailed(String),
    PodcastProgress(podcast_sync::Progress),
    /// Progress of the music.
    Progress(Progress),
    SyncDone(Outcome),
    Removed(usize),
    Ejected,
    /// The current operation failed; the worker stays usable.
    Error(String),
}

/// Finds the iPod and says where it is mounted.
type Finder = Box<dyn Fn(&Config) -> Result<(Device, PathBuf)> + Send>;

/// What the worker takes from the computer it runs on. Only tests change the default.
#[doc(hidden)]
pub struct Hooks {
    pub find_ipod: Finder,
    /// Read and write stored passwords.
    pub keyring: bool,
}

impl Default for Hooks {
    fn default() -> Self {
        Self { find_ipod: Box::new(find_ipod), keyring: true }
    }
}

/// Run until `Command::Quit` or the TUI hangs up. `cancel` is set by the TUI during a sync.
pub fn worker(config: Config, commands: Receiver<Command>, events: Sender<Event>, cancel: Arc<AtomicBool>) {
    worker_with(config, commands, events, cancel, Hooks::default());
}

#[doc(hidden)]
pub fn worker_with(
    config: Config,
    commands: Receiver<Command>,
    events: Sender<Event>,
    cancel: Arc<AtomicBool>,
    hooks: Hooks,
) {
    let mut worker = Worker {
        config,
        events,
        cancel,
        hooks,
        ssh: Credential::default(),
        navidrome: Credential::default(),
        audiobookshelf: Credential::default(),
        device: None,
        ipod: None,
        routes: None,
        reconnect: false,
        client: None,
        server: None,
        podcasts: None,
        storyteller: None,
        book_changes: Vec::new(),
        book_sources: Vec::new(),
        episode_sources: Vec::new(),
    };
    if worker.config.audiobookshelf.is_some() {
        worker.send(Event::PodcastsConfigured);
    }
    if worker.config.storyteller.is_some() {
        worker.send(Event::BooksChecking);
    }
    while let Ok(command) = commands.recv() {
        if matches!(command, Command::Quit) {
            break;
        }
        if let Err(error) = worker.handle(command) {
            worker.send(Event::Error(format!("{error:#}")));
        }
    }
}

#[derive(Default)]
struct Credential {
    value: Option<String>,
    /// Store in the keyring once the server has accepted it.
    remember: bool,
    keyring_checked: bool,
}

struct Worker {
    config: Config,
    events: Sender<Event>,
    cancel: Arc<AtomicBool>,
    hooks: Hooks,
    ssh: Credential,
    navidrome: Credential,
    audiobookshelf: Credential,
    device: Option<Device>,
    ipod: Option<Ipod>,
    /// Music, then the optional podcast and audiobook servers, in that order.
    routes: Option<Routes>,
    /// A server could not be reached: the tunnel may be dead, so open a new one.
    reconnect: bool,
    client: Option<Client>,
    server: Option<Vec<ServerTrack>>,
    /// Signed in to Audiobookshelf.
    podcasts: Option<audiobookshelf::Client>,
    storyteller: Option<storyteller::Client>,
    book_changes: Vec<(storyteller::Book, storyteller::Plan)>,
    book_sources: Vec<Bookmark>,
    episode_sources: Vec<Bookmark>,
}

impl Worker {
    fn send(&self, event: Event) {
        // A closed channel means the TUI is gone; `commands.recv` ends the loop.
        let _ = self.events.send(event);
    }

    fn status(&self, text: impl Into<String>) {
        self.send(Event::Status(text.into()));
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Connect => self.connect(),
            Command::Password { which, value, remember } => {
                let credential = self.credential(&which);
                credential.value = Some(value);
                credential.remember = remember;
                // Only the side that asked, so that the other one is left in peace.
                match which {
                    _ if self.routes.is_none() => self.connect(),
                    Login::Ssh => self.connect(),
                    Login::Navidrome => self.connect_music(),
                    Login::Audiobookshelf { .. } => {
                        self.connect_podcasts();
                        Ok(())
                    }
                }
            }
            Command::OpenIpod => self.open_ipod(),
            Command::Sync(scope) => self.sync(scope),
            Command::Bookmark(scope, row) => {
                let sources = match scope {
                    Scope::Books => &mut self.book_sources,
                    Scope::Podcasts => &mut self.episode_sources,
                    _ => bail!("invalid bookmark scope"),
                };
                sources.retain(|r| r.id != row.id);
                if row.source != Source::Auto { sources.push(row); }
                if scope == Scope::Books { self.check_books(); } else { self.check_podcasts(); }
                self.send(Event::BookmarkPreviewed);
                Ok(())
            }
            Command::Select { scope, choices } => self.select(scope, choices),
            Command::Remove(ids) => self.remove(&ids),
            Command::Eject => self.eject(),
            Command::Quit => Ok(()),
        }
    }

    fn credential(&mut self, which: &Login) -> &mut Credential {
        match which {
            Login::Ssh => &mut self.ssh,
            Login::Navidrome => &mut self.navidrome,
            Login::Audiobookshelf { .. } => &mut self.audiobookshelf,
        }
    }

    fn load_stored(&self, which: &Login) -> Result<Option<String>> {
        let server = &self.config.server;
        match (which, &self.config.audiobookshelf) {
            (Login::Ssh, _) => secrets::load(Secret::Ssh, server),
            (Login::Navidrome, _) => secrets::load(Secret::Navidrome, server),
            (Login::Audiobookshelf { .. }, Some(abs)) => secrets::load_audiobookshelf(server, abs),
            (Login::Audiobookshelf { .. }, None) => Ok(None),
        }
    }

    fn store(&self, which: &Login, value: &str) -> Result<()> {
        let server = &self.config.server;
        match (which, &self.config.audiobookshelf) {
            (Login::Ssh, _) => secrets::store(Secret::Ssh, server, value),
            (Login::Navidrome, _) => secrets::store(Secret::Navidrome, server, value),
            (Login::Audiobookshelf { .. }, Some(abs)) => secrets::store_audiobookshelf(server, abs, value),
            (Login::Audiobookshelf { .. }, None) => Ok(()),
        }
    }

    /// The password typed this session, else the stored one. The keyring is asked once.
    fn password(&mut self, which: &Login) -> Option<String> {
        let keyring = self.hooks.keyring;
        let credential = self.credential(which);
        if credential.value.is_none() && !credential.keyring_checked && keyring {
            credential.keyring_checked = true;
            match self.load_stored(which) {
                Ok(found) => self.credential(which).value = found,
                Err(error) => self.status(format!("Keyring not available: {error:#}")),
            }
        }
        self.credential(which).value.clone()
    }

    fn accepted(&mut self, which: &Login) {
        if !std::mem::take(&mut self.credential(which).remember) || !self.hooks.keyring {
            return;
        }
        let Some(value) = self.credential(which).value.clone() else { return };
        match self.store(which, &value) {
            Ok(()) => self.status("Password stored in the system keyring"),
            Err(error) => self.status(format!("Password not stored: {error:#}")),
        }
    }

    fn need_password(&mut self, which: Login, retry: bool) {
        let credential = self.credential(&which);
        credential.value = None;
        credential.remember = false;
        self.send(Event::NeedPassword { which, retry });
    }

    /// Both servers, one after the other. What goes wrong with one is reported for
    /// that one, and the other is still tried.
    fn connect(&mut self) -> Result<()> {
        self.book_sources.clear();
        self.episode_sources.clear();
        self.client = None;
        self.podcasts = None;
        self.storyteller = None;
        self.book_changes.clear();
        if std::mem::take(&mut self.reconnect) {
            self.routes = None;
        }
        if self.routes.is_none() {
            match self.open_routes() {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(error) => {
                    if self.config.storyteller.is_some() {
                        self.books_failed(&error);
                    }
                    if self.config.audiobookshelf.is_some() {
                        self.send(Event::PodcastsFailed(format!("{error:#}")));
                    }
                    return Err(error);
                }
            }
        }
        // Check before Connected finishes Op::Connect, even without podcasts.
        if self.config.storyteller.is_some() {
            self.status("Checking Storyteller audiobooks");
            if let Err(error) = self.connect_books() {
                self.books_failed(&error);
            }
        }
        // Sent here, before the podcasts, so that it is not taken for their failure.
        if let Err(error) = self.connect_music() {
            self.send(Event::Error(format!("{error:#}")));
        }
        self.connect_podcasts();
        Ok(())
    }

    fn base_url(&self, index: usize) -> Result<String> {
        let routes = self.routes.as_ref().context("there is no way to the server yet")?;
        routes.base_urls().get(index).cloned().context("there is no way to the server")
    }

    fn books_failed(&self, error: &anyhow::Error) {
        self.send(Event::Books(BookPreview {
            problems: vec![format!("{error:#}")],
            ..Default::default()
        }));
    }

    fn connect_books(&mut self) -> Result<()> {
        let st = self.config.storyteller.as_ref().context("Storyteller not configured")?;
        let base = self.base_url(1 + usize::from(self.config.audiobookshelf.is_some()))?;
        let password = if self.hooks.keyring {
            secrets::load_storyteller(&self.config.server, st)?
        } else {
            None
        }.context("run wheelsync storyteller-login --remember first")?;
        let token = storyteller::login(&base, &st.username, &password)?
            .context("password refused; run wheelsync storyteller-login --remember")?;
        self.storyteller = Some(storyteller::Client::new(&base, token, &st.username));
        self.check_books();
        Ok(())
    }

    fn check_books(&mut self) {
        self.book_changes.clear();
        let mut rows = Vec::new();
        let Some(client) = &self.storyteller else { return };
        let mut preview = BookPreview::default();
        if let Some(ipod) = &self.ipod {
            let books = match client.catalog(ipod) {
                Ok(books) => books,
                Err(error) => return self.books_failed(&error),
            };
            for (book, mut choice) in books {
                if !choice.selected {
                    preview.choices.push(choice);
                    continue;
                }
                preview.linked += 1;
                match client.plan_with(&book, ipod, &self.book_sources, &mut rows) {
                    Ok(plan) if plan.changed() => {
                        if let Some(bytes) = plan.download_bytes(&book) {
                            preview.downloads += 1;
                            preview.bytes = preview.bytes.saturating_add(bytes);
                        }
                        choice.detail = plan.description();
                        preview.changes.push(format!("{}: {}", book.title, plan.description()));
                        self.book_changes.push((book, plan));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        choice.detail = format!("⚠ {error}");
                        preview.problems.push(format!("{}: {error:#}", book.title));
                    }
                }
                if let Some(row) = rows.last().filter(|r| r.id == choice.id) {
                    choice.detail = row.detail();
                }
                preview.choices.push(choice);
            }
        }
        self.book_sources.retain(|r| rows.contains(r));
        self.send(Event::Bookmarks(Scope::Books, rows));
        self.send(Event::Books(preview));
    }

    fn connect_music(&mut self) -> Result<()> {
        self.client = None;
        let base_url = self.base_url(0)?;
        let Some(password) = self.password(&Login::Navidrome) else {
            self.need_password(Login::Navidrome, false);
            return Ok(());
        };
        self.status("Logging in to the music server");
        let client = Client::new(&base_url, &self.config.server.username, password);
        if let Err(error) = client.ping() {
            if error.is::<WrongLogin>() {
                self.need_password(Login::Navidrome, true);
                return Ok(());
            }
            self.reconnect = true;
            return Err(error);
        }
        self.accepted(&Login::Navidrome);
        self.status("Reading the server's library");
        // If the connection broke, trying again must not use the same tunnel.
        let tracks = client.all_tracks().inspect_err(|_| self.reconnect = true)?;
        self.send(Event::Connected { server_tracks: tracks.len() });
        self.server = Some(tracks);
        self.client = Some(client);
        self.send_plan();
        Ok(())
    }

    /// Does nothing unless Audiobookshelf is configured. Reports for itself.
    fn connect_podcasts(&mut self) {
        let Some(Audiobookshelf { username, .. }) = self.config.audiobookshelf.clone() else { return };
        self.podcasts = None;
        let base_url = match self.base_url(1) {
            Ok(url) => url,
            Err(error) => return self.send(Event::PodcastsFailed(format!("{error:#}"))),
        };
        let which = Login::Audiobookshelf { user: username.clone() };
        let Some(secret) = self.password(&which) else {
            return self.need_password(which, false);
        };
        self.status("Logging in to Audiobookshelf");
        let credentials = match username {
            Some(username) => audiobookshelf::Credentials::Password { username, password: secret },
            None => audiobookshelf::Credentials::ApiKey(secret),
        };
        let client = audiobookshelf::Client::new(&base_url, credentials);
        match client.check() {
            Ok(()) => {
                self.accepted(&which);
                self.podcasts = Some(client);
                self.check_podcasts();
            }
            Err(error) if error.is::<audiobookshelf::WrongLogin>() => self.need_password(which, true),
            Err(error) => {
                self.reconnect = true;
                self.send(Event::PodcastsFailed(format!("{error:#}")));
            }
        }
    }

    /// Ask the server what a podcast sync would do. Changes nothing.
    fn check_podcasts(&mut self) {
        let (Some(abs), Some(client)) = (&self.config.audiobookshelf, &self.podcasts) else { return };
        let Some(ipod) = &self.ipod else {
            return self.send(Event::Podcasts(None));
        };
        self.status("Reading the podcasts");
        let options = podcast_sync::Options::new(abs, self.config.sync.artwork);
        let result = podcast_sync::check_overrides(client, ipod, &options, &self.episode_sources);
        match result {
            Ok(prepared) => {
                self.send(Event::Bookmarks(Scope::Podcasts, prepared.bookmarks));
                self.send(Event::Shows(prepared.choices));
                self.send(Event::Podcasts(Some(prepared.preview)));
            }
            Err(error) => {
                self.reconnect = true;
                self.send(Event::PodcastsFailed(format!("{error:#}")));
            }
        }
    }

    /// `Ok(false)` if a password is needed first.
    fn open_routes(&mut self) -> Result<bool> {
        let server = self.config.server.clone();
        let mut targets = vec![(server.host.clone(), server.port)];
        if let Some(abs) = &self.config.audiobookshelf {
            targets.push(abs.target(&server));
        }
        if let Some(st) = &self.config.storyteller {
            targets.push(st.target(&server));
        }
        let typed = self.ssh.value.is_some();
        if let Some(host) = &server.ssh_host {
            self.status(format!("Opening tunnel to {host}"));
        }
        let mut result = match self.ssh.value.clone() {
            Some(password) => tunnel::open_many(&server, &targets, Auth::Password(password)),
            None => tunnel::open_many(&server, &targets, Auth::KeyOnly),
        };
        let mut used_password = typed;
        if !typed && matches!(result, Err(TunnelError::AuthFailed)) {
            if let Some(password) = self.password(&Login::Ssh) {
                used_password = true;
                result = tunnel::open_many(&server, &targets, Auth::Password(password));
            }
        }
        match result {
            Ok(routes) => {
                self.routes = Some(routes);
                if used_password {
                    self.accepted(&Login::Ssh);
                }
                Ok(true)
            }
            Err(TunnelError::AuthFailed) => {
                self.need_password(Login::Ssh, used_password);
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn open_ipod(&mut self) -> Result<()> {
        self.book_sources.clear();
        self.episode_sources.clear();
        self.book_changes.clear();
        self.ipod = None;
        self.device = None;
        let (device, mount) = (self.hooks.find_ipod)(&self.config)?;
        let ipod = Ipod::open(&mount, self.config.ipod.model.as_deref())?;
        self.device = Some(device);
        self.ipod = Some(ipod);
        self.send_ipod()?;
        self.send_plan();
        Ok(())
    }

    /// After a step failed, memory and disk may disagree: read the iPod again.
    fn reopen_ipod(&mut self) {
        if let Err(error) = self.open_ipod() {
            self.status(format!("Could not reopen the iPod: {error:#}"));
        }
    }

    fn mount(&self) -> Result<PathBuf> {
        self.device.as_ref().and_then(|d| d.mount.clone()).context("no iPod is open")
    }

    fn send_ipod(&self) -> Result<()> {
        let (Some(ipod), Some(device)) = (&self.ipod, &self.device) else { return Ok(()) };
        self.send(Event::Ipod {
            name: device.label.clone(),
            model: ipod.model_name(),
            space: device::space(&self.mount()?)?,
            tracks: ipod.tracks(),
            books: ipod.books(),
        });
        Ok(())
    }

    fn plan(&self) -> Option<Plan> {
        let (Some(server), Some(ipod)) = (&self.server, &self.ipod) else { return None };
        let mut plan = plan::build(server.clone(), ipod.tracks());
        if !self.config.sync.artwork {
            plan.missing_covers.clear();
        }
        Some(plan)
    }

    fn send_plan(&self) {
        if let Some(plan) = self.plan() {
            self.send(Event::Plan {
                to_add: plan.to_add,
                damaged: plan.replace.len(),
                matched: plan.matched.len(),
                missing_covers: plan.missing_covers.len(),
                only_on_ipod: plan.only_on_ipod,
            });
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Apply only the audiobook changes shown at preview. `apply` rechecks the
    /// server position before writing, so listening during the preview is safe.
    fn sync(&mut self, scope: Scope) -> Result<()> {
        let ipod = self.ipod.is_some();
        let books = ipod && matches!(scope, Scope::Everything | Scope::Books) && !self.book_changes.is_empty();
        let podcasts = ipod && matches!(scope, Scope::Everything | Scope::Podcasts) && self.podcasts.is_some();
        let music = ipod && matches!(scope, Scope::Everything | Scope::Music) && self.client.is_some() && self.server.is_some();
        if !podcasts && !music && !books {
            bail!("connect the iPod and the server first");
        }
        let mut outcome = Outcome::default();
        let mut usable = true;
        if books {
            self.book_sources.clear();
            for (book, plan) in std::mem::take(&mut self.book_changes) {
                if self.cancelled() { break; }
                self.status(format!("Syncing audiobook: {}", book.title));
                let client = self.storyteller.as_ref().context("Storyteller disconnected")?;
                let ipod = self.ipod.as_mut().context("no iPod is open")?;
                let adding = plan.download_bytes(&book).is_some();
                match client.apply_until(&book, ipod, plan, self.config.sync.artwork, &self.cancel) {
                    Ok(false) => break,
                    Ok(true) if adding => outcome.books.added += 1,
                    Ok(true) => outcome.books.synced += 1,
                    Err(error) => {
                        outcome.books.error = Some(format!("{}: {error:#}", book.title));
                        self.reopen_ipod();
                        usable = self.ipod.is_some();
                        break;
                    }
                }
            }
            outcome.books.cancelled = self.cancelled();
        }
        if podcasts && usable && !self.cancelled() {
            // Reopening the device after an error invalidates all preview overrides.
            if outcome.books.error.is_some() {
                outcome.podcasts = Some(Err("Skipped after audiobook error. Review podcast bookmarks before syncing again.".into()));
            } else {
                let result = self.sync_podcasts();
                self.episode_sources.clear();
                usable = self.after_podcasts(&result);
                outcome.podcasts = Some(result.map_err(|error| format!("{error:#}")));
            }
        }
        if music && usable && !self.cancelled() {
            match self.sync_music() {
                Ok(report) => {
                    self.reconnect |= report.failed.iter().any(|(_, why)| why.starts_with("download: "));
                    outcome.music = Some(Ok(report));
                }
                Err(error) => {
                    self.reopen_ipod();
                    if !podcasts && !books {
                        return Err(error);
                    }
                    outcome.music = Some(Err(format!("{error:#}")));
                }
            }
        }
        self.check_books();
        if self.podcasts.is_none() {
            self.send(Event::SyncDone(outcome));
            self.send_ipod()?;
            self.send_plan();
            return Ok(());
        }
        // Read everything again first, so that the result can be acted on at once.
        if let Err(error) = self.send_ipod() {
            self.status(format!("Could not read the iPod: {error:#}"));
        }
        self.send_plan();
        self.check_podcasts();
        self.send(Event::SyncDone(outcome));
        Ok(())
    }

    fn sync_podcasts(&mut self) -> Result<podcast_sync::Report> {
        let abs = self.config.audiobookshelf.as_ref().context("podcasts are not configured")?;
        let client = self.podcasts.as_ref().context("not signed in to Audiobookshelf")?;
        let ipod = self.ipod.as_mut().context("no iPod is open")?;
        let options = podcast_sync::Options::new(abs, self.config.sync.artwork);
        // Looked at again: listening may have gone on since the screen was drawn.
        let prepared = podcast_sync::check_overrides(client, ipod, &options, &self.episode_sources)?;
        let events = self.events.clone();
        podcast_sync::run(&prepared, client, ipod, &self.cancel, &mut |progress| {
            let _ = events.send(Event::PodcastProgress(progress));
        })
    }

    /// Reads the iPod again if need be. False if nothing more should be written to it.
    fn after_podcasts(&mut self, result: &Result<podcast_sync::Report>) -> bool {
        // The names `podcast_sync` gives to what goes wrong with the iPod itself.
        let broken = match result {
            Ok(report) => report.failed.iter().any(|(name, why)| {
                name == "Saving the iPod database"
                    || name == "Saving the podcast state"
                    || (name == "Sync stopped early" && why.contains("gone or read-only"))
            }),
            Err(error) => sync::broken(error) == Some(sync::Broken::Unusable),
        };
        if broken || result.is_err() {
            self.reopen_ipod();
        }
        !broken && self.ipod.as_ref().is_some_and(|ipod| ipod.check_writable().is_ok())
    }

    fn sync_music(&mut self) -> Result<Report> {
        // Built now, so it knows what the podcasts have changed.
        let plan = self.plan().context("connect the iPod and the server first")?;
        let (Some(client), Some(ipod)) = (&self.client, &mut self.ipod) else {
            return Err(anyhow!("connect the iPod and the server first"));
        };
        let events = self.events.clone();
        sync::run(&plan, false, client, ipod, &self.config.sync, &self.cancel, &mut |progress| {
            let _ = events.send(Event::Progress(progress));
        })
    }

    fn select(&mut self, scope: Scope, choices: Vec<Choice>) -> Result<()> {
        let ipod = self.ipod.as_ref().context("no iPod is open")?;
        ipod.check_writable()?;
        let path = ipod.podcast_state_path()?;
        let mut saved = Selection::load(&path)?;
        match scope {
            Scope::Books => saved.books.extend(choices.into_iter().map(|c| (c.id, c.selected))),
            Scope::Podcasts => saved.update_shows(choices),
            _ => bail!("invalid selection"),
        }
        saved.save(&path)?;
        if scope == Scope::Books { self.check_books(); } else { self.check_podcasts(); }
        self.send(Event::SelectionSaved);
        Ok(())
    }

    fn remove(&mut self, ids: &[u64]) -> Result<()> {
        let ipod = self.ipod.as_mut().context("no iPod is open")?;
        // A deliberately removed book must not be queued for download again.
        let removed: Vec<_> = ipod.books().into_iter()
            .filter(|t| ids.contains(&t.dbid)).filter_map(|t| t.marker).collect();
        if !removed.is_empty() {
            ipod.check_writable()?;
            let path = ipod.podcast_state_path()?;
            let mut saved = Selection::load(&path)?;
            for marker in removed { saved.books.remove(&marker.item_id); }
            saved.save(&path)?;
        }
        let result = ids.iter().try_for_each(|id| ipod.remove(*id)).and_then(|()| ipod.save());
        if let Err(error) = result {
            self.reopen_ipod();
            return Err(error);
        }
        // Said before `Removed`, so that the interface does not look idle in between.
        if self.podcasts.is_some() {
            self.send(Event::PodcastsChecking);
        }
        self.check_books();
        self.send(Event::Removed(ids.len()));
        self.send_ipod()?;
        self.send_plan();
        self.check_podcasts();
        Ok(())
    }

    fn eject(&mut self) -> Result<()> {
        self.ipod = None;
        let device = self.device.take().context("no iPod is open")?;
        if let Err(error) = device::eject(&device) {
            // Still connected, for example because another program is using it.
            self.reopen_ipod();
            return Err(error);
        }
        self.send(Event::Ejected);
        Ok(())
    }
}

/// The one connected iPod, mounted if necessary and writable.
pub fn find_ipod(config: &Config) -> Result<(Device, PathBuf)> {
    let mut devices = device::list()?;
    if let Some(wanted) = &config.ipod.mount {
        devices.retain(|d| d.mount.as_deref() == Some(wanted));
        if devices.is_empty() {
            bail!("no iPod is mounted at {}", wanted.display());
        }
    }
    if devices.len() > 1 {
        bail!("more than one iPod is connected: unplug one, or set ipod.mount in the config");
    }
    let mut device = devices.pop().context("no iPod found: is it plugged in?")?;
    let mount = device::mount(&device)?;
    if let Some(now) = device::list()?.into_iter().find(|d| d.partition == device.partition) {
        device = now;
    }
    if device.read_only {
        bail!("the iPod is mounted read-only: eject it, plug it in again and retry");
    }
    device.mount = Some(mount.clone());
    Ok((device, mount))
}
