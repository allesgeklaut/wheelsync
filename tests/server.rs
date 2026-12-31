//! Client, tunnel, config and keyring tests. Everything stays on 127.0.0.1.
use md5::{Digest, Md5};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wheelsync::config::{self, Server};
use wheelsync::model::ServerTrack;
use wheelsync::secrets::{self, Secret};
use wheelsync::subsonic::{Client, WrongLogin};
use wheelsync::tunnel::{self, Auth, Programs, TunnelError};

// ---------------------------------------------------------------- tiny server

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Content-Length to announce, if not the real one.
    claim: Option<usize>,
}

fn reply(content_type: &str, body: impl Into<Vec<u8>>) -> Reply {
    Reply {
        status: 200,
        headers: vec![("Content-Type".into(), content_type.into())],
        body: body.into(),
        claim: None,
    }
}

fn ok(payload: &str) -> Reply {
    let sep = if payload.is_empty() { "" } else { "," };
    reply("application/json", format!(r#"{{"subsonic-response":{{"status":"ok"{sep}{payload}}}}}"#))
}

fn failed(code: u32, message: &str) -> Reply {
    reply(
        "application/json",
        format!(r#"{{"subsonic-response":{{"status":"failed","error":{{"code":{code},"message":"{message}"}}}}}}"#),
    )
}

type Params = HashMap<String, String>;

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// Returns the base URL. `handler` gets the endpoint path and the query.
fn serve(handler: impl Fn(&str, &Params) -> Reply + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handler = handler.clone();
            std::thread::spawn(move || answer(stream, &*handler));
        }
    });
    url
}

fn answer(mut stream: TcpStream, handler: &dyn Fn(&str, &Params) -> Reply) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 2 {
        line.clear();
    }
    let Some(target) = first.split_whitespace().nth(1) else { return };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let params = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_string(), decode(v)))
        .collect();
    let r = handler(path, &params);
    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", r.status);
    for (k, v) in &r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", r.claim.unwrap_or(r.body.len())));
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&r.body);
}

fn client(url: &str) -> Client {
    Client::new(url, "alice", "s3cret-pw".into())
}

fn track(id: &str, size: u64) -> ServerTrack {
    ServerTrack { id: id.into(), size_bytes: size, ..Default::default() }
}

fn files_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

/// Display and Debug of an error, for leak checks.
fn everything(e: &anyhow::Error) -> String {
    format!("{e} {e:#} {e:?}")
}

fn assert_clean(e: &anyhow::Error) {
    let text = everything(e);
    for bad in ["s3cret-pw", "t=", "s=", "/rest/", "u=alice"] {
        assert!(!text.contains(bad), "`{bad}` leaked in: {text}");
    }
}

// ---------------------------------------------------------------- client

#[test]
fn salted_token_is_correct_and_fresh() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let url = serve(move |path, q| {
        assert_eq!(path, "/rest/ping");
        assert_eq!(q["u"], "a b&c=d+é");
        assert_eq!((q["v"].as_str(), q["c"].as_str(), q["f"].as_str()), ("1.16.1", "wheelsync", "json"));
        assert!(!q.contains_key("p"));
        let expected: String = Md5::digest(format!("pässword{}", q["s"]))
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(q["t"], expected);
        assert!(q["s"].len() >= 16 && q["s"].chars().all(|c| c.is_ascii_hexdigit()));
        log.lock().unwrap().push(q["s"].clone());
        ok("")
    });
    let c = Client::new(&url, "a b&c=d+é", "pässword".into());
    c.ping().unwrap();
    c.ping().unwrap();
    let salts = seen.lock().unwrap();
    assert_eq!(salts.len(), 2);
    assert_ne!(salts[0], salts[1]);
    assert_eq!(format!("{c:?}"), "Client { .. }");
}

fn song(i: usize) -> String {
    format!(
        r#"{{"id":"s{i:05}","title":"T{i:05}","artist":"A","album":"Al","albumId":"al{}","track":{},"size":10,"suffix":"FLAC","displayAlbumArtist":"AA"}}"#,
        i % 2,
        i + 1
    )
}

fn paged_server(total: usize, cap: usize, ignore_offset: bool) -> String {
    serve(move |path, q| match path {
        "/rest/search3" => {
            assert_eq!((q["query"].as_str(), q["songCount"].as_str()), ("", "500"));
            assert_eq!((q["artistCount"].as_str(), q["albumCount"].as_str()), ("0", "0"));
            let offset: usize = if ignore_offset { 0 } else { q["songOffset"].parse().unwrap() };
            let songs: Vec<String> = (offset..total.min(offset + cap)).rev().map(song).collect();
            ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, songs.join(",")))
        }
        "/rest/getAlbumList2" => {
            if q["offset"] == "0" {
                ok(r#""albumList2":{"album":[{"id":"al0"},{"id":"al1","isCompilation":true}]}"#)
            } else {
                ok(r#""albumList2":{}"#)
            }
        }
        _ => panic!("unexpected {path}"),
    })
}

#[test]
fn pages_through_all_songs() {
    for cap in [500, 100] {
        let tracks = client(&paged_server(1203, cap, false)).all_tracks().unwrap();
        assert_eq!(tracks.len(), 1203);
        assert!(tracks.windows(2).all(|w| w[0].track_no < w[1].track_no));
        let t = &tracks[1];
        assert_eq!((t.id.as_str(), t.suffix.as_str(), t.size_bytes), ("s00001", "flac", 10));
        assert_eq!(t.album_artist.as_deref(), Some("AA"));
        assert!(t.compilation && !tracks[0].compilation);
    }
    // A server that ignores the offset must not loop forever.
    assert_eq!(client(&paged_server(1203, 500, true)).all_tracks().unwrap().len(), 500);
}

#[test]
fn falls_back_to_albums() {
    let url = serve(|path, q| match path {
        "/rest/search3" => ok(r#""searchResult3":{}"#),
        "/rest/getAlbumList2" => {
            assert_eq!(q["type"], "alphabeticalByArtist");
            if q["offset"] == "0" {
                ok(r#""albumList2":{"album":[{"id":"b"},{"id":"a","compilation":true}]}"#)
            } else {
                ok(r#""albumList2":{}"#)
            }
        }
        "/rest/getAlbum" => match q["id"].as_str() {
            "a" => ok(r#""album":{"song":[{"id":"2","albumId":"a","title":"x","discNumber":2},{"id":"1","albumId":"a"},{"id":"d","isDir":true},{"id":"v","isVideo":true}]}"#),
            _ => ok(r#""album":{"song":[{"id":"1","albumId":"a"},{"id":3,"artist":"Zed","album":"Z","albumArtists":[{"name":"AAA"}]}]}"#),
        },
        _ => panic!("unexpected {path}"),
    });
    let tracks = client(&url).all_tracks().unwrap();
    assert_eq!(tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["3", "1", "2"]);
    assert_eq!(tracks[1].artist, "Unknown Artist");
    assert_eq!(tracks[1].album, "Unknown Album");
    assert!(tracks[1].compilation && tracks[2].compilation && !tracks[0].compilation);
}

#[test]
fn wrong_login_is_typed() {
    let url = serve(|_, _| failed(40, "Wrong username or password"));
    let c = client(&url);
    for e in [c.ping().unwrap_err(), c.all_tracks().unwrap_err()] {
        assert!(e.is::<WrongLogin>(), "{e}");
        assert_clean(&e);
    }
    let dir = tempfile::tempdir().unwrap();
    let e = c.download(&track("1", 0), &dir.path().join("x"), &mut |_| true).unwrap_err();
    assert!(e.is::<WrongLogin>(), "{e}");
    let e = c.cover_art("1", 100, &dir.path().join("c")).unwrap_err();
    assert!(e.is::<WrongLogin>(), "{e}");
    assert_eq!(files_in(dir.path()), 0);
}

#[test]
fn downloads_whole_files_only() {
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let served = data.clone();
    let url = serve(move |path, q| {
        assert_eq!(path, "/rest/download");
        assert_eq!(q["format"], "raw");
        let mut r = reply("audio/flac", served.clone());
        match q["id"].as_str() {
            "good" => {}
            "short" => r.claim = Some(served.len() + 100),
            "json" => return failed(70, "Song not found"),
            "xml" => {
                return reply(
                    "application/xml",
                    r#"<?xml version="1.0"?><subsonic-response status="failed"><error code="40" message="no"/></subsonic-response>"#,
                )
            }
            "html" => return reply("text/html", "<!DOCTYPE html><title>Sign in</title>"),
            "500" => r.status = 500,
            _ => unreachable!(),
        }
        r
    });
    let c = client(&url);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("song.flac");
    let fail = |id: &str, size: u64, go: bool| {
        let e = c.download(&track(id, size), &dest, &mut |_| go).unwrap_err();
        assert_clean(&e);
        assert_eq!(files_in(dir.path()), 0, "files left after {id}");
        e
    };
    assert!(fail("short", 0, true).to_string().contains("broke off"));
    assert!(fail("good", 299_999, true).to_string().contains("wrong size"));
    assert!(fail("good", 0, false).to_string().contains("cancelled"));
    assert!(fail("json", 0, true).to_string().contains("Song not found"));
    assert!(fail("xml", 0, true).is::<WrongLogin>());
    assert!(fail("html", 0, true).to_string().contains("web page"));
    assert!(fail("500", 0, true).to_string().contains("500"));

    let mut calls = Vec::new();
    c.download(&track("good", data.len() as u64), &dest, &mut |n| {
        calls.push(n);
        true
    })
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert_eq!(*calls.last().unwrap(), data.len() as u64);
    assert!(calls.len() < 10, "not rate limited: {}", calls.len());
    assert_eq!(files_in(dir.path()), 1);
}

#[test]
fn redirects_stay_on_the_same_server() {
    let other_hits = Arc::new(Mutex::new(0));
    let hits = other_hits.clone();
    let other = serve(move |_, _| {
        *hits.lock().unwrap() += 1;
        ok("")
    });
    let elsewhere = other.clone();
    let url = serve(move |path, q| {
        let query: String = format!("u={}&t={}&s={}", q["u"], q.get("t").map_or("", |s| s), q.get("s").map_or("", |s| s));
        let to = |location: String| {
            let mut r = reply("text/html", "moved");
            r.status = 302;
            r.headers.push(("Location".into(), location));
            r
        };
        match (path, q["u"].as_str()) {
            ("/rest/ping", "same") => to(format!("/moved?{query}")),
            ("/moved", _) => ok(""),
            ("/rest/ping", "away") => to(format!("{elsewhere}/login?redirect_url=%2Frest%2Fping%3F{query}")),
            ("/rest/ping", "loop") => to(format!("/rest/ping?{query}")),
            _ => panic!("unexpected {path}"),
        }
    });
    Client::new(&url, "same", "s3cret-pw".into()).ping().unwrap();
    let e = Client::new(&url, "away", "s3cret-pw".into()).ping().unwrap_err();
    assert!(e.to_string().contains("Cloudflare Access"), "{e}");
    assert_clean(&e);
    assert_eq!(*other_hits.lock().unwrap(), 0);
    let e = Client::new(&url, "loop", "s3cret-pw".into()).ping().unwrap_err();
    assert!(e.to_string().contains("loop"), "{e}");
    assert_clean(&e);
}

#[test]
fn transport_and_protocol_errors_are_scrubbed() {
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    assert_clean(&client(&closed).ping().unwrap_err());
    for bad in ["not a url", "http://", "ftp://127.0.0.1"] {
        assert_clean(&client(bad).ping().unwrap_err());
    }
    let url = serve(|_, _| reply("text/plain", "hello"));
    assert_clean(&client(&url).ping().unwrap_err());
    // A server echoing the request in its message.
    let url = serve(|_, q| failed(10, &format!("bad request t={} s={}", q["t"], q["s"])));
    let e = client(&url).ping().unwrap_err();
    assert!(e.to_string().contains("withheld"), "{e}");
    assert_clean(&e);
}

#[test]
fn cover_art_accepts_only_jpeg_and_png() {
    let url = serve(|_, q| match q["id"].as_str() {
        "jpg" => reply("image/jpeg", vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]),
        "none" => failed(70, "Artwork not found"),
        "404" => {
            let mut r = reply("text/plain", "no");
            r.status = 404;
            r
        }
        // WebP thumbnail, PNG original.
        "webp" if q.contains_key("size") => reply("image/webp", b"RIFF\0\0\0\0WEBPVP8 ".to_vec()),
        "webp" => reply("image/png", b"\x89PNG\r\n\x1a\nrest".to_vec()),
        "gif" => reply("image/gif", b"GIF89a-------------".to_vec()),
        "huge" => {
            let mut body = vec![0xFF, 0xD8, 0xFF];
            body.resize((20 << 20) + 1, 0);
            reply("image/jpeg", body)
        }
        _ => unreachable!(),
    });
    let c = client(&url);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("art");
    for id in ["none", "404", "gif"] {
        assert!(!c.cover_art(id, 320, &dest).unwrap(), "{id}");
    }
    assert!(c.cover_art("huge", 320, &dest).is_err());
    assert_eq!(files_in(dir.path()), 0);
    assert!(c.cover_art("jpg", 320, &dest).unwrap());
    assert!(c.cover_art("webp", 320, &dest).unwrap());
    assert!(std::fs::read(&dest).unwrap().starts_with(b"\x89PNG"));
    assert_eq!(files_in(dir.path()), 1);
}

// ---------------------------------------------------------------- config

fn load(text: &str) -> anyhow::Result<config::Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.toml");
    std::fs::write(&path, text).unwrap();
    config::load(&path)
}

#[test]
fn audiobookshelf_section() {
    let base = "[server]\nusername = \"a\"\nhost = \"music.lan\"\n";
    assert!(load(base).unwrap().audiobookshelf.is_none());

    let config = load(&format!("{base}[audiobookshelf]\nport = 13378")).unwrap();
    let abs = config.audiobookshelf.unwrap();
    assert_eq!(abs.target(&config.server), ("music.lan".to_string(), 13378));
    assert_eq!((abs.username.as_deref(), abs.episodes, abs.podcasts.len()), (None, 5, 0));

    let full = "[audiobookshelf]\nport = 80\nhost = \"::1\"\nusername = \"b\"\nepisodes = 100\n\
                podcasts = [\"The Password Podcast\", \"Token\"]";
    let config = load(&format!("{base}{full}")).unwrap();
    let abs = config.audiobookshelf.unwrap();
    assert_eq!((abs.host(&config.server), abs.username.as_deref(), abs.episodes), ("::1", Some("b"), 100));
    assert_eq!(abs.podcasts, ["The Password Podcast", "Token"]);

    for (section, needle) in [
        ("", "port"),
        ("port = 0", "audiobookshelf.port"),
        ("port = 1\nhost = \"-x\"", "audiobookshelf.host"),
        ("port = 1\nhost = \"http://x\"", "audiobookshelf.host"),
        ("port = 1\nhost = \"x:1\"", "audiobookshelf.port"),
        ("port = 1\nhost = \"a b\"", "audiobookshelf.host"),
        ("port = 1\nusername = \" \"", "audiobookshelf.username"),
        ("port = 1\nepisodes = 0", "audiobookshelf.episodes"),
        ("port = 1\nepisodes = 101", "audiobookshelf.episodes"),
        ("port = 1\npodcasts = [\"\"]", "audiobookshelf.podcasts"),
        ("port = 1\ncolour = 1", "colour"),
    ] {
        let e = format!("{:#}", load(&format!("{base}[audiobookshelf]\n{section}")).unwrap_err());
        assert!(e.contains(needle) && e.contains("c.toml"), "{section}: {e}");
    }
    for line in [
        "password = \"hunter2\"",
        "api_key = \"hunter2\"",
        "apiKey = \"hunter2\"",
        "api-key = \"hunter2\"",
        "token = \"hunter2\"",
        "refresh_token = \"hunter2\"",
        // These do not parse.
        "api_key = hunter2",
        "token = hunter2",
        "password: hunter2",
    ] {
        let e = format!("{:?}", load(&format!("{base}[audiobookshelf]\nport = 1\n{line}")).unwrap_err());
        assert!(e.contains("keyring") && e.contains("API keys") && !e.contains("hunter2"), "{line}: {e}");
    }
    // A broken file with a title that merely sounds like a secret.
    let text = format!("{base}[audiobookshelf]\nport = 1\npodcasts = [\n  \"Token Talk\",\n  oops\n]");
    let e = format!("{:?}", load(&text).unwrap_err());
    assert!(!e.contains("keyring") && e.contains("line"), "{e}");
}

#[test]
fn config_validation_names_the_setting() {
    load("[server]\nusername = \"a\"").unwrap();
    load("[server]\nusername = \"a\"\nhost = \"[::1]\"\nssh_host = \"box\"").unwrap();
    for (extra, needle) in [
        ("port = 0", "server.port"),
        ("ssh_port = 0", "server.ssh_port"),
        ("port = 70000", "port"),
        ("username = \"\"", "username"),
        ("ssh_host = \"-oProxyCommand=x\"", "server.ssh_host"),
        ("ssh_user = \"a b\"", "server.ssh_user"),
        ("host = \"a\\n\"", "server.host"),
        ("host = \"-x\"", "server.host"),
        ("host = \"http://x\"", "server.host"),
        ("host = \"x:4533\"", "server.host"),
        ("https = true\nssh_host = \"b\"", "server.https"),
        ("colour = 1", "colour"),
        ("[ipod]\nmodel = \"classic\"", "ipod.model"),
    ] {
        let base = if extra.starts_with("username") { "[server]\n" } else { "[server]\nusername = \"a\"\n" };
        let e = format!("{:#}", load(&format!("{base}{extra}")).unwrap_err());
        assert!(e.contains(needle) && e.contains("c.toml"), "{extra}: {e}");
    }
    for text in [
        "[server]\nusername = \"a\"\npassword = \"hunter2\"",
        "password = \"hunter2\"\n[server]\nusername = \"a\"",
        "[server]\nusername = \"a\"\n[sync]\nssh_password = \"hunter2\"",
        "[server]\nusername = \"a\"\npassword = hunter2",
    ] {
        let e = format!("{:?}", load(text).unwrap_err());
        assert!(e.contains("keyring") && !e.contains("hunter2"), "{e}");
    }
    let e = format!("{:?}", load("[server]\nusername = hunter2").unwrap_err());
    assert!(e.contains("line 2") && !e.contains("hunter2"), "{e}");
}

#[test]
fn example_config_loads_and_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/config.toml");
    config::write_example(&path).unwrap();
    assert!(config::load(&path).unwrap().audiobookshelf.is_none());
    // Both optional sections work once uncommented.
    let text = std::fs::read_to_string(&path).unwrap();
    let (before, section) = text.split_once("# [audiobookshelf]").unwrap();
    let section: String = section.lines().map(|l| {
        let line = l.strip_prefix("# ").unwrap_or(l);
        let setting = line.starts_with('[') || line.contains(" = ");
        (if setting { line } else { l }).to_string() + "\n"
    }).collect();
    std::fs::write(&path, format!("{before}[audiobookshelf]{section}")).unwrap();
    let config = config::load(&path).unwrap();
    let st = config.storyteller.unwrap();
    assert_eq!((st.port, st.username.as_str()), (8001, "alice"));
    let abs = config.audiobookshelf.unwrap();
    assert_eq!((abs.port, abs.episodes, abs.podcasts.as_slice()), (13378, 5, &["Title".to_string()][..]));
    std::fs::write(&path, "mine").unwrap();
    assert!(config::write_example(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
}

// ---------------------------------------------------------------- tunnel

fn server() -> Server {
    Server {
        ssh_host: Some("box.example".into()),
        ssh_user: Some("alice".into()),
        ssh_port: Some(2222),
        host: "127.0.0.1".into(),
        port: 4533,
        https: false,
        username: "alice".into(),
    }
}

/// Stand-ins started by the fake ssh; they do nothing in a normal test run.
#[test]
fn helper_fake_listen() {
    let Ok(ports) = std::env::var("WS_FAKE_PORT") else { return };
    let listeners: Vec<TcpListener> = ports
        .split_whitespace()
        .map(|port| TcpListener::bind(("127.0.0.1", port.parse().unwrap())).unwrap())
        .collect();
    let end = Instant::now() + Duration::from_secs(20);
    listeners.iter().for_each(|l| l.set_nonblocking(true).unwrap());
    while Instant::now() < end {
        for listener in &listeners {
            let _ = listener.accept();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn helper_askpass() {
    let Ok(out) = std::env::var("WS_ASK_OUT") else { return };
    let prompt = std::env::var("WS_ASK_PROMPT").unwrap();
    let mut file = std::fs::File::create(out).unwrap();
    std::process::exit(tunnel::askpass_answer(&prompt, &mut file).unwrap_or(99));
}

#[test]
fn helper_holder() {
    let Ok(dir) = std::env::var("WS_HOLD_DIR") else { return };
    let dir = Path::new(&dir);
    let fake = Fake::in_dir(dir, "listen");
    let route = tunnel::open_with(&server(), Auth::KeyOnly, &fake).unwrap();
    std::fs::write(dir.join("ssh.pid"), route.ssh_pid().unwrap().to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(20));
}

struct Fake;

impl Fake {
    /// A shell script standing in for ssh. `body` may use `listen`, `$port` (the last
    /// forwarded one), `$ports` (all), `$dir`.
    fn in_dir(dir: &Path, body: &str) -> Programs {
        let exe = std::env::current_exe().unwrap();
        let (exe, d) = (exe.display(), dir.display());
        let script = format!(
            r#"dir='{d}'
printf '%s\n' "$@" >> "$dir/args"
env | grep -c '^WHEELSYNC_ASKPASS_SOCKET=' > "$dir/has_socket"
prev=
ports=
for a in "$@"; do [ "$prev" = -L ] && port=$(echo "$a" | cut -d: -f2) && ports="$ports $port"; prev=$a; done
listen() {{ WS_FAKE_PORT="$ports" exec '{exe}' helper_fake_listen --exact >/dev/null 2>&1; }}
{body}
"#
        );
        std::fs::write(dir.join("ssh.sh"), script).unwrap();
        let ask = format!(
            "WS_ASK_PROMPT=\"$1\" WS_ASK_OUT='{d}/answer' '{exe}' helper_askpass --exact >/dev/null 2>&1\n\
             code=$?\ncat '{d}/answer'\nexit $code\n"
        );
        std::fs::write(dir.join("askpass.sh"), ask).unwrap();
        Programs {
            ssh: vec![OsString::from("/bin/sh"), dir.join("ssh.sh").into()],
            askpass: Some(dir.join("askpass.sh")),
            timeout: Duration::from_secs(10),
        }
    }
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !s.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'))
}

#[test]
fn direct_urls() {
    let mut s = server();
    s.ssh_host = None;
    assert_eq!(tunnel::open(&s, Auth::KeyOnly).unwrap().base_url(), "http://127.0.0.1:4533");
    s.host = "fd00::1".into();
    s.https = true;
    assert_eq!(tunnel::open(&s, Auth::KeyOnly).unwrap().base_url(), "https://[fd00::1]:4533");
}

#[test]
fn ssh_arguments_and_cleanup_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::in_dir(dir.path(), "listen");
    // Opened on a thread that then exits: ssh must survive that.
    let route = std::thread::scope(|scope| {
        scope.spawn(|| tunnel::open_with(&server(), Auth::KeyOnly, &fake).unwrap()).join().unwrap()
    });
    std::thread::sleep(Duration::from_millis(200));
    let pid = route.ssh_pid().unwrap();
    assert!(alive(pid));
    let port = route.base_url().strip_prefix("http://127.0.0.1:").unwrap().to_string();
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[..2], ["-N", "-T"]);
    let forward = format!("127.0.0.1:{port}:127.0.0.1:4533");
    assert_eq!(args[args.len() - 8..], ["-L", &forward, "-p", "2222", "-l", "alice", "--", "box.example"]);
    for option in ["ExitOnForwardFailure=yes", "ConnectTimeout=10", "ServerAliveInterval=15",
        "ServerAliveCountMax=3", "NumberOfPasswordPrompts=1", "BatchMode=yes"] {
        assert!(args.windows(2).any(|w| w == ["-o", option]), "{option}");
    }
    assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking") || a.contains("KnownHosts")));
    assert_eq!(std::fs::read_to_string(dir.path().join("has_socket")).unwrap().trim(), "0");
    drop(route);
    assert!(!alive(pid));
}

fn targets() -> Vec<(String, u16)> {
    vec![("127.0.0.1".into(), 4533), ("fd00::2".into(), 13378), ("abs.lan".into(), 4533)]
}

#[test]
fn direct_urls_for_several_targets() {
    let mut s = server();
    s.ssh_host = None;
    let routes = tunnel::open_many(&s, &targets(), Auth::KeyOnly).unwrap();
    assert_eq!(
        routes.base_urls(),
        ["http://127.0.0.1:4533", "http://[fd00::2]:13378", "http://abs.lan:4533"]
    );
    s.https = true;
    let routes = tunnel::open_many(&s, &targets()[2..], Auth::KeyOnly).unwrap();
    assert_eq!(routes.base_urls(), ["https://abs.lan:4533"]);
}

#[test]
fn one_ssh_forwards_several_targets() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::in_dir(dir.path(), "listen");
    let routes = tunnel::open_many_with(&server(), &targets(), Auth::KeyOnly, &fake).unwrap();
    let pid = routes.ssh_pid().unwrap();
    assert!(alive(pid));
    let ports: Vec<&str> = routes
        .base_urls()
        .iter()
        .map(|u| u.strip_prefix("http://127.0.0.1:").unwrap())
        .collect();
    assert!(ports[0] != ports[1] && ports[1] != ports[2] && ports[0] != ports[2], "{ports:?}");
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args.iter().filter(|a| **a == "-N").count(), 1, "one ssh only");
    let forwards: Vec<&str> = args.windows(2).filter(|w| w[0] == "-L").map(|w| w[1]).collect();
    assert_eq!(
        forwards,
        [
            format!("127.0.0.1:{}:127.0.0.1:4533", ports[0]),
            format!("127.0.0.1:{}:[fd00::2]:13378", ports[1]),
            format!("127.0.0.1:{}:abs.lan:4533", ports[2]),
        ]
    );
    assert!(args.windows(2).any(|w| w == ["-o", "ExitOnForwardFailure=yes"]));
    assert!(!args.iter().any(|a| a.contains("StrictHostKeyChecking") || a.contains("KnownHosts")));
    drop(routes);
    assert!(!alive(pid));
}

#[test]
fn every_forward_must_be_up() {
    let dir = tempfile::tempdir().unwrap();
    // Only the last port is ever listened on.
    let mut fake = Fake::in_dir(dir.path(), "ports=$port\nlisten");
    fake.timeout = Duration::from_secs(2);
    let e = tunnel::open_many_with(&server(), &targets(), Auth::KeyOnly, &fake).unwrap_err();
    assert!(e.to_string().contains("no tunnel"), "{e}");
}

#[test]
fn bad_targets_are_refused_before_ssh_runs() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::in_dir(dir.path(), "listen");
    for targets in [vec![], vec![("-oProxyCommand=x".to_string(), 1)], vec![("a b".to_string(), 1)]] {
        let e = tunnel::open_many_with(&server(), &targets, Auth::KeyOnly, &fake).unwrap_err();
        assert!(matches!(e, TunnelError::Other(_)), "{e}");
    }
    assert!(!dir.path().join("args").exists());
}

#[test]
fn ssh_exit_is_mapped() {
    let open = |message: &str| {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::in_dir(dir.path(), &format!("echo \"{message}\" >&2\nexit 255"));
        tunnel::open_with(&server(), Auth::KeyOnly, &fake).unwrap_err()
    };
    match open("No ED25519 host key is known for box.example and you have requested strict checking.\nHost key verification failed.") {
        TunnelError::HostKey(text) => assert!(text.contains("ssh -p 2222 alice@box.example") && text.contains("fingerprint")),
        e => panic!("{e}"),
    }
    match open("@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\nHost key verification failed.") {
        TunnelError::HostKey(text) => {
            assert!(text.contains("CHANGED") && text.contains("find out why"));
            assert!(!text.contains("ssh-keygen") && !text.contains("delete"));
        }
        e => panic!("{e}"),
    }
    assert!(matches!(open("alice@box.example: Permission denied (publickey,password)."), TunnelError::AuthFailed));
    match open("ssh: Could not resolve hostname box.example: Name or service not known") {
        TunnelError::Other(text) => assert!(text.contains("Could not resolve")),
        e => panic!("{e}"),
    }
}

#[test]
fn a_taken_port_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"if [ ! -e "$dir/tried" ]; then : > "$dir/tried"
echo "bind [127.0.0.1]:$port: Address already in use" >&2; exit 255; fi
listen"#;
    let fake = Fake::in_dir(dir.path(), body);
    tunnel::open_with(&server(), Auth::KeyOnly, &fake).unwrap();
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert_eq!(args.lines().filter(|l| *l == "-L").count(), 2);
}

#[test]
fn someone_elses_listener_is_not_accepted() {
    let dir = tempfile::tempdir().unwrap();
    // The listener is a child of the fake ssh, not the fake ssh itself.
    let exe = std::env::current_exe().unwrap();
    let body = format!(
        "WS_FAKE_PORT=$port timeout 5 '{}' helper_fake_listen --exact >/dev/null 2>&1 &\nexec sleep 8",
        exe.display()
    );
    let mut fake = Fake::in_dir(dir.path(), &body);
    fake.timeout = Duration::from_secs(2);
    let e = tunnel::open_with(&server(), Auth::KeyOnly, &fake).unwrap_err();
    assert!(e.to_string().contains("no tunnel"), "{e}");
}

#[test]
fn password_is_handed_over_once() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"ask() { /bin/sh "$SSH_ASKPASS" "$1" > "$dir/$2"; echo $? > "$dir/$2.code"; }
echo "$SSH_ASKPASS_REQUIRE" > "$dir/require"
echo "$WHEELSYNC_ASKPASS_SOCKET" > "$dir/socket"
stat -c %a "$(dirname "$WHEELSYNC_ASKPASS_SOCKET")" > "$dir/mode"
env > "$dir/env"
ask "Are you sure you want to continue connecting (yes/no/[fingerprint])? " q
ask "Enter passphrase for key '/x/password:' " p
ask "(alice@box.example) Password: " first
ask "alice@box.example's password: " second
listen"#;
    let fake = Fake::in_dir(dir.path(), body);
    let route = tunnel::open_with(&server(), Auth::Password("pw with 'quotes' $x".into()), &fake).unwrap();
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    assert_eq!(read("first"), "pw with 'quotes' $x\n");
    assert_eq!(read("first.code").trim(), "0");
    for refused in ["q", "p", "second"] {
        assert_eq!(read(refused), "", "{refused}");
        assert_eq!(read(&format!("{refused}.code")).trim(), "1", "{refused}");
    }
    assert_eq!(read("require").trim(), "force");
    assert_eq!(read("mode").trim(), "700");
    assert!(!read("env").contains("quotes") && !read("args").contains("quotes"));
    let socket = read("socket");
    assert!(!Path::new(socket.trim()).parent().unwrap().exists());
    drop(route);
}

#[test]
fn ssh_dies_when_we_are_killed() {
    let dir = tempfile::tempdir().unwrap();
    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["helper_holder", "--exact"])
        .env("WS_HOLD_DIR", dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let wait = |mut done: Box<dyn FnMut() -> bool>| {
        let end = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < end, "timed out");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let file = dir.path().join("ssh.pid");
    let f = file.clone();
    wait(Box::new(move || std::fs::read_to_string(&f).is_ok_and(|s| !s.is_empty())));
    let pid: u32 = std::fs::read_to_string(&file).unwrap().parse().unwrap();
    assert!(alive(pid));
    holder.kill().unwrap();
    holder.wait().unwrap();
    wait(Box::new(move || !alive(pid)));
}

/// The real ssh against a port where nothing listens: the arguments are accepted
/// and the failure is reported. No authentication is attempted.
#[test]
fn real_ssh_connection_refused() {
    if std::process::Command::new("ssh").arg("-V").output().is_err() {
        return;
    }
    let mut s = server();
    s.ssh_host = Some("127.0.0.1".into());
    s.ssh_port = Some(1);
    for auth in [Auth::KeyOnly, Auth::Password("unused".into())] {
        match tunnel::open(&s, auth).unwrap_err() {
            TunnelError::Other(text) => assert!(text.contains("refused"), "{text}"),
            e => panic!("{e}"),
        }
    }
}

// ---------------------------------------------------------------- keyring

/// Writes one obviously fake entry to the real keyring and removes it again.
#[test]
#[ignore = "uses the desktop keyring"]
fn keyring_round_trip() {
    let mut s = server();
    s.ssh_host = None;
    s.username = format!("wheelsync-test-fake-{}", std::process::id());
    s.host = "fake.invalid".into();
    assert_eq!(secrets::load(Secret::Ssh, &s).unwrap(), None);
    assert!(secrets::store(Secret::Ssh, &s, "x").is_err());
    assert_eq!(secrets::load(Secret::Navidrome, &s).unwrap(), None);
    secrets::store(Secret::Navidrome, &s, "not-a-real-password").unwrap();
    let loaded = secrets::load(Secret::Navidrome, &s);
    secrets::forget(Secret::Navidrome, &s).unwrap();
    assert_eq!(loaded.unwrap().as_deref(), Some("not-a-real-password"));
    assert_eq!(secrets::load(Secret::Navidrome, &s).unwrap(), None);
    secrets::forget(Secret::Navidrome, &s).unwrap();
}
