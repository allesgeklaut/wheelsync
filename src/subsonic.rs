//! Minimal blocking Subsonic client (salted-token authentication, JSON).
//!
//! Request URLs carry the login token, so no error made here may contain a URL or
//! the text of an HTTP library error that might.
use crate::model::ServerTrack;
use anyhow::{anyhow, bail, Result};
use md5::{Digest, Md5};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use ureq::http::{header, Response};
use ureq::Body;

const PAGE: usize = 500;
const MAX_JSON: u64 = 64 << 20;
const MAX_ART: u64 = 20 << 20;
const MAX_REDIRECTS: u32 = 3;
/// Longest silence from the server. There is no total limit: originals can be large.
const STALL: Duration = Duration::from_secs(60);

/// The server rejected the user name or password (Subsonic error 40).
#[derive(Debug)]
pub struct WrongLogin;

impl fmt::Display for WrongLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the music server rejected the user name or password")
    }
}
impl std::error::Error for WrongLogin {}

/// An error reported by the server itself.
#[derive(Debug)]
struct ServerError {
    code: i64,
    message: String,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the server reported error {}: {}", self.code, self.message)
    }
}
impl std::error::Error for ServerError {}

const CODE_NOT_FOUND: i64 = 70;

pub struct Client {
    agent: ureq::Agent,
    base_url: String,
    username: String,
    password: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Client { .. }")
    }
}

impl Client {
    pub fn new(base_url: &str, username: &str, password: String) -> Self {
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // Followed by hand, so that the token never goes to another host.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(STALL))
            .timeout_per_read(Some(STALL))
            .timeout_per_write(Some(STALL))
            .user_agent("wheelsync");
        // A plain-HTTP proxy from the environment would see the token, and could
        // not reach a tunnel on this machine anyway.
        if !base_url.starts_with("https://") {
            config = config.proxy(None);
        }
        Self {
            agent: config.build().into(),
            base_url: base_url.trim_end_matches('/').to_string(),
            username: username.to_string(),
            password,
        }
    }

    /// Check address and login.
    pub fn ping(&self) -> Result<()> {
        self.json("ping", &[]).map(drop)
    }

    /// Every song on the server, in a stable order.
    pub fn all_tracks(&self) -> Result<Vec<ServerTrack>> {
        let mut songs = Songs::default();
        let mut offset = 0;
        loop {
            let body = self.json(
                "search3",
                &[
                    ("query", ""),
                    ("songCount", &PAGE.to_string()),
                    ("songOffset", &offset.to_string()),
                    ("artistCount", "0"),
                    ("albumCount", "0"),
                ],
            )?;
            let page = list(&body["searchResult3"]["song"]);
            offset += page.len();
            // Stop on "nothing new" rather than on a short page: the server may use
            // smaller pages than asked for, or ignore the offset.
            if songs.add(page) == 0 {
                break;
            }
        }
        if songs.tracks.is_empty() {
            for album in self.albums()? {
                let Some(id) = string(&album["id"]) else { continue };
                let body = self.json("getAlbum", &[("id", &id)])?;
                songs.add(list(&body["album"]["song"]));
                songs.note_album(&album);
            }
        } else {
            // Navidrome flags compilations on albums only, not on songs.
            for album in self.albums()? {
                songs.note_album(&album);
            }
        }
        Ok(songs.finish())
    }

    fn albums(&self) -> Result<Vec<Value>> {
        let mut albums: Vec<Value> = Vec::new();
        let mut seen = HashSet::new();
        let mut offset = 0;
        loop {
            let body = self.json(
                "getAlbumList2",
                &[
                    ("type", "alphabeticalByArtist"),
                    ("size", &PAGE.to_string()),
                    ("offset", &offset.to_string()),
                ],
            )?;
            let page = list(&body["albumList2"]["album"]);
            offset += page.len();
            let before = albums.len();
            albums.extend(
                page.iter()
                    .filter(|a| string(&a["id"]).is_some_and(|id| seen.insert(id)))
                    .cloned(),
            );
            if albums.len() == before {
                return Ok(albums);
            }
        }
    }

    /// Download the untouched original to `dest`, checking it arrived complete.
    /// `on_bytes` gets the running total; returning false aborts with an error.
    pub fn download(&self, track: &ServerTrack, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()> {
        let response = self.get("download", &[("id", &track.id), ("format", "raw")], true)?;
        let expected = response.body().content_length();
        let (head, mut reader, content_type) = start_body(response)?;
        if looks_like_text(&content_type, &head) {
            return Err(self.text_answer(&head, reader));
        }

        let mut file = temp_beside(dest)?;
        let mut total = 0u64;
        let mut reported: Option<Instant> = None;
        let mut buf = vec![0u8; 64 * 1024];
        let mut chunk: &[u8] = &head;
        let cancelled = || anyhow!("download cancelled");
        loop {
            if !chunk.is_empty() {
                file.write_all(chunk)
                    .map_err(|e| anyhow!("cannot write the downloaded file: {e}"))?;
                total += chunk.len() as u64;
                if reported.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)) {
                    reported = Some(Instant::now());
                    if !on_bytes(total) {
                        return Err(cancelled());
                    }
                }
            }
            let n = read_some(&mut reader, &mut buf)
                .map_err(|e| anyhow!("download broke off after {total} bytes: {}", e.kind()))?;
            if n == 0 {
                break;
            }
            chunk = &buf[..n];
        }
        if expected.is_some_and(|n| n != total) {
            bail!("incomplete download: got {total} of {} bytes", expected.unwrap_or(0));
        }
        if track.size_bytes > 0 && track.size_bytes != total {
            bail!(
                "download has the wrong size: got {total} bytes, the server's library says {} \
                 (a rescan on the server may help)",
                track.size_bytes
            );
        }
        if !on_bytes(total) {
            return Err(cancelled());
        }
        persist(file, dest)
    }

    /// Fetch cover art scaled to about `size` pixels. `Ok(false)` if there is none.
    pub fn cover_art(&self, id: &str, size: u32, dest: &Path) -> Result<bool> {
        let size = size.to_string();
        // A server set to encode thumbnails as WebP may still hold a JPEG or PNG
        // original, so ask again without a size.
        for params in [&[("id", id), ("size", size.as_str())][..], &[("id", id)][..]] {
            let response = match self.get("getCoverArt", params, true) {
                Ok(r) => r,
                Err(e) if is_not_found(&e) => return Ok(false),
                Err(e) => return Err(e),
            };
            let expected = response.body().content_length();
            let (mut data, reader, content_type) = start_body(response)?;
            if looks_like_text(&content_type, &data) {
                let error = self.text_answer(&data, reader);
                return if is_not_found(&error) { Ok(false) } else { Err(error) };
            }
            reader
                .take((MAX_ART + 1).saturating_sub(data.len() as u64))
                .read_to_end(&mut data)
                .map_err(|e| anyhow!("cover art download broke off: {}", e.kind()))?;
            if data.len() as u64 > MAX_ART {
                bail!("cover art is larger than 20 MB");
            }
            if expected.is_some_and(|n| n != data.len() as u64) {
                bail!("incomplete cover art download");
            }
            if data.starts_with(&[0xFF, 0xD8, 0xFF]) || data.starts_with(b"\x89PNG\r\n\x1a\n") {
                let mut file = temp_beside(dest)?;
                file.write_all(&data)
                    .map_err(|e| anyhow!("cannot write the cover art: {e}"))?;
                persist(file, dest)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn url(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<(String, [String; 2])> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|e| anyhow!("no random numbers available: {e}"))?;
        let salt = hex(&random);
        let token = hex(&Md5::digest(format!("{}{salt}", self.password).as_bytes()));
        let mut url = format!("{}/rest/{endpoint}?", self.base_url);
        let auth = [
            ("u", self.username.as_str()),
            ("t", token.as_str()),
            ("s", salt.as_str()),
            ("v", "1.16.1"),
            ("c", "wheelsync"),
            ("f", "json"),
        ];
        for (i, (key, value)) in auth.iter().chain(params).enumerate() {
            if i > 0 {
                url.push('&');
            }
            url.push_str(key);
            url.push('=');
            encode(value, &mut url);
        }
        Ok((url, [token, salt]))
    }

    /// One request, following redirects within the same server only.
    fn get(&self, endpoint: &str, params: &[(&str, &str)], binary: bool) -> Result<Response<Body>> {
        let (mut url, _) = self.url(endpoint, params)?;
        for _ in 0..=MAX_REDIRECTS {
            let mut request = self.agent.get(&url);
            if binary {
                // Keep Content-Length meaningful.
                request = request.header(header::ACCEPT_ENCODING, "identity");
            }
            let response = request
                .call()
                .map_err(|e| anyhow!("cannot reach the music server ({endpoint}): {}", describe(&e)))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("the server sent a redirect without a target"))?;
                url = self.redirect_target(location)?;
                continue;
            }
            if status.as_u16() == 404 && endpoint == "getCoverArt" {
                return Err(ServerError { code: CODE_NOT_FOUND, message: "not found".into() }.into());
            }
            if !status.is_success() {
                bail!("the music server answered {endpoint} with HTTP status {}", status.as_u16());
            }
            return Ok(response);
        }
        bail!("the music server redirects in a loop")
    }

    fn redirect_target(&self, location: &str) -> Result<String> {
        let origin = origin(&self.base_url);
        if location.starts_with('/') && !location.starts_with("//") {
            return Ok(format!("{origin}{location}"));
        }
        let target = origin_of_location(location);
        if target.eq_ignore_ascii_case(origin) {
            return Ok(location.to_string());
        }
        // Name the host only: the rest of the target may repeat our query string.
        let host = target.rsplit("//").next().unwrap_or("");
        let host: String = host
            .rsplit('@')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(*c))
            .take(100)
            .collect();
        bail!(
            "the music server redirected to another address ({host}), probably a login page such \
             as Cloudflare Access. wheelsync does not follow it: use an SSH tunnel or an address \
             that reaches the server directly"
        )
    }

    /// Call an endpoint and return the contents of `subsonic-response`.
    fn json(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<Value> {
        let mut response = self.get(endpoint, params, false)?;
        let data = response
            .body_mut()
            .with_config()
            .limit(MAX_JSON)
            .read_to_vec()
            .map_err(|e| anyhow!("cannot read the server's answer: {}", describe(&e)))?;
        self.parse(&data)
    }

    fn parse(&self, data: &[u8]) -> Result<Value> {
        let value: Option<Value> = serde_json::from_slice(data).ok();
        let body = value.and_then(|mut v| v.get_mut("subsonic-response").map(Value::take));
        match body {
            Some(body) if body["status"] == "ok" => Ok(body),
            Some(body) => Err(self.server_error(
                body["error"]["code"].as_i64().unwrap_or(0),
                body["error"]["message"].as_str().unwrap_or("no message"),
            )),
            None => Err(self.not_subsonic(data)),
        }
    }

    fn server_error(&self, code: i64, message: &str) -> anyhow::Error {
        if code == 40 {
            return WrongLogin.into();
        }
        let mut message: String = message.chars().filter(|c| !c.is_control()).take(200).collect();
        // Never pass on an echo of our own request.
        if (!self.password.is_empty() && message.contains(&self.password)) || message.contains("t=") {
            message = "(message withheld)".into();
        }
        ServerError { code, message }.into()
    }

    fn not_subsonic(&self, data: &[u8]) -> anyhow::Error {
        let start = String::from_utf8_lossy(&data[..data.len().min(512)]).to_lowercase();
        if start.contains("<html") || start.contains("<!doctype html") {
            anyhow!(
                "the server sent a web page instead of a Subsonic answer: a login page in front \
                 of it, or a wrong address or port?"
            )
        } else {
            anyhow!("the server's answer is not a Subsonic reply: is this the right address and port?")
        }
    }

    /// A download answered with text: turn it into the matching error.
    fn text_answer(&self, head: &[u8], reader: impl Read) -> anyhow::Error {
        let mut data = head.to_vec();
        // What has arrived is enough to report even if the rest fails.
        let _ = reader.take(64 * 1024).read_to_end(&mut data);
        let text = String::from_utf8_lossy(&data);
        if text.trim_start().starts_with('{') {
            return match self.parse(&data) {
                Err(e) => e,
                Ok(_) => anyhow!("the server sent a status message instead of the file"),
            };
        }
        if text.contains("<subsonic-response") {
            let attribute = |name: &str| {
                let rest = &text[text.find("<error")?..];
                let start = rest.find(&format!("{name}=\""))? + name.len() + 2;
                rest[start..].split('"').next()
            };
            if let Some(code) = attribute("code").and_then(|c| c.parse().ok()) {
                return self.server_error(code, attribute("message").unwrap_or("no message"));
            }
        }
        self.not_subsonic(&data)
    }
}

#[derive(Default)]
struct Songs {
    tracks: Vec<ServerTrack>,
    album_of: Vec<Option<String>>,
    seen: HashSet<String>,
    compilations: HashMap<String, bool>,
}

impl Songs {
    /// Returns how many ids were new, whether or not they are usable songs.
    fn add(&mut self, page: &[Value]) -> usize {
        let mut new = 0;
        for song in page {
            let Some(id) = string(&song["id"]) else { continue };
            if !self.seen.insert(id.clone()) {
                continue;
            }
            new += 1;
            if flag(&song["isDir"]) || flag(&song["isVideo"]) || song["type"] == "video" {
                continue;
            }
            self.album_of.push(string(&song["albumId"]));
            self.tracks.push(track(id, song));
        }
        new
    }

    fn note_album(&mut self, album: &Value) {
        if let Some(id) = string(&album["id"]) {
            if flag(&album["isCompilation"]) || flag(&album["compilation"]) {
                self.compilations.insert(id, true);
            }
        }
    }

    fn finish(mut self) -> Vec<ServerTrack> {
        for (track, album) in self.tracks.iter_mut().zip(&self.album_of) {
            if album.as_ref().is_some_and(|a| self.compilations.contains_key(a)) {
                track.compilation = true;
            }
        }
        self.tracks.sort_by_cached_key(|t| {
            (
                t.album_artist.as_ref().unwrap_or(&t.artist).to_lowercase(),
                t.album.to_lowercase(),
                t.disc_no.unwrap_or(1),
                t.track_no.unwrap_or(0),
                t.title.to_lowercase(),
                t.id.clone(),
            )
        });
        self.tracks
    }
}

fn track(id: String, song: &Value) -> ServerTrack {
    let album_artist = string(&song["displayAlbumArtist"])
        .or_else(|| {
            let names: Vec<String> = list(&song["albumArtists"])
                .iter()
                .filter_map(|a| string(&a["name"]))
                .collect();
            (!names.is_empty()).then(|| names.join(", "))
        })
        .or_else(|| string(&song["albumArtist"]));
    ServerTrack {
        title: string(&song["title"]).unwrap_or_else(|| "Unknown Title".into()),
        artist: string(&song["artist"])
            .or_else(|| string(&song["displayArtist"]))
            .unwrap_or_else(|| "Unknown Artist".into()),
        album: string(&song["album"]).unwrap_or_else(|| "Unknown Album".into()),
        album_artist,
        genre: string(&song["genre"]),
        track_no: number(&song["track"]),
        disc_no: number(&song["discNumber"]),
        year: number(&song["year"]),
        duration_secs: number(&song["duration"]).unwrap_or(0),
        suffix: string(&song["suffix"])
            .unwrap_or_default()
            .trim_start_matches('.')
            .to_ascii_lowercase(),
        size_bytes: song["size"].as_u64().unwrap_or(0),
        cover_art: string(&song["coverArt"]),
        compilation: flag(&song["isCompilation"]) || flag(&song["compilation"]),
        id,
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// Non-empty string; some servers send ids as numbers.
fn string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A positive number; 0 means "not set" for track, disc and year.
fn number(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0)
}

fn flag(value: &Value) -> bool {
    value.as_bool() == Some(true)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode(value: &str, out: &mut String) {
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

/// `scheme://authority` of an absolute URL.
fn origin(url: &str) -> &str {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| start + i);
    &url[..end]
}

fn origin_of_location(location: &str) -> &str {
    if location.contains("://") || location.starts_with("//") {
        let start = location.find("//").map_or(0, |i| i + 2);
        let end = location[start..]
            .find(['/', '?', '#'])
            .map_or(location.len(), |i| start + i);
        &location[..end]
    } else {
        ""
    }
}

/// A description of a transport error that cannot contain the request URL.
fn describe(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Io(e) => e.kind().to_string(),
        ureq::Error::Timeout(_) => "timed out".into(),
        ureq::Error::HostNotFound => "host name not found".into(),
        ureq::Error::ConnectionFailed => "connection failed".into(),
        ureq::Error::Tls(what) => format!("TLS error: {what}"),
        ureq::Error::Rustls(e) => format!("TLS error: {e}"),
        ureq::Error::Protocol(_) => "the server broke the HTTP protocol".into(),
        ureq::Error::BodyExceedsLimit(_) => "the answer is too large".into(),
        _ => "HTTP request failed".into(),
    }
}

fn read_some(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// The first few bytes of a body (for sniffing), the rest, and the content type.
fn start_body(response: Response<Body>) -> Result<(Vec<u8>, impl Read, String)> {
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut reader = response.into_body().into_reader();
    let mut head = vec![0u8; 512];
    let mut len = 0;
    while len < 16 {
        let n = read_some(&mut reader, &mut head[len..])
            .map_err(|e| anyhow!("download broke off: {}", e.kind()))?;
        if n == 0 {
            break;
        }
        len += n;
    }
    head.truncate(len);
    Ok((head, reader, content_type))
}

fn looks_like_text(content_type: &str, head: &[u8]) -> bool {
    let kind = content_type.split(';').next().unwrap_or("").trim();
    kind.starts_with("text/")
        || kind.ends_with("json")
        || kind.ends_with("/xml")
        || matches!(head.iter().find(|b| !b.is_ascii_whitespace()), Some(b'{' | b'<'))
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ServerError>()
        .is_some_and(|e| e.code == CODE_NOT_FOUND)
}

/// A temporary file next to `dest`; removed again unless persisted.
fn temp_beside(dest: &Path) -> Result<tempfile::NamedTempFile> {
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    tempfile::Builder::new()
        .prefix(".wheelsync-")
        .suffix(".part")
        .tempfile_in(dir)
        .map_err(|e| anyhow!("cannot create a file in {}: {e}", dir.display()))
}

fn persist(file: tempfile::NamedTempFile, dest: &Path) -> Result<()> {
    file.persist(dest)
        .map(drop)
        .map_err(|e| anyhow!("cannot save {}: {}", dest.display(), e.error))
}
