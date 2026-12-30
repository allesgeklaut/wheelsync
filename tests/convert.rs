//! Real ffmpeg/ffprobe runs on generated audio.
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use wheelsync::config::Lossless;
use wheelsync::transcode::{decide, prepare, probe, Action};

fn ffmpeg(args: &[&str], out: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(out)
        .status()
        .expect("ffmpeg");
    assert!(status.success(), "generating {}", out.display());
}

/// Two seconds of tone, encoded with `codec_args`.
fn tone(dir: &Path, name: &str, rate: u32, channels: u32, codec_args: &[&str]) -> PathBuf {
    let out = dir.join(name);
    let src = format!("sine=frequency=440:sample_rate={rate}:duration=2");
    let channels = channels.to_string();
    let mut args = vec!["-f", "lavfi", "-i", &src, "-ac", &channels];
    args.extend_from_slice(codec_args);
    ffmpeg(&args, &out);
    out
}

fn dirs() -> (TempDir, TempDir) {
    (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap())
}

/// Convert and check the result by probing it.
fn convert(input: &Path, out: &Path, mode: Lossless, action: Action, codec: &str, rate: u32) -> PathBuf {
    let before = probe(input).unwrap();
    let ext = input.extension().unwrap().to_str().unwrap();
    assert_eq!(decide(&before, ext, mode), action, "{}: {before:?}", input.display());
    let (file, reported) = prepare(input, out, mode).unwrap();
    let after = probe(&file).unwrap();
    assert_eq!(after, reported);
    assert_eq!((after.codec.as_str(), after.sample_rate), (codec, rate), "{}", input.display());
    assert!(after.channels <= 2);
    assert!(after.duration_ms.abs_diff(before.duration_ms) <= 1000);
    if codec == "alac" {
        assert_eq!(after.bits_per_sample, Some(16));
    }
    if action == Action::Copy {
        assert_eq!(file, input);
    } else {
        assert_eq!(file.parent(), Some(out));
    }
    // Nothing partial left behind.
    let partial = std::fs::read_dir(out)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(".part-"))
        .count();
    assert_eq!(partial, 0);
    file
}

#[test]
fn hires_lossless() {
    let (src, out) = dirs();
    let flac24 = ["-sample_fmt", "s32", "-bits_per_raw_sample", "24"];
    let a = tone(src.path(), "a.flac", 96_000, 2, &flac24);
    assert_eq!(probe(&a).unwrap().bits_per_sample, Some(24));
    convert(&a, out.path(), Lossless::Alac, Action::ToAlac, "alac", 48_000);
    convert(&a, out.path(), Lossless::Aac, Action::ToAac, "aac", 48_000);
    let b = tone(src.path(), "b.flac", 88_200, 2, &flac24);
    convert(&b, out.path(), Lossless::Alac, Action::ToAlac, "alac", 44_100);
    let c = tone(src.path(), "c.m4a", 44_100, 2, &["-c:a", "alac", "-sample_fmt", "s32p"]);
    assert_eq!(probe(&c).unwrap().bits_per_sample, Some(24));
    convert(&c, out.path(), Lossless::Alac, Action::ToAlac, "alac", 44_100);
    let d = tone(src.path(), "d.flac", 48_000, 6, &[]);
    convert(&d, out.path(), Lossless::Alac, Action::ToAlac, "alac", 48_000);
}

#[test]
fn cd_quality_lossless() {
    let (src, out) = dirs();
    let a = tone(src.path(), "a.flac", 44_100, 2, &["-sample_fmt", "s16"]);
    let converted = convert(&a, out.path(), Lossless::Alac, Action::ToAlac, "alac", 44_100);
    assert_eq!(pcm(&a), pcm(&converted), "16 bit conversion must be bit exact");
    let b = tone(src.path(), "b.m4a", 44_100, 2, &["-c:a", "alac", "-sample_fmt", "s16p"]);
    convert(&b, out.path(), Lossless::Alac, Action::Copy, "alac", 44_100);
    convert(&b, out.path(), Lossless::Aac, Action::ToAac, "aac", 44_100);
    let c = tone(src.path(), "c.wav", 44_100, 2, &[]);
    convert(&c, out.path(), Lossless::Alac, Action::Copy, "pcm_s16le", 44_100);
    convert(&c, out.path(), Lossless::Aac, Action::ToAac, "aac", 44_100);
    let d = tone(src.path(), "d.aiff", 44_100, 2, &[]);
    convert(&d, out.path(), Lossless::Alac, Action::Copy, "pcm_s16be", 44_100);
}

#[test]
fn lossy() {
    let (src, out) = dirs();
    let mp3 = tone(src.path(), "a.mp3", 44_100, 2, &["-b:a", "320k"]);
    convert(&mp3, out.path(), Lossless::Alac, Action::Copy, "mp3", 44_100);
    let aac = tone(src.path(), "b.m4a", 44_100, 2, &["-c:a", "aac", "-b:a", "256k"]);
    convert(&aac, out.path(), Lossless::Aac, Action::Copy, "aac", 44_100);
    let opus = tone(src.path(), "c.opus", 48_000, 2, &["-c:a", "libopus"]);
    convert(&opus, out.path(), Lossless::Alac, Action::ToAac, "aac", 48_000);
    let vorbis = tone(src.path(), "d.ogg", 44_100, 2, &["-c:a", "libvorbis"]);
    convert(&vorbis, out.path(), Lossless::Alac, Action::ToAac, "aac", 44_100);
}

/// Playable streams in the wrong container are moved, not re-encoded.
#[test]
fn remux() {
    let (src, out) = dirs();
    let aac = tone(src.path(), "a.mka", 44_100, 2, &["-c:a", "aac"]);
    let file = convert(&aac, out.path(), Lossless::Alac, Action::ToAac, "aac", 44_100);
    assert!(pcm(&aac).len().abs_diff(pcm(&file).len()) < 16_384);
    assert_eq!(file.extension().unwrap(), "m4a");
    let alac = tone(src.path(), "b.mp4", 44_100, 2, &["-c:a", "alac", "-sample_fmt", "s16p"]);
    let file = convert(&alac, out.path(), Lossless::Alac, Action::ToAlac, "alac", 44_100);
    assert_eq!(file.extension().unwrap(), "m4a");
    assert_eq!(pcm(&alac), pcm(&file));
}

/// A signal below one 16-bit step survives only as dither noise.
#[test]
fn bit_depth_reduction_is_dithered() {
    let (src, out) = dirs();
    let quiet = src.path().join("quiet.flac");
    ffmpeg(
        &[
            "-f", "lavfi", "-i", "aevalsrc=0.00001*sin(440*2*PI*t):s=44100:d=1",
            "-sample_fmt", "s32", "-bits_per_raw_sample", "24",
        ],
        &quiet,
    );
    let (file, _) = prepare(&quiet, out.path(), Lossless::Alac).unwrap();
    assert!(pcm(&file).iter().any(|&b| b != 0), "no dither noise");
}

#[test]
fn awkward_names_artwork_and_damage() {
    let (src, out) = dirs();
    let cover = src.path().join("cover.png");
    ffmpeg(&["-f", "lavfi", "-i", "color=red:s=64x64", "-frames:v", "1"], &cover);
    let plain = tone(src.path(), "plain.flac", 44_100, 2, &[]);
    let odd = src.path().join("-odd: name %d.flac");
    ffmpeg(
        &[
            "-i", plain.to_str().unwrap(), "-i", cover.to_str().unwrap(), "-map", "0:a", "-map",
            "1:v", "-c:a", "copy", "-c:v", "copy", "-disposition:v", "attached_pic",
        ],
        &odd,
    );
    let first = convert(&odd, out.path(), Lossless::Alac, Action::ToAlac, "alac", 44_100);
    let second = convert(&odd, out.path(), Lossless::Alac, Action::ToAlac, "alac", 44_100);
    assert_ne!(first, second);

    let junk = src.path().join("junk.flac");
    std::fs::write(&junk, b"not audio at all").unwrap();
    assert!(prepare(&junk, out.path(), Lossless::Alac).is_err());

    let bytes = std::fs::read(&plain).unwrap();
    let cut = src.path().join("cut.flac");
    std::fs::write(&cut, &bytes[..bytes.len() / 4]).unwrap();
    let error = prepare(&cut, out.path(), Lossless::Alac).unwrap_err().to_string();
    assert!(["duration", "unreadable", "ffmpeg"].iter().any(|w| error.contains(w)), "{error}");
    assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 2);
}

/// Decoded samples as 16-bit PCM.
fn pcm(file: &Path) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(file)
        .args(["-map", "0:a:0", "-f", "s16le", "-"])
        .output()
        .expect("ffmpeg");
    assert!(out.status.success());
    out.stdout
}
