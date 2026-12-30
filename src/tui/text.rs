//! Cleaning, measuring and formatting of text.
use ratatui::style::Style;
use ratatui::text::Span;
use std::time::Duration;

const MAX_CHARS: usize = 400;

/// Make text from tags or the server safe to draw: no control or direction-override
/// characters, bounded length.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\t' | '\n' => Some(' '),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}' => None,
            c if c.is_control() => None,
            c => Some(c),
        })
        .take(MAX_CHARS)
        .collect()
}

pub fn width(s: &str) -> usize {
    Span::raw(s).width()
}

fn graphemes(s: &str) -> Vec<(String, usize)> {
    Span::raw(s)
        .styled_graphemes(Style::default())
        .map(|g| (g.symbol.to_string(), width(g.symbol)))
        .collect()
}

/// Cut to `max` columns, marking a cut with an ellipsis.
pub fn fit(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for (g, w) in graphemes(s) {
        if used + w + 1 > max {
            break;
        }
        used += w;
        out.push_str(&g);
    }
    if max > 0 {
        out.push('…');
    }
    out
}

/// `fit`, then pad with spaces to exactly `max` columns.
pub fn pad(s: &str, max: usize) -> String {
    let mut out = fit(s, max);
    let w = width(&out);
    out.extend(std::iter::repeat_n(' ', max.saturating_sub(w)));
    out
}

/// `pad`, with the text in the middle.
pub fn center(s: &str, max: usize) -> String {
    let s = fit(s, max);
    let left = max.saturating_sub(width(&s)) / 2;
    pad(&format!("{}{s}", " ".repeat(left)), max)
}

/// Break into lines of at most `max` columns, at spaces where possible.
pub fn wrap(s: &str, max: usize) -> Vec<String> {
    let max = max.max(2);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in s.split(' ') {
        let w = width(word);
        if used > 0 && used + 1 + w > max && w <= max {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 && used < max {
            line.push(' ');
            used += 1;
        }
        for (g, gw) in graphemes(word) {
            if used + gw > max {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(&g);
            used += gw;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// A progress bar of exactly `width` cells, in eighths of a cell.
pub fn bar(ratio: f64, width: usize) -> String {
    const PARTS: [&str; 7] = ["▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = (ratio.clamp(0.0, 1.0) * (width * 8) as f64) as usize;
    let mut out = "█".repeat(eighths / 8);
    let mut used = eighths / 8;
    if !eighths.is_multiple_of(8) {
        out.push_str(PARTS[eighths % 8 - 1]);
        used += 1;
    }
    out.push_str(&"░".repeat(width - used));
    out
}

/// A whole number with thousands separators.
pub fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 song", "2,666 songs".
pub fn plural(n: usize, one: &str) -> String {
    format!("{} {one}{}", count(n), if n == 1 { "" } else { "s" })
}

pub fn songs(n: usize) -> String {
    plural(n, "song")
}

pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes >= 999_950_000 {
        format!("{:.1} GB", b / 1e9)
    } else if bytes >= 999_500 {
        format!("{:.0} MB", b / 1e6)
    } else {
        format!("{:.0} kB", b / 1e3)
    }
}

/// A transfer speed; small ones keep a decimal, which tells more than "2 MB".
pub fn speed(bytes_per_second: f64) -> String {
    if (999_500.0..10e6).contains(&bytes_per_second) {
        format!("{:.1} MB/s", bytes_per_second / 1e6)
    } else {
        format!("{}/s", size(bytes_per_second as u64))
    }
}

pub fn length(ms: u32) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Rough remaining time, coarse on purpose so it does not jitter.
pub fn remaining(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{} h {} min", s / 3600, s / 60 % 60)
    } else if s >= 90 {
        format!("{} min", (s + 30) / 60)
    } else {
        format!("{} s", s.div_ceil(5) * 5)
    }
}

/// A guess before anything has been measured, so rounder still.
pub fn estimate(d: Duration) -> String {
    let minutes = (d.as_secs() + 30) / 60;
    match minutes {
        0 | 1 => "about a minute".into(),
        2..=10 => format!("about {minutes} min"),
        11..=59 => format!("about {} min", (minutes + 2) / 5 * 5),
        _ => {
            let quarters = (minutes + 7) / 15;
            match quarters % 4 {
                0 => format!("about {} h", quarters / 4),
                q => format!("about {} h {} min", quarters / 4, q * 15),
            }
        }
    }
}

/// Overwrite a secret's buffer before freeing it.
pub fn wipe(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// How long something plays, in round minutes.
pub fn playing(ms: u64) -> String {
    let minutes = ((ms + 30_000) / 60_000).max(1);
    if minutes >= 60 {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}
