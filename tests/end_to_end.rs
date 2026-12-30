//! The whole chain: a fake music server, real downloads and conversion, a fake iPod.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use wheelsync::config::SyncOptions;
use wheelsync::ipod::{testing, Ipod};
use wheelsync::plan;
use wheelsync::subsonic::Client;
use wheelsync::sync;

const MODEL: Option<&str> = Some("video-5.5g");
const SONGS: usize = 60;
const ALBUMS: usize = 6;
const COLOURS: [&str; ALBUMS] = ["FF0000", "00FF00", "0000FF", "FFFF00", "00FFFF", "FF00FF"];

fn ffmpeg(args: &[&str], out: &Path) -> Vec<u8> {
    let status = Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).arg(out).status();
    assert!(status.expect("ffmpeg is needed").success());
    std::fs::read(out).unwrap()
}

fn suffix(song: usize) -> &'static str {
    ["flac", "mp3", "m4a"][song % 3]
}

/// Song 7 is damaged. Everything else is one second of sound.
fn start_server(dir: &Path) -> String {
    let tone = ["-f", "lavfi", "-i", "sine=duration=1:sample_rate=44100"];
    let make = |extra: &[&str], name: &str| ffmpeg(&[&tone[..], extra].concat(), &dir.join(name));
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    files.insert("flac".into(), make(&["-ar", "96000", "-sample_fmt", "s32", "-c:a", "flac"], "a.flac"));
    files.insert("mp3".into(), make(&["-c:a", "libmp3lame"], "a.mp3"));
    files.insert("m4a".into(), make(&["-c:a", "alac", "-sample_fmt", "s16p"], "a.m4a"));
    for (n, colour) in COLOURS.iter().enumerate() {
        let source = format!("color=c=0x{colour}:s=600x600:d=1");
        let args = ["-f", "lavfi", "-i", &source, "-frames:v", "1"];
        files.insert(format!("cover{n}"), ffmpeg(&args, &dir.join(format!("{n}.jpg"))));
    }
    let songs: Vec<String> = (0..SONGS)
        .map(|n| {
            let size = if n == 7 { 4000 } else { files[suffix(n)].len() };
            format!(
                r#"{{"id":"s{n}","title":"Süng {n} 歌","artist":"Artist","album":"Album {a}","albumId":"a{a}",
                "track":{t},"year":2001,"duration":1,"suffix":"{s}","size":{size},"coverArt":"cover{a}"}}"#,
                a = n % ALBUMS,
                t = n / ALBUMS + 1,
                s = suffix(n)
            )
        })
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new((files, songs));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let state = state.clone();
            std::thread::spawn(move || {
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok);
                let first = lines.next().unwrap_or_default();
                lines.take_while(|l| !l.is_empty()).for_each(drop);
                let param = |name: &str| {
                    let query = first.split(' ').nth(1).unwrap_or("").split('?').nth(1).unwrap_or("");
                    query.split('&').find_map(|p| p.strip_prefix(&format!("{name}="))).unwrap_or("").to_string()
                };
                let (files, songs) = &*state;
                let json = |inner: String| {
                    ("application/json", format!(r#"{{"subsonic-response":{{"status":"ok",{inner}}}}}"#).into_bytes())
                };
                let (kind, body) = if first.contains("/search3") {
                    let page: Vec<_> = songs.iter().skip(param("songOffset").parse().unwrap()).take(25).cloned().collect();
                    json(format!(r#""searchResult3":{{"song":[{}]}}"#, page.join(",")))
                } else if first.contains("/getAlbumList2") {
                    json(r#""albumList2":{}"#.into())
                } else if first.contains("/getCoverArt") {
                    ("image/jpeg", files[&param("id")].clone())
                } else if first.contains("/download") {
                    let n: usize = param("id")[1..].parse().unwrap();
                    ("audio/x", if n == 7 { vec![0x55; 4000] } else { files[suffix(n)].clone() })
                } else {
                    json(r#""version":"1.16.1""#.into())
                };
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = stream.write_all(&body);
            });
        }
    });
    url
}

fn music_files(ipod: &Path) -> usize {
    let dirs = std::fs::read_dir(ipod.join("iPod_Control/Music")).unwrap().flatten();
    dirs.map(|d| std::fs::read_dir(d.path()).unwrap().count()).sum()
}

/// Every song has its own album's cover, read back from the thumbnail files.
fn check_covers(ipod: &Ipod) {
    for track in ipod.tracks() {
        let album: usize = track.album.strip_prefix("Album ").unwrap().parse().unwrap();
        let want: Vec<bool> = (0..3).map(|i| &COLOURS[album][i * 2..i * 2 + 2] == "FF").collect();
        let cover = testing::cover(ipod, track.dbid, 200).unwrap_or_else(|| panic!("no cover: {}", track.title));
        let got: Vec<bool> = cover.top.iter().map(|&c| c > 128).collect();
        assert_eq!(got, want, "wrong cover for {} on {}", track.title, track.album);
    }
}

#[test]
fn sync_cancel_resume_fresh_and_repair() {
    let dir = tempfile::tempdir().unwrap();
    // The only test in this binary, so changing the environment is safe.
    std::env::set_var("XDG_CACHE_HOME", dir.path().join("cache"));
    let mount = dir.path().join("ipod");
    std::fs::create_dir(&mount).unwrap();
    testing::init_fake_ipod(&mount, "MA446").unwrap();
    // Like the real one: the iPod does not say what it is.
    std::fs::write(mount.join("iPod_Control/Device/SysInfo"), "").unwrap();

    let client = Client::new(&start_server(dir.path()), "u", "p".into());
    client.ping().unwrap();
    let library = client.all_tracks().unwrap();
    assert_eq!(library.len(), SONGS);
    let opts = SyncOptions::default();
    let cancel = AtomicBool::new(false);

    // Cancelled after 10 songs: what was copied is kept.
    let mut ipod = Ipod::open(&mount, MODEL).unwrap();
    let first = plan::build(library.clone(), ipod.tracks());
    assert_eq!(first.to_add.len(), SONGS);
    let report = sync::run(&first, false, &client, &mut ipod, &opts, &cancel, &mut |p| {
        cancel.store(p.done >= 10, Ordering::Relaxed);
    })
    .unwrap();
    assert!(report.cancelled);
    let kept = report.added;
    assert!((9..=10).contains(&kept), "{kept}");
    drop(ipod);

    // Resumed: only the rest is copied, and the damaged song is reported.
    cancel.store(false, Ordering::Relaxed);
    let mut ipod = Ipod::open(&mount, MODEL).unwrap();
    let rest = plan::build(library.clone(), ipod.tracks());
    assert_eq!((rest.matched.len(), rest.only_on_ipod.len()), (kept, 0));
    let report = sync::run(&rest, false, &client, &mut ipod, &opts, &cancel, &mut |_| {}).unwrap();
    assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
    assert_eq!(kept + report.added, SONGS - 1);
    drop(ipod);

    let mut ipod = Ipod::open(&mount, MODEL).unwrap();
    assert_eq!(ipod.tracks().len(), SONGS - 1);
    assert_eq!(music_files(&mount), SONGS - 1);
    check_covers(&ipod);
    let again = plan::build(library.clone(), ipod.tracks());
    assert_eq!((again.to_add.len(), again.only_on_ipod.len()), (1, 0));

    // Fresh: empty the iPod, then copy everything again.
    for track in ipod.tracks() {
        ipod.remove(track.dbid).unwrap();
    }
    ipod.save().unwrap();
    assert_eq!((ipod.tracks().len(), music_files(&mount)), (0, 0));
    let all = plan::build(library.clone(), ipod.tracks());
    let report = sync::run(&all, false, &client, &mut ipod, &opts, &cancel, &mut |_| {}).unwrap();
    assert_eq!(report.added, SONGS - 1);
    drop(ipod);
    let mut ipod = Ipod::open(&mount, MODEL).unwrap();
    assert_eq!((ipod.tracks().len(), music_files(&mount)), (SONGS - 1, SONGS - 1));
    check_covers(&ipod);

    // A damaged file system: an MP3 is cut short, a converted FLAC is gone, and so
    // are the cover index and the thumbnails.
    let find = |ipod: &Ipod, n: usize| {
        let title = format!("Süng {n} 歌");
        ipod.tracks().into_iter().find(|t| t.title == title).unwrap().dbid
    };
    let (cut, gone) = (find(&ipod, 1), find(&ipod, 3));
    testing::set_int(&mut ipod, cut, "rating", 80);
    testing::set_int(&mut ipod, cut, "playcount", 4);
    testing::add_playlist(&mut ipod, "Mix", &[gone, cut]);
    ipod.save().unwrap();
    let file = |dbid| {
        let path = testing::get_string(&ipod, dbid, "ipod_path").unwrap();
        mount.join(path.trim_start_matches(':').replace(':', "/"))
    };
    let cut_file = std::fs::OpenOptions::new().write(true).open(file(cut)).unwrap();
    cut_file.set_len(1000).unwrap();
    std::fs::remove_file(file(gone)).unwrap();
    for entry in std::fs::read_dir(mount.join("iPod_Control/Artwork")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    drop(ipod);

    let mut ipod = Ipod::open(&mount, MODEL).unwrap();
    let repair = plan::build(library.clone(), ipod.tracks());
    let coverless = SONGS - 3;
    assert_eq!((repair.to_add.len(), repair.replace.len()), (3, 2));
    assert_eq!((repair.missing_covers.len(), repair.only_on_ipod.len()), (coverless, 0));
    // Interrupted while adding covers.
    let report = sync::run(&repair, false, &client, &mut ipod, &opts, &cancel, &mut |p| {
        cancel.store(p.covers_done >= 20, Ordering::Relaxed);
    })
    .unwrap();
    assert!(report.cancelled);
    assert_eq!((report.added, report.replaced, report.covers), (2, 2, 20));
    drop(ipod);

    cancel.store(false, Ordering::Relaxed);
    let mut ipod = Ipod::open(&mount, MODEL).unwrap();
    let rest = plan::build(library.clone(), ipod.tracks());
    assert_eq!((rest.to_add.len(), rest.replace.len()), (1, 0));
    assert_eq!(rest.missing_covers.len(), coverless - 20);
    let mut last = None;
    let report = sync::run(&rest, false, &client, &mut ipod, &opts, &cancel, &mut |p| last = Some(p)).unwrap();
    assert_eq!((report.added, report.covers, report.failed.len()), (0, coverless - 20, 1));
    let last = last.unwrap();
    assert_eq!(last.covers_done, last.covers_total);
    drop(ipod);

    // Whole again.
    let ipod = Ipod::open(&mount, MODEL).unwrap();
    assert_eq!((ipod.tracks().len(), music_files(&mount)), (SONGS - 1, SONGS - 1));
    assert!(ipod.tracks().iter().all(|t| !t.damaged && t.has_cover));
    check_covers(&ipod);
    let done = plan::build(library, ipod.tracks());
    assert_eq!((done.to_add.len(), done.replace.len(), done.missing_covers.len()), (1, 0, 0));
    let (cut, gone) = (find(&ipod, 1), find(&ipod, 3));
    assert_eq!(testing::get_int(&ipod, cut, "rating"), 80);
    assert_eq!(testing::get_int(&ipod, cut, "playcount"), 4);
    assert_eq!(testing::playlist(&ipod, "Mix"), Some(vec![gone, cut]));
}
