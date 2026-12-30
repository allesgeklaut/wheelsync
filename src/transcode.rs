//! Decide whether a file plays on the iPod and convert it with ffmpeg if not.
use crate::config::Lossless;
use crate::model::AudioInfo;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// iPod Video limits.
const MAX_RATE: u32 = 48_000;
/// 320 kbit/s, with a little room for encoders which overshoot their target.
const MAX_LOSSY_KBPS: u32 = 325;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Playable as is.
    Copy,
    ToAlac,
    ToAac,
}

/// Details of the first audio stream.
pub fn probe(file: &Path) -> Result<AudioInfo> {
    Ok(probe_full(file)?.0)
}

/// `probe` plus the codec profile, needed to tell AAC-LC from HE-AAC.
fn probe_full(file: &Path) -> Result<(AudioInfo, Option<String>)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-protocol_whitelist", "file", "-show_streams", "-show_format"])
        .args(["-of", "json", "-i"])
        .arg(file_url(file))
        .stdin(Stdio::null())
        .output()
        .context("cannot run ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        bail!("ffprobe failed on {}: {}", file.display(), tail(&out.stderr));
    }
    parse_probe(&out.stdout).with_context(|| format!("reading {}", file.display()))
}

fn parse_probe(json: &[u8]) -> Result<(AudioInfo, Option<String>)> {
    let root: Value = serde_json::from_slice(json).context("ffprobe output is not JSON")?;
    let stream = root["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["codec_type"] == "audio" && s["disposition"]["attached_pic"] != 1)
        .ok_or_else(|| anyhow!("no audio stream"))?;
    // ffprobe writes some numbers as strings.
    let number = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    let positive = |v: &Value| number(v).filter(|&n| n > 0.0);
    let codec = stream["codec_name"].as_str().unwrap_or("").to_string();
    let bits = if is_lossless(&codec) {
        positive(&stream["bits_per_raw_sample"])
            .or_else(|| positive(&stream["bits_per_sample"]))
            .map(|n| n as u32)
            .or_else(|| match stream["sample_fmt"].as_str()?.trim_end_matches('p') {
                "u8" => Some(8),
                "s16" => Some(16),
                "s32" | "flt" => Some(32),
                "s64" | "dbl" => Some(64),
                _ => None,
            })
    } else {
        None
    };
    let bit_rate = positive(&stream["bit_rate"]).or_else(|| positive(&root["format"]["bit_rate"]));
    let duration = positive(&stream["duration"]).or_else(|| positive(&root["format"]["duration"]));
    let info = AudioInfo {
        codec,
        sample_rate: positive(&stream["sample_rate"]).unwrap_or(0.0) as u32,
        bits_per_sample: bits,
        channels: positive(&stream["channels"]).unwrap_or(0.0) as u32,
        bitrate_kbps: (bit_rate.unwrap_or(0.0) / 1000.0).round() as u32,
        duration_ms: (duration.unwrap_or(0.0) * 1000.0).round() as u32,
    };
    Ok((info, stream["profile"].as_str().map(String::from)))
}

fn is_lossless(codec: &str) -> bool {
    codec.starts_with("pcm_")
        || codec.starts_with("dsd_")
        || matches!(
            codec,
            "flac" | "alac" | "wavpack" | "ape" | "tta" | "tak" | "mlp" | "truehd" | "shorten"
                | "wmalossless" | "mp4als"
        )
}

/// Pure decision, no I/O.
pub fn decide(info: &AudioInfo, container_ext: &str, lossless: Lossless) -> Action {
    let ext = container_ext.to_ascii_lowercase();
    let mp4 = matches!(ext.as_str(), "m4a" | "m4b" | "mp4");
    let basic = (1..=2).contains(&info.channels) && info.sample_rate <= MAX_RATE;
    let bits_ok = info.bits_per_sample.is_some_and(|b| b <= 16);
    let playable = basic
        && match info.codec.as_str() {
            "mp3" => ext == "mp3" && info.bitrate_kbps <= MAX_LOSSY_KBPS,
            "aac" => mp4 && info.bitrate_kbps <= MAX_LOSSY_KBPS,
            "alac" => mp4 && ext != "mp4" && bits_ok,
            "pcm_s16le" => matches!(ext.as_str(), "wav" | "aif" | "aiff" | "aifc"),
            "pcm_u8" => ext == "wav",
            "pcm_s16be" => matches!(ext.as_str(), "aif" | "aiff" | "aifc"),
            _ => false,
        };
    match (is_lossless(&info.codec), lossless) {
        (true, Lossless::Aac) => Action::ToAac,
        _ if playable => Action::Copy,
        (true, Lossless::Alac) => Action::ToAlac,
        (false, _) => Action::ToAac,
    }
}

/// 44.1 kHz multiples go to 44.1 kHz, everything else above the limit to 48 kHz.
fn target_rate(rate: u32) -> u32 {
    match rate {
        0 => 44_100,
        r if r <= MAX_RATE => r,
        r if r % 11_025 == 0 => 44_100,
        _ => MAX_RATE,
    }
}

/// Returns the playable file and its details: `input` itself, or a new file in `out_dir`.
///
/// Audio which the iPod can decode but which sits in the wrong container (AAC in
/// Matroska, ALAC in ".mp4") is moved to the right one without re-encoding.
pub fn prepare(input: &Path, out_dir: &Path, lossless: Lossless) -> Result<(PathBuf, AudioInfo)> {
    convert(input, out_dir, lossless, "256k", None)
}

/// `prepare` for spoken word: lossless is never kept, and what has to be converted
/// becomes AAC 128 kbit/s, which is plenty and keeps hours of talk small. Hours take
/// minutes to convert, so setting `cancel` stops ffmpeg and fails.
pub fn prepare_spoken(input: &Path, out_dir: &Path, cancel: &AtomicBool) -> Result<(PathBuf, AudioInfo)> {
    convert(input, out_dir, Lossless::Aac, "128k", Some(cancel))
}

fn convert(
    input: &Path,
    out_dir: &Path,
    lossless: Lossless,
    aac_rate: &str,
    cancel: Option<&AtomicBool>,
) -> Result<(PathBuf, AudioInfo)> {
    let (info, profile) = probe_full(input)?;
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut action = decide(&info, ext, lossless);
    // HE-AAC and other profiles beyond LC do not play.
    let bad_profile = info.codec == "aac" && profile.as_deref().is_some_and(|p| p != "LC");
    if bad_profile {
        action = Action::ToAac;
    }
    if action == Action::Copy {
        return Ok((input.to_path_buf(), info));
    }

    // Would the unchanged stream play if only the container were right?
    let right_ext = match info.codec.as_str() {
        "mp3" => Some("mp3"),
        "aac" if !bad_profile => Some("m4a"),
        "alac" => Some("m4a"),
        _ => None,
    };
    let remux = right_ext.filter(|right| {
        let wanted = if info.codec == "alac" { Action::ToAlac } else { Action::ToAac };
        action == wanted && decide(&info, right, lossless) == Action::Copy
    });

    let out_ext = remux.unwrap_or("m4a");
    let part = tempfile::Builder::new()
        .prefix(".part-")
        .suffix(&format!(".{out_ext}"))
        .tempfile_in(out_dir)
        .with_context(|| format!("cannot write to {}", out_dir.display()))?
        .into_temp_path();

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-v", "error", "-y", "-protocol_whitelist", "file", "-i"])
        .arg(file_url(input))
        .args(["-map", "0:a:0", "-map_metadata", "-1", "-map_chapters", "-1", "-vn", "-sn", "-dn"]);
    if remux.is_some() {
        cmd.args(["-c:a", "copy"]);
    } else {
        let rate = target_rate(info.sample_rate);
        let downmix = if info.channels > 2 { ":ochl=stereo" } else { "" };
        if action == Action::ToAlac {
            let reduces = info.bits_per_sample.is_none_or(|b| b > 16);
            let dither = if reduces { ":dither_method=triangular" } else { "" };
            cmd.arg("-af")
                .arg(format!("aresample=osr={rate}:osf=s16{downmix}{dither}"))
                .args(["-c:a", "alac", "-sample_fmt", "s16p"]);
        } else {
            cmd.arg("-af")
                .arg(format!("aresample=osr={rate}{downmix}"))
                .args(["-c:a", "aac", "-b:a", aac_rate]);
        }
    }
    if out_ext == "m4a" {
        cmd.args(["-movflags", "+faststart", "-f", "ipod"]);
    } else {
        cmd.args(["-f", "mp3"]);
    }
    cmd.arg(file_url(&part)).stdin(Stdio::null());
    let out = match cancel {
        None => cmd.output().context("cannot run ffmpeg (is it installed?)")?,
        Some(cancel) => output_unless(cmd, cancel)?,
    };
    if !out.status.success() {
        bail!("ffmpeg failed ({}): {}", out.status, tail(&out.stderr));
    }

    let result = probe(&part)
        .with_context(|| format!("the converted file is unreadable {}", tail(&out.stderr)))?;
    if info.duration_ms > 0 && result.duration_ms.abs_diff(info.duration_ms) > 1000 {
        bail!(
            "conversion changed the duration from {} ms to {} ms (damaged source?) {}",
            info.duration_ms,
            result.duration_ms,
            tail(&out.stderr)
        );
    }

    let stem = input.file_stem().unwrap_or_default();
    let mut part = part;
    for n in 0..100 {
        let mut name = OsString::from(stem);
        if n > 0 {
            name.push(format!("-{n}"));
        }
        name.push(format!(".{out_ext}"));
        let dest = out_dir.join(name);
        // Never overwrite anything, least of all the input.
        match part.persist_noclobber(&dest) {
            Ok(()) => return Ok((dest, result)),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => part = e.path,
            Err(e) => return Err(e.error).context("renaming the converted file"),
        }
    }
    bail!("too many files with the same name in {}", out_dir.display())
}

/// `Command::output`, killing the program if `cancel` gets set.
fn output_unless(mut cmd: Command, cancel: &AtomicBool) -> Result<Output> {
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run ffmpeg (is it installed?)")?;
    // Read meanwhile, so that a talkative ffmpeg never waits for us.
    let pipe = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut all);
        }
        all
    });
    let status = loop {
        let waited = child.try_wait();
        if cancel.load(Ordering::Relaxed) || waited.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            waited.context("cannot wait for ffmpeg")?;
            bail!("conversion cancelled");
        }
        if let Ok(Some(status)) = waited {
            break status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stderr = reader.join().unwrap_or_default();
    Ok(Output { status, stdout: Vec::new(), stderr })
}

/// An explicit `file:` URL, so that ffmpeg never reads a name as an option or a protocol.
fn file_url(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path);
    url
}

/// The end of a program's error output.
fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(800);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(codec: &str, rate: u32, bits: Option<u32>, channels: u32, kbps: u32) -> AudioInfo {
        AudioInfo {
            codec: codec.into(),
            sample_rate: rate,
            bits_per_sample: bits,
            channels,
            bitrate_kbps: kbps,
            duration_ms: 1000,
        }
    }

    #[test]
    fn decisions() {
        use Action::*;
        let cases = [
            (info("mp3", 44100, None, 2, 320), "mp3", Copy, Copy),
            (info("mp3", 44100, None, 2, 320), "MP3", Copy, Copy),
            (info("aac", 48000, None, 2, 256), "mp4", Copy, Copy),
            (info("aac", 96000, None, 2, 256), "m4a", ToAac, ToAac),
            (info("aac", 44100, None, 6, 256), "m4a", ToAac, ToAac),
            (info("aac", 44100, None, 2, 500), "m4a", ToAac, ToAac),
            (info("alac", 44100, Some(16), 2, 900), "m4a", Copy, ToAac),
            (info("alac", 44100, Some(24), 2, 900), "m4a", ToAlac, ToAac),
            (info("alac", 44100, Some(16), 2, 900), "mp4", ToAlac, ToAac),
            (info("flac", 44100, Some(16), 2, 900), "flac", ToAlac, ToAac),
            (info("pcm_s16le", 44100, Some(16), 2, 1411), "wav", Copy, ToAac),
            (info("pcm_s16be", 44100, Some(16), 2, 1411), "aiff", Copy, ToAac),
            (info("pcm_s24le", 44100, Some(24), 2, 2116), "wav", ToAlac, ToAac),
            (info("opus", 48000, None, 2, 128), "opus", ToAac, ToAac),
            (info("vorbis", 44100, None, 2, 128), "ogg", ToAac, ToAac),
        ];
        for (i, ext, alac, aac) in cases {
            assert_eq!(decide(&i, ext, Lossless::Alac), alac, "{i:?} {ext}");
            assert_eq!(decide(&i, ext, Lossless::Aac), aac, "{i:?} {ext}");
        }
    }

    #[test]
    fn rates() {
        assert_eq!(target_rate(88_200), 44_100);
        assert_eq!(target_rate(176_400), 44_100);
        assert_eq!(target_rate(96_000), 48_000);
        assert_eq!(target_rate(192_000), 48_000);
        assert_eq!(target_rate(32_000), 32_000);
    }

    #[test]
    fn a_cancelled_program_is_killed() {
        let started = std::time::Instant::now();
        let mut sleep = Command::new("sleep");
        sleep.arg("30");
        assert!(output_unless(sleep, &AtomicBool::new(true)).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        let mut fails = Command::new("sh");
        fails.args(["-c", "echo broken >&2; exit 3"]);
        let out = output_unless(fails, &AtomicBool::new(false)).unwrap();
        assert_eq!((out.status.code(), tail(&out.stderr).as_str()), (Some(3), "broken"));
    }

    #[test]
    fn parses_profile_and_skips_pictures() {
        let json = br#"{"streams":[
            {"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}},
            {"codec_type":"audio","codec_name":"aac","profile":"HE-AAC","sample_rate":"44100",
             "channels":2,"bits_per_sample":0}],
            "format":{"duration":"2.5","bit_rate":"64000"}}"#;
        let (info, profile) = parse_probe(json).unwrap();
        assert_eq!(profile.as_deref(), Some("HE-AAC"));
        assert_eq!((info.bitrate_kbps, info.duration_ms, info.bits_per_sample), (64, 2500, None));
    }
}
