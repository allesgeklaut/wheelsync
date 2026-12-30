//! libgpod tests against fake iPods in temporary directories. Needs ffmpeg.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

use tempfile::TempDir;
use wheelsync::ipod::{testing, EpisodeTrack, Ipod, Marker, NewEpisode};
use wheelsync::model::{AudioInfo, PreparedTrack, ServerTrack};

const MODEL: Option<&str> = Some("video-5g");

// ---- fixtures ---------------------------------------------------------------

fn ffmpeg(args: &[&str], out: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg(out)
        .status()
        .expect("ffmpeg is needed for these tests");
    assert!(status.success());
}

struct Media {
    _dir: TempDir,
    alac: PathBuf,
    mp3: PathBuf,
    aac: PathBuf,
}

fn media() -> &'static Media {
    static MEDIA: OnceLock<Media> = OnceLock::new();
    MEDIA.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let make = |codec: &str, name: &str| {
            let out = dir.path().join(name);
            ffmpeg(
                &["-f", "lavfi", "-i", "sine=duration=1", "-c:a", codec],
                &out,
            );
            out
        };
        Media {
            alac: make("alac", "a.m4a"),
            mp3: make("libmp3lame", "b.mp3"),
            aac: make("aac", "c.m4a"),
            _dir: dir,
        }
    })
}

type Rgb = [u8; 3];
const RED: Rgb = [255, 0, 0];
const GREEN: Rgb = [0, 255, 0];
const BLUE: Rgb = [0, 0, 255];
const YELLOW: Rgb = [255, 255, 0];
const CYAN: Rgb = [0, 255, 255];
const MAGENTA: Rgb = [255, 0, 255];
const WHITE: Rgb = [255, 255, 255];
const BLACK: Rgb = [0, 0, 0];

/// A square JPEG (or PNG, by extension) with differently coloured halves.
fn cover_file(dir: &Path, name: &str, top: Rgb, bottom: Rgb) -> PathBuf {
    let out = dir.join(name);
    let colour = |c: Rgb| {
        format!(
            "color=c=0x{:02X}{:02X}{:02X}:s=600x300:d=1",
            c[0], c[1], c[2]
        )
    };
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            &colour(top),
            "-f",
            "lavfi",
            "-i",
            &colour(bottom),
            "-filter_complex",
            "vstack",
            "-frames:v",
            "1",
            "-q:v",
            "2",
        ],
        &out,
    );
    out
}

/// A fake 30 GB 5G iPod whose SysInfo is empty, like the real one.
fn fake_ipod() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    testing::init_fake_ipod(dir.path(), "MA002").unwrap();
    fs::write(sysinfo(dir.path()), "").unwrap();
    dir
}

fn sysinfo(ipod: &Path) -> PathBuf {
    ipod.join("iPod_Control/Device/SysInfo")
}

fn database(ipod: &Path) -> PathBuf {
    ipod.join("iPod_Control/iTunes/iTunesDB")
}

fn music_files(ipod: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in fs::read_dir(ipod.join("iPod_Control/Music")).unwrap() {
        for file in fs::read_dir(dir.unwrap().path()).unwrap() {
            files.push(file.unwrap().path());
        }
    }
    files.sort();
    files
}

fn track(title: &str, album: &str) -> PreparedTrack {
    with_file(title, album, &media().mp3, "mp3")
}

fn with_file(title: &str, album: &str, file: &Path, codec: &str) -> PreparedTrack {
    PreparedTrack {
        source: ServerTrack {
            id: title.into(),
            title: title.into(),
            artist: "Artist".into(),
            album: album.into(),
            duration_secs: 1,
            ..Default::default()
        },
        file: file.into(),
        audio: AudioInfo {
            codec: codec.into(),
            sample_rate: 44_100,
            bits_per_sample: Some(16),
            channels: 1,
            bitrate_kbps: 64,
            duration_ms: 1000,
        },
        artwork: None,
    }
}

fn with_art(title: &str, album: &str, art: &Path) -> PreparedTrack {
    PreparedTrack {
        artwork: Some(art.into()),
        ..track(title, album)
    }
}

#[track_caller]
fn assert_cover(ipod: &Ipod, dbid: u64, top: Rgb, bottom: Rgb) {
    let near = |a: Rgb, b: Rgb| a.iter().zip(b).all(|(&a, b)| a.abs_diff(b) <= 24);
    // The two cover formats of the 5G: 100x100 and 200x200.
    for size in [100, 200] {
        let c = testing::cover(ipod, dbid, size).expect("no cover stored");
        assert_eq!((c.width, c.height), (size, size));
        assert!(
            near(c.top, top) && near(c.bottom, bottom),
            "track {dbid} at {size}px: {:?}/{:?}, expected {top:?}/{bottom:?}",
            c.top,
            c.bottom
        );
    }
}

fn titles(ipod: &Ipod) -> Vec<String> {
    let mut titles: Vec<_> = ipod.tracks().into_iter().map(|t| t.title).collect();
    titles.sort();
    titles
}

// ---- tests ------------------------------------------------------------------

#[test]
fn add_save_reopen_keeps_all_metadata() {
    let dir = fake_ipod();
    let long = "Sehr langer Titel – ".repeat(300);
    let mut unicode = with_file(
        "Ölüberschuß 東京の夜 🎵🎧",
        "Ärger & Co – アルバム",
        &media().alac,
        "alac",
    );
    unicode.source.artist = "Björk Guðmundsdóttir".into();
    unicode.source.album_artist = Some("Sigur Rós 🌋".into());
    unicode.source.genre = Some("Électronique".into());
    unicode.source.track_no = Some(3);
    unicode.source.disc_no = Some(2);
    unicode.source.year = Some(1997);
    unicode.source.compilation = true;

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert!(ipod.model_name().contains("Video"), "{}", ipod.model_name());
    assert!(ipod.supports_artwork());
    assert!(ipod.tracks().is_empty());
    let a = ipod.add(&unicode).unwrap();
    let b = ipod.add(&track(&long, "B")).unwrap();
    let c = ipod
        .add(&with_file("nul\0byte", "C", &media().aac, "aac"))
        .unwrap();
    assert!(a != 0 && b != 0 && c != 0 && a != b && b != c && a != c);
    ipod.save().unwrap();
    drop(ipod);

    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let tracks = ipod.tracks();
    assert_eq!(tracks.len(), 3);
    let get = |id| tracks.iter().find(|t| t.dbid == id).expect("dbid changed");
    let t = get(a);
    assert_eq!(t.title, "Ölüberschuß 東京の夜 🎵🎧");
    assert_eq!(t.artist, "Björk Guðmundsdóttir");
    assert_eq!(t.album, "Ärger & Co – アルバム");
    assert_eq!(
        (t.track_no, t.disc_no, t.duration_ms),
        (Some(3), Some(2), 1000)
    );
    assert_eq!(t.size_bytes, fs::metadata(&media().alac).unwrap().len());
    assert_eq!(get(b).title, long);
    assert_eq!((get(b).track_no, get(b).disc_no), (None, None));
    assert_eq!(get(c).title, "nulbyte");

    let string = |field| testing::get_string(&ipod, a, field).unwrap();
    assert_eq!(string("albumartist"), "Sigur Rós 🌋");
    assert_eq!(string("genre"), "Électronique");
    assert_eq!(string("filetype"), "Apple Lossless audio file");
    assert_eq!(testing::get_int(&ipod, a, "year"), 1997);
    assert_eq!(testing::get_int(&ipod, a, "compilation"), 1);
    assert_eq!(testing::get_int(&ipod, a, "mediatype"), 1);
    assert_eq!(testing::get_int(&ipod, a, "samplerate"), 44_100);
    assert_eq!(testing::get_int(&ipod, a, "bitrate"), 64);
    let added = testing::get_int(&ipod, a, "time_added");
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    assert!((now - added).abs() < 600, "time_added {added}, now {now}");

    // The audio is on the iPod, byte for byte, with the right extension.
    let on_ipod = testing::get_string(&ipod, a, "ipod_path").unwrap();
    assert!(on_ipod.ends_with(".m4a"), "{on_ipod}");
    let file = dir
        .path()
        .join(on_ipod.trim_start_matches(':').replace(':', "/"));
    assert_eq!(fs::read(file).unwrap(), fs::read(&media().alac).unwrap());
    assert_eq!(music_files(dir.path()).len(), 3);
    // The model was only ever set in memory.
    assert_eq!(fs::read(sysinfo(dir.path())).unwrap(), b"");
}

#[test]
fn extension_follows_the_codec_and_unplayable_files_are_refused() {
    let dir = fake_ipod();
    let tmp = tempfile::tempdir().unwrap();
    let odd = tmp.path().join("download.tmp");
    fs::copy(&media().mp3, &odd).unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let a = ipod.add(&with_file("odd", "A", &odd, "mp3")).unwrap();
    assert!(testing::get_string(&ipod, a, "ipod_path")
        .unwrap()
        .ends_with(".mp3"));
    let error = ipod.add(&with_file("flac", "A", &odd, "flac")).unwrap_err();
    assert!(error.to_string().contains("flac"), "{error}");
    assert!(ipod
        .add(&with_file("gone", "A", &tmp.path().join("nope.mp3"), "mp3"))
        .is_err());
    assert_eq!(music_files(dir.path()).len(), 1);
}

/// Several sessions, each adding and removing albums with different covers.
fn covers_across_saves(model: &str) {
    let dir = fake_ipod();
    let art = tempfile::tempdir().unwrap();
    let open = || Ipod::open(dir.path(), Some(model)).unwrap();
    let cover = |name: &str, top, bottom| cover_file(art.path(), name, top, bottom);

    let mut ipod = open();
    let a = cover("a.jpg", RED, BLUE);
    let b = cover("b.png", GREEN, YELLOW);
    let a1 = ipod.add(&with_art("a1", "A", &a)).unwrap();
    let a2 = ipod.add(&with_art("a2", "A", &a)).unwrap();
    let b1 = ipod.add(&with_art("b1", "B", &b)).unwrap();
    let plain = ipod.add(&track("plain", "P")).unwrap();
    let b2 = ipod.add(&with_art("b2", "B", &b)).unwrap();
    // The caller may delete its temporary files before saving.
    fs::remove_file(&a).unwrap();
    fs::remove_file(&b).unwrap();
    ipod.save().unwrap();
    assert_cover(&ipod, a1, RED, BLUE);
    assert_cover(&ipod, b2, GREEN, YELLOW);
    drop(ipod);

    // The same file name with another picture must not reuse the old one.
    let mut ipod = open();
    let c = cover("a.jpg", CYAN, MAGENTA);
    let c1 = ipod.add(&with_art("c1", "C", &c)).unwrap();
    ipod.remove(a1).unwrap();
    ipod.save().unwrap();
    drop(ipod);

    let mut ipod = open();
    let d = cover("d.jpg", WHITE, BLACK);
    ipod.remove(b1).unwrap();
    let d1 = ipod.add(&with_art("d1", "D", &d)).unwrap();
    ipod.save().unwrap();
    ipod.remove(b2).unwrap();
    ipod.save().unwrap();
    drop(ipod);

    // A session that only adds a track without a cover.
    let mut ipod = open();
    let plain2 = ipod.add(&track("plain2", "P")).unwrap();
    ipod.save().unwrap();
    drop(ipod);

    let ipod = open();
    assert_eq!(titles(&ipod), ["a2", "c1", "d1", "plain", "plain2"]);
    assert_cover(&ipod, a2, RED, BLUE);
    assert_cover(&ipod, c1, CYAN, MAGENTA);
    assert_cover(&ipod, d1, WHITE, BLACK);
    assert!(testing::cover(&ipod, plain, 100).is_none());
    assert!(testing::cover(&ipod, plain2, 100).is_none());
    assert_eq!(fs::read(sysinfo(dir.path())).unwrap(), b"");
}

#[test]
fn covers_stay_right_on_a_5g() {
    covers_across_saves("video-5g");
}

#[test]
fn covers_stay_right_on_a_5_5g() {
    covers_across_saves("video-5.5g");
}

#[test]
fn covers_are_kept_when_sysinfo_names_the_model() {
    let dir = fake_ipod();
    fs::write(sysinfo(dir.path()), "ModelNumStr: MA446\n").unwrap();
    let art = tempfile::tempdir().unwrap();
    let a = cover_file(art.path(), "a.jpg", RED, BLUE);
    let mut ipod = Ipod::open(dir.path(), None).unwrap();
    let a1 = ipod.add(&with_art("a1", "A", &a)).unwrap();
    ipod.save().unwrap();
    drop(ipod);
    let mut ipod = Ipod::open(dir.path(), None).unwrap();
    ipod.add(&track("plain", "P")).unwrap();
    ipod.save().unwrap();
    drop(ipod);
    assert_cover(&Ipod::open(dir.path(), None).unwrap(), a1, RED, BLUE);
    assert_eq!(
        fs::read(sysinfo(dir.path())).unwrap(),
        b"ModelNumStr: MA446\n"
    );
}

#[test]
fn a_broken_cover_does_not_fail_the_track() {
    let dir = fake_ipod();
    let tmp = tempfile::tempdir().unwrap();
    let bad = tmp.path().join("bad.jpg");
    fs::write(&bad, b"this is not a JPEG").unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let a = ipod.add(&with_art("a", "A", &bad)).unwrap();
    let b = ipod
        .add(&with_art("b", "A", &tmp.path().join("missing.jpg")))
        .unwrap();
    ipod.save().unwrap();
    assert_eq!(titles(&ipod), ["a", "b"]);
    assert!(testing::cover(&ipod, a, 100).is_none());
    assert!(testing::cover(&ipod, b, 100).is_none());
}

#[test]
fn unreadable_cover_database_makes_the_ipod_read_only() {
    let dir = fake_ipod();
    let art = tempfile::tempdir().unwrap();
    let a = cover_file(art.path(), "a.jpg", RED, BLUE);
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.add(&with_art("a", "A", &a)).unwrap();
    ipod.save().unwrap();
    drop(ipod);
    fs::write(
        dir.path().join("iPod_Control/Artwork/ArtworkDB"),
        b"garbage",
    )
    .unwrap();

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert!(!ipod.supports_artwork());
    let error = ipod.save().unwrap_err().to_string();
    assert!(error.contains("cover art"), "{error}");
    let ithmbs = fs::read_dir(dir.path().join("iPod_Control/Artwork"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "ithmb")
        })
        .count();
    assert_eq!(ithmbs, 2);
}

#[test]
fn remove_deletes_the_file_only_after_save() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let a = ipod.add(&track("a", "A")).unwrap();
    ipod.add(&track("b", "A")).unwrap();
    ipod.save().unwrap();
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let before = fs::read(database(dir.path())).unwrap();
    ipod.remove(a).unwrap();
    assert_eq!(titles(&ipod), ["b"]);
    assert_eq!(music_files(dir.path()).len(), 2);
    assert_eq!(fs::read(database(dir.path())).unwrap(), before);
    assert!(ipod.remove(a).is_err());
    // Dropping without saving changes nothing.
    drop(ipod);
    assert_eq!(music_files(dir.path()).len(), 2);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(titles(&ipod), ["a", "b"]);
    ipod.remove(a).unwrap();
    ipod.save().unwrap();
    assert_eq!(music_files(dir.path()).len(), 1);
    assert_eq!(titles(&Ipod::open(dir.path(), MODEL).unwrap()), ["b"]);
}

#[test]
fn files_outside_the_music_directory_are_never_deleted() {
    let dir = fake_ipod();
    let outside = tempfile::tempdir().unwrap();
    let precious = outside.path().join("precious.mp3");
    fs::write(&precious, b"keep me").unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let a = ipod.add(&track("a", "A")).unwrap();
    ipod.save().unwrap();
    // The track's file turns out to be a link to somewhere else.
    let file = music_files(dir.path()).remove(0);
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&precious, &file).unwrap();
    ipod.remove(a).unwrap();
    ipod.save().unwrap();
    assert_eq!(fs::read(&precious).unwrap(), b"keep me");
}

#[test]
fn adds_that_are_never_saved_leave_no_files() {
    let dir = fake_ipod();
    let before = fs::read(database(dir.path())).unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.add(&track("a", "A")).unwrap();
    assert_eq!(music_files(dir.path()).len(), 1);
    drop(ipod);
    assert!(music_files(dir.path()).is_empty());
    assert_eq!(fs::read(database(dir.path())).unwrap(), before);
}

/// Write what the iPod firmware leaves behind after playing music.
fn write_play_counts(ipod: &Path, entries: &[(u32, u32)]) {
    let mut data = b"mhdp".to_vec();
    for value in [0x60_u32, 0x1c, entries.len() as u32] {
        data.extend(value.to_le_bytes());
    }
    data.resize(0x60, 0);
    for &(plays, rating) in entries {
        // plays, last played, bookmark, rating, unknown, skips, last skipped
        for value in [plays, 0, 0, rating, 0, 0, 0] {
            data.extend(value.to_le_bytes());
        }
    }
    fs::write(ipod.join("iPod_Control/iTunes/Play Counts"), data).unwrap();
}

#[test]
fn playlists_ratings_and_play_counts_survive() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let a = ipod.add(&track("a", "A")).unwrap();
    let b = ipod.add(&track("b", "A")).unwrap();
    let c = ipod.add(&track("c", "A")).unwrap();
    testing::add_playlist(&mut ipod, "Favourites ♥", &[c, a, b, a]);
    testing::set_int(&mut ipod, c, "playcount", 7);
    testing::set_int(&mut ipod, c, "rating", 100);
    ipod.save().unwrap();
    drop(ipod);

    // Entries are in database order: a, b, c.
    write_play_counts(dir.path(), &[(2, 60), (0, 0), (1, 80)]);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.remove(a).unwrap();
    let d = ipod.add(&track("d", "A")).unwrap();
    ipod.save().unwrap();
    drop(ipod);
    assert!(!dir.path().join("iPod_Control/iTunes/Play Counts").exists());

    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(testing::playlist(&ipod, "Favourites ♥"), Some(vec![c, b]));
    assert_eq!(testing::get_int(&ipod, c, "playcount"), 8);
    assert_eq!(testing::get_int(&ipod, c, "rating"), 80);
    assert_eq!(testing::get_int(&ipod, b, "playcount"), 0);
    assert_eq!(testing::get_int(&ipod, d, "playcount"), 0);
}

#[test]
fn videos_and_podcasts_are_not_listed_as_songs() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.add(&track("song", "A")).unwrap();
    let video = ipod.add(&track("video", "A")).unwrap();
    let podcast = ipod.add(&track("podcast", "A")).unwrap();
    testing::set_int(&mut ipod, video, "mediatype", 2);
    testing::set_int(&mut ipod, podcast, "mediatype", 4);
    ipod.save().unwrap();
    drop(ipod);
    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(titles(&ipod), ["song"]);
    assert_eq!(testing::get_int(&ipod, video, "mediatype"), 2);
}

#[test]
fn backup_is_the_database_from_before_the_first_save() {
    let dir = fake_ipod();
    let backup = dir
        .path()
        .join("iPod_Control/iTunes/iTunesDB.wheelsync-backup");
    let original = fs::read(database(dir.path())).unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.add(&track("a", "A")).unwrap();
    assert!(!backup.exists());
    ipod.save().unwrap();
    assert_eq!(fs::read(&backup).unwrap(), original);
    ipod.add(&track("b", "A")).unwrap();
    ipod.save().unwrap();
    assert_eq!(fs::read(&backup).unwrap(), original);
    drop(ipod);

    let second = fs::read(database(dir.path())).unwrap();
    Ipod::open(dir.path(), MODEL).unwrap().save().unwrap();
    assert_eq!(fs::read(&backup).unwrap(), second);
    assert!(!backup.with_extension("wheelsync-backup.tmp").exists());
}

#[test]
fn a_directory_without_database_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let error = Ipod::open(dir.path(), MODEL).err().unwrap().to_string();
        assert!(error.contains("iPod_Control/iTunes/iTunesDB"), "{error}");
        fs::create_dir_all(dir.path().join("iPod_Control/iTunes")).unwrap();
    }
    fs::write(database(dir.path()), b"not a database").unwrap();
    assert!(Ipod::open(dir.path(), MODEL).is_err());
    assert!(Ipod::open(&dir.path().join("missing"), MODEL).is_err());
}

#[test]
fn unknown_config_model_lists_the_accepted_values() {
    let dir = fake_ipod();
    let error = Ipod::open(dir.path(), Some("nano"))
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("video-5g") && error.contains("video-5.5g"),
        "{error}"
    );
}

#[track_caller]
fn assert_read_only(dir: &Path, model: Option<&str>, reason: &str) {
    let before = fs::read(database(dir)).unwrap();
    let files = music_files(dir);
    let mut ipod = Ipod::open(dir, model).unwrap();
    assert!(!ipod.supports_artwork());
    let tracks = ipod.tracks();
    assert_eq!(tracks.len(), 1);
    assert!(tracks[0].has_cover, "nothing may be attempted");
    let image = dir.join("no-such-image.jpg");
    for error in [
        ipod.set_cover(tracks[0].dbid, &image).unwrap_err(),
        ipod.replace(tracks[0].dbid, 1).unwrap_err(),
        ipod.add(&track("x", "A")).unwrap_err(),
        ipod.remove(tracks[0].dbid).unwrap_err(),
        ipod.save().unwrap_err(),
    ] {
        assert!(error.to_string().contains(reason), "{error}");
    }
    drop(ipod);
    assert_eq!(fs::read(database(dir)).unwrap(), before);
    assert_eq!(music_files(dir), files);
}

#[test]
fn unidentified_and_unsupported_models_are_read_only() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.add(&track("a", "A")).unwrap();
    ipod.save().unwrap();
    drop(ipod);
    fs::remove_file(
        dir.path()
            .join("iPod_Control/iTunes/iTunesDB.wheelsync-backup"),
    )
    .unwrap();

    assert_read_only(dir.path(), None, "ipod.model");
    assert_eq!(
        Ipod::open(dir.path(), None).unwrap().model_name(),
        "Unknown iPod"
    );
    // A Classic identifies itself; the config value must not override that.
    fs::write(sysinfo(dir.path()), "ModelNumStr: MB029\n").unwrap();
    assert_read_only(dir.path(), MODEL, "not supported");
    assert!(!dir
        .path()
        .join("iPod_Control/iTunes/iTunesDB.wheelsync-backup")
        .exists());
}

#[test]
fn a_failed_copy_is_rolled_back() {
    use std::os::unix::fs::PermissionsExt;
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let keep = ipod.add(&track("keep", "A")).unwrap();

    // A sysfs file claims 4096 bytes but delivers a few: a partial copy.
    let short = Path::new("/sys/kernel/uevent_seqnum");
    let error = ipod
        .add(&with_file("short", "A", short, "mp3"))
        .unwrap_err();
    assert!(error.to_string().contains("incomplete"), "{error}");

    // The copy cannot even start.
    let music = dir.path().join("iPod_Control/Music");
    let mode = |m: u32| {
        for d in fs::read_dir(&music).unwrap() {
            fs::set_permissions(d.unwrap().path(), fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0o555);
    let result = ipod.add(&track("denied", "A"));
    mode(0o755);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("copying to the iPod failed"));

    assert_eq!(music_files(dir.path()).len(), 1);
    assert_eq!(titles(&ipod), ["keep"]);
    ipod.save().unwrap();
    drop(ipod);
    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(titles(&ipod), ["keep"]);
    assert_eq!(ipod.tracks()[0].dbid, keep);
}

#[test]
fn three_hundred_tracks_with_covers() {
    let dir = fake_ipod();
    let art = tempfile::tempdir().unwrap();
    let colours = [RED, GREEN, BLUE, YELLOW, CYAN, MAGENTA, WHITE, BLACK];
    let covers: Vec<_> = (0..30)
        .map(|i| {
            let (top, bottom) = (colours[i % 8], colours[(i / 8 + i + 1) % 8]);
            (
                cover_file(art.path(), &format!("{i}.jpg"), top, bottom),
                top,
                bottom,
            )
        })
        .collect();
    let start = Instant::now();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let ids: Vec<u64> = (0..300)
        .map(|i| {
            let album = i / 10;
            ipod.add(&with_art(
                &format!("t{i}"),
                &format!("album {album}"),
                &covers[album].0,
            ))
            .unwrap()
        })
        .collect();
    let added = start.elapsed();
    ipod.save().unwrap();
    let saved = start.elapsed();
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(ipod.tracks().len(), 300);
    // Holes all over the thumbnail files, which get compacted on save.
    for id in ids.iter().step_by(3) {
        ipod.remove(*id).unwrap();
    }
    ipod.save().unwrap();
    drop(ipod);
    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(ipod.tracks().len(), 200);
    assert_eq!(music_files(dir.path()).len(), 200);
    for (i, id) in ids.iter().enumerate().filter(|(i, _)| i % 3 != 0) {
        let (_, top, bottom) = &covers[i / 10];
        assert_cover(&ipod, *id, *top, *bottom);
    }
    println!(
        "300 tracks: add {added:?}, add+save {saved:?}, total {:?}",
        start.elapsed()
    );
    assert!(saved.as_secs() < 60);
}

#[test]
fn unreadable_cover_database_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    testing::init_fake_ipod(dir.path(), "MA446").unwrap();
    let artwork = dir.path().join("iPod_Control/Artwork");
    fs::create_dir_all(&artwork).unwrap();
    let _ = fs::remove_file(artwork.join("ArtworkDB"));
    // Reading a directory fails like a damaged file does.
    fs::create_dir(artwork.join("ArtworkDB")).unwrap();
    let error = Ipod::open(dir.path(), MODEL).err().expect("must fail");
    assert!(format!("{error:#}").contains("fsck.vfat"), "{error:#}");
}

// ---- repair -------------------------------------------------------------------

/// Where the audio of a track is.
fn file_of(dir: &Path, ipod: &Ipod, dbid: u64) -> PathBuf {
    let path = testing::get_string(ipod, dbid, "ipod_path").unwrap();
    dir.join(path.trim_start_matches(':').replace(':', "/"))
}

fn damaged(ipod: &Ipod) -> Vec<String> {
    let mut titles: Vec<_> = ipod
        .tracks()
        .into_iter()
        .filter(|t| t.damaged)
        .map(|t| t.title)
        .collect();
    titles.sort();
    titles
}

fn set_len(file: &Path, len: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(file)
        .unwrap()
        .set_len(len)
        .unwrap();
}

#[test]
fn missing_and_cut_off_files_are_damaged() {
    use std::os::unix::fs::PermissionsExt;
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let names = ["whole", "cut", "gone", "longer", "unsized", "lost"];
    let ids = names.map(|n| ipod.add(&track(n, "A")).unwrap());
    let [_, cut, gone, longer, unsized_, lost] = ids;
    assert!(damaged(&ipod).is_empty());
    testing::set_int(&mut ipod, unsized_, "size", 0);
    testing::set_int(&mut ipod, lost, "size", 0);
    ipod.save().unwrap();

    let size = fs::metadata(&media().mp3).unwrap().len();
    set_len(&file_of(dir.path(), &ipod, cut), size - 1);
    set_len(&file_of(dir.path(), &ipod, longer), size + 100);
    set_len(&file_of(dir.path(), &ipod, unsized_), 10);
    fs::remove_file(file_of(dir.path(), &ipod, gone)).unwrap();
    fs::remove_file(file_of(dir.path(), &ipod, lost)).unwrap();
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(damaged(&ipod), ["cut", "gone", "lost"]);
    // Kept up to date while open.
    ipod.remove(gone).unwrap();
    ipod.add(&track("new", "A")).unwrap();
    assert_eq!(damaged(&ipod), ["cut", "lost"]);
    drop(ipod);

    // Files that cannot even be looked at are not called damaged.
    let mode = |m: u32| {
        for d in fs::read_dir(dir.path().join("iPod_Control/Music")).unwrap() {
            fs::set_permissions(d.unwrap().path(), fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0o000);
    let ipod = Ipod::open(dir.path(), MODEL);
    mode(0o755);
    assert!(damaged(&ipod.unwrap()).is_empty());
}

#[test]
fn an_ipod_without_artwork_never_lacks_a_cover() {
    let dir = tempfile::tempdir().unwrap();
    testing::init_fake_ipod(dir.path(), "M9282").unwrap();
    fs::write(sysinfo(dir.path()), "ModelNumStr: M9282\n").unwrap();
    let art = tempfile::tempdir().unwrap();
    let a = cover_file(art.path(), "a.jpg", RED, BLUE);
    let mut ipod = Ipod::open(dir.path(), None).unwrap();
    assert!(!ipod.supports_artwork(), "{}", ipod.model_name());
    let id = ipod.add(&track("a", "A")).unwrap();
    assert!(ipod.tracks()[0].has_cover);
    assert!(ipod.set_cover(id, &a).is_err());
    ipod.save().unwrap();
}

/// Everything a new cover must leave alone.
fn history(ipod: &Ipod, dbid: u64) -> Vec<i64> {
    [
        "rating",
        "playcount",
        "skipcount",
        "time_added",
        "time_modified",
        "year",
        "size",
        "mediatype",
    ]
    .map(|field| testing::get_int(ipod, dbid, field))
    .into()
}

fn artwork_files(ipod: &Path) -> Vec<PathBuf> {
    fs::read_dir(ipod.join("iPod_Control/Artwork"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "ithmb") || p.ends_with("ArtworkDB"))
        .collect()
}

/// The cover index and thumbnails are lost, the songs are not.
fn covers_restored(some_new_covers_first: bool) {
    let dir = fake_ipod();
    let art = tempfile::tempdir().unwrap();
    let colours = [
        (RED, BLUE),
        (GREEN, YELLOW),
        (CYAN, MAGENTA),
        (WHITE, BLACK),
        (BLUE, GREEN),
    ];
    let covers: Vec<_> = colours
        .iter()
        .enumerate()
        .map(|(i, &(top, bottom))| cover_file(art.path(), &format!("{i}.jpg"), top, bottom))
        .collect();
    let open = || Ipod::open(dir.path(), MODEL).unwrap();

    let mut ipod = open();
    // Albums interleaved, as after several syncs.
    let ids: Vec<u64> = (0..20)
        .map(|i| {
            ipod.add(&with_art(
                &format!("t{i}"),
                &format!("{}", i % 5),
                &covers[i % 5],
            ))
            .unwrap()
        })
        .collect();
    testing::add_playlist(&mut ipod, "Mix", &[ids[7], ids[0], ids[12]]);
    for (i, &id) in ids.iter().enumerate() {
        testing::set_int(&mut ipod, id, "rating", (i % 6) as i64 * 20);
        testing::set_int(&mut ipod, id, "playcount", i as i64);
        testing::set_int(&mut ipod, id, "skipcount", 2);
        testing::set_int(&mut ipod, id, "time_added", 1_500_000_000 + i as i64);
    }
    ipod.save().unwrap();
    let before: Vec<_> = ids.iter().map(|&id| history(&ipod, id)).collect();
    drop(ipod);
    assert_eq!(artwork_files(dir.path()).len(), 3);
    for file in artwork_files(dir.path()) {
        fs::remove_file(file).unwrap();
    }

    let mut extra = Vec::new();
    if some_new_covers_first {
        let mut ipod = open();
        assert!(ipod.supports_artwork(), "must still be writable");
        extra = (0..3)
            .map(|i| {
                ipod.add(&with_art(&format!("new{i}"), "n", &covers[i]))
                    .unwrap()
            })
            .collect();
        ipod.save().unwrap();
    }

    let mut ipod = open();
    assert!(ipod.supports_artwork(), "must still be writable");
    let lacking: Vec<u64> = ipod
        .tracks()
        .iter()
        .filter(|t| !t.has_cover)
        .map(|t| t.dbid)
        .collect();
    assert_eq!(lacking.len(), ids.len());
    assert!(damaged(&ipod).is_empty());
    for (n, &id) in ids.iter().enumerate() {
        assert!(ipod.set_cover(id, &covers[n % 5]).unwrap());
        assert!(ipod.tracks().iter().any(|t| t.dbid == id && t.has_cover));
        // Several saves, some in the same session and some not.
        if n % 4 == 3 {
            ipod.save().unwrap();
        }
        if n % 8 == 7 {
            drop(ipod);
            ipod = open();
        }
    }
    ipod.save().unwrap();
    drop(ipod);

    let ipod = open();
    assert!(ipod.tracks().iter().all(|t| t.has_cover && !t.damaged));
    for (n, &id) in ids.iter().enumerate() {
        let (top, bottom) = colours[n % 5];
        assert_cover(&ipod, id, top, bottom);
        assert_eq!(history(&ipod, id), before[n], "track {n}");
    }
    for (n, &id) in extra.iter().enumerate() {
        assert_cover(&ipod, id, colours[n].0, colours[n].1);
    }
    assert_eq!(
        testing::playlist(&ipod, "Mix"),
        Some(vec![ids[7], ids[0], ids[12]])
    );
    assert_eq!(music_files(dir.path()).len(), ipod.tracks().len());
    // One 100x100 and one 200x200 thumbnail per song, shared by nobody, no holes.
    let total: u64 = artwork_files(dir.path())
        .iter()
        .filter(|p| !p.ends_with("ArtworkDB"))
        .map(|p| fs::metadata(p).unwrap().len())
        .sum();
    assert_eq!(total, ipod.tracks().len() as u64 * 100_000);
}

#[test]
fn lost_covers_are_restored() {
    covers_restored(false);
}

#[test]
fn lost_covers_are_restored_next_to_new_ones() {
    covers_restored(true);
}

#[test]
fn a_cover_that_cannot_be_decoded_changes_nothing() {
    let dir = fake_ipod();
    let tmp = tempfile::tempdir().unwrap();
    let good = cover_file(tmp.path(), "a.jpg", RED, BLUE);
    let bad = tmp.path().join("bad.jpg");
    fs::write(&bad, [0xff, 0xd8, 0xff, 0xe0, 1, 2, 3]).unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let a = ipod.add(&with_art("a", "A", &good)).unwrap();
    let b = ipod.add(&track("b", "A")).unwrap();
    for id in [a, b] {
        assert!(!ipod.set_cover(id, &bad).unwrap());
        assert!(!ipod.set_cover(id, &tmp.path().join("missing.jpg")).unwrap());
    }
    assert!(ipod.set_cover(12345, &good).is_err());
    ipod.save().unwrap();
    drop(ipod);
    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_cover(&ipod, a, RED, BLUE);
    assert!(testing::cover(&ipod, b, 100).is_none());
}

#[test]
fn a_replacement_takes_over_history_and_playlists() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let x = ipod.add(&track("x", "A")).unwrap();
    let old = ipod.add(&track("song", "A")).unwrap();
    let y = ipod.add(&track("y", "A")).unwrap();
    testing::add_playlist(&mut ipod, "One", &[x, old, y, old]);
    testing::add_playlist(&mut ipod, "Two", &[old]);
    testing::set_int(&mut ipod, old, "rating", 80);
    testing::set_int(&mut ipod, old, "playcount", 9);
    testing::set_int(&mut ipod, old, "skipcount", 1);
    testing::set_int(&mut ipod, old, "time_added", 1_500_000_000);
    ipod.save().unwrap();
    let old_file = file_of(dir.path(), &ipod, old);
    set_len(&old_file, 100);
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(damaged(&ipod), ["song"]);
    let new = ipod.add(&track("song", "A")).unwrap();
    assert!(ipod.replace(new, new).is_err());
    ipod.replace(old, new).unwrap();
    assert!(damaged(&ipod).is_empty());
    assert!(
        old_file.exists(),
        "only deleted once the database is written"
    );
    ipod.save().unwrap();
    drop(ipod);

    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(titles(&ipod), ["song", "x", "y"]);
    assert!(damaged(&ipod).is_empty());
    assert_eq!(testing::playlist(&ipod, "One"), Some(vec![x, new, y, new]));
    assert_eq!(testing::playlist(&ipod, "Two"), Some(vec![new]));
    let got =
        ["rating", "playcount", "skipcount", "time_added"].map(|f| testing::get_int(&ipod, new, f));
    assert_eq!(got, [80, 9, 1, 1_500_000_000]);
    assert_eq!(music_files(dir.path()).len(), 3);
}

// ---- podcasts ---------------------------------------------------------------

fn marker(episode: &str, position_ms: u64) -> Marker {
    Marker {
        item_id: "li_show-1".into(),
        episode_id: episode.into(),
        position_ms,
        play_count: 0,
        written_ms: 1_700_000_000_123,
    }
}

fn episode(title: &str, bookmark_ms: u64) -> NewEpisode {
    let audio = track(title, "").audio;
    NewEpisode {
        title: title.into(),
        podcast: "The Show – 番組".into(),
        author: "Host".into(),
        description: "What it is about.\nSecond line.".into(),
        published_ms: 1_600_000_000_000,
        bookmark_ms,
        marker: marker(title, bookmark_ms),
        file: media().mp3.clone(),
        audio,
        artwork: None,
    }
}

fn listed(ipod: &Ipod, dbid: u64) -> EpisodeTrack {
    ipod.episodes()
        .into_iter()
        .find(|e| e.dbid == dbid)
        .expect("not listed as an episode")
}

#[test]
fn an_episode_is_a_podcast_in_every_respect() {
    let dir = fake_ipod();
    let art = tempfile::tempdir().unwrap();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let song = ipod.add(&track("song", "A")).unwrap();
    assert_eq!(testing::playlist(&ipod, "Podcasts"), None);
    let one = ipod
        .add_episode(&NewEpisode {
            artwork: Some(cover_file(art.path(), "c.jpg", RED, BLUE)),
            ..episode("one", 0)
        })
        .unwrap();
    let two = ipod
        .add_episode(&NewEpisode {
            author: String::new(),
            ..episode("two", 61_000)
        })
        .unwrap();
    ipod.save().unwrap();
    drop(ipod);

    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    // One Podcasts playlist with both; like every track they are in the master playlist.
    assert_eq!(testing::playlist(&ipod, "Podcasts"), Some(vec![one, two]));
    assert_eq!(testing::playlist(&ipod, "test"), Some(vec![song, one, two]));
    assert_eq!(titles(&ipod), ["song"]);
    for (field, value) in [
        ("mediatype", 4),
        ("mark_unplayed", 2),
        ("remember_playback_position", 1),
        ("skip_when_shuffling", 1),
        ("flag4", 1),
        ("time_released", 1_600_000_000),
    ] {
        assert_eq!(testing::get_int(&ipod, two, field), value, "{field}");
    }
    for (field, value) in [
        ("album", "The Show – 番組"),
        ("artist", "The Show – 番組"),
        ("description", "What it is about.\nSecond line."),
        ("podcasturl", "wheelsync:li_show-1/two"),
        ("podcastrss", "wheelsync:61000/0/1700000000123"),
    ] {
        assert_eq!(
            testing::get_string(&ipod, two, field).as_deref(),
            Some(value),
            "{field}"
        );
    }
    assert_eq!(
        testing::get_string(&ipod, one, "artist").as_deref(),
        Some("Host")
    );
    assert_cover(&ipod, one, RED, BLUE);

    let got = listed(&ipod, two);
    assert_eq!(
        (
            got.bookmark_ms,
            got.play_count,
            got.played_at_ms,
            got.damaged
        ),
        (61_000, 0, None, false)
    );
    assert_eq!(
        (got.title.as_str(), got.podcast.as_str()),
        ("two", "The Show – 番組")
    );
    assert_eq!(got.marker, Some(marker("two", 61_000)));
    assert_eq!(ipod.episodes().len(), 2);
}

#[test]
fn bookmarks_and_removal_of_episodes() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let one = ipod.add_episode(&episode("one", 0)).unwrap();
    let two = ipod.add_episode(&episode("two", 0)).unwrap();
    testing::set_int(&mut ipod, two, "playcount", 3);
    ipod.save().unwrap();
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.set_bookmark(two, 90_000, 1_700_000_999_000).unwrap();
    assert!(ipod.set_bookmark(99, 1, 1).is_err());
    ipod.remove(one).unwrap();
    assert_eq!(music_files(dir.path()).len(), 2);
    ipod.save().unwrap();
    assert_eq!(music_files(dir.path()).len(), 1);
    drop(ipod);

    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(testing::playlist(&ipod, "Podcasts"), Some(vec![two]));
    assert_eq!(testing::playlist(&ipod, "test"), Some(vec![two]));
    let got = listed(&ipod, two);
    assert_eq!(got.bookmark_ms, 90_000);
    let want = Marker {
        position_ms: 90_000,
        play_count: 3,
        written_ms: 1_700_000_999_000,
        ..marker("two", 0)
    };
    assert_eq!(got.marker, Some(want));
}

#[test]
fn a_replaced_episode_keeps_its_progress_and_one_place_under_podcasts() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    let old = ipod.add_episode(&episode("one", 30_000)).unwrap();
    testing::set_int(&mut ipod, old, "playcount", 1);
    testing::set_int(&mut ipod, old, "mark_unplayed", 1);
    ipod.save().unwrap();
    set_len(&file_of(dir.path(), &ipod, old), 100);
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert!(listed(&ipod, old).damaged);
    let new = ipod.add_episode(&episode("one", 0)).unwrap();
    ipod.replace(old, new).unwrap();
    ipod.save().unwrap();
    drop(ipod);
    let ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(testing::playlist(&ipod, "Podcasts"), Some(vec![new]));
    let got = listed(&ipod, new);
    assert_eq!(
        (got.bookmark_ms, got.play_count, got.damaged),
        (30_000, 1, false)
    );
    assert_eq!(testing::get_int(&ipod, new, "mark_unplayed"), 1);
}

#[test]
fn podcasts_of_other_programs_are_not_songs_and_have_no_marker() {
    let dir = fake_ipod();
    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    ipod.add(&track("song", "A")).unwrap();
    // One says so by its media type, one only by the playlist it is in.
    let typed = ipod.add(&track("typed", "A")).unwrap();
    let listed_only = ipod.add(&track("listed", "A")).unwrap();
    testing::set_int(&mut ipod, typed, "mediatype", 4);
    testing::add_playlist(&mut ipod, "Casts", &[listed_only]);
    testing::set_podcasts(&mut ipod, "Casts");
    ipod.save().unwrap();
    drop(ipod);

    let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
    assert_eq!(titles(&ipod), ["song"]);
    let found = ipod.episodes();
    assert_eq!(
        found.iter().map(|e| e.dbid).collect::<Vec<_>>(),
        [typed, listed_only]
    );
    assert!(found.iter().all(|e| e.marker.is_none()));
    assert!(ipod.set_bookmark(typed, 1, 1).is_err());
    // Ours joins their Podcasts playlist.
    let ours = ipod.add_episode(&episode("ours", 0)).unwrap();
    assert_eq!(
        testing::playlist(&ipod, "Casts"),
        Some(vec![listed_only, ours])
    );
    assert_eq!(testing::playlist(&ipod, "Podcasts"), None);
}

/// Seconds between the Mac epoch of 1904 and the Unix epoch.
const MAC_EPOCH: i64 = 2_082_844_800;

/// What this computer's clock is ahead of UTC at the moment.
fn local_offset() -> i64 {
    // SAFETY: plain out-parameters of the right types.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm.tm_gmtoff
    }
}

/// A `Play Counts` file as the iPod leaves it: one entry per track, in database order,
/// times in Mac seconds of the iPod's local time.
fn listen(ipod: &Path, order: &[u64], dbid: u64, plays: u32, bookmark_ms: u32, played_mac: i64) {
    let mut data = b"mhdp".to_vec();
    for value in [0x60_u32, 0x1c, order.len() as u32] {
        data.extend(value.to_le_bytes());
    }
    data.resize(0x60, 0);
    for &track in order {
        let entry = if track == dbid {
            [plays, played_mac as u32, bookmark_ms, 0, 0, 0, 0]
        } else {
            [0; 7]
        };
        for value in entry {
            data.extend(value.to_le_bytes());
        }
    }
    fs::write(ipod.join("iPod_Control/iTunes/Play Counts"), data).unwrap();
}

/// An iPod video's Preferences file saying that its clock is `hours` ahead of UTC.
fn set_time_zone(ipod: &Path, hours: i16) {
    let mut data = vec![0_u8; 2924];
    data[0xb22..0xb24].copy_from_slice(&((hours + 8) * 60).to_le_bytes());
    fs::write(ipod.join("iPod_Control/Device/Preferences"), data).unwrap();
}

#[test]
fn what_the_ipod_noted_survives_a_save_that_is_about_something_else() {
    for zone in [None, Some(-7_i16), Some(9)] {
        let dir = fake_ipod();
        if let Some(hours) = zone {
            set_time_zone(dir.path(), hours);
        }
        let offset = zone.map_or_else(local_offset, |h| i64::from(h) * 3600);
        let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
        ipod.add(&track("song", "A")).unwrap();
        let part = ipod.add_episode(&episode("part", 0)).unwrap();
        let whole = ipod.add_episode(&episode("whole", 5_000)).unwrap();
        ipod.save().unwrap();
        assert!(!ipod.has_play_counts());
        drop(ipod);
        let order = testing::order(&Ipod::open(dir.path(), MODEL).unwrap());
        let at = 1_750_000_000_i64;

        listen(
            dir.path(),
            &order,
            part,
            0,
            754_000,
            at + MAC_EPOCH + offset,
        );
        let ipod = Ipod::open(dir.path(), MODEL).unwrap();
        assert!(ipod.has_play_counts());
        let got = listed(&ipod, part);
        assert_eq!(
            (got.bookmark_ms, got.play_count, got.played_at_ms),
            (754_000, 0, Some(at as u64 * 1000))
        );
        // Partly heard keeps the bullet.
        assert_eq!(testing::get_int(&ipod, part, "mark_unplayed"), 2);
        drop(ipod);

        // A sync of music only, then another: nothing gets lost or counted twice.
        let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
        ipod.add(&track("new song", "A")).unwrap();
        ipod.save().unwrap();
        assert!(!ipod.has_play_counts());
        drop(ipod);
        let order = testing::order(&Ipod::open(dir.path(), MODEL).unwrap());
        // Played to the end: the iPod counts it and drops the bookmark.
        listen(
            dir.path(),
            &order,
            whole,
            1,
            0,
            at + 60 + MAC_EPOCH + offset,
        );
        let mut ipod = Ipod::open(dir.path(), MODEL).unwrap();
        ipod.save().unwrap();
        ipod.save().unwrap();
        drop(ipod);

        let ipod = Ipod::open(dir.path(), MODEL).unwrap();
        let got = listed(&ipod, part);
        assert_eq!(
            (got.bookmark_ms, got.play_count, got.played_at_ms),
            (754_000, 0, Some(at as u64 * 1000))
        );
        let got = listed(&ipod, whole);
        assert_eq!(
            (got.play_count, got.played_at_ms),
            (1, Some((at as u64 + 60) * 1000)),
            "{zone:?}"
        );
        assert_eq!(testing::get_int(&ipod, whole, "mark_unplayed"), 1);
    }
}
