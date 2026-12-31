//! TOML configuration. Never contains passwords.
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    #[serde(default)]
    pub ipod: Ipod,
    #[serde(default)]
    pub sync: SyncOptions,
    /// Podcasts; `None` without an `[audiobookshelf]` section.
    pub audiobookshelf: Option<Audiobookshelf>,
    pub storyteller: Option<Storyteller>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storyteller {
    pub host: Option<String>,
    pub port: u16,
    pub username: String,
}

impl Storyteller {
    pub fn target(&self, server: &Server) -> (String, u16) {
        (self.host.as_ref().unwrap_or(&server.host).clone(), self.port)
    }
}

/// Where the podcasts are and which of them go to the iPod. Reached the same way as
/// the music server: through the same SSH tunnel, or directly (then `server.https`
/// applies to it too).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audiobookshelf {
    pub port: u16,
    /// Unset: the `[server]` host. Like that one, as seen from the SSH machine.
    pub host: Option<String>,
    /// Unset: log in with an API key instead of a password.
    pub username: Option<String>,
    /// Newest unfinished episodes per podcast.
    #[serde(default = "default_episodes")]
    pub episodes: u32,
    /// Titles, compared without regard to case. Empty: all podcasts.
    #[serde(default)]
    pub podcasts: Vec<String>,
}

impl Audiobookshelf {
    pub fn host<'a>(&'a self, server: &'a Server) -> &'a str {
        self.host.as_deref().unwrap_or(&server.host)
    }

    /// For `tunnel::open_many`.
    pub fn target(&self, server: &Server) -> (String, u16) {
        (self.host(server).to_string(), self.port)
    }
}

fn default_episodes() -> u32 {
    5
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// Set: open an SSH tunnel to this machine. Unset: talk to `host:port` directly.
    pub ssh_host: Option<String>,
    pub ssh_user: Option<String>,
    pub ssh_port: Option<u16>,
    /// Address of the music server. With a tunnel it is resolved on the SSH machine.
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Only for direct connections.
    #[serde(default)]
    pub https: bool,
    pub username: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ipod {
    /// Mount point. Unset: look for a mounted iPod.
    pub mount: Option<PathBuf>,
    /// "video-5g" or "video-5.5g"; used when the iPod does not say what it is.
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lossless {
    /// Keep lossless as ALAC.
    Alac,
    /// Convert lossless to AAC 256 kbit/s to save space.
    Aac,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyncOptions {
    pub lossless: Lossless,
    pub artwork: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self { lossless: Lossless::Alac, artwork: true }
    }
}

fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_port() -> u16 {
    4533
}

/// `$XDG_CONFIG_HOME/wheelsync/config.toml`, falling back to `~/.config`.
pub fn default_path() -> Result<PathBuf> {
    // The XDG specification says a relative value must be ignored.
    let absolute = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".config")))
        .ok_or_else(|| anyhow!("cannot locate the config file: HOME is not set"))?;
    Ok(base.join("wheelsync").join("config.toml"))
}

/// Read and validate. Errors name the file and the offending setting.
pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid config file {}", path.display()))
}

const NO_PASSWORDS: &str = "passwords, API keys and tokens do not belong in the config file: \
remove the line. wheelsync asks for them when it needs them and can remember them in the system \
keyring";

fn parse(text: &str) -> Result<Config> {
    // Checked on the raw text first so that a syntax error on such a line is not
    // reported in a way that hides the real problem.
    let table: toml::Table = match toml::from_str(text) {
        Ok(table) => table,
        Err(e) => {
            if text.lines().any(line_sets_secret) {
                bail!(NO_PASSWORDS);
            }
            return Err(describe(text, &e));
        }
    };
    if let Some(key) = password_key(&table) {
        bail!("setting `{key}`: {NO_PASSWORDS}");
    }
    let config: Config = toml::from_str(text).map_err(|e| describe(text, &e))?;
    validate(&config)?;
    Ok(config)
}

/// toml's own `Display` quotes the source line; only report where and what.
fn describe(text: &str, error: &toml::de::Error) -> anyhow::Error {
    let Some(span) = error.span() else {
        return anyhow!("{}", error.message());
    };
    let before = &text.as_bytes()[..span.start.min(text.len())];
    let number = before.iter().filter(|&&b| b == b'\n').count();
    let key = text
        .lines()
        .nth(number)
        .and_then(|l| l.split_once('='))
        .map(|(k, _)| k.trim());
    match key {
        Some(key) => anyhow!("line {}, setting `{key}`: {}", number + 1, error.message()),
        None => anyhow!("line {}: {}", number + 1, error.message()),
    }
}

fn mentions_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    !key.trim_start().starts_with('#')
        && ["password", "passwd", "api_key", "apikey", "token"].iter().any(|w| key.contains(w))
}

/// For a file that does not parse. A quoted string alone on a line (a podcast title in a
/// list, say) is not a setting.
fn line_sets_secret(line: &str) -> bool {
    match line.split_once('=') {
        Some((key, _)) => mentions_secret(key),
        None => !line.trim_start().starts_with(['"', '\'']) && mentions_secret(line),
    }
}

fn password_key(table: &toml::Table) -> Option<String> {
    fn in_value(value: &toml::Value) -> Option<String> {
        match value {
            toml::Value::Table(t) => password_key(t),
            toml::Value::Array(a) => a.iter().find_map(in_value),
            _ => None,
        }
    }
    table.iter().find_map(|(key, value)| {
        if mentions_secret(key) {
            Some(key.clone())
        } else {
            in_value(value)
        }
    })
}

fn validate(config: &Config) -> Result<()> {
    let server = &config.server;
    if server.port == 0 {
        bail!("setting server.port must not be 0");
    }
    if server.ssh_port == Some(0) {
        bail!("setting server.ssh_port must not be 0");
    }
    if server.username.trim().is_empty() {
        bail!("setting server.username must not be empty");
    }
    check_host("server.host", "server.port", &server.host)?;
    if let Some(v) = &server.ssh_host {
        check_word("server.ssh_host", v)?;
    }
    if let Some(v) = &server.ssh_user {
        check_word("server.ssh_user", v)?;
    }
    if server.https && server.ssh_host.is_some() {
        bail!("setting server.https is only for direct connections; remove it or server.ssh_host");
    }
    if let Some(model) = &config.ipod.model {
        if model != "video-5g" && model != "video-5.5g" {
            bail!("setting ipod.model must be \"video-5g\" or \"video-5.5g\"");
        }
    }
    if let Some(st) = &config.storyteller {
        if st.port == 0 || st.username.trim().is_empty() {
            bail!("storyteller requires a nonzero port and a nonempty username");
        }
        if let Some(host) = &st.host {
            check_host("storyteller.host", "storyteller.port", host)?;
        }
    }
    if let Some(abs) = &config.audiobookshelf {
        if abs.port == 0 {
            bail!("setting audiobookshelf.port must not be 0");
        }
        if let Some(host) = &abs.host {
            check_host("audiobookshelf.host", "audiobookshelf.port", host)?;
        }
        if abs.username.as_ref().is_some_and(|u| u.trim().is_empty()) {
            bail!("setting audiobookshelf.username must not be empty; remove it to use an API key");
        }
        if !(1..=100).contains(&abs.episodes) {
            bail!("setting audiobookshelf.episodes must be between 1 and 100");
        }
        if abs.podcasts.iter().any(|p| p.trim().is_empty()) {
            bail!("setting audiobookshelf.podcasts must not contain an empty title");
        }
    }
    Ok(())
}

fn check_host(setting: &str, port_setting: &str, host: &str) -> Result<()> {
    check_word(setting, host)?;
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if host.contains('/') {
        bail!("setting {setting} must be a host name or address only, without http:// or a path");
    }
    if bare.contains(':') && bare.split('%').next().unwrap_or("").parse::<std::net::Ipv6Addr>().is_err() {
        bail!("setting {setting} must not contain a port; use {port_setting}");
    }
    Ok(())
}

/// These end up as `ssh` arguments or in a URL.
fn check_word(setting: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("setting {setting} must not be empty");
    }
    if value.starts_with('-') {
        bail!("setting {setting} must not start with '-'");
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("setting {setting} must not contain spaces or control characters");
    }
    Ok(())
}

const EXAMPLE: &str = r#"# wheelsync configuration. No passwords here: wheelsync asks for them.

[server]
# Reach the server through SSH. Remove ssh_host to connect directly.
ssh_host = "music.example.lan"
ssh_user = "alice"
# ssh_port = 22

# The music server, as seen from the SSH machine (or from here without SSH).
host = "127.0.0.1"
port = 4533
# https = true          # direct connections only

username = "alice"      # your Navidrome user

[ipod]
# mount = "/media/alice/IPOD"
# model = "video-5.5g"  # or "video-5g"

[sync]
lossless = "alac"       # or "aac" to save space
artwork = true

# Podcasts from Audiobookshelf, reached the same way as the music server.
# [audiobookshelf]
# port = 13378
# host = "127.0.0.1"    # default: the [server] host
# username = "alice"    # without it wheelsync asks for an API key instead of a password
# episodes = 5          # newest unfinished episodes per podcast
# podcasts = ["Title"]  # default: all

# Storyteller login, reached the same way as the music server.
# [storyteller]
# port = 8001
# username = "alice"
"#;

/// Write a commented example config. Refuses to overwrite an existing file.
pub fn write_example(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create {} (an existing file is never overwritten)", path.display()))?;
    file.write_all(EXAMPLE.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))
}
