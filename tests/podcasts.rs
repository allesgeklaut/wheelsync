//! Podcast sync end to end: a fake Audiobookshelf on 127.0.0.1, the real client, real
//! conversion and libgpod on a fake iPod. Listening on the iPod is simulated with the
//! `Play Counts` file the firmware writes. Needs ffmpeg.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tempfile::TempDir;
use wheelsync::audiobookshelf::{Client, Credentials, WrongLogin};
use wheelsync::ipod::{testing, EpisodeTrack, Ipod};
use wheelsync::model::{AudioInfo, PreparedTrack, ServerTrack};
use wheelsync::podcast_sync::{self, Options, Preview, Report, Why};
use wheelsync::transcode;

const MODEL: Option<&str> = Some("video-5.5g");
/// What the server says every episode lasts, in seconds; the files are shorter.
const DURATION: u64 = 1800;
const KEY: &str = "key-for-tests";

// ---- the server ---------------------------------------------------------------

#[derive(Clone)]
struct Episode {
    podcast: &'static str,
    id: String,
    published: u64,
    /// "mp3" or "opus".
    kind: &'static str,
}

#[derive(Default)]
struct Library {
    episodes: Vec<Episode>,
    /// Episode id to (seconds, finished, last update).
    progress: HashMap<String, (f64, bool, u64)>,
    /// (method, path) of everything asked.
    seen: Vec<(String, String)>,
    /// Episode ids whose progress cannot be stored, or whose file cannot be had.
    refuse_updates: Vec<String>,
    refuse_downloads: Vec<String>,
}

struct Server {
    url: String,
    library: Arc<Mutex<Library>>,
}

fn media() -> &'static HashMap<&'static str, Vec<u8>> {
    static MEDIA: OnceLock<HashMap<&'static str, Vec<u8>>> = OnceLock::new();
    MEDIA.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let make = |input: &str, extra: &[&str], name: &str| {
            let out = dir.path().join(name);
            let status = Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", input])
                .args(extra)
                .arg(&out)
                .status();
            assert!(status.expect("ffmpeg is needed").success());
            fs::read(out).unwrap()
        };
        let tone = "sine=duration=3:sample_rate=48000";
        HashMap::from([
            ("mp3", make(tone, &["-c:a", "libmp3lame", "-b:a", "64k"], "a.mp3")),
            ("opus", make(tone, &["-c:a", "libopus", "-b:a", "48k"], "a.opus")),
            (
                "cover",
                make("color=c=0xFF0000:s=600x600:d=1", &["-frames:v", "1"], "c.jpg"),
            ),
        ])
    })
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let library = Arc::new(Mutex::new(Library::default()));
        let shared = library.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let (mut authorised, mut length) = (false, 0);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap() > 2 {
                        let lower = line.to_ascii_lowercase();
                        authorised |= line.contains(KEY);
                        if let Some(value) = lower.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let mut words = first.split_whitespace();
                    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                    let (status, body) = if authorised {
                        answer(&mut shared.lock().unwrap(), method, path, &body)
                    } else {
                        (401, Vec::new())
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&body);
                });
            }
        });
        Self { url, library }
    }

    fn client(&self) -> Client {
        Client::new(&self.url, Credentials::ApiKey(KEY.into()))
    }

    fn library(&self) -> MutexGuard<'_, Library> {
        self.library.lock().unwrap()
    }

    fn publish(&self, podcast: &'static str, numbers: std::ops::Range<u64>, kind: &'static str) {
        for n in numbers {
            self.library().episodes.push(Episode {
                podcast,
                id: format!("{podcast}{n}"),
                published: 1_600_000_000_000 + n * 86_400_000,
                kind,
            });
        }
    }

    /// Listening somewhere else, `ago` milliseconds before now.
    fn hear(&self, id: &str, seconds: u64, finished: bool, ago: i64) {
        let at = (now_ms() as i64 - ago) as u64;
        self.library()
            .progress
            .insert(id.into(), (seconds as f64, finished, at));
    }

    fn progress(&self, id: &str) -> Option<(f64, bool)> {
        self.library().progress.get(id).map(|p| (p.0, p.1))
    }

    fn updates(&self) -> usize {
        self.library().seen.iter().filter(|(m, _)| m == "PATCH").count()
    }
}

fn answer(library: &mut Library, method: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    library.seen.push((method.into(), path.into()));
    let ok = |v: Value| (200, v.to_string().into_bytes());
    let progress = |library: &Library, id: &str| {
        let (seconds, finished, at) = library.progress[id];
        let item = format!(
            "li_{}",
            library.episodes.iter().find(|e| e.id == id).unwrap().podcast
        );
        json!({"libraryItemId": item, "episodeId": id, "currentTime": seconds,
               "isFinished": finished, "lastUpdate": at})
    };
    let path = path.split('?').next().unwrap_or("");
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let mut podcasts: Vec<&str> = library.episodes.iter().map(|e| e.podcast).collect();
    podcasts.sort_unstable();
    podcasts.dedup();
    match (method, parts.as_slice()) {
        ("GET", ["api", "me"]) => {
            let all: Vec<Value> = library.progress.keys().map(|id| progress(library, id)).collect();
            ok(json!({"id": "user", "mediaProgress": all}))
        }
        ("GET", ["api", "libraries"]) => ok(json!({"libraries": [{"id": "lib", "mediaType": "podcast"}]})),
        ("GET", ["api", "libraries", "lib", "items"]) => {
            let items: Vec<Value> = podcasts
                .iter()
                .map(|p| {
                    json!({"id": format!("li_{p}"), "media": {"coverPath": "/c.jpg",
                           "metadata": {"title": format!("The {p} show"), "author": "Host"}}})
                })
                .collect();
            ok(json!({"results": items}))
        }
        ("GET", ["api", "items", item]) => {
            let episodes: Vec<Value> = library
                .episodes
                .iter()
                .filter(|e| format!("li_{}", e.podcast) == *item)
                .map(|e| {
                    json!({"id": e.id, "title": format!("Episode {}", e.id), "publishedAt": e.published,
                        "description": "<p>About &amp; more</p>", "duration": DURATION,
                        "size": media()[e.kind].len(),
                        "audioFile": {"ino": e.id, "codec": e.kind,
                                      "metadata": {"ext": format!(".{}", e.kind)}}})
                })
                .collect();
            ok(json!({"media": {"episodes": episodes}}))
        }
        ("GET", ["api", "items", _, "cover"]) => (200, media()["cover"].clone()),
        ("GET", ["api", "items", _, "file", ino, "download"]) => {
            if library.refuse_downloads.iter().any(|id| id == ino) {
                return (500, Vec::new());
            }
            let kind = library.episodes.iter().find(|e| e.id == *ino).unwrap().kind;
            (200, media()[kind].clone())
        }
        ("GET", ["api", "me", "progress", _, id]) => {
            if library.progress.contains_key(*id) {
                ok(progress(library, id))
            } else {
                (404, Vec::new())
            }
        }
        ("PATCH", ["api", "me", "progress", _, id]) => {
            if library.refuse_updates.iter().any(|r| r == id) {
                return (500, Vec::new());
            }
            let update: Value = serde_json::from_slice(body).unwrap();
            let old = library.progress.get(*id).copied().unwrap_or_default();
            let new = (
                update["currentTime"].as_f64().unwrap_or(old.0),
                update["isFinished"].as_bool().unwrap_or(false),
                update["lastUpdate"].as_u64().unwrap(),
            );
            library.progress.insert(id.to_string(), new);
            ok(json!({}))
        }
        _ => (404, Vec::new()),
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

// ---- the iPod -----------------------------------------------------------------

/// The tests share the cache directory, which holds the work directory, so they take
/// turns. The environment is only changed while holding the turn.
fn setup() -> (MutexGuard<'static, ()>, TempDir, Server) {
    static TURN: Mutex<()> = Mutex::new(());
    static CACHE: OnceLock<TempDir> = OnceLock::new();
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    CACHE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CACHE_HOME", dir.path());
        dir
    });
    let ipod = tempfile::tempdir().unwrap();
    testing::init_fake_ipod(ipod.path(), "MA446").unwrap();
    // Like the real one: the iPod does not say what it is.
    fs::write(ipod.path().join("iPod_Control/Device/SysInfo"), "").unwrap();
    (turn, ipod, Server::start())
}

fn open(dir: &TempDir) -> Ipod {
    Ipod::open(dir.path(), MODEL).unwrap()
}

fn options(per_podcast: u32) -> Options {
    Options {
        per_podcast,
        only: Vec::new(),
        limit: None,
        artwork: true,
    }
}

/// One run of `wheelsync podcasts`, with its own opening of the iPod.
fn sync_with(dir: &TempDir, server: &Server, options: &Options) -> (Preview, Report) {
    let mut ipod = open(dir);
    let client = server.client();
    let prepared = podcast_sync::check(&client, &ipod, options).unwrap();
    let report = podcast_sync::run(
        &prepared,
        &client,
        &mut ipod,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    (prepared.preview, report)
}

fn sync2(dir: &TempDir, server: &Server) -> (Preview, Report) {
    sync_with(dir, server, &options(2))
}

fn done(report: &Report) -> [usize; 4] {
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    [
        report.updated_on_server,
        report.updated_on_ipod,
        report.added,
        report.removed,
    ]
}

fn database(dir: &TempDir) -> PathBuf {
    dir.path().join("iPod_Control/iTunes/iTunesDB")
}

fn state_file(dir: &TempDir) -> PathBuf {
    dir.path().join("iPod_Control/wheelsync/podcasts.json")
}

fn play_counts(dir: &TempDir) -> PathBuf {
    dir.path().join("iPod_Control/iTunes/Play Counts")
}

/// The episodes on the iPod by episode id.
fn episodes(dir: &TempDir) -> HashMap<String, EpisodeTrack> {
    let all = open(dir).episodes();
    let count = all.len();
    let map: HashMap<String, EpisodeTrack> = all
        .into_iter()
        .map(|e| (e.marker.clone().expect("not ours").episode_id, e))
        .collect();
    assert_eq!(map.len(), count, "an episode is on the iPod twice");
    map
}

fn ids(dir: &TempDir) -> Vec<String> {
    let mut ids: Vec<String> = episodes(dir).into_keys().collect();
    ids.sort();
    ids
}

fn music_files(dir: &TempDir) -> usize {
    let dirs = fs::read_dir(dir.path().join("iPod_Control/Music"))
        .unwrap()
        .flatten();
    dirs.map(|d| fs::read_dir(d.path()).unwrap().count()).sum()
}

/// What the iPod writes after someone listens: an entry per track in database order.
/// `heard` is (episode id, times played to the end, resume position in seconds).
fn listen(dir: &TempDir, heard: &[(&str, u32, u32)]) {
    let on_ipod = episodes(dir);
    let order = testing::order(&open(dir));
    // SAFETY: plain out-parameters of the right types.
    let offset = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm.tm_gmtoff
    };
    // A moment from now, in the iPod's local time counted from 1904.
    let at = (now_ms() / 1000 + 2) as i64 + 2_082_844_800 + offset;
    let mut data = b"mhdp".to_vec();
    for value in [0x60_u32, 0x1c, order.len() as u32] {
        data.extend(value.to_le_bytes());
    }
    data.resize(0x60, 0);
    for dbid in order {
        let entry = heard
            .iter()
            .find(|(id, ..)| on_ipod[*id].dbid == dbid)
            .map_or([0; 7], |&(_, plays, seconds)| {
                [plays, at as u32, seconds * 1000, 0, 0, 0, 0]
            });
        for value in entry {
            data.extend(value.to_le_bytes());
        }
    }
    fs::write(play_counts(dir), data).unwrap();
}

/// What the music commands do to an iPod: `sync --fresh` removes every track that
/// `tracks` lists, then a sync copies a song and saves.
fn music_sync(dir: &TempDir) {
    let source = tempfile::tempdir().unwrap();
    let song = source.path().join("song.mp3");
    fs::write(&song, &media()["mp3"]).unwrap();
    let mut ipod = open(dir);
    for track in ipod.tracks() {
        ipod.remove(track.dbid).unwrap();
    }
    ipod.save().unwrap();
    let audio: AudioInfo = transcode::probe(&song).unwrap();
    ipod.add(&PreparedTrack {
        source: ServerTrack {
            title: "A song".into(),
            ..Default::default()
        },
        file: song,
        audio,
        artwork: None,
    })
    .unwrap();
    ipod.save().unwrap();
}

// ---- tests --------------------------------------------------------------------

#[test]
fn round_trip_between_ipod_and_server() {
    let (_turn, dir, server) = setup();
    server.publish("a", 0..4, "mp3");
    server.publish("b", 0..3, "opus");
    server.hear("a3", 300, false, 60_000);

    // A check changes nothing anywhere.
    let before = fs::read(database(&dir)).unwrap();
    let preview = podcast_sync::check(&server.client(), &open(&dir), &options(2))
        .unwrap()
        .preview;
    assert_eq!(preview.to_add.len(), 4);
    assert_eq!(fs::read(database(&dir)).unwrap(), before);
    assert!(!state_file(&dir).exists() && server.updates() == 0 && music_files(&dir) == 0);

    // The newest two of each, the server's position as bookmark, opus made playable.
    let (_, report) = sync2(&dir, &server);
    assert_eq!(done(&report), [0, 0, 4, 0]);
    assert_eq!(ids(&dir), ["a2", "a3", "b1", "b2"]);
    let ipod = open(&dir);
    assert!(ipod.tracks().is_empty());
    assert_eq!(testing::playlist(&ipod, "Podcasts").map(|p| p.len()), Some(4));
    let on_ipod = episodes(&dir);
    assert_eq!(on_ipod["a3"].bookmark_ms, 300_000);
    assert_eq!(on_ipod["a3"].podcast, "The a show");
    let converted = on_ipod["b2"].dbid;
    assert!(testing::get_string(&ipod, converted, "ipod_path")
        .unwrap()
        .ends_with(".m4a"));
    assert_eq!(
        testing::get_string(&ipod, converted, "description").as_deref(),
        Some("About & more")
    );
    assert!(testing::cover(&ipod, converted, 200).is_some());
    drop(ipod);

    // Straight again: nothing is done and nothing is written.
    let (database_before, state_before) = (
        fs::read(database(&dir)).unwrap(),
        fs::read(state_file(&dir)).unwrap(),
    );
    let (preview, report) = sync2(&dir, &server);
    assert!(preview.is_empty() && !preview.bookkeeping, "{preview:?}");
    assert_eq!(report, Report::default());
    assert_eq!(fs::read(database(&dir)).unwrap(), database_before);
    assert_eq!(fs::read(state_file(&dir)).unwrap(), state_before);
    assert_eq!(server.updates(), 0);

    // Listened on the iPod.
    listen(&dir, &[("a3", 0, 600), ("b2", 0, 120)]);
    let (preview, report) = sync2(&dir, &server);
    assert_eq!(preview.to_server.len(), 2);
    assert_eq!(done(&report), [2, 0, 0, 0]);
    assert_eq!(server.progress("a3"), Some((600.0, false)));
    assert_eq!(server.progress("b2"), Some((120.0, false)));
    assert!(!play_counts(&dir).exists());

    // A music sync in between changes nothing about the episodes.
    let before = episodes(&dir);
    music_sync(&dir);
    music_sync(&dir);
    assert_eq!(episodes(&dir), before);
    assert_eq!(open(&dir).tracks().len(), 1);
    let (preview, report) = sync2(&dir, &server);
    assert!(
        preview.is_empty() && report == Report::default(),
        "{preview:?} {report:?}"
    );

    // Continued on the phone.
    server.hear("a3", 900, false, -1000);
    let (preview, report) = sync2(&dir, &server);
    assert_eq!(preview.to_ipod.len(), 1);
    assert_eq!(done(&report), [0, 1, 0, 0]);
    assert_eq!(episodes(&dir)["a3"].bookmark_ms, 900_000);

    // Finished on the iPod: finished on the server, gone, and the next one comes.
    listen(&dir, &[("a3", 1, 0)]);
    let (preview, report) = sync2(&dir, &server);
    assert_eq!(
        preview.to_remove.iter().map(|r| r.why).collect::<Vec<_>>(),
        [Why::Finished]
    );
    assert_eq!(done(&report), [1, 0, 1, 1]);
    assert_eq!(server.progress("a3"), Some((DURATION as f64, true)));
    assert_eq!(ids(&dir), ["a1", "a2", "b1", "b2"]);
    assert_eq!(music_files(&dir), 5);

    // Finished on the phone, and a new one published: that one and the next newest come.
    server.hear("a2", DURATION, true, -2000);
    server.publish("b", 3..4, "mp3");
    let (_, report) = sync2(&dir, &server);
    // b1 was not begun and makes way; b2 was.
    assert_eq!(done(&report), [0, 0, 2, 2]);
    assert_eq!(ids(&dir), ["a0", "a1", "b2", "b3"]);
}

#[test]
fn music_and_podcasts_leave_each_other_alone() {
    let (_turn, dir, server) = setup();
    server.publish("a", 0..2, "mp3");
    music_sync(&dir);
    let (_, report) = sync2(&dir, &server);
    assert_eq!(done(&report), [0, 0, 2, 0]);
    let ipod = open(&dir);
    assert_eq!(ipod.tracks().len(), 1);
    drop(ipod);
    let before = episodes(&dir);
    music_sync(&dir);
    assert_eq!(episodes(&dir), before);
    assert_eq!(
        testing::playlist(&open(&dir), "Podcasts").map(|p| p.len()),
        Some(2)
    );
    assert_eq!(music_files(&dir), 3, "two episodes and one song");
}

/// The state file as it was, or none, as after a crash between saving the database
/// and saving the state.
struct OldState(Option<Vec<u8>>);

impl OldState {
    fn take(dir: &TempDir) -> Self {
        Self(fs::read(state_file(dir)).ok())
    }

    fn put_back(&self, dir: &TempDir) {
        match &self.0 {
            Some(data) => fs::write(state_file(dir), data).unwrap(),
            None => fs::remove_file(state_file(dir)).unwrap(),
        }
    }
}

#[test]
fn a_state_behind_the_database_loses_and_invents_nothing() {
    let (_turn, dir, server) = setup();
    server.publish("a", 0..5, "mp3");
    server.hear("a4", 100, false, 60_000);

    // Gone right after the first copying: recognised, not copied again.
    let nothing = OldState::take(&dir);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 0, 2, 0]);
    nothing.put_back(&dir);
    let (preview, report) = sync2(&dir, &server);
    assert!(preview.is_empty() && preview.bookkeeping, "{preview:?}");
    assert_eq!(done(&report), [0, 0, 0, 0]);
    assert_eq!((ids(&dir), server.updates()), (vec!["a3".into(), "a4".into()], 0));
    assert!(state_file(&dir).exists());

    // The same, and listened elsewhere since: backwards too.
    fs::remove_file(state_file(&dir)).unwrap();
    server.hear("a4", 40, false, -1000);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 1, 0, 0]);
    assert_eq!(episodes(&dir)["a4"].bookmark_ms, 40_000);

    // A bookmark was set and the state not saved; then a rewind on the phone.
    let old = OldState::take(&dir);
    server.hear("a4", 700, false, -2000);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 1, 0, 0]);
    old.put_back(&dir);
    server.hear("a4", 500, false, -3000);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 1, 0, 0]);
    assert_eq!(episodes(&dir)["a4"].bookmark_ms, 500_000);
    assert_eq!(server.progress("a4"), Some((500.0, false)));

    // Sent to the server and the state not saved: not sent again.
    let old = OldState::take(&dir);
    listen(&dir, &[("a4", 0, 800)]);
    assert_eq!(done(&sync2(&dir, &server).1), [1, 0, 0, 0]);
    old.put_back(&dir);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 0, 0, 0]);
    assert_eq!(server.progress("a4"), Some((800.0, false)));
    assert_eq!(episodes(&dir)["a4"].bookmark_ms, 800_000);

    // The iPod's notes are in the database, but the server could not be told.
    listen(&dir, &[("a4", 1, 0), ("a3", 0, 55)]);
    server.library().refuse_updates = vec!["a4".into(), "a3".into()];
    let (_, report) = sync2(&dir, &server);
    assert_eq!((report.failed.len(), report.removed, report.added), (2, 0, 0));
    assert!(!play_counts(&dir).exists());
    server.library().refuse_updates.clear();
    assert_eq!(done(&sync2(&dir, &server).1), [2, 0, 1, 1]);
    assert_eq!(server.progress("a4").map(|p| p.1), Some(true));
    assert_eq!(server.progress("a3"), Some((55.0, false)));
    assert_eq!(ids(&dir), ["a2", "a3"]);

    // Removed and replaced, and the state not saved.
    let old = OldState::take(&dir);
    server.hear("a3", DURATION, true, -4000);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 0, 1, 1]);
    old.put_back(&dir);
    assert_eq!(done(&sync2(&dir, &server).1), [0, 0, 0, 0]);
    assert_eq!(ids(&dir), ["a1", "a2"]);
    assert_eq!(music_files(&dir), 2);
    let finished = server.library().progress.values().filter(|p| p.1).count();
    assert_eq!(finished, 2, "only a3 and a4 were ever finished");
}

#[test]
fn a_damaged_episode_and_a_failed_download() {
    let (_turn, dir, server) = setup();
    server.publish("a", 0..2, "mp3");
    server.library().refuse_downloads = vec!["a0".into()];
    let (_, report) = sync2(&dir, &server);
    assert_eq!((report.added, report.failed.len()), (1, 1), "{:?}", report.failed);
    assert!(report.failed[0].1.starts_with("download:"), "{:?}", report.failed);
    server.library().refuse_downloads.clear();
    assert_eq!(done(&sync2(&dir, &server).1), [0, 0, 1, 0]);

    listen(&dir, &[("a1", 0, 77)]);
    assert_eq!(done(&sync2(&dir, &server).1), [1, 0, 0, 0]);
    let ipod = open(&dir);
    let old = episodes(&dir)["a1"].dbid;
    let path = testing::get_string(&ipod, old, "ipod_path").unwrap();
    let file = dir.path().join(path.trim_start_matches(':').replace(':', "/"));
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(100)
        .unwrap();
    drop(ipod);
    let (preview, report) = sync2(&dir, &server);
    assert_eq!(preview.to_replace.len(), 1);
    assert_eq!((done(&report), report.replaced), ([0, 0, 1, 0], 1));
    let now = episodes(&dir)["a1"].clone();
    assert!(
        now.dbid != old && !now.damaged && now.bookmark_ms == 77_000,
        "{now:?}"
    );
    assert_eq!(music_files(&dir), 2);
    assert_eq!(server.progress("a1"), Some((77.0, false)));
    assert_eq!(done(&sync2(&dir, &server).1), [0, 0, 0, 0]);
}

#[test]
fn a_refused_key_and_an_unreadable_state_stop_before_any_change() {
    let (_turn, dir, server) = setup();
    server.publish("a", 0..1, "mp3");
    let wrong = Client::new(&server.url, Credentials::ApiKey("nope".into()));
    let error = podcast_sync::check(&wrong, &open(&dir), &options(2)).unwrap_err();
    assert!(error.is::<WrongLogin>(), "{error:#}");
    fs::create_dir_all(state_file(&dir).parent().unwrap()).unwrap();
    fs::write(state_file(&dir), "{").unwrap();
    let error = podcast_sync::check(&server.client(), &open(&dir), &options(2)).unwrap_err();
    assert!(error.to_string().contains("unreadable"), "{error:#}");
    assert!(open(&dir).episodes().is_empty());
}
