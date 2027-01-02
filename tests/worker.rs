//! The worker behind the TUI with both servers: two fake ones on 127.0.0.1, the real
//! clients and libgpod on a fake iPod in a temporary directory. The keyring is off and
//! the iPod is handed over by the test, so nothing of this computer is touched. Needs
//! ffmpeg.
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};

use tempfile::TempDir;
use wheelsync::app::{worker_with, Command, Event, Hooks, Login, Outcome, Scope};
use wheelsync::config;
use wheelsync::device::Device;
use wheelsync::ipod::{testing, Ipod};

const SONGS: usize = 3;
const EPISODES: usize = 2;
const KEY: &str = "key-for-tests";

fn media() -> &'static (Vec<u8>, Vec<u8>) {
    static MEDIA: OnceLock<(Vec<u8>, Vec<u8>)> = OnceLock::new();
    MEDIA.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let make = |input: &str, extra: &[&str], name: &str| {
            let out = dir.path().join(name);
            let status = Process::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", input])
                .args(extra)
                .arg(&out)
                .status();
            assert!(status.expect("ffmpeg is needed").success());
            fs::read(out).unwrap()
        };
        (
            make("sine=duration=1:sample_rate=44100", &["-c:a", "libmp3lame"], "a.mp3"),
            make("color=c=0xFF0000:s=600x600:d=1", &["-frames:v", "1"], "c.jpg"),
        )
    })
}

/// A server that answers every request with `answer(path, key sent)`.
fn serve(answer: impl Fn(&str, bool) -> (u16, Vec<u8>) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let (mut authorised, mut length) = (false, 0);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    authorised |= line.contains(KEY);
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    line.clear();
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let path = first.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = answer(path, authorised);
                let kind = if body.starts_with(b"{") { "application/json" } else { "audio/mpeg" };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            });
        }
    });
    port
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn music_server() -> u16 {
    serve(|path, _| {
        let (song, cover) = media();
        let ok = |mut inner: Value| {
            inner["status"] = json!("ok");
            (200, json!({"subsonic-response": inner}).to_string().into_bytes())
        };
        if path.contains("/search3") {
            let songs: Vec<Value> = (0..SONGS)
                .filter(|_| path.contains("songOffset=0"))
                .map(|n| {
                    json!({"id": format!("s{n}"), "title": format!("Song {n}"), "artist": "Artist",
                           "album": "Album", "track": n + 1, "duration": 1, "suffix": "mp3",
                           "size": song.len(), "coverArt": "c"})
                })
                .collect();
            ok(json!({"searchResult3": {"song": songs}}))
        } else if path.contains("/getAlbumList2") {
            ok(json!({"albumList2": {}}))
        } else if path.contains("/getCoverArt") {
            (200, cover.clone())
        } else if path.contains("/download") {
            (200, song.clone())
        } else {
            ok(json!({}))
        }
    })
}

/// What the podcast server does besides answering properly.
#[derive(Default)]
struct Trouble {
    /// Answer everything about the library with an error.
    broken_library: AtomicBool,
    /// Break the library once the episodes have been listed.
    break_after_first_look: AtomicBool,
    /// Refuse every episode file.
    refuse_downloads: AtomicBool,
    /// Run when the first episode file is asked for.
    on_download: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

fn podcast_server(trouble: Arc<Trouble>) -> u16 {
    serve(move |path, authorised| {
        if !authorised {
            return (401, Vec::new());
        }
        let (audio, cover) = media();
        let ok = |v: Value| (200, v.to_string().into_bytes());
        let path = path.split('?').next().unwrap_or("");
        if path.starts_with("/api/libraries") && trouble.broken_library.load(Ordering::SeqCst) {
            return (500, Vec::new());
        }
        match path.trim_start_matches('/').split('/').collect::<Vec<_>>().as_slice() {
            ["api", "me"] => ok(json!({"id": "user", "mediaProgress": []})),
            ["api", "libraries"] => ok(json!({"libraries": [{"id": "lib", "mediaType": "podcast"}]})),
            ["api", "libraries", "lib", "items"] => ok(json!({"results": [{"id": "li",
                "media": {"coverPath": "/c.jpg", "metadata": {"title": "Show", "author": "Host"}}}]})),
            ["api", "items", "li"] => {
                let episodes: Vec<Value> = (0..EPISODES)
                    .map(|n| {
                        json!({"id": format!("e{n}"), "title": format!("Episode {n}"),
                               "publishedAt": 1_600_000_000_000u64 + n as u64, "duration": 1800,
                               "size": audio.len(),
                               "audioFile": {"ino": format!("e{n}"), "codec": "mp3",
                                             "metadata": {"ext": ".mp3"}}})
                    })
                    .collect();
                if trouble.break_after_first_look.load(Ordering::SeqCst) {
                    trouble.broken_library.store(true, Ordering::SeqCst);
                }
                ok(json!({"media": {"episodes": episodes}}))
            }
            ["api", "items", _, "cover"] => (200, cover.clone()),
            ["api", "items", _, "file", _, "download"] => {
                if let Some(run) = trouble.on_download.lock().unwrap().take() {
                    run();
                }
                if trouble.refuse_downloads.load(Ordering::SeqCst) {
                    (500, Vec::new())
                } else {
                    (200, audio.clone())
                }
            }
            _ => (404, Vec::new()),
        }
    })
}

struct Rig {
    /// The tests share the cache directory, which holds the work directory, so they
    /// take turns.
    _turn: MutexGuard<'static, ()>,
    dir: TempDir,
    cancel: Arc<AtomicBool>,
}

impl Rig {
    fn new() -> Self {
        static TURN: Mutex<()> = Mutex::new(());
        static CACHE: OnceLock<TempDir> = OnceLock::new();
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        CACHE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_var("XDG_CACHE_HOME", dir.path());
            dir
        });
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("ipod");
        fs::create_dir(&mount).unwrap();
        testing::init_fake_ipod(&mount, "MA446").unwrap();
        fs::write(mount.join("iPod_Control/Device/SysInfo"), "").unwrap();
        Self { _turn: turn, dir, cancel: Arc::new(AtomicBool::new(false)) }
    }

    fn mount(&self) -> PathBuf {
        self.dir.path().join("ipod")
    }

    /// Start a worker, give it the passwords and then `commands`, and return all it
    /// said.
    fn run(&self, music: u16, podcasts: Option<u16>, key: &str, commands: &[Command]) -> Vec<Event> {
        let mut text = format!(
            "[server]\nport = {music}\nusername = \"u\"\n[ipod]\nmodel = \"video-5.5g\"\n"
        );
        if let Some(port) = podcasts {
            text.push_str(&format!("[audiobookshelf]\nport = {port}\n"));
        }
        let path = self.dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        let config = config::load(&path).unwrap();

        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let password = |which, value: &str| Command::Password {
            which,
            value: value.into(),
            remember: false,
        };
        let mut script = vec![
            Command::OpenIpod,
            Command::Connect,
            password(Login::Navidrome, "p"),
        ];
        if podcasts.is_some() {
            script.push(password(Login::Audiobookshelf { user: None }, key));
        }
        script.extend_from_slice(commands);
        script.push(Command::Quit);
        for command in script {
            command_tx.send(command).unwrap();
        }
        let mount = self.mount();
        let hooks = Hooks {
            find_ipod: Box::new(move |_| Ok((fake_device(&mount), mount.clone()))),
            keyring: false,
        };
        worker_with(config, command_rx, event_tx, self.cancel.clone(), hooks);
        event_rx.try_iter().collect()
    }
}

fn fake_device(mount: &Path) -> Device {
    Device {
        partition: "/nonexistent/partition".into(),
        disk: "/nonexistent/disk".into(),
        label: "Test iPod".into(),
        mount: Some(mount.into()),
        read_only: false,
    }
}

fn outcome(events: &[Event]) -> &Outcome {
    events
        .iter()
        .find_map(|e| match e {
            Event::SyncDone(outcome) => Some(outcome),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the sync never ended: {events:#?}"))
}

/// Songs the last comparison would still copy, and those only on the iPod.
fn last_plan(events: &[Event]) -> (usize, usize) {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Plan { to_add, only_on_ipod, .. } => Some((to_add.len(), only_on_ipod.len())),
            _ => None,
        })
        .expect("no comparison was sent")
}

fn music_added(outcome: &Outcome) -> usize {
    match &outcome.music {
        Some(Ok(report)) => report.added,
        other => panic!("the music did not run: {other:?}"),
    }
}

const SYNC: &[Command] = &[Command::Sync(Scope::Everything)];

#[test]
fn saving_no_shows_survives_reconnecting_and_keeps_music_available() {
    let rig = Rig::new();
    let podcasts = podcast_server(Arc::default());
    let events = rig.run(music_server(), Some(podcasts), KEY, &[
        Command::Select { scope: Scope::Podcasts, choices: vec![] },
    ]);
    assert!(events.iter().any(|e| matches!(e, Event::SelectionSaved)));
    assert!(!events.iter().any(|e| matches!(e, Event::SyncDone(_))));
    let events = rig.run(music_server(), Some(podcasts), KEY, SYNC);
    assert!(events.iter().any(|e| matches!(e, Event::Shows(shows)
        if !shows.is_empty() && shows.iter().all(|show| !show.selected))));
    let result = outcome(&events);
    assert_eq!(result.podcasts.as_ref().unwrap().as_ref().unwrap().added, 0);
    assert_eq!(music_added(result), SONGS);
}

#[test]
fn podcasts_are_copied_before_music_and_nothing_stays_stale() {
    let rig = Rig::new();
    let podcasts = podcast_server(Arc::default());
    let events = rig.run(music_server(), Some(podcasts), KEY, SYNC);

    assert!(matches!(events[0], Event::PodcastsConfigured));
    let outcome = outcome(&events);
    let report = outcome.podcasts.as_ref().unwrap().as_ref().unwrap();
    assert_eq!(report.added, EPISODES, "{report:?}");
    assert_eq!(music_added(outcome), SONGS);

    let last_episode = events.iter().rposition(|e| matches!(e, Event::PodcastProgress(_))).unwrap();
    let first_song = events.iter().position(|e| matches!(e, Event::Progress(_))).unwrap();
    assert!(last_episode < first_song, "podcasts must come first");

    // Both comparisons were made again, and the episodes are not taken for songs that
    // are only on the iPod.
    assert_eq!(last_plan(&events), (0, 0));
    let preview = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Podcasts(Some(preview)) => Some(preview),
            _ => None,
        })
        .unwrap();
    assert!(preview.to_add.is_empty() && preview.to_remove.is_empty(), "{preview:?}");
}

#[test]
fn each_scope_copies_only_its_own_kind() {
    let rig = Rig::new();
    let podcasts = podcast_server(Arc::default());
    let events = rig.run(music_server(), Some(podcasts), KEY, &[Command::Sync(Scope::Podcasts)]);
    let done = outcome(&events);
    assert!(done.music.is_none() && done.podcasts.is_some());
    assert_eq!(last_plan(&events).0, SONGS);
}

#[test]
fn a_podcast_server_that_is_down_or_refuses_does_not_stop_the_music() {
    let rig = Rig::new();
    let events = rig.run(music_server(), Some(closed_port()), KEY, SYNC);
    assert!(events.iter().any(|e| matches!(e, Event::PodcastsFailed(_))), "{events:#?}");
    assert!(outcome(&events).podcasts.is_none());
    assert_eq!(music_added(outcome(&events)), SONGS);

    drop(rig);

    let rig = Rig::new();
    let podcasts = podcast_server(Arc::default());
    let events = rig.run(music_server(), Some(podcasts), "not-the-key", SYNC);
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::NeedPassword { which: Login::Audiobookshelf { user: None }, retry: true }
        )),
        "{events:#?}"
    );
    assert_eq!(music_added(outcome(&events)), SONGS);
}

#[test]
fn a_podcast_sync_that_fails_is_followed_by_the_music() {
    // Every episode is refused.
    let rig = Rig::new();
    let trouble = Arc::new(Trouble::default());
    trouble.refuse_downloads.store(true, Ordering::SeqCst);
    let events = rig.run(music_server(), Some(podcast_server(trouble)), KEY, SYNC);
    let report = outcome(&events).podcasts.clone().unwrap().unwrap();
    assert_eq!((report.added, report.failed.len()), (0, EPISODES), "{report:?}");
    assert_eq!(music_added(outcome(&events)), SONGS);
    drop(rig);

    // The server breaks between signing in and the sync, so the sync cannot even start.
    let rig = Rig::new();
    let trouble = Arc::new(Trouble::default());
    trouble.break_after_first_look.store(true, Ordering::SeqCst);
    let events = rig.run(music_server(), Some(podcast_server(trouble)), KEY, SYNC);
    assert!(matches!(outcome(&events).podcasts, Some(Err(_))), "{events:#?}");
    assert_eq!(music_added(outcome(&events)), SONGS);
}

#[test]
fn a_music_server_that_is_down_does_not_stop_the_podcasts() {
    let rig = Rig::new();
    let podcasts = podcast_server(Arc::default());
    let events = rig.run(closed_port(), Some(podcasts), KEY, SYNC);
    assert!(events.iter().any(|e| matches!(e, Event::Error(_))), "{events:#?}");
    let done = outcome(&events);
    assert_eq!(done.podcasts.as_ref().unwrap().as_ref().unwrap().added, EPISODES);
    assert!(done.music.is_none());
}

#[test]
fn stopping_during_the_podcasts_also_skips_the_music() {
    let rig = Rig::new();
    let trouble = Arc::new(Trouble::default());
    let cancel = rig.cancel.clone();
    *trouble.on_download.lock().unwrap() =
        Some(Box::new(move || cancel.store(true, Ordering::SeqCst)));
    let events = rig.run(music_server(), Some(podcast_server(trouble)), KEY, SYNC);
    let done = outcome(&events);
    assert!(done.podcasts.as_ref().unwrap().as_ref().unwrap().cancelled);
    assert!(done.music.is_none());
    assert!(!events.iter().any(|e| matches!(e, Event::Progress(_))));
}

#[test]
fn music_is_not_written_to_an_ipod_that_broke_during_the_podcasts() {
    let rig = Rig::new();
    let trouble = Arc::new(Trouble::default());
    let database = rig.mount().join("iPod_Control/iTunes");
    let lock = database.clone();
    *trouble.on_download.lock().unwrap() = Some(Box::new(move || {
        fs::set_permissions(lock, fs::Permissions::from_mode(0o500)).unwrap();
    }));
    let events = rig.run(music_server(), Some(podcast_server(trouble)), KEY, SYNC);
    fs::set_permissions(database, fs::Permissions::from_mode(0o700)).unwrap();
    let report = outcome(&events).podcasts.clone().unwrap().unwrap();
    assert!(report.failed.iter().any(|(name, _)| name.starts_with("Saving")), "{report:?}");
    assert!(outcome(&events).music.is_none(), "{events:#?}");
    assert!(!events.iter().any(|e| matches!(e, Event::Progress(_))));
}

#[test]
fn without_the_section_nothing_changes() {
    let rig = Rig::new();
    let events = rig.run(music_server(), None, "", SYNC);
    assert!(!events.iter().any(|e| matches!(
        e,
        Event::PodcastsConfigured
            | Event::PodcastsChecking
            | Event::Podcasts(_)
            | Event::PodcastsFailed(_)
            | Event::PodcastProgress(_)
    )));
    assert_eq!(
        events.iter().filter(|e| matches!(e, Event::NeedPassword { .. })).count(),
        1,
        "only the music password is asked for"
    );
    let done = outcome(&events);
    assert!(done.podcasts.is_none());
    assert_eq!(music_added(done), SONGS);
    assert_eq!(last_plan(&events), (0, 0));
}

#[test]
fn an_episode_from_elsewhere_survives_a_sync_and_can_be_removed() {
    let rig = Rig::new();
    let (music, podcasts) = (music_server(), podcast_server(Arc::default()));
    rig.run(music, Some(podcasts), KEY, SYNC);
    // Another program's episode: of the podcast kind, without our marker.
    let mut ipod = Ipod::open(&rig.mount(), Some("video-5.5g")).unwrap();
    let foreign = ipod.tracks()[0].dbid;
    testing::set_int(&mut ipod, foreign, "mediatype", 4);
    ipod.save().unwrap();
    drop(ipod);
    let others = |events: &[Event]| -> Vec<u64> {
        let last = events.iter().rev().find_map(|e| match e {
            Event::Podcasts(Some(preview)) => Some(preview),
            _ => None,
        });
        last.unwrap().others.iter().map(|o| o.dbid).collect()
    };

    let events = rig.run(music, Some(podcasts), KEY, &[Command::Sync(Scope::Podcasts)]);
    assert_eq!(others(&events), [foreign], "a sync leaves it alone");

    let events = rig.run(music, Some(podcasts), KEY, &[Command::Remove(vec![foreign])]);
    assert!(events.iter().any(|e| matches!(e, Event::Removed(1))));
    assert!(others(&events).is_empty());
    let left = Ipod::open(&rig.mount(), Some("video-5.5g")).unwrap().episodes();
    assert_eq!(left.len(), EPISODES);
    assert!(left.iter().all(|e| e.marker.is_some() && !e.damaged));
}
