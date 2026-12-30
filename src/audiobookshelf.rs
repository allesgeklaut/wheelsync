//! Minimal blocking Audiobookshelf client: podcasts, episodes, listening progress.
//!
//! The password, API key and login token only ever travel in a header or the body of
//! the login request, never in a URL, and no error made here contains any of them or
//! any text sent by the server.
use crate::podcasts::{AudioFile, Episode, Listing, Podcast, Progress, ProgressUpdate};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use ureq::http::{header, Response};
use ureq::Body;

const MAX_JSON: u64 = 64 << 20;
const MAX_ART: u64 = 20 << 20;
/// For episodes whose size the server does not give.
const MAX_EPISODE: u64 = 4 << 30;
const MAX_REDIRECTS: u32 = 3;
const MAX_TITLE: usize = 300;
const MAX_DESCRIPTION: usize = 2000;
/// Longest silence from the server. There is no total limit: episodes can be large.
const STALL: Duration = Duration::from_secs(60);

/// How to log in.
pub enum Credentials {
    Password { username: String, password: String },
    ApiKey(String),
}

/// The server rejected the user name or password, or the API key.
#[derive(Debug)]
pub struct WrongLogin {
    pub api_key: bool,
}

impl fmt::Display for WrongLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.api_key {
            "Audiobookshelf refused the API key: it may be mistyped, expired or disabled. An \
             administrator can create a new one in Audiobookshelf under Settings, API Keys \
             (`wheelsync forget-passwords` removes a stored one)"
        } else {
            "Audiobookshelf rejected the user name or password"
        })
    }
}
impl std::error::Error for WrongLogin {}

/// The server answered with an HTTP status that means failure.
#[derive(Debug)]
pub struct HttpStatus {
    /// What was being done.
    pub what: &'static str,
    pub code: u16,
}

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hint = match self.code {
            403 => " (this Audiobookshelf user may not access it)",
            404 => " (not found)",
            _ => "",
        };
        write!(f, "Audiobookshelf answered {} with HTTP status {}{hint}", self.what, self.code)
    }
}
impl std::error::Error for HttpStatus {}

enum Method<'a> {
    Get,
    Post(&'a Value),
    Patch(&'a Value),
}

pub struct Client {
    agent: ureq::Agent,
    base_url: String,
    credentials: Credentials,
    /// From the last password login. Access tokens last about an hour.
    token: Mutex<Option<String>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Client { .. }")
    }
}

impl Client {
    pub fn new(base_url: &str, credentials: Credentials) -> Self {
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // Followed by hand, so that nothing goes to another host.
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
            credentials,
            token: Mutex::new(None),
        }
    }

    /// Check address and login.
    pub fn check(&self) -> Result<()> {
        let me = self.json("the login check", "/api/me")?;
        if me["id"].is_null() {
            return Err(unexpected("the login check"));
        }
        Ok(())
    }

    /// The podcasts in every podcast library the user can see, by title.
    pub fn podcasts(&self) -> Result<Vec<Podcast>> {
        let answer = self.json("the list of libraries", "/api/libraries")?;
        // Very old servers send the array itself.
        let libraries = answer["libraries"]
            .as_array()
            .or_else(|| answer.as_array())
            .ok_or_else(|| unexpected("the list of libraries"))?;
        let mut podcasts = Vec::new();
        for library in libraries {
            let Some(id) = id(&library["id"]) else { continue };
            if library["mediaType"] != "podcast" {
                continue;
            }
            let what = "the list of podcasts";
            let items = match self.json(what, &format!("/api/libraries/{id}/items")) {
                Ok(items) => items,
                Err(e) if status_of(&e) == Some(403) => continue,
                Err(e) => return Err(e),
            };
            let items = items["results"].as_array().ok_or_else(|| unexpected(what))?;
            podcasts.extend(items.iter().filter_map(podcast));
        }
        podcasts.sort_by_cached_key(|p| (p.title.to_lowercase(), p.id.clone()));
        Ok(podcasts)
    }

    /// The episodes of one podcast, with the user's progress.
    pub fn episodes(&self, podcast: &Podcast) -> Result<Vec<Episode>> {
        let progress = self.all_progress()?;
        self.episodes_with(podcast, &progress)
    }

    /// `episodes` for several podcasts, reading the progress once. A podcast that
    /// cannot be read gets an `Err` listing; a refused login or unreadable progress
    /// fails the whole call.
    pub fn listings(&self, podcasts: &[Podcast]) -> Result<Vec<Listing>> {
        let progress = self.all_progress()?;
        podcasts
            .iter()
            .map(|podcast| {
                let episodes = match self.episodes_with(podcast, &progress) {
                    Ok(episodes) => Ok(episodes),
                    Err(e) if e.is::<WrongLogin>() => return Err(e),
                    Err(e) => Err(format!("{e:#}")),
                };
                Ok(Listing { item_id: podcast.id.clone(), title: podcast.title.clone(), episodes })
            })
            .collect()
    }

    /// The progress on one episode as it is now; `None` if there is none.
    pub fn progress(&self, item_id: &str, episode_id: &str) -> Result<Option<Progress>> {
        let path = progress_path(item_id, episode_id)?;
        match self.json("a progress request", &path) {
            Ok(value) if value.is_object() => Ok(Some(progress(&value))),
            Ok(_) => Err(unexpected("a progress request")),
            Err(e) if status_of(&e) == Some(404) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Store new progress. Audiobookshelf un-finishes a finished episode whose position
    /// moves, so only call this after `progress` showed it unfinished (`Reconciled::recheck`).
    pub fn set_progress(&self, item_id: &str, episode_id: &str, update: &ProgressUpdate) -> Result<()> {
        let path = progress_path(item_id, episode_id)?;
        let body = update_body(update);
        let what = "a progress update";
        let response = self.request(what, &Method::Patch(&body), &path)?;
        expect_success(what, &response)
    }

    /// Download the episode's audio file to `dest`, checking it arrived complete.
    /// `on_bytes` gets the running total; returning false aborts with an error.
    pub fn download(&self, episode: &Episode, dest: &Path, on_bytes: &mut dyn FnMut(u64) -> bool) -> Result<()> {
        let what = "a download";
        let (Some(file), Some(item)) = (&episode.file, segment(&episode.item_id)) else {
            bail!("the episode has no audio file on the server");
        };
        let ino = segment(&file.ino).ok_or_else(|| anyhow!("the episode has no usable file id"))?;
        let path = format!("/api/items/{item}/file/{ino}/download");
        let response = self.request(what, &Method::Get, &path)?;
        if response.status().as_u16() == 403 {
            bail!(
                "this Audiobookshelf user may not download: allow \"Can Download\" for the user in \
                 Audiobookshelf's settings"
            );
        }
        expect_success(what, &response)?;
        let content_type = content_type(&response);
        if content_type.starts_with("text/") || content_type.starts_with("application/json") {
            bail!("Audiobookshelf sent text instead of the audio file: is the address right?");
        }
        let expected = response.body().content_length();
        let limit = if episode.size > 0 { episode.size } else { MAX_EPISODE };
        let mut reader = response.into_body().into_reader();

        let mut file = temp_beside(dest)?;
        let mut total = 0u64;
        let mut reported: Option<Instant> = None;
        let mut buf = vec![0u8; 64 * 1024];
        let cancelled = || anyhow!("download cancelled");
        loop {
            let n = read_some(&mut reader, &mut buf)
                .map_err(|e| anyhow!("download broke off after {total} bytes: {}", e.kind()))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > limit {
                bail!(
                    "download has the wrong size: more than the {limit} bytes expected (a rescan \
                     on the server may help)"
                );
            }
            file.write_all(&buf[..n])
                .map_err(|e| anyhow!("cannot write the downloaded file: {e}"))?;
            if reported.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)) {
                reported = Some(Instant::now());
                if !on_bytes(total) {
                    return Err(cancelled());
                }
            }
        }
        if expected.is_some_and(|n| n != total) {
            bail!("incomplete download: got {total} of {} bytes", expected.unwrap_or(0));
        }
        if total == 0 || (episode.size > 0 && episode.size != total) {
            bail!(
                "download has the wrong size: got {total} bytes, the server's library says {} \
                 (a rescan on the server may help)",
                episode.size
            );
        }
        if !on_bytes(total) {
            return Err(cancelled());
        }
        persist(file, dest)
    }

    /// The podcast's cover as a JPEG about `size` pixels wide. `Ok(false)` if none.
    pub fn cover(&self, podcast_id: &str, size: u32, dest: &Path) -> Result<bool> {
        let what = "a cover request";
        let item = segment(podcast_id).ok_or_else(|| anyhow!("not a usable podcast id"))?;
        let size = size.clamp(1, 4096);
        let path = format!("/api/items/{item}/cover?format=jpeg&width={size}");
        let mut response = self.request(what, &Method::Get, &path)?;
        if response.status().as_u16() == 404 {
            return Ok(false);
        }
        expect_success(what, &response)?;
        if content_type(&response).starts_with("text/") {
            bail!("Audiobookshelf sent a web page instead of a cover");
        }
        let data = read_body(&mut response, MAX_ART, what)?;
        if !data.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return Ok(false);
        }
        let mut file = temp_beside(dest)?;
        file.write_all(&data)
            .map_err(|e| anyhow!("cannot write the cover: {e}"))?;
        persist(file, dest)?;
        Ok(true)
    }

    fn episodes_with(&self, podcast: &Podcast, progress: &[(String, String, Progress)]) -> Result<Vec<Episode>> {
        let what = "a list of episodes";
        let item = segment(&podcast.id).ok_or_else(|| anyhow!("not a usable podcast id"))?;
        let answer = self.json(what, &format!("/api/items/{item}?expanded=1"))?;
        let list = answer["media"]["episodes"].as_array().ok_or_else(|| unexpected(what))?;
        Ok(list
            .iter()
            .filter_map(|value| episode(value, podcast))
            .map(|mut episode| {
                episode.progress = progress
                    .iter()
                    .filter(|(item, id, _)| {
                        *id == episode.episode_id && (item.is_empty() || *item == episode.item_id)
                    })
                    .map(|(_, _, p)| *p)
                    .max_by_key(|p| p.last_update_ms);
                episode
            })
            .collect())
    }

    /// `(item id, episode id, progress)` for every episode the user has touched.
    fn all_progress(&self) -> Result<Vec<(String, String, Progress)>> {
        let what = "the listening progress";
        let me = self.json(what, "/api/me")?;
        // Missing is not the same as empty: it must not look like "nothing was heard".
        let list = me["mediaProgress"].as_array().ok_or_else(|| unexpected(what))?;
        Ok(list
            .iter()
            .filter_map(|value| {
                let episode = id(&value["episodeId"])?;
                let item = id(&value["libraryItemId"]).unwrap_or_default();
                Some((item, episode, progress(value)))
            })
            .collect())
    }

    /// An authenticated request. A password login that has expired is renewed once.
    fn request(&self, what: &'static str, method: &Method, path: &str) -> Result<Response<Body>> {
        let mut renewed = false;
        loop {
            let token = self.token()?;
            let response = self.send(what, method, path, Some(&token))?;
            if response.status().as_u16() != 401 {
                return Ok(response);
            }
            match &self.credentials {
                Credentials::ApiKey(_) => return Err(WrongLogin { api_key: true }.into()),
                Credentials::Password { .. } if !renewed => {
                    renewed = true;
                    *self.token.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                Credentials::Password { .. } => return Err(HttpStatus { what, code: 401 }.into()),
            }
        }
    }

    fn token(&self) -> Result<String> {
        let (username, password) = match &self.credentials {
            Credentials::ApiKey(key) => {
                let key = key.trim();
                if !usable_token(key) {
                    return Err(WrongLogin { api_key: true }.into());
                }
                return Ok(key.to_string());
            }
            Credentials::Password { username, password } => (username, password),
        };
        let mut stored = self.token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(token) = &*stored {
            return Ok(token.clone());
        }
        let what = "the login";
        let body = json!({ "username": username, "password": password });
        let mut response = self.send(what, &Method::Post(&body), "/login", None)?;
        match response.status().as_u16() {
            401 => return Err(WrongLogin { api_key: false }.into()),
            429 => bail!("Audiobookshelf has had too many login attempts: wait ten minutes"),
            _ => expect_success(what, &response)?,
        }
        let answer = parse_json(&read_body(&mut response, MAX_JSON, what)?, what)?;
        // Since 2.26 `accessToken` (short lived); before that `token`.
        let token = [&answer["user"]["accessToken"], &answer["user"]["token"]]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|t| usable_token(t))
            .ok_or_else(|| anyhow!("Audiobookshelf accepted the login but gave no token"))?;
        *stored = Some(token.to_string());
        Ok(token.to_string())
    }

    /// One request, following redirects within the same server only.
    fn send(&self, what: &str, method: &Method, path: &str, token: Option<&str>) -> Result<Response<Body>> {
        let mut url = format!("{}{path}", self.base_url);
        for _ in 0..=MAX_REDIRECTS {
            let bearer = token.map(|t| format!("Bearer {t}"));
            let result = match method {
                Method::Get => {
                    // Keep Content-Length meaningful for downloads.
                    let mut request = self.agent.get(&url).header(header::ACCEPT_ENCODING, "identity");
                    if let Some(bearer) = &bearer {
                        request = request.header(header::AUTHORIZATION, bearer);
                    }
                    request.call()
                }
                Method::Post(body) | Method::Patch(body) => {
                    let mut request = match method {
                        Method::Patch(_) => self.agent.patch(&url),
                        _ => self.agent.post(&url),
                    };
                    if let Some(bearer) = &bearer {
                        request = request.header(header::AUTHORIZATION, bearer);
                    }
                    request.send_json(body)
                }
            };
            let response = result
                .map_err(|e| anyhow!("cannot reach Audiobookshelf ({what}): {}", describe(&e)))?;
            let status = response.status();
            if !status.is_redirection() {
                return Ok(response);
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("Audiobookshelf sent a redirect without a target"))?;
            url = self.redirect_target(location)?;
            // Other redirects would turn the request into a GET.
            if !matches!(method, Method::Get) && !matches!(status.as_u16(), 307 | 308) {
                bail!("Audiobookshelf redirected {what}: check the address and port");
            }
        }
        bail!("Audiobookshelf redirects in a loop")
    }

    fn redirect_target(&self, location: &str) -> Result<String> {
        let origin = origin(&self.base_url);
        if location.starts_with('/') && !location.starts_with("//") {
            return Ok(format!("{origin}{location}"));
        }
        let target = if location.contains("://") { self::origin(location) } else { "" };
        if target.eq_ignore_ascii_case(origin) {
            return Ok(location.to_string());
        }
        // Name the host only: the rest of the target may repeat things of ours.
        let host = location.split("//").nth(1).unwrap_or("");
        let host = host.split(['/', '?', '#']).next().unwrap_or("");
        let host: String = host
            .rsplit('@')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(*c))
            .take(100)
            .collect();
        bail!(
            "Audiobookshelf redirected to another address ({host}), probably a login page such as \
             Cloudflare Access. wheelsync does not follow it: use an SSH tunnel or an address that \
             reaches the server directly"
        )
    }

    fn json(&self, what: &'static str, path: &str) -> Result<Value> {
        let mut response = self.request(what, &Method::Get, path)?;
        expect_success(what, &response)?;
        parse_json(&read_body(&mut response, MAX_JSON, what)?, what)
    }
}

fn expect_success(what: &'static str, response: &Response<Body>) -> Result<()> {
    let code = response.status().as_u16();
    // 204 is how a server behind nginx's X-Accel hands out files; nobody sends the file then.
    if code == 200 {
        Ok(())
    } else {
        Err(HttpStatus { what, code }.into())
    }
}

fn status_of(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<HttpStatus>().map(|s| s.code)
}

fn read_body(response: &mut Response<Body>, limit: u64, what: &str) -> Result<Vec<u8>> {
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| anyhow!("cannot read the answer to {what}: {}", describe(&e)))
}

fn parse_json(data: &[u8], what: &str) -> Result<Value> {
    serde_json::from_slice(data).map_err(|_| {
        let start = String::from_utf8_lossy(&data[..data.len().min(512)]).to_lowercase();
        if start.contains("<html") || start.contains("<!doctype html") {
            anyhow!(
                "Audiobookshelf's address answered {what} with a web page: a login page in front \
                 of it, or a wrong address or port?"
            )
        } else {
            unexpected(what)
        }
    })
}

fn unexpected(what: &str) -> anyhow::Error {
    anyhow!("unexpected answer to {what}: is this the address and port of Audiobookshelf?")
}

/// Fits in a header as it is.
fn usable_token(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_graphic())
}

/// An id that is safe as one part of a URL path.
fn segment(id: &str) -> Option<&str> {
    let safe = !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    safe.then_some(id)
}

fn id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => segment(s).map(str::to_string),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn progress_path(item_id: &str, episode_id: &str) -> Result<String> {
    match (segment(item_id), segment(episode_id)) {
        (Some(item), Some(episode)) => Ok(format!("/api/me/progress/{item}/{episode}")),
        _ => bail!("not a usable episode id"),
    }
}

/// Audiobookshelf marks progress as not finished again if a finished episode's position
/// changes to more than 10 s before the end, so "finished" goes with the very end.
fn update_body(update: &ProgressUpdate) -> Value {
    let seconds = |ms: u64| json!(ms as f64 / 1000.0);
    let mut body = Map::new();
    let duration = update.duration_ms;
    if duration > 0 {
        let position = if update.finished { duration } else { update.position_ms.min(duration) };
        body.insert("currentTime".into(), seconds(position));
        body.insert("duration".into(), seconds(duration));
        body.insert("progress".into(), json!(position as f64 / duration as f64));
    } else if !update.finished {
        body.insert("currentTime".into(), seconds(update.position_ms));
    }
    if update.finished {
        body.insert("isFinished".into(), Value::Bool(true));
    }
    body.insert("lastUpdate".into(), json!(update.last_update_ms));
    Value::Object(body)
}

fn progress(value: &Value) -> Progress {
    Progress {
        position_ms: milliseconds(&value["currentTime"]),
        finished: value["isFinished"].as_bool() == Some(true),
        last_update_ms: whole(&value["lastUpdate"]),
    }
}

/// A time in seconds.
fn milliseconds(value: &Value) -> u64 {
    // `as` saturates, and turns NaN and negative numbers into 0.
    value.as_f64().map_or(0, |s| (s * 1000.0).round() as u64)
}

fn whole(value: &Value) -> u64 {
    value.as_u64().unwrap_or_else(|| value.as_f64().map_or(0, |n| n as u64))
}

/// A non-empty single line of bounded length.
fn line(value: &Value) -> Option<String> {
    let text: String = value
        .as_str()?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TITLE)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn podcast(item: &Value) -> Option<Podcast> {
    let media = &item["media"];
    Some(Podcast {
        id: id(&item["id"])?,
        title: line(&media["metadata"]["title"]).unwrap_or_else(|| "Unknown Podcast".into()),
        author: line(&media["metadata"]["author"]).unwrap_or_default(),
        has_cover: media["coverPath"].as_str().is_some_and(|p| !p.is_empty()),
    })
}

fn episode(value: &Value, podcast: &Podcast) -> Option<Episode> {
    let audio = if value["audioFile"].is_object() { &value["audioFile"] } else { &value["audioTrack"] };
    let file = id(&audio["ino"]).map(|ino| AudioFile {
        ino,
        extension: audio["metadata"]["ext"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches('.')
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(8)
            .collect::<String>()
            .to_ascii_lowercase(),
        mime: line(&audio["mimeType"]).unwrap_or_default(),
        codec: line(&audio["codec"]).unwrap_or_default(),
    });
    let first = |a: u64, b: u64| if a > 0 { a } else { b };
    Some(Episode {
        item_id: podcast.id.clone(),
        episode_id: id(&value["id"])?,
        podcast: podcast.title.clone(),
        title: line(&value["title"]).unwrap_or_else(|| "Unknown Episode".into()),
        description: plain_text(
            value["description"]
                .as_str()
                .or_else(|| value["subtitle"].as_str())
                .unwrap_or(""),
        ),
        published_ms: first(whole(&value["publishedAt"]), whole(&value["addedAt"])),
        duration_ms: first(milliseconds(&value["duration"]), milliseconds(&audio["duration"])),
        size: first(whole(&value["size"]), whole(&audio["metadata"]["size"])),
        file,
        progress: None,
    })
}

/// Show notes come as HTML. Tags go, the common character references are resolved,
/// and the result is cut to a bounded length.
fn plain_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    // Bounds the work on absurdly long input.
    while !rest.is_empty() && out.len() < 4 * MAX_DESCRIPTION {
        let c = rest.chars().next().unwrap_or_default();
        let tag_starts = c == '<'
            && rest[1..].starts_with(|n: char| n.is_ascii_alphabetic() || n == '/' || n == '!');
        if tag_starts {
            let Some(end) = rest.find('>') else { break };
            let tag = rest[1..end].to_ascii_lowercase();
            let name: String = tag.trim_start_matches('/').chars().take_while(char::is_ascii_alphanumeric).collect();
            rest = &rest[end + 1..];
            if !tag.starts_with('/') && (name == "script" || name == "style") {
                // Skip the content too.
                let close = format!("</{name}");
                match rest.to_ascii_lowercase().find(&close) {
                    Some(at) => rest = &rest[at..],
                    None => break,
                }
            } else if ["br", "p", "div", "li", "ul", "ol", "tr", "h1", "h2", "h3", "h4"].contains(&name.as_str()) {
                out.push('\n');
            }
            continue;
        }
        if c == '&' {
            if let Some((decoded, len)) = reference(rest) {
                out.push(decoded);
                rest = &rest[len..];
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    let lines: Vec<String> = out
        .split('\n')
        .map(|line| {
            let line: String = line.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            line.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .filter(|line| !line.is_empty())
        .collect();
    lines.join("\n").chars().take(MAX_DESCRIPTION).collect()
}

/// A character reference at the start of `text`, and its length.
fn reference(text: &str) -> Option<(char, usize)> {
    let end = text.bytes().take(12).position(|b| b == b';')?;
    let c = match &text[1..end] {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "hellip" => '\u{2026}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        name => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 1))
}

/// `scheme://authority` of an absolute URL.
fn origin(url: &str) -> &str {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| start + i);
    &url[..end]
}

/// A description of a transport error that cannot contain anything that was sent.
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

fn content_type(response: &Response<Body>) -> String {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn read_some(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_notes_become_plain_text() {
        for (html, text) in [
            ("", ""),
            ("plain", "plain"),
            ("<p>One &amp; two</p><p>a<br/>b</p>", "One & two\na\nb"),
            ("<b>bo</b>ld &lt;tag&gt; &#8217;&#x41; &nbsp; x", "bold <tag> \u{2019}A x"),
            ("<style>p{}</style>a<script>alert(1)</script>b", "ab"),
            ("1 < 2 & 3 > 2", "1 < 2 & 3 > 2"),
            ("&unknown; &#x110000; &", "&unknown; &#x110000; &"),
            ("a\u{1b}[31mb<p", "a [31mb"),
            ("é<i>ü</i>", "éü"),
        ] {
            assert_eq!(plain_text(html), text, "{html}");
        }
        assert_eq!(plain_text(&"é".repeat(100_000)).chars().count(), MAX_DESCRIPTION);
        assert_eq!(plain_text(&"<p>x</p>".repeat(100_000)).chars().count(), MAX_DESCRIPTION);
    }

    #[test]
    fn finished_is_sent_with_the_very_end() {
        let mut update =
            ProgressUpdate { position_ms: 5_000, duration_ms: 60_500, finished: false, last_update_ms: 7 };
        let body = update_body(&update);
        assert_eq!((body["currentTime"].as_f64(), body["duration"].as_f64()), (Some(5.0), Some(60.5)));
        assert!(body.get("isFinished").is_none() && body["lastUpdate"] == 7);
        update.finished = true;
        let body = update_body(&update);
        assert_eq!((body["currentTime"].as_f64(), body["progress"].as_f64()), (Some(60.5), Some(1.0)));
        assert_eq!(body["isFinished"], true);
        update.duration_ms = 0;
        assert_eq!(update_body(&update), json!({ "isFinished": true, "lastUpdate": 7 }));
    }
}
