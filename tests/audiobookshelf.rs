//! The Audiobookshelf client against a fake server on 127.0.0.1.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use wheelsync::audiobookshelf::{Client, Credentials, HttpStatus, WrongLogin};
use wheelsync::podcasts::{AudioFile, Episode, Podcast, Progress, ProgressUpdate};

// ---------------------------------------------------------------- tiny server

#[derive(Debug, Clone)]
struct Request {
    method: String,
    /// Path and query.
    target: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

impl Request {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Content-Length to announce, if not the real one.
    claim: Option<usize>,
}

fn reply(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Reply {
    Reply {
        status,
        headers: vec![("Content-Type".into(), content_type.into())],
        body: body.into(),
        claim: None,
    }
}

fn ok(value: Value) -> Reply {
    reply(200, "application/json", value.to_string())
}

fn status(code: u16) -> Reply {
    // A server that puts the request's secrets into its complaint.
    reply(code, "text/plain", "no: tok-secret pw-s3cret key-s3cret")
}

struct Server {
    url: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    fn start(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let handler = Arc::new(handler);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (handler, log) = (handler.clone(), log.clone());
                std::thread::spawn(move || answer(stream, &*handler, &log));
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }

    fn count(&self, target: &str) -> usize {
        self.requests().iter().filter(|r| r.target == target).count()
    }
}

fn answer(mut stream: TcpStream, handler: &dyn Fn(&Request) -> Reply, log: &Mutex<Vec<Request>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let (mut authorization, mut length) = (None, 0);
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 2 {
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "authorization" => authorization = Some(value.trim().to_string()),
                "content-length" => length = value.trim().parse().unwrap(),
                _ => {}
            }
        }
        line.clear();
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let mut words = first.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else { return };
    let request = Request { method: method.into(), target: target.into(), authorization, body };
    log.lock().unwrap().push(request.clone());
    let r = handler(&request);
    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", r.status);
    for (k, v) in &r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", r.claim.unwrap_or(r.body.len())));
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&r.body);
}

// ---------------------------------------------------------------- helpers

fn password() -> Credentials {
    Credentials::Password { username: "alice".into(), password: "pw-s3cret".into() }
}

fn api_key() -> Credentials {
    Credentials::ApiKey("key-s3cret".into())
}

/// Answers the login in the new style and hands everything else, authorised with the
/// current token, to `handler`.
fn abs(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Server {
    Server::start(move |r| {
        if r.target == "/login" {
            return ok(json!({"user": {"id": "u", "accessToken": "tok-secret"}}));
        }
        match r.authorization.as_deref() {
            Some("Bearer tok-secret" | "Bearer key-s3cret") => handler(r),
            _ => status(401),
        }
    })
}

fn assert_clean(e: &anyhow::Error) {
    let text = format!("{e} {e:#} {e:?}");
    for bad in ["pw-s3cret", "tok-secret", "key-s3cret", "Bearer", "alice"] {
        assert!(!text.contains(bad), "`{bad}` leaked in: {text}");
    }
}

fn files_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

fn podcast() -> Podcast {
    Podcast { id: "li-1".into(), title: "The Show".into(), ..Default::default() }
}

fn episode(size: u64) -> Episode {
    Episode {
        item_id: "li-1".into(),
        episode_id: "ep-1".into(),
        size,
        file: Some(AudioFile { ino: "4711".into(), ..Default::default() }),
        ..Default::default()
    }
}

fn status_code(e: &anyhow::Error) -> Option<u16> {
    e.downcast_ref::<HttpStatus>().map(|s| s.code)
}

// ---------------------------------------------------------------- login

#[test]
fn login_new_and_old_style() {
    for (user, token) in [
        (json!({"accessToken": "new", "refreshToken": null}), "new"),
        // 2.26 and later send both for a while; the short-lived one is the one to use.
        (json!({"accessToken": "new", "token": "old"}), "new"),
        (json!({"token": "old"}), "old"),
    ] {
        let server = Server::start(move |r| match r.target.as_str() {
            "/login" => {
                assert_eq!(r.method, "POST");
                assert_eq!(r.json(), json!({"username": "alice", "password": "pw-s3cret"}));
                assert_eq!(r.authorization, None);
                ok(json!({"user": user.clone()}))
            }
            "/api/me" => {
                assert_eq!(r.authorization.as_deref(), Some(format!("Bearer {token}").as_str()));
                ok(json!({"id": "u", "mediaProgress": []}))
            }
            other => panic!("unexpected {other}"),
        });
        let client = Client::new(&format!("{}/", server.url), password());
        client.check().unwrap();
        client.check().unwrap();
        assert_eq!(server.count("/login"), 1, "the token is kept");
        assert_eq!(format!("{client:?}"), "Client { .. }");
    }
}

#[test]
fn an_expired_token_is_renewed_once() {
    let logins = Arc::new(Mutex::new(0));
    let valid = Arc::new(Mutex::new(1));
    let (n, v) = (logins.clone(), valid.clone());
    let server = Server::start(move |r| {
        if r.target == "/login" {
            let mut n = n.lock().unwrap();
            *n += 1;
            return ok(json!({"user": {"accessToken": format!("tok-secret-{n}")}}));
        }
        if r.authorization != Some(format!("Bearer tok-secret-{}", v.lock().unwrap())) {
            return status(401);
        }
        if r.method == "PATCH" {
            reply(200, "text/plain", "OK")
        } else {
            ok(json!({"id": "u"}))
        }
    });
    let client = Client::new(&server.url, password());
    client.check().unwrap();
    // An hour later.
    *valid.lock().unwrap() = 2;
    let update = ProgressUpdate { position_ms: 1000, duration_ms: 0, finished: false, last_update_ms: 1 };
    client.set_progress("li-1", "ep-1", &update).unwrap();
    assert_eq!(*logins.lock().unwrap(), 2);
    let patches: Vec<Request> = server.requests().into_iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0].body, patches[1].body);
    // A server that refuses every token is not asked forever.
    *valid.lock().unwrap() = 99;
    let e = client.check().unwrap_err();
    assert_eq!((status_code(&e), *logins.lock().unwrap()), (Some(401), 3), "{e}");
    assert_clean(&e);
}

#[test]
fn wrong_password_is_typed() {
    let server = Server::start(|_| status(401));
    let client = Client::new(&server.url, password());
    for e in [client.check().unwrap_err(), client.podcasts().unwrap_err()] {
        assert!(!e.downcast_ref::<WrongLogin>().expect("WrongLogin").api_key, "{e}");
        assert_clean(&e);
    }
    assert!(server.requests().iter().all(|r| r.target == "/login"));

    // The password was changed during a sync.
    let logins = Arc::new(Mutex::new(0));
    let server = Server::start(move |r| {
        if r.target != "/login" {
            return status(401);
        }
        let mut n = logins.lock().unwrap();
        *n += 1;
        if *n == 1 {
            ok(json!({"user": {"accessToken": "tok-secret"}}))
        } else {
            status(401)
        }
    });
    let e = Client::new(&server.url, password()).check().unwrap_err();
    assert!(e.is::<WrongLogin>(), "{e}");
    assert_eq!(server.count("/login"), 2);
}

#[test]
fn api_keys() {
    let server = abs(|r| {
        assert_eq!(r.authorization.as_deref(), Some("Bearer key-s3cret"));
        ok(json!({"id": "u"}))
    });
    Client::new(&server.url, Credentials::ApiKey("  key-s3cret\n".into())).check().unwrap();
    assert_eq!(server.count("/login"), 0);

    let expired = Server::start(|_| status(401));
    let e = Client::new(&expired.url, api_key()).check().unwrap_err();
    assert!(e.downcast_ref::<WrongLogin>().expect("WrongLogin").api_key, "{e}");
    assert!(e.to_string().contains("expired"), "{e}");
    assert_eq!(expired.requests().len(), 1);
    assert_clean(&e);

    // Cannot go into a header: refused without sending or quoting it.
    for bad in ["", "key-s3cret\r\nX: y", "key-s3cret é"] {
        let e = Client::new(&expired.url, Credentials::ApiKey(bad.into())).check().unwrap_err();
        assert!(e.is::<WrongLogin>(), "{e}");
        assert_clean(&e);
    }
    assert_eq!(expired.requests().len(), 1);
}

#[test]
fn odd_login_answers() {
    for (code, body, needle) in [
        (429, "Too many authentication requests", "too many login attempts"),
        (500, "tok-secret", "500"),
        (200, "<!DOCTYPE html><title>Sign in</title>", "web page"),
        (200, "tok-secret is not JSON", "unexpected answer"),
        (200, r#"{"user":{}}"#, "no token"),
        (200, r#"{"user":{"accessToken":"a b"}}"#, "no token"),
    ] {
        let server = Server::start(move |_| reply(code, "text/html", body));
        let e = Client::new(&server.url, password()).check().unwrap_err();
        assert!(e.to_string().contains(needle), "{body}: {e}");
        assert_clean(&e);
    }
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    for url in [closed.as_str(), "not a url", "ftp://127.0.0.1"] {
        assert_clean(&Client::new(url, password()).check().unwrap_err());
        assert_clean(&Client::new(url, api_key()).check().unwrap_err());
    }
}

// ---------------------------------------------------------------- reading

fn library(r: &Request) -> Reply {
    match r.target.as_str() {
        "/api/libraries" => ok(json!({"libraries": [
            {"id": "books", "mediaType": "book"},
            {"id": "closed", "mediaType": "podcast"},
            {"id": "pods", "mediaType": "podcast"},
        ]})),
        "/api/libraries/closed/items" => status(403),
        "/api/libraries/pods/items" => ok(json!({"results": [
            {"id": "li-2", "media": {"metadata": {"title": "zebra", "author": null}, "coverPath": null}},
            {"id": "li-1", "media": {"metadata": {"title": "The\u{7} Show", "author": "Ann"}, "coverPath": "/c.jpg"}},
            {"id": "../../etc", "media": {"metadata": {"title": "bad"}}},
            {"media": {}},
        ], "total": 4})),
        "/api/me" => ok(json!({"id": "u", "mediaProgress": [
            {"libraryItemId": "li-1", "episodeId": "ep-1", "currentTime": 12.3456, "isFinished": false, "lastUpdate": 1700000000000u64},
            {"libraryItemId": null, "episodeId": "ep-2", "currentTime": null, "isFinished": true, "lastUpdate": 5},
            {"libraryItemId": "other", "episodeId": "ep-3", "currentTime": 9, "isFinished": false, "lastUpdate": 5},
            {"libraryItemId": "book", "episodeId": null, "currentTime": 9},
        ]})),
        "/api/items/li-1?expanded=1" => ok(json!({"media": {"episodes": [
            {"id": "ep-1", "title": "One", "description": "<p>Hi &amp; bye</p>", "publishedAt": 1000, "addedAt": 9,
             "size": 77, "duration": 61.5,
             "audioFile": {"ino": "4711", "mimeType": "audio/mpeg", "codec": "mp3",
                           "metadata": {"ext": ".MP3", "size": 77}, "duration": 61.5}},
            {"id": "ep-2", "title": null, "description": null, "subtitle": "sub", "publishedAt": null, "addedAt": 9,
             "audioFile": {"ino": 12, "metadata": {"ext": null, "size": 5}, "duration": 2}},
            {"id": "ep-3", "title": "no audio", "audioFile": null},
            {"title": "no id"},
        ]}})),
        "/api/items/li-2?expanded=1" => status(500),
        other => panic!("unexpected {other}"),
    }
}

#[test]
fn podcasts_and_episodes() {
    let server = abs(library);
    let client = Client::new(&server.url, password());
    let podcasts = client.podcasts().unwrap();
    assert_eq!(
        podcasts,
        [
            Podcast { id: "li-1".into(), title: "The  Show".into(), author: "Ann".into(), has_cover: true },
            Podcast { id: "li-2".into(), title: "zebra".into(), author: String::new(), has_cover: false },
        ]
    );
    let episodes = client.episodes(&podcasts[0]).unwrap();
    assert_eq!(
        episodes[0],
        Episode {
            item_id: "li-1".into(),
            episode_id: "ep-1".into(),
            podcast: "The  Show".into(),
            title: "One".into(),
            description: "Hi & bye".into(),
            published_ms: 1000,
            duration_ms: 61_500,
            size: 77,
            file: Some(AudioFile {
                ino: "4711".into(),
                extension: "mp3".into(),
                mime: "audio/mpeg".into(),
                codec: "mp3".into()
            }),
            progress: Some(Progress { position_ms: 12_346, finished: false, last_update_ms: 1_700_000_000_000 }),
        }
    );
    let two = &episodes[1];
    assert_eq!((two.title.as_str(), two.description.as_str()), ("Unknown Episode", "sub"));
    assert_eq!((two.published_ms, two.duration_ms, two.size), (9, 2000, 5));
    assert_eq!(two.file.as_ref().unwrap().ino, "12");
    assert_eq!(two.progress, Some(Progress { position_ms: 0, finished: true, last_update_ms: 5 }));
    // Progress of another item with the same episode id is not ours.
    assert_eq!((episodes.len(), episodes[2].file.clone(), episodes[2].progress), (3, None, None));

    let listings = client.listings(&podcasts).unwrap();
    assert_eq!(listings[0].episodes.as_ref().unwrap(), &episodes);
    assert!(listings[1].episodes.as_ref().unwrap_err().contains("500"));
    assert_eq!((listings[1].item_id.as_str(), listings[1].title.as_str()), ("li-2", "zebra"));
}

#[test]
fn missing_progress_is_not_empty_progress() {
    let server = abs(|r| match r.target.as_str() {
        "/api/me" => ok(json!({"id": "u"})),
        other => panic!("unexpected {other}"),
    });
    let client = Client::new(&server.url, password());
    assert!(client.episodes(&podcast()).is_err());
    assert!(client.listings(&[podcast()]).is_err());
}

#[test]
fn single_progress() {
    let server = abs(|r| match r.target.as_str() {
        "/api/me/progress/li-1/ep-1" => ok(json!({"currentTime": 5, "isFinished": true, "lastUpdate": 3})),
        "/api/me/progress/li-1/none" => status(404),
        "/api/me/progress/li-1/denied" => status(403),
        "/api/me/progress/li-1/broken" => status(500),
        "/api/me/progress/li-1/odd" => ok(json!("tok-secret")),
        other => panic!("unexpected {other}"),
    });
    let client = Client::new(&server.url, password());
    assert_eq!(
        client.progress("li-1", "ep-1").unwrap(),
        Some(Progress { position_ms: 5000, finished: true, last_update_ms: 3 })
    );
    assert_eq!(client.progress("li-1", "none").unwrap(), None);
    for (episode, code) in [("denied", Some(403)), ("broken", Some(500)), ("odd", None)] {
        let e = client.progress("li-1", episode).unwrap_err();
        assert_eq!(status_code(&e), code, "{e}");
        assert_clean(&e);
    }
    let count = server.requests().len();
    assert!(client.progress("li-1", "../x").is_err());
    assert!(client.progress("a/b", "ep").is_err());
    assert_eq!(server.requests().len(), count);
}

#[test]
fn progress_updates() {
    let server = abs(|r| match r.target.as_str() {
        "/api/me/progress/li-1/ep-1" => reply(200, "text/plain", "OK"),
        "/api/me/progress/li-1/gone" => status(404),
        "/api/me/progress/li-1/denied" => status(403),
        "/api/me/progress/li-1/broken" => status(500),
        other => panic!("unexpected {other}"),
    });
    let client = Client::new(&server.url, api_key());
    let mut update =
        ProgressUpdate { position_ms: 30_500, duration_ms: 61_000, finished: false, last_update_ms: 1_700_000_000_000 };
    client.set_progress("li-1", "ep-1", &update).unwrap();
    update.finished = true;
    client.set_progress("li-1", "ep-1", &update).unwrap();
    let requests = server.requests();
    assert!(requests.iter().all(|r| r.method == "PATCH" && !r.target.contains("s3cret")));
    assert_eq!(
        requests[0].json(),
        json!({"currentTime": 30.5, "duration": 61.0, "progress": 0.5, "lastUpdate": 1_700_000_000_000u64})
    );
    assert_eq!(
        requests[1].json(),
        json!({"currentTime": 61.0, "duration": 61.0, "progress": 1.0, "isFinished": true,
               "lastUpdate": 1_700_000_000_000u64})
    );
    for (episode, code) in [("gone", 404), ("denied", 403), ("broken", 500)] {
        let e = client.set_progress("li-1", episode, &update).unwrap_err();
        assert_eq!(status_code(&e), Some(code), "{e}");
        assert_clean(&e);
    }
}

// ---------------------------------------------------------------- files

#[test]
fn downloads_whole_files_only() {
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let served = data.clone();
    let mode = Arc::new(Mutex::new("good"));
    let current = mode.clone();
    let server = abs(move |r| {
        assert_eq!(r.target, "/api/items/li-1/file/4711/download");
        let mut reply_ = reply(200, "audio/mpeg", served.clone());
        match *current.lock().unwrap() {
            "good" => {}
            "short" => reply_.claim = Some(served.len() + 100),
            "html" => return reply(200, "text/html", "<!DOCTYPE html>"),
            "xaccel" => return status(204),
            "403" => return status(403),
            "404" => return status(404),
            "500" => return status(500),
            other => panic!("{other}"),
        }
        reply_
    });
    let client = Client::new(&server.url, password());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("episode.mp3");
    let size = data.len() as u64;
    let fail = |how: &'static str, size: u64, go: bool| {
        *mode.lock().unwrap() = how;
        let e = client.download(&episode(size), &dest, &mut |_| go).unwrap_err();
        assert_clean(&e);
        assert_eq!(files_in(dir.path()), 0, "files left after {how}");
        e.to_string()
    };
    assert!(fail("short", size, true).contains("broke off"));
    assert!(fail("short", 0, true).contains("broke off"));
    assert!(fail("good", size - 1, true).contains("wrong size"));
    assert!(fail("good", size + 1, true).contains("wrong size"));
    assert!(fail("good", size, false).contains("cancelled"));
    assert!(fail("html", 0, true).contains("text instead"));
    assert!(fail("xaccel", size, true).contains("204"));
    assert!(fail("403", size, true).contains("may not download"));
    assert!(fail("404", size, true).contains("404"));
    assert!(fail("500", size, true).contains("500"));

    *mode.lock().unwrap() = "good";
    for size in [size, 0] {
        let mut calls = Vec::new();
        client
            .download(&episode(size), &dest, &mut |n| {
                calls.push(n);
                true
            })
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(*calls.last().unwrap(), data.len() as u64);
        assert!(calls.len() < 10, "not rate limited: {}", calls.len());
        assert_eq!(files_in(dir.path()), 1);
    }
    let mut nothing = episode(0);
    nothing.file = None;
    assert!(client.download(&nothing, &dest, &mut |_| true).is_err());
}

#[test]
fn covers_are_jpeg_or_nothing() {
    let server = abs(|r| match r.target.as_str() {
        "/api/items/jpg/cover?format=jpeg&width=320" => reply(200, "image/jpeg", vec![0xFF, 0xD8, 0xFF, 1]),
        "/api/items/none/cover?format=jpeg&width=320" => status(404),
        "/api/items/png/cover?format=jpeg&width=320" => reply(200, "image/png", b"\x89PNG".to_vec()),
        "/api/items/html/cover?format=jpeg&width=320" => reply(200, "text/html", "<html>"),
        "/api/items/broken/cover?format=jpeg&width=320" => status(500),
        "/api/items/huge/cover?format=jpeg&width=320" => {
            let mut body = vec![0xFF, 0xD8, 0xFF];
            body.resize((20 << 20) + 1, 0);
            reply(200, "image/jpeg", body)
        }
        "/api/items/short/cover?format=jpeg&width=320" => {
            let mut r = reply(200, "image/jpeg", vec![0xFF, 0xD8, 0xFF, 1]);
            r.claim = Some(100);
            r
        }
        other => panic!("unexpected {other}"),
    });
    let client = Client::new(&server.url, password());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("cover.jpg");
    for id in ["none", "png"] {
        assert!(!client.cover(id, 320, &dest).unwrap(), "{id}");
    }
    for id in ["html", "broken", "huge", "short", "../x"] {
        let e = client.cover(id, 320, &dest).unwrap_err();
        assert_clean(&e);
    }
    assert_eq!(files_in(dir.path()), 0);
    assert!(client.cover("jpg", 320, &dest).unwrap());
    assert_eq!(std::fs::read(&dest).unwrap(), [0xFF, 0xD8, 0xFF, 1]);
    assert_eq!(files_in(dir.path()), 1);
}

#[test]
fn oversized_json_is_refused() {
    let server = abs(|_| reply(200, "application/json", vec![b' '; (64 << 20) + 1]));
    let e = Client::new(&server.url, password()).check().unwrap_err();
    assert!(e.to_string().contains("too large"), "{e}");
    assert_clean(&e);
}

#[test]
fn redirects_stay_on_the_same_server() {
    let other = Server::start(|_| ok(json!({"id": "u", "user": {"accessToken": "x"}})));
    let elsewhere = other.url.clone();
    let mode = Arc::new(Mutex::new(("", 302)));
    let current = mode.clone();
    let server = abs(move |r| {
        let (how, code) = *current.lock().unwrap();
        let to = |location: String| {
            let mut r = status(code);
            r.headers.push(("Location".into(), location));
            r
        };
        match (how, r.target.starts_with("/moved")) {
            ("same", false) => to(format!("/moved{}", r.target)),
            ("same", true) => ok(json!({"id": "u"})),
            ("away", _) => to(format!("{elsewhere}/login?x=tok-secret")),
            ("scheme-relative", _) => to(elsewhere.trim_start_matches("http:").to_string()),
            ("loop", _) => to(r.target.clone()),
            other => panic!("{other:?}"),
        }
    });
    let client = Client::new(&server.url, password());
    *mode.lock().unwrap() = ("same", 302);
    client.check().unwrap();
    for how in ["away", "scheme-relative"] {
        *mode.lock().unwrap() = (how, 302);
        let e = client.check().unwrap_err();
        assert!(e.to_string().contains("Cloudflare Access"), "{e}");
        assert_clean(&e);
    }
    *mode.lock().unwrap() = ("loop", 302);
    let e = client.check().unwrap_err();
    assert!(e.to_string().contains("loop"), "{e}");
    assert_clean(&e);

    // A change must not turn into a GET that looks like success.
    let update = ProgressUpdate { position_ms: 1, duration_ms: 0, finished: false, last_update_ms: 1 };
    *mode.lock().unwrap() = ("same", 302);
    let e = client.set_progress("li-1", "ep-1", &update).unwrap_err();
    assert!(e.to_string().contains("redirected"), "{e}");
    assert_clean(&e);
    assert!(server.requests().iter().all(|r| !(r.target.starts_with("/moved") && r.target.contains("progress"))));

    // Not even the password goes to another host.
    let target = other.url.clone();
    let login = Server::start(move |_| {
        let mut r = status(307);
        r.headers.push(("Location".into(), format!("{target}/login")));
        r
    });
    let e = Client::new(&login.url, password()).check().unwrap_err();
    assert!(e.to_string().contains("Cloudflare Access"), "{e}");
    assert_clean(&e);
    assert!(other.requests().is_empty());
}
