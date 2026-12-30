//! Types shared by all modules. Changing these affects every module.
use std::path::PathBuf;

/// A song as described by the server.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub duration_secs: u32,
    /// File extension of the original, lower case, without a dot.
    pub suffix: String,
    pub size_bytes: u64,
    pub cover_art: Option<String>,
    pub compilation: bool,
}

/// A song already in the iPod's database.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IpodTrack {
    /// Persistent id (`dbid`); stable across re-opening the database.
    pub dbid: u64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub duration_ms: u32,
    pub size_bytes: u64,
    /// The audio file is missing or shorter than the database says.
    pub damaged: bool,
    pub has_cover: bool,
}

/// A local, iPod-playable file ready to be copied to the iPod.
#[derive(Debug, Clone)]
pub struct PreparedTrack {
    pub source: ServerTrack,
    pub file: PathBuf,
    pub audio: AudioInfo,
    /// Local JPEG or PNG.
    pub artwork: Option<PathBuf>,
}

/// What ffprobe says about a local file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioInfo {
    /// ffprobe codec name, e.g. "alac", "aac", "mp3", "flac".
    pub codec: String,
    pub sample_rate: u32,
    pub bits_per_sample: Option<u32>,
    pub channels: u32,
    pub bitrate_kbps: u32,
    pub duration_ms: u32,
}
