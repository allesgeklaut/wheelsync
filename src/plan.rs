//! Compare the server's library with the iPod. Pure logic, no I/O.
use crate::model::{IpodTrack, ServerTrack};
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Default)]
pub struct Plan {
    /// On the server, not on the iPod.
    pub to_add: Vec<ServerTrack>,
    /// On both: (server, iPod).
    pub matched: Vec<(ServerTrack, IpodTrack)>,
    /// On the iPod, not on the server. Only ever removed when the user asks for it.
    pub only_on_ipod: Vec<IpodTrack>,
    /// Damaged songs that are also on the server: (server track id, dbid of the damaged
    /// copy). The server track is in `to_add`, not in `matched`; the damaged copy is
    /// removed once its replacement is on the iPod.
    pub replace: Vec<(String, u64)>,
    /// Matched songs without a cover whose server track has one: (server track, dbid).
    pub missing_covers: Vec<(ServerTrack, u64)>,
}

/// Durations closer than this are evidence of the same recording.
const CLOSE_MS: u64 = 3_000;
/// Without matching track numbers, even identical tags are not trusted beyond this.
const FAR_MS: u64 = 10_000;

/// Match server tracks against iPod tracks, one to one, in three tiers of decreasing certainty.
/// A matched song whose iPod copy is damaged is to be added again.
pub fn build(server: Vec<ServerTrack>, ipod: Vec<IpodTrack>) -> Plan {
    let skeys: Vec<Key> = server.iter().map(|t| Key::new(&t.artist, &t.album, &t.title)).collect();
    let ikeys: Vec<Key> = ipod.iter().map(|t| Key::new(&t.artist, &t.album, &t.title)).collect();
    // server index -> iPod index, and which iPod tracks are taken
    let mut pair: Vec<Option<usize>> = vec![None; server.len()];
    let mut used = vec![false; ipod.len()];

    // Tier 1: same artist, album and title; disc and track compatible.
    assign(
        &server,
        &ipod,
        &mut pair,
        &mut used,
        |i| {
            let k = &skeys[i];
            (!k.title.is_empty()).then(|| [k.artist.clone(), k.album.clone(), k.title.clone()])
        },
        |j| {
            let k = &ikeys[j];
            (!k.title.is_empty()).then(|| [k.artist.clone(), k.album.clone(), k.title.clone()])
        },
        |i, j| {
            let (s, p) = (&server[i], &ipod[j]);
            let numbered = same_number(s.track_no, p.track_no);
            numbers_compatible(s, p) && (numbered || duration_diff(s, p).is_none_or(|d| d <= FAR_MS))
        },
    );

    // Tier 2: same artist and title, albums differing only in edition suffix, close duration.
    let edition_key = |k: &Key| {
        (!k.title.is_empty() && !k.artist.is_empty() && !k.album.is_empty())
            .then(|| [k.artist.clone(), base_album(&k.album), k.title.clone()])
    };
    assign(
        &server,
        &ipod,
        &mut pair,
        &mut used,
        |i| edition_key(&skeys[i]),
        |j| edition_key(&ikeys[j]),
        |i, j| {
            // Within one and the same album, differing numbers mean different tracks.
            let same_album = skeys[i].album == ikeys[j].album;
            is_close(&server[i], &ipod[j]) && (!same_album || numbers_compatible(&server[i], &ipod[j]))
        },
    );

    // Tier 3: same album, title and track number, close duration, artists written differently.
    let numbered_key = |k: &Key, track: Option<u32>| {
        let n = track.filter(|&n| n > 0)?;
        (!k.title.is_empty() && !k.album.is_empty())
            .then(|| [k.album.clone(), k.title.clone(), n.to_string()])
    };
    let server_names: Vec<Vec<String>> = server
        .iter()
        .zip(&skeys)
        .map(|(t, k)| {
            let mut names = artist_names(&k.artist);
            if let Some(a) = &t.album_artist {
                names.extend(artist_names(&normalise(a)));
            }
            names
        })
        .collect();
    let ipod_names: Vec<Vec<String>> = ikeys.iter().map(|k| artist_names(&k.artist)).collect();
    assign(
        &server,
        &ipod,
        &mut pair,
        &mut used,
        |i| numbered_key(&skeys[i], server[i].track_no),
        |j| numbered_key(&ikeys[j], ipod[j].track_no),
        |i, j| {
            let (s, p) = (&server[i], &ipod[j]);
            // At least one performer in common, so two different acts never pair up.
            numbers_compatible(s, p)
                && is_close(s, p)
                && ipod_names[j].iter().any(|n| server_names[i].contains(n))
        },
    );

    let mut plan = Plan::default();
    let mut ipod: Vec<Option<IpodTrack>> = ipod.into_iter().map(Some).collect();
    for (s, m) in server.into_iter().zip(pair) {
        match m.and_then(|j| ipod[j].take()) {
            Some(p) if p.damaged => {
                plan.replace.push((s.id.clone(), p.dbid));
                plan.to_add.push(s);
            }
            Some(p) => {
                if !p.has_cover && s.cover_art.is_some() {
                    plan.missing_covers.push((s.clone(), p.dbid));
                }
                plan.matched.push((s, p));
            }
            None => plan.to_add.push(s),
        }
    }
    plan.only_on_ipod = ipod.into_iter().flatten().collect();
    plan
}

/// Greedy one-to-one assignment within hash buckets, best pairs first.
/// Ties are broken by track content and ids, so input order does not matter.
fn assign(
    server: &[ServerTrack],
    ipod: &[IpodTrack],
    pair: &mut [Option<usize>],
    used: &mut [bool],
    server_key: impl Fn(usize) -> Option<[String; 3]>,
    ipod_key: impl Fn(usize) -> Option<[String; 3]>,
    accept: impl Fn(usize, usize) -> bool,
) {
    let mut buckets: HashMap<[String; 3], Vec<usize>> = HashMap::new();
    for j in (0..ipod.len()).filter(|&j| !used[j]) {
        if let Some(k) = ipod_key(j) {
            buckets.entry(k).or_default().push(j);
        }
    }
    let mut candidates = Vec::new();
    for i in (0..server.len()).filter(|&i| pair[i].is_none()) {
        let Some(bucket) = server_key(i).and_then(|k| buckets.get(&k)) else { continue };
        for &j in bucket.iter().filter(|&&j| accept(i, j)) {
            let (s, p) = (&server[i], &ipod[j]);
            let score = (
                !same_number(s.track_no, p.track_no),
                !same_number(s.disc_no, p.disc_no),
                duration_diff(s, p).unwrap_or(u64::MAX),
                s.title != p.title || s.artist != p.artist || s.album != p.album,
                s.size_bytes != p.size_bytes,
            );
            candidates.push((score, i, j));
        }
    }
    candidates.sort_by(|a, b| {
        let skey = |i: usize| (server[i].disc_no, server[i].track_no, &server[i].id);
        let pkey = |j: usize| (ipod[j].disc_no, ipod[j].track_no, ipod[j].duration_ms, ipod[j].dbid);
        a.0.cmp(&b.0)
            .then_with(|| skey(a.1).cmp(&skey(b.1)))
            .then_with(|| pkey(a.2).cmp(&pkey(b.2)))
    });
    for (_, i, j) in candidates {
        if pair[i].is_none() && !used[j] {
            pair[i] = Some(j);
            used[j] = true;
        }
    }
}

fn same_number(a: Option<u32>, b: Option<u32>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a == b && a > 0)
}

/// Missing (or zero) numbers are compatible with anything.
fn numbers_compatible(s: &ServerTrack, p: &IpodTrack) -> bool {
    let ok = |a: Option<u32>, b: Option<u32>| match (a.filter(|&n| n > 0), b.filter(|&n| n > 0)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    };
    ok(s.track_no, p.track_no) && ok(s.disc_no, p.disc_no)
}

/// `None` if either duration is unknown.
fn duration_diff(s: &ServerTrack, p: &IpodTrack) -> Option<u64> {
    (s.duration_secs > 0 && p.duration_ms > 0)
        .then(|| (u64::from(s.duration_secs) * 1000).abs_diff(u64::from(p.duration_ms)))
}

fn is_close(s: &ServerTrack, p: &IpodTrack) -> bool {
    duration_diff(s, p).is_some_and(|d| d <= CLOSE_MS)
}

struct Key {
    artist: String,
    album: String,
    title: String,
}

impl Key {
    fn new(artist: &str, album: &str, title: &str) -> Self {
        Key { artist: normalise(artist), album: normalise(album), title: normalise(title) }
    }
}

/// Form used for comparison only: typography and compatibility variants folded (NFKC),
/// lower case, single spaces. Accents are kept.
fn normalise(s: &str) -> String {
    let mut folded = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '‘' | '’' | '‚' | '‛' | '′' | 'ʼ' | '`' | '´' => folded.push('\''),
            '“' | '”' | '„' | '‟' | '″' | '«' | '»' => folded.push('"'),
            '‐' | '‑' | '‒' | '–' | '—' | '―' | '−' => folded.push('-'),
            '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{feff}' | '\0' => {}
            _ => folded.push(c),
        }
    }
    let lower = folded.nfkc().collect::<String>().to_lowercase();
    lower.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Is a suffix such as "deluxe edition" or "2011 remaster" only naming an edition?
/// Every word must be harmless, so "live", "remix", "acoustic" and the like never qualify.
fn is_edition(suffix: &str) -> bool {
    const STRONG: &[&str] = &[
        "deluxe", "edition", "remaster", "remastered", "expanded", "anniversary", "reissue", "bonus",
    ];
    const FILLER: &[&str] = &[
        "special", "limited", "collector", "collectors", "collector's", "track", "tracks",
        "version", "the", "super", "legacy", "digital", "disc", "cd", "explicit", "year", "years",
    ];
    let mut strong = false;
    for word in suffix.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()) {
        let number = ["st", "nd", "rd", "th"]
            .iter()
            .find_map(|end| word.strip_suffix(end))
            .unwrap_or(word);
        if STRONG.contains(&word) {
            strong = true;
        } else if !FILLER.contains(&word) && !number.parse::<u32>().is_ok() {
            return false;
        }
    }
    strong
}

/// A normalised album name without its edition suffixes.
fn base_album(album: &str) -> String {
    let mut name = album;
    loop {
        let open = match name.chars().next_back() {
            Some(')') => name.rfind('('),
            Some(']') => name.rfind('['),
            _ => None,
        };
        let split = match open {
            Some(at) => Some((&name[..at], &name[at + 1..name.len() - 1])),
            None => name.rsplit_once(" - "),
        };
        match split {
            Some((head, tail)) if !head.trim().is_empty() && is_edition(tail) => name = head.trim(),
            _ => return name.to_string(),
        }
    }
}

/// The individual performers in a normalised artist string.
fn artist_names(artist: &str) -> Vec<String> {
    let mut s = format!(" {artist} ");
    for sep in [
        " featuring ", " feat. ", " feat ", " ft. ", " ft ", " with ", " vs. ", " vs ", " and ",
        " x ", "(", ")", "[", "]", ",", "&", "/",
    ] {
        s = s.replace(sep, ";");
    }
    s.split(';').map(str::trim).filter(|n| !n.is_empty()).map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str, artist: &str, album: &str, title: &str, n: u32, secs: u32) -> ServerTrack {
        ServerTrack {
            id: id.into(),
            artist: artist.into(),
            album: album.into(),
            title: title.into(),
            track_no: (n > 0).then_some(n),
            duration_secs: secs,
            ..Default::default()
        }
    }
    fn p(dbid: u64, artist: &str, album: &str, title: &str, n: u32, secs: u32) -> IpodTrack {
        IpodTrack {
            dbid,
            artist: artist.into(),
            album: album.into(),
            title: title.into(),
            track_no: (n > 0).then_some(n),
            duration_ms: secs * 1000,
            ..Default::default()
        }
    }
    fn matches(a: ServerTrack, b: IpodTrack) -> bool {
        build(vec![a], vec![b]).matched.len() == 1
    }
    fn ids(plan: &Plan) -> Vec<(String, u64)> {
        let mut v: Vec<_> = plan.matched.iter().map(|(s, p)| (s.id.clone(), p.dbid)).collect();
        v.sort();
        v
    }

    #[test]
    fn typography_and_unicode_forms_match() {
        assert!(matches(
            s("1", "Sigur Rós", "Ágætis  byrjun", "Don’t Stop – Now…", 1, 200),
            p(1, "SIGUR RO\u{301}S", "ágætis byrjun", "don't stop - now...", 1, 200),
        ));
        assert!(matches(s("1", "ＡＢＣ", "x", "y", 0, 0), p(1, "abc", "x", "y", 0, 0)));
    }

    #[test]
    fn accents_are_not_dropped() {
        assert!(!matches(s("1", "a", "b", "schon", 1, 100), p(1, "a", "b", "schön", 1, 100)));
    }

    #[test]
    fn versions_are_different_songs() {
        for v in ["Song (Live)", "Song (Remix)", "Song - Acoustic", "Song (Instrumental)"] {
            assert!(!matches(s("1", "a", "b", v, 1, 100), p(1, "a", "b", "Song", 1, 100)), "{v}");
        }
        for v in ["B (Live)", "B (Acoustic Version)", "B (Deluxe Live Edition)", "B - Remixes"] {
            assert!(!matches(s("1", "a", v, "Song", 1, 100), p(1, "a", "B", "Song", 1, 100)), "{v}");
        }
    }

    #[test]
    fn edition_suffixes_need_close_duration() {
        for v in ["B (Deluxe Edition)", "B [Remastered 2011]", "B - 20th Anniversary Edition"] {
            let old = p(1, "a", "B", "Song", 1, 100);
            assert!(matches(s("1", "a", v, "Song", 1, 102), old.clone()), "{v}");
            assert!(!matches(s("1", "a", v, "Song", 1, 104), old.clone()), "{v}");
            assert!(!matches(s("1", "a", v, "Song", 1, 0), old), "{v}");
        }
        assert!(!matches(s("1", "a", "Other", "Song", 1, 100), p(1, "a", "B", "Song", 1, 100)));
    }

    #[test]
    fn differing_artist_strings() {
        let old = p(1, "A feat. B", "Album", "Song", 3, 100);
        assert!(matches(s("1", "A; B", "Album", "Song", 3, 100), old.clone()));
        assert!(matches(s("1", "A", "Album", "Song", 3, 100), old.clone()));
        assert!(!matches(s("1", "A", "Album", "Song", 4, 100), old.clone()));
        assert!(!matches(s("1", "A", "Album", "Song", 3, 120), old.clone()));
        assert!(!matches(s("1", "C", "Album", "Song", 3, 100), old));
        let mut track_artist = s("1", "Guest", "Comp", "Song", 3, 100);
        track_artist.album_artist = Some("Various Artists".into());
        assert!(matches(track_artist, p(1, "Various Artists", "Comp", "Song", 3, 100)));
    }

    #[test]
    fn tier_one_respects_numbers_and_wild_durations() {
        let old = p(1, "a", "b", "Intro", 1, 60);
        assert!(!matches(s("1", "a", "b", "Intro", 9, 200), old.clone()));
        assert!(!matches(s("1", "a", "b", "Intro", 0, 200), old.clone()));
        assert!(matches(s("1", "a", "b", "Intro", 0, 0), old.clone()));
        assert!(matches(s("1", "a", "b", "Intro", 1, 200), old));
        let mut disc2 = s("1", "a", "b", "Intro", 1, 60);
        disc2.disc_no = Some(2);
        let mut disc1 = p(1, "a", "b", "Intro", 1, 60);
        disc1.disc_no = Some(1);
        assert!(!matches(disc2, disc1));
    }

    #[test]
    fn one_to_one_and_order_independent() {
        let server = vec![
            s("1", "a", "b", "t", 0, 100),
            s("2", "a", "b", "t", 0, 100),
            s("3", "a", "b (Deluxe)", "u", 1, 101),
            s("4", "a", "b", "u", 1, 100),
        ];
        let ipod = vec![p(11, "a", "b", "t", 0, 100), p(12, "a", "b", "u", 1, 100)];
        let forward = build(server.clone(), ipod.clone());
        let backward = build(
            server.iter().rev().cloned().collect(),
            ipod.iter().rev().cloned().collect(),
        );
        assert_eq!(ids(&forward), ids(&backward));
        assert_eq!(ids(&forward), [("1".to_string(), 11), ("4".to_string(), 12)]);
        assert_eq!(forward.to_add.iter().map(|t| &t.id[..]).collect::<Vec<_>>(), ["2", "3"]);
        assert!(forward.only_on_ipod.is_empty());
    }

    #[test]
    fn damaged_copies_are_replaced_and_missing_covers_listed() {
        let mut server: Vec<_> =
            (1..=6).map(|i| s(&i.to_string(), "a", "b", &format!("t{i}"), i, 100)).collect();
        for t in &mut server[..5] {
            t.cover_art = Some("al".into());
        }
        // 1: new; 2: damaged; 3: no cover; 4: fine; 5: damaged without cover;
        // 6: no cover, and the server has none either.
        let mut ipod: Vec<_> =
            (2..=6).map(|i| p(u64::from(i), "a", "b", &format!("t{i}"), i, 100)).collect();
        for t in &mut ipod {
            t.has_cover = ![3, 5, 6].contains(&t.dbid);
            t.damaged = [2, 5].contains(&t.dbid);
        }
        let mut orphan = p(9, "z", "z", "z", 1, 100);
        orphan.damaged = true;
        ipod.push(orphan);

        let plan = build(server, ipod);
        assert_eq!(plan.to_add.iter().map(|t| &t.id[..]).collect::<Vec<_>>(), ["1", "2", "5"]);
        assert_eq!(plan.replace, [("2".to_string(), 2), ("5".to_string(), 5)]);
        assert_eq!(ids(&plan), [("3".to_string(), 3), ("4".to_string(), 4), ("6".to_string(), 6)]);
        let covers: Vec<_> = plan.missing_covers.iter().map(|(t, d)| (&t.id[..], *d)).collect();
        assert_eq!(covers, [("3", 3)]);
        assert_eq!(plan.only_on_ipod.iter().map(|t| t.dbid).collect::<Vec<_>>(), [9]);
    }

    #[test]
    fn untitled_tracks_never_match() {
        assert!(!matches(s("1", "", "", "", 0, 100), p(1, "", "", "", 0, 100)));
    }

    #[test]
    fn large_library_is_fast() {
        let n = 20_000u32;
        let server: Vec<_> = (0..n)
            .map(|i| s(&i.to_string(), "a", &format!("al{}", i / 12), &format!("t{i}"), i % 12 + 1, 100))
            .collect();
        let ipod: Vec<_> = (0..n)
            .map(|i| p(u64::from(i), "a", &format!("al{}", i / 12), &format!("t{i}"), i % 12 + 1, 100))
            .collect();
        let start = std::time::Instant::now();
        assert_eq!(build(server, ipod).matched.len(), n as usize);
        assert!(start.elapsed().as_secs() < 20);
    }

    #[test]
    fn decomposed_scripts_compare_equal() {
        // Files from macOS often store kana and accents decomposed.
        assert_eq!(normalise("カ\u{3099}ラス"), normalise("ガラス"));
        assert_eq!(normalise("и\u{306}"), normalise("й"));
        assert_ne!(normalise("Bjork"), normalise("Björk"));
    }
}
