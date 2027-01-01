use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use wheelsync::audiobookshelf::{self, Credentials};
use wheelsync::config::{self, Audiobookshelf, Config, Server};
use wheelsync::ipod::Ipod;
use wheelsync::model::ServerTrack;
use wheelsync::plan::{self, Plan};
use wheelsync::podcast_sync::{self, Position, Preview, Why};
use wheelsync::secrets::{self, Secret};
use wheelsync::subsonic::{Client, WrongLogin};
use wheelsync::sync::{self, Progress, Report, Stage};
use wheelsync::tunnel::{self, Auth, Route, TunnelError};
use wheelsync::{app, device, tui};

#[derive(Parser)]
#[command(version, about, after_help = "Without a command, the terminal interface opens.")]
struct Cli {
    /// Config file [default: ~/.config/wheelsync/config.toml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Store passwords you type in the system keyring, once accepted
    #[arg(long, global = true)]
    remember: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write an example config file
    Init,
    /// Show what a sync would do, without changing anything on the iPod
    Plan(Filter),
    /// Copy missing songs to the iPod; replace damaged ones and add missing covers
    Sync {
        #[command(flatten)]
        filter: Filter,
        /// Also remove songs from the iPod that are not on the server
        #[arg(long, conflicts_with_all = ["artist", "album", "limit"])]
        delete: bool,
        /// First remove every song from the iPod, then copy the whole library
        #[arg(long, conflicts_with_all = ["artist", "album", "limit", "delete"])]
        fresh: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Sync podcast episodes from Audiobookshelf, and listening positions both ways
    Podcasts {
        /// Only show what would happen; changes nothing on the iPod or the server
        #[arg(long)]
        dry_run: bool,
        /// Copy at most this many episodes, and remove none
        #[arg(long)]
        limit: Option<usize>,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Check Storyteller credentials without accessing the iPod
    StorytellerLogin,
    /// Sync a single-file Storyteller audiobook and its listening position
    Books {
        /// Exact title (omit to list available books)
        #[arg(long)]
        title: Option<String>,
        /// Preview the transfer or bookmark change without writing it
        #[arg(long)]
        dry_run: bool,
        /// Apply the change without asking for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Unmount the iPod so it can be unplugged
    Eject,
    /// Delete this server's passwords from the system keyring
    ForgetPasswords,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Add,
    /// Also remove what is not on the server.
    Delete,
    /// Empty the iPod first.
    Fresh,
}

#[derive(Args, Default)]
struct Filter {
    /// Only songs whose artist contains this text
    #[arg(long)]
    artist: Option<String>,
    /// Only songs whose album contains this text
    #[arg(long)]
    album: Option<String>,
    /// At most this many songs to copy, and as many missing covers to add
    #[arg(long)]
    limit: Option<usize>,
}

impl Filter {
    fn apply(&self, plan: &mut Plan) {
        let has = |text: &str, part: &Option<String>| {
            part.as_ref().is_none_or(|p| text.to_lowercase().contains(&p.to_lowercase()))
        };
        let wanted = |t: &ServerTrack| has(&t.artist, &self.artist) && has(&t.album, &self.album);
        plan.to_add.retain(|t| wanted(t));
        plan.missing_covers.retain(|(t, _)| wanted(t));
        if let Some(limit) = self.limit {
            plan.to_add.truncate(limit);
            plan.missing_covers.truncate(limit);
        }
        // A damaged copy is only replaced if its song is still to be copied.
        let adding: HashSet<&str> = plan.to_add.iter().map(|t| t.id.as_str()).collect();
        plan.replace.retain(|(id, _)| adding.contains(id.as_str()));
    }
}

fn main() -> ExitCode {
    // `ssh` may have started this program to ask for a password.
    if let Some(code) = tunnel::askpass_main() {
        return ExitCode::from(code as u8);
    }
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {}", clean(&format!("{error:#}")));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let path = match cli.config {
        Some(path) => path,
        None => config::default_path()?,
    };
    if let Some(Cmd::Init) = cli.command {
        config::write_example(&path)?;
        println!("Wrote {}. Edit it, then run `wheelsync plan`.", path.display());
        return Ok(ExitCode::SUCCESS);
    }
    let config = config::load(&path)?;
    let _lock = lock()?;
    match cli.command {
        None => run_tui(config),
        Some(Cmd::Init) => unreachable!("handled above"),
        Some(Cmd::Plan(filter)) => {
            let (_ipod, plan, _client, _route) = prepare(&config, cli.remember, &filter, Mode::Add)?;
            let replaced: HashSet<&str> = plan.replace.iter().map(|(id, _)| id.as_str()).collect();
            for track in &plan.to_add {
                let mark = if replaced.contains(track.id.as_str()) { '~' } else { '+' };
                println!("{mark} {}", describe(track));
            }
            for track in &plan.only_on_ipod {
                println!("? {}", clean(&format!("{} - {} [{}]", track.artist, track.title, track.album)));
            }
            summary(&plan);
            println!("Nothing was changed.");
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Sync { filter, delete, fresh, yes }) => {
            let mode = match (fresh, delete) {
                (true, _) => Mode::Fresh,
                (_, true) => Mode::Delete,
                _ => Mode::Add,
            };
            run_sync(&config, cli.remember, &filter, mode, yes)
        },
        Some(Cmd::Podcasts { dry_run, limit, yes }) => {
            run_podcasts(&config, &path, cli.remember, dry_run, limit, yes)
        }
        Some(command @ (Cmd::StorytellerLogin | Cmd::Books { .. })) => {
            let st = config.storyteller.as_ref().context("add [storyteller] with port and username to your config")?;
            let targets = [st.target(&config.server)];
            let routes = open_route(&config.server, cli.remember, |auth| {
                tunnel::open_many(&config.server, &targets, auth)
            })?;
            let base = routes.base_urls().first().context("no route to Storyteller")?;
            let token = log_in_storyteller(&config.server, st, base, cli.remember)?;
            if let Cmd::Books { title, dry_run, yes } = command {
                let client = wheelsync::storyteller::Client::new(base, token, &st.username);
                let books = client.books()?;
                let Some(title) = title else {
                    for book in books {
                        println!("{}", clean(&book.title));
                    }
                    return Ok(ExitCode::SUCCESS);
                };
                let mut matches = books.iter().filter(|b| b.title.eq_ignore_ascii_case(&title));
                let book = matches.next().context("no such Storyteller audiobook")?;
                if matches.next().is_some() {
                    bail!("more than one audiobook has that title");
                }
                let (_, mount) = app::find_ipod(&config)?;
                let mut ipod = Ipod::open(&mount, config.ipod.model.as_deref())?;
                let plan = client.plan(book, &ipod)?;
                println!("{}: {}", clean(&book.title), plan.description());
                if !dry_run && plan.changed() && (yes || confirm("Go ahead?")?) {
                    client.apply(book, &mut ipod, plan, config.sync.artwork)?;
                    println!("Saved.");
                }
                return Ok(ExitCode::SUCCESS);
            }
            println!("Storyteller login successful.");
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Eject) => {
            let devices = device::list()?;
            let [device] = devices.as_slice() else {
                bail!("expected one connected iPod, found {}", devices.len());
            };
            device::eject(device)?;
            println!("You can unplug the iPod.");
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::ForgetPasswords) => {
            if let Some(st) = &config.storyteller {
                secrets::forget_storyteller(&config.server, st)?;
            }
            secrets::forget(Secret::Navidrome, &config.server)?;
            secrets::forget(Secret::Ssh, &config.server)?;
            if let Some(abs) = &config.audiobookshelf {
                // The password and the API key are stored apart; forget whichever there is.
                secrets::forget_audiobookshelf(&config.server, abs)?;
                let by_key = Audiobookshelf { username: None, ..abs.clone() };
                secrets::forget_audiobookshelf(&config.server, &by_key)?;
            }
            println!("No passwords are stored for this server.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Two instances writing to the same iPod would damage its database.
fn lock() -> Result<std::fs::File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let path = dir.join("wheelsync.lock");
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&path);
    let file = file.with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => bail!("wheelsync is already running"),
        Err(std::fs::TryLockError::Error(error)) => Err(error).context("cannot lock"),
    }
}

fn run_tui(config: Config) -> Result<ExitCode> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        bail!("the interface needs a terminal; see `wheelsync --help` for commands");
    }
    let (command_tx, command_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let worker = std::thread::spawn(move || app::worker(config, command_rx, event_tx, worker_cancel));
    let result = tui::run(command_tx.clone(), event_rx, cancel.clone());
    // Let the worker save and close the iPod before exiting.
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = command_tx.send(app::Command::Quit);
    if worker.join().is_err() {
        bail!("the background worker crashed");
    }
    result.map(|()| ExitCode::SUCCESS)
}

fn run_sync(config: &Config, remember: bool, filter: &Filter, mode: Mode, yes: bool) -> Result<ExitCode> {
    let (mut ipod, mut plan, client, _route) = prepare(config, remember, filter, mode)?;
    summary(&plan);
    let removals = if mode == Mode::Add { 0 } else { plan.only_on_ipod.len() };
    let Some(question) = question(&plan, removals) else {
        println!("Nothing to do.");
        return Ok(ExitCode::SUCCESS);
    };
    if !yes && !confirm(&question)? {
        println!("Nothing was changed.");
        return Ok(ExitCode::SUCCESS);
    }
    if mode == Mode::Fresh {
        println!("Removing {removals} songs from the iPod...");
        for track in std::mem::take(&mut plan.only_on_ipod) {
            ipod.remove(track.dbid)?;
        }
        ipod.save()?;
    }
    let delete = mode == Mode::Delete;
    let live = std::io::stdout().is_terminal();
    let mut last = String::new();
    let report = sync::run(&plan, delete, &client, &mut ipod, &config.sync, &AtomicBool::new(false), &mut |p| {
        let line = progress_line(&p);
        if line == last {
            return;
        }
        if live {
            print!("\r\x1b[K{}", line.chars().take(78).collect::<String>());
            let _ = std::io::stdout().flush();
        } else if matches!(p.stage, Stage::Downloading | Stage::Covers) && !last.ends_with(&clean(&p.track)) {
            println!("{line}");
        }
        last = line;
    })?;
    if live {
        println!();
    }
    println!("{}", outcome(&report));
    for (track, error) in &report.failed {
        println!("! {}: {}", clean(track), clean(error));
    }
    println!("Run `wheelsync eject` before unplugging.");
    Ok(if report.failed.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(2) })
}

/// Connect to both sides and compare them. The route must outlive the client.
fn prepare(config: &Config, remember: bool, filter: &Filter, mode: Mode) -> Result<(Ipod, Plan, Client, Route)> {
    let (_, mount) = app::find_ipod(config)?;
    let ipod = Ipod::open(&mount, config.ipod.model.as_deref())?;
    println!("iPod: {} at {}", clean(&ipod.model_name()), mount.display());
    let route = open_route(&config.server, remember, |auth| tunnel::open(&config.server, auth))?;
    let client = log_in(&config.server, route.base_url(), remember)?;
    println!("Reading the server's library...");
    let library = client.all_tracks()?;
    if library.is_empty() {
        bail!("the server has no songs");
    }
    let mut plan = if mode == Mode::Fresh {
        Plan { to_add: library, only_on_ipod: ipod.tracks(), ..Plan::default() }
    } else {
        plan::build(library, ipod.tracks())
    };
    if !config.sync.artwork {
        plan.missing_covers.clear();
    }
    filter.apply(&mut plan);
    let space = device::space(&mount)?;
    println!("Free space: {} of {}", size(space.free), size(space.total));
    Ok((ipod, plan, client, route))
}

/// Open the way to the server or servers with `open`, asking for SSH credentials as
/// far as needed.
fn open_route<T>(
    server: &Server,
    remember: bool,
    open: impl Fn(Auth) -> Result<T, TunnelError>,
) -> Result<T> {
    if server.ssh_host.is_none() {
        return Ok(open(Auth::KeyOnly)?);
    }
    match open(Auth::KeyOnly) {
        Err(TunnelError::AuthFailed) => {}
        // Let ssh itself ask about an unknown host key.
        Err(TunnelError::HostKey(_)) if !remember => return Ok(open(Auth::Terminal)?),
        other => return Ok(other?),
    }
    if let Ok(Some(password)) = secrets::load(Secret::Ssh, server) {
        match open(Auth::Password(password)) {
            Err(TunnelError::AuthFailed) => eprintln!("The stored SSH password was refused."),
            other => return Ok(other?),
        }
    }
    if !remember {
        return Ok(open(Auth::Terminal)?);
    }
    let password = rpassword::prompt_password("SSH password: ").context("could not read the password")?;
    let route = open(Auth::Password(password.clone()))?;
    secrets::store(Secret::Ssh, server, &password)?;
    Ok(route)
}

fn log_in_storyteller(server: &Server, st: &config::Storyteller, base: &str, remember: bool) -> Result<String> {
    let login = |password: &str| wheelsync::storyteller::login(base, &st.username, password);
    if let Some(password) = secrets::load_storyteller(server, st)? {
        if let Some(token) = login(&password)? {
            return Ok(token);
        }
        eprintln!("The stored Storyteller password was refused.");
    }
    let prompt = format!("Storyteller password for {}: ", clean(&st.username));
    let password = rpassword::prompt_password(prompt).context("could not read Storyteller password")?;
    let token = login(&password)?.context("Storyteller refused the username or password")?;
    if remember {
        secrets::store_storyteller(server, st, &password)?;
        println!("Storyteller password stored in the system keyring.");
    }
    Ok(token)
}

/// Attempts at typing the Audiobookshelf password or API key.
const ATTEMPTS: u32 = 3;

fn log_in_audiobookshelf(
    server: &Server,
    abs: &Audiobookshelf,
    base_url: &str,
    remember: bool,
) -> Result<audiobookshelf::Client> {
    let what = if abs.username.is_some() { "password" } else { "API key" };
    let connect = |secret: String| {
        let credentials = match &abs.username {
            Some(username) => Credentials::Password { username: username.clone(), password: secret },
            None => Credentials::ApiKey(secret),
        };
        let client = audiobookshelf::Client::new(base_url, credentials);
        client.check().map(|()| client)
    };
    if let Ok(Some(secret)) = secrets::load_audiobookshelf(server, abs) {
        match connect(secret) {
            Err(error) if error.is::<audiobookshelf::WrongLogin>() => {
                eprintln!("The stored Audiobookshelf {what} was refused.")
            }
            other => return other,
        }
    }
    let prompt = match &abs.username {
        Some(user) => format!("Audiobookshelf password for {}: ", clean(user)),
        None => "Audiobookshelf API key: ".to_string(),
    };
    let mut attempt = 1;
    loop {
        let secret = rpassword::prompt_password(&prompt).with_context(|| format!("could not read the {what}"))?;
        match connect(secret.clone()) {
            Ok(client) => {
                if remember {
                    secrets::store_audiobookshelf(server, abs, &secret)?;
                    println!("The {what} is stored in the system keyring.");
                }
                return Ok(client);
            }
            Err(error) if error.is::<audiobookshelf::WrongLogin>() && attempt < ATTEMPTS => {
                eprintln!("{}", clean(&error.to_string()));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

fn run_podcasts(
    config: &Config,
    path: &std::path::Path,
    remember: bool,
    dry_run: bool,
    limit: Option<usize>,
    yes: bool,
) -> Result<ExitCode> {
    let Some(abs) = &config.audiobookshelf else {
        bail!(
            "podcasts come from Audiobookshelf. Add this to {} and adjust it:\n\n\
             [audiobookshelf]\n\
             port = 13378\n\
             username = \"you\"   # leave out to use an API key instead of a password",
            path.display()
        );
    };
    let (_, mount) = app::find_ipod(config)?;
    let mut ipod = Ipod::open(&mount, config.ipod.model.as_deref())?;
    println!("iPod: {} at {}", clean(&ipod.model_name()), mount.display());
    if !dry_run {
        ipod.check_writable()?;
    }
    // Only Audiobookshelf: the music server does not have to be running.
    let targets = [abs.target(&config.server)];
    let routes = open_route(&config.server, remember, |auth| tunnel::open_many(&config.server, &targets, auth))?;
    let base_url = routes.base_urls().first().context("there is no way to Audiobookshelf")?;
    let client = log_in_audiobookshelf(&config.server, abs, base_url, remember)?;
    println!("Reading the podcasts...");
    let mut options = podcast_sync::Options::new(abs, config.sync.artwork);
    options.limit = limit;
    let prepared = podcast_sync::check(&client, &ipod, &options)?;
    let preview = &prepared.preview;
    for line in preview_lines(preview) {
        println!("{line}");
    }
    let unreadable = !preview.unreadable.is_empty();
    let done = |failed: bool| if failed { ExitCode::from(2) } else { ExitCode::SUCCESS };
    if preview.is_empty() {
        println!("Nothing to do.");
    }
    if dry_run {
        println!("Nothing was changed.");
        return Ok(done(unreadable));
    }
    if preview.is_empty() {
        if !preview.bookkeeping {
            return Ok(done(unreadable));
        }
    } else if !yes && !confirm("Go ahead?")? {
        println!("Nothing was changed.");
        return Ok(ExitCode::SUCCESS);
    }
    let live = std::io::stdout().is_terminal();
    let mut last = String::new();
    let report = podcast_sync::run(&prepared, &client, &mut ipod, &AtomicBool::new(false), &mut |p| {
        let line = podcast_line(&p);
        if line == last {
            return;
        }
        if live {
            print!("\r\x1b[K{}", line.chars().take(78).collect::<String>());
            let _ = std::io::stdout().flush();
        } else if p.stage == podcast_sync::Stage::Downloading && !last.ends_with(&clean(&p.episode)) {
            println!("{line}");
        }
        last = line;
    })?;
    if live && !last.is_empty() {
        println!();
    }
    if !preview.is_empty() || !report.failed.is_empty() {
        println!("{}", podcast_outcome(&report));
        for episode in &report.unsaved_positions {
            println!("Warning: removed without confirming listening progress: {}", clean(episode));
        }
        for (episode, error) in &report.failed {
            println!("! {}: {}", clean(episode), clean(error));
        }
        println!("Run `wheelsync eject` before unplugging.");
    }
    Ok(done(!report.failed.is_empty()))
}

/// What a podcast sync is going to do, in words.
fn preview_lines(preview: &Preview) -> Vec<String> {
    let mut lines = Vec::new();
    let positions = |lines: &mut Vec<String>, heading: &str, all: &[Position]| {
        if !all.is_empty() {
            lines.push(format!("{heading} ({}):", all.len()));
        }
        for p in all {
            let at = if p.finished { "finished".into() } else { time(p.position_ms) };
            lines.push(clean(&format!("  {} - {}: {at}", p.podcast, p.title)));
        }
    };
    positions(&mut lines, "Listened on the iPod, to send to Audiobookshelf", &preview.to_server);
    positions(&mut lines, "Listened elsewhere, to set on the iPod", &preview.to_ipod);
    for (heading, mark, episodes) in [
        ("Episodes to copy", '+', &preview.to_add),
        ("Damaged episodes to copy again", '~', &preview.to_replace),
    ] {
        if !episodes.is_empty() {
            let total = size(episodes.iter().map(|e| e.size).sum());
            lines.push(format!("{heading} ({}, {total} on the server):", episodes.len()));
        }
        for e in episodes {
            lines.push(clean(&format!("{mark} {} - {} ({})", e.podcast, e.title, size(e.size))));
        }
    }
    if !preview.to_remove.is_empty() {
        lines.push(format!("Episodes to remove from the iPod ({}):", preview.to_remove.len()));
    }
    for r in &preview.to_remove {
        let why = match r.why {
            Why::Deselected => "show deselected",
            Why::Finished => "finished",
            Why::Gone => "no longer on the server",
            Why::Superseded => "not begun, and there are newer ones",
            Why::Duplicate => "on the iPod twice",
        };
        lines.push(clean(&format!("- {} - {} ({why})", r.podcast, r.title)));
    }
    if !preview.others.is_empty() {
        lines.push(format!(
            "Not from Audiobookshelf ({}), left alone. To remove them, press d on the Podcasts screen of wheelsync:",
            preview.others.len()
        ));
    }
    for o in &preview.others {
        lines.push(clean(&format!("  {} - {} ({})", o.podcast, o.title, size(o.size))));
    }
    for (podcast, error) in &preview.unreadable {
        lines.push(clean(&format!("! {podcast}: {error}")));
    }
    lines
}

/// A position in an episode, "1:02:03" or "2:03".
fn time(ms: u64) -> String {
    let seconds = ms / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn podcast_line(p: &podcast_sync::Progress) -> String {
    use podcast_sync::Stage;
    let stage = match p.stage {
        Stage::Positions => "Position of",
        Stage::Removing => "Removing",
        Stage::Downloading => "Downloading",
        Stage::Converting => "Converting",
        Stage::Copying => "Copying",
        Stage::Saving => "Saving",
    };
    let count = if p.total > 0 {
        let percent = (p.bytes_done * 100).checked_div(p.bytes_total).unwrap_or(100);
        format!("[{}/{} {percent}%] ", p.done, p.total)
    } else {
        String::new()
    };
    clean(&format!("{count}{stage} {}", p.episode))
}

fn podcast_outcome(report: &podcast_sync::Report) -> String {
    let mut text = format!(
        "Positions sent to Audiobookshelf: {}, set on the iPod: {}. Added {}",
        report.updated_on_server, report.updated_on_ipod, report.added
    );
    if report.replaced > 0 {
        text += &format!(" ({} replacing damaged episodes)", report.replaced);
    }
    text + &format!(", removed {}, failed {}.", report.removed, report.failed.len())
}

fn log_in(server: &Server, base_url: &str, remember: bool) -> Result<Client> {
    if let Ok(Some(password)) = secrets::load(Secret::Navidrome, server) {
        let client = Client::new(base_url, &server.username, password);
        match client.ping() {
            Err(error) if error.is::<WrongLogin>() => eprintln!("The stored music server password was refused."),
            other => return other.map(|()| client),
        }
    }
    let prompt = format!("Music server password for {}: ", server.username);
    let password = rpassword::prompt_password(prompt).context("could not read the password")?;
    let client = Client::new(base_url, &server.username, password.clone());
    client.ping()?;
    if remember {
        secrets::store(Secret::Navidrome, server, &password)?;
        println!("Password stored in the system keyring.");
    }
    Ok(client)
}

fn summary(plan: &Plan) {
    println!("{}", summary_text(plan));
}

fn summary_text(plan: &Plan) -> String {
    let replaced: HashSet<&str> = plan.replace.iter().map(|(id, _)| id.as_str()).collect();
    let (old, new): (Vec<_>, Vec<_>) =
        plan.to_add.iter().partition(|t| replaced.contains(t.id.as_str()));
    let bytes = |tracks: &[&ServerTrack]| size(tracks.iter().map(|t| t.size_bytes).sum());
    let mut text = format!(
        "{} new songs ({}), {} already on the iPod, {} only on the iPod.",
        new.len(),
        bytes(&new),
        plan.matched.len(),
        plan.only_on_ipod.len()
    );
    if !old.is_empty() {
        text += &format!("\nDamaged songs to replace: {} ({}).", old.len(), bytes(&old));
    }
    if !plan.missing_covers.is_empty() {
        text += &format!("\nMissing covers to add: {}.", plan.missing_covers.len());
    }
    text
}

/// What to confirm before a sync, or `None` if there is nothing to do.
fn question(plan: &Plan, removals: usize) -> Option<String> {
    let new = plan.to_add.len() - plan.replace.len();
    let parts: Vec<String> = [
        (new, format!("copy {new} songs to the iPod")),
        (plan.replace.len(), format!("replace {} damaged songs", plan.replace.len())),
        (plan.missing_covers.len(), format!("add {} missing covers", plan.missing_covers.len())),
        (removals, format!("permanently delete {removals} songs from the iPod")),
    ]
    .into_iter()
    .filter_map(|(count, part)| (count > 0).then_some(part))
    .collect();
    let (last, rest) = parts.split_last()?;
    let mut text = match rest {
        [] => last.clone(),
        _ => format!("{} and {last}", rest.join(", ")),
    };
    text[..1].make_ascii_uppercase();
    Some(text + "?")
}

fn progress_line(p: &Progress) -> String {
    let stage = match p.stage {
        Stage::Downloading => "Downloading",
        Stage::Converting => "Converting",
        Stage::Copying => "Copying",
        Stage::Covers => "Adding covers",
        Stage::Saving => "Saving",
    };
    // Covers come after all songs, so any cover done means we are at them.
    let count = if p.stage == Stage::Covers || p.covers_done > 0 {
        format!("{}/{} covers", p.covers_done, p.covers_total)
    } else {
        let percent = (p.bytes_done * 100).checked_div(p.bytes_total).unwrap_or(100);
        format!("{}/{} {percent}%", p.done, p.total)
    };
    clean(&format!("[{count}] {stage} {}", p.track))
}

/// The line at the end of a sync.
fn outcome(report: &Report) -> String {
    let mut text = format!("Added {}", report.added);
    if report.replaced > 0 {
        text += &format!(" ({} replacing damaged songs)", report.replaced);
    }
    if report.covers > 0 {
        text += &format!(", added {} missing covers", report.covers);
    }
    text + &format!(", removed {}, failed {}.", report.removed, report.failed.len())
}

fn describe(track: &ServerTrack) -> String {
    clean(&format!("{} - {} [{}]", track.artist, track.title, track.album))
}

/// Tags and server messages must not be able to send control codes to the terminal.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} kB", bytes / 1000),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn confirm(question: &str) -> Result<bool> {
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, artist: &str, album: &str) -> ServerTrack {
        ServerTrack {
            id: id.into(),
            artist: artist.into(),
            album: album.into(),
            size_bytes: 2_000_000,
            ..Default::default()
        }
    }

    /// Four songs to copy, two of them replacements, and four missing covers.
    fn plan() -> Plan {
        let songs = |ids: [&str; 4]| {
            ids.map(|id| song(id, if id < "e" { "Ann" } else { "Bob" }, "Best"))
        };
        Plan {
            to_add: songs(["a", "b", "e", "f"]).into(),
            replace: vec![("b".into(), 2), ("f".into(), 6)],
            missing_covers: songs(["c", "d", "g", "h"]).into_iter().zip(3..).collect(),
            ..Plan::default()
        }
    }

    fn filtered(artist: Option<&str>, album: Option<&str>, limit: Option<usize>) -> (String, String, String) {
        let mut plan = plan();
        Filter { artist: artist.map(Into::into), album: album.map(Into::into), limit }.apply(&mut plan);
        let ids = |tracks: Vec<&ServerTrack>| tracks.iter().map(|t| &t.id[..]).collect::<String>();
        (
            ids(plan.to_add.iter().collect()),
            plan.replace.iter().map(|(id, _)| &id[..]).collect(),
            ids(plan.missing_covers.iter().map(|(t, _)| t).collect()),
        )
    }

    #[test]
    fn filters_cover_replacements_and_covers() {
        let want = |a: &str, r: &str, c: &str| (a.to_string(), r.to_string(), c.to_string());
        assert_eq!(filtered(None, None, None), want("abef", "bf", "cdgh"));
        assert_eq!(filtered(Some("bOB"), None, None), want("ef", "f", "gh"));
        assert_eq!(filtered(None, Some("nothing"), None), want("", "", ""));
        assert_eq!(filtered(None, None, Some(1)), want("a", "", "c"));
        assert_eq!(filtered(None, None, Some(3)), want("abe", "b", "cdg"));
        assert_eq!(filtered(Some("ann"), Some("best"), Some(5)), want("ab", "b", "cd"));
    }

    #[test]
    fn summary_and_question_mention_repairs_only_if_any() {
        let text = summary_text(&plan());
        assert!(text.starts_with("2 new songs (4.0 MB),"), "{text}");
        assert!(text.contains("\nDamaged songs to replace: 2 (4.0 MB)."), "{text}");
        assert!(text.ends_with("\nMissing covers to add: 4."), "{text}");
        assert_eq!(
            question(&plan(), 0).unwrap(),
            "Copy 2 songs to the iPod, replace 2 damaged songs and add 4 missing covers?"
        );

        let mut covers_only = plan();
        covers_only.to_add.clear();
        covers_only.replace.clear();
        assert_eq!(question(&covers_only, 0).unwrap(), "Add 4 missing covers?");

        let plain = Plan { to_add: vec![song("a", "x", "y")], ..Plan::default() };
        assert!(!summary_text(&plain).contains('\n'));
        assert_eq!(
            question(&plain, 3).unwrap(),
            "Copy 1 songs to the iPod and permanently delete 3 songs from the iPod?"
        );
        assert_eq!(question(&Plan::default(), 0), None);
    }

    #[test]
    fn podcast_preview_is_in_plain_words() {
        use wheelsync::podcast_sync::Removal;
        use wheelsync::podcasts::Episode;
        let position = |position_ms, finished| Position {
            podcast: "Show".into(),
            title: "One\u{1b}".into(),
            position_ms,
            finished,
        };
        let preview = Preview {
            to_server: vec![position(3_723_000, false), position(1, true)],
            to_ipod: vec![position(65_000, false)],
            to_add: vec![Episode { podcast: "Show".into(), title: "Two".into(), size: 2_000_000, ..Default::default() }],
            to_remove: vec![Removal { podcast: "Show".into(), title: "Old".into(), why: Why::Finished }],
            ..Preview::default()
        };
        assert_eq!(
            preview_lines(&preview),
            [
                "Listened on the iPod, to send to Audiobookshelf (2):",
                "  Show - One : 1:02:03",
                "  Show - One : finished",
                "Listened elsewhere, to set on the iPod (1):",
                "  Show - One : 1:05",
                "Episodes to copy (1, 2.0 MB on the server):",
                "+ Show - Two (2.0 MB)",
                "Episodes to remove from the iPod (1):",
                "- Show - Old (finished)",
            ]
        );
        assert!(preview_lines(&Preview::default()).is_empty());
    }

    #[test]
    fn progress_and_outcome_show_covers() {
        let mut p = Progress {
            stage: Stage::Downloading,
            track: "A - B".into(),
            done: 1,
            total: 4,
            covers_done: 0,
            covers_total: 2666,
            bytes_done: 1,
            bytes_total: 4,
        };
        assert_eq!(progress_line(&p), "[1/4 25%] Downloading A - B");
        p.stage = Stage::Covers;
        assert_eq!(progress_line(&p), "[0/2666 covers] Adding covers A - B");
        (p.stage, p.covers_done, p.track) = (Stage::Saving, 12, String::new());
        assert_eq!(progress_line(&p), "[12/2666 covers] Saving ");

        let report = Report { added: 3, removed: 1, ..Report::default() };
        assert_eq!(outcome(&report), "Added 3, removed 1, failed 0.");
        let report = Report { added: 7, replaced: 7, covers: 2666, ..Report::default() };
        assert_eq!(
            outcome(&report),
            "Added 7 (7 replacing damaged songs), added 2666 missing covers, removed 0, failed 0."
        );
    }
}
