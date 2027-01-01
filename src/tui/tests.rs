use super::state::{Home, ListRow, Op, Question, Server, State, View, ENTER_GAP, MAX_PASSWORD};
use super::text;
use crate::app::{Command, Event, Login, Outcome, Scope};
use crate::device::Space;
use crate::model::{IpodTrack, ServerTrack};
use crate::sync::{Progress, Report, Stage};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;
use ratatui::Terminal;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SIZES: [(u16, u16); 4] = [(60, 16), (80, 24), (120, 35), (200, 50)];

pub(super) fn ipod_track(n: u64) -> IpodTrack {
    IpodTrack {
        dbid: n,
        title: format!("Song {n:05}"),
        artist: format!("Artist {:03}", n / 100),
        album: format!("Album {:04}", n / 10),
        duration_ms: 200_000,
        has_cover: true,
        ..Default::default()
    }
}

pub(super) fn server_track(n: u64) -> ServerTrack {
    ServerTrack {
        id: n.to_string(),
        title: format!("New {n}"),
        artist: "椎名林檎 🎵".into(),
        size_bytes: 30_000_000,
        ..Default::default()
    }
}

pub(super) fn ipod_event(tracks: Vec<IpodTrack>) -> Event {
    Event::Ipod {
        name: "Jo's iPod".into(),
        model: "iPod Video 5.5G".into(),
        space: Space {
            total: 80_000_000_000,
            free: 20_000_000_000,
        },
        tracks,
        books: Vec::new(),
    }
}

#[test]
fn bookmark_keys_preview_sources_without_syncing() {
    use crate::selection::{Bookmark, Choice, Source};
    let (mut s, _) = ready(1, 2);
    let mut row = Bookmark {
        id: "1".into(), title: "Winter Road".into(), local: 61000, remote: Some(95000),
        timestamp: 1, conflict: true, source: Source::Auto, auto: "Choose",
    };
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(Event::Podcasts(Some(Default::default())));
    s.handle_event(Event::Bookmarks(Scope::Books, vec![row.clone()]));
    s.handle_event(Event::Books(crate::app::BookPreview {
        choices: vec![Choice { id: row.id.clone(), title: row.title.clone(), selected: true, detail: row.detail() }],
        ..Default::default()
    }));
    press(&mut s, KeyCode::Char('3'));
    let view = screen(&mut s, 80, 24);
    assert!(view.contains("Choose") && view.contains("0:01:35"), "{view}");
    assert!(matches!(&press(&mut s, KeyCode::Char('b'))[..],
        [Command::Bookmark(Scope::Books, b)] if b.source == Source::Ipod));
    s.handle_event(Event::BookmarkPreviewed);
    row.cycle();
    s.handle_event(Event::Bookmarks(Scope::Podcasts, vec![row]));
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char('b'));
    assert!(screen(&mut s, 80, 24).contains("Episode bookmarks"));
    assert!(matches!(&press(&mut s, KeyCode::Char('b'))[..],
        [Command::Bookmark(Scope::Podcasts, b)] if b.source == Source::Server));
    s.handle_event(Event::BookmarkPreviewed);
    press(&mut s, KeyCode::Esc);
    assert!(!s.picking());
}

#[test]
fn saving_another_show_does_not_authorize_removing_a_returning_show() {
    let (mut s, _) = ready(1, 2);
    let show = |id: &str, selected| crate::selection::Choice {
        id: id.into(), title: id.into(), selected, detail: String::new(),
    };
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(Event::Podcasts(Some(Default::default())));
    s.handle_event(Event::Shows(vec![show("A", true), show("B", false), show("C", true)]));
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char('p'));
    press(&mut s, KeyCode::Char(' '));
    let mut saved = crate::selection::Selection::default();
    let Some(Command::Select { choices, .. }) = press(&mut s, KeyCode::Enter).pop()
        else { panic!("expected a selection save") };
    saved.update_shows(choices);
    assert_eq!(saved.deselected, ["A".to_string()].into());
    assert_eq!(saved.podcasts.unwrap(), ["C".to_string()].into());
}

#[test]
fn book_and_show_pickers_save_without_starting_a_sync() {
    let (mut s, _) = ready(1, 2);
    let choice = crate::selection::Choice {
        id: "one".into(), title: "Winter Road".into(), selected: false, detail: "10 MB".into(),
    };
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(Event::Podcasts(Some(Default::default())));
    s.handle_event(Event::Shows(vec![choice.clone()]));
    s.handle_event(Event::Books(crate::app::BookPreview {
        choices: vec![choice.clone()], ..Default::default()
    }));
    press(&mut s, KeyCode::Char('3'));
    for (w, h) in SIZES {
        let view = screen(&mut s, w, h);
        assert!(view.contains("3 Books") && view.contains("[ ] Winter Road"), "{view}");
    }
    press(&mut s, KeyCode::Char(' '));
    press(&mut s, KeyCode::Esc);
    assert!(!s.book_picker.rows[0].selected);
    press(&mut s, KeyCode::Char(' '));
    assert!(matches!(&press(&mut s, KeyCode::Enter)[..],
        [Command::Select{scope:Scope::Books,choices}] if choices[0].selected));
    s.handle_event(Event::Books(crate::app::BookPreview {
        choices: vec![crate::selection::Choice { selected:true, ..choice }],
        changes: vec!["Winter Road: copy".into()], downloads:1, bytes:10_000_000,
        ..Default::default()
    }));
    s.handle_event(Event::SelectionSaved);
    assert_eq!(s.bytes_for(Scope::Books), 10_000_000);
    assert!(s.songs_for(Scope::Books).is_none());
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char('p'));
    assert!(screen(&mut s, 80, 24).contains("Choose shows"));
    press(&mut s, KeyCode::Char('a'));
    assert!(matches!(&press(&mut s, KeyCode::Enter)[..],
        [Command::Select{scope:Scope::Podcasts,choices}] if choices[0].selected));
    s.handle_event(Event::SelectionSaved);
    assert!(!s.choosing_shows);
    press(&mut s, KeyCode::Char('3'));
    assert!(matches!(press(&mut s, KeyCode::Enter)[..], [Command::Sync(Scope::Books)]));
}

#[test]
fn storyteller_failure_does_not_block_music_or_claim_everything_is_current() {
    let (mut s, _) = ready(1, 0);
    s.handle_event(Event::Books(crate::app::BookPreview {
        problems: vec!["both bookmarks changed".into()],
        ..Default::default()
    }));
    let view = screen(&mut s, 100, 26);
    assert!(view.contains("both bookmarks changed") && !view.contains("Your iPod is up to date"));
    s.handle_event(plan(1, vec![]));
    assert_eq!(s.home(), Home::Ready);
    assert!(screen(&mut s, 100, 26).contains("both bookmarks changed"));
    assert!(matches!(press(&mut s, KeyCode::Enter)[..], [Command::Sync(Scope::Everything)]));
}

#[test]
fn book_only_cancellation_is_reported() {
    let (mut s, _) = ready(1, 0);
    s.handle_event(Event::Books(crate::app::BookPreview {
        changes: vec!["Winter Road".into()], ..Default::default()
    }));
    press(&mut s, KeyCode::Enter);
    s.handle_event(Event::SyncDone(Outcome {
        books: crate::app::BookReport { cancelled: true, ..Default::default() },
        ..Default::default()
    }));
    assert!(s.summary.as_ref().unwrap().cancelled);
}

#[test]
fn audiobook_positions_appear_on_sync_and_can_be_the_only_work() {
    let (mut s, _) = ready(1, 0);
    s.handle_event(Event::Books(crate::app::BookPreview {
        linked: 1,
        ..Default::default()
    }));
    assert!(screen(&mut s, 100, 26).contains("Audiobooks: 1 up to date"));
    s.handle_event(Event::Books(crate::app::BookPreview {
        linked: 1,
        changes: vec!["Winter Road: iPod → Storyteller 10:58:45".into()],
        problems: vec![],
        ..Default::default()
    }));
    assert_eq!(s.home(), Home::Ready);
    assert!(!s.has_work(Scope::Podcasts));
    assert!(!s.has_work(Scope::Music));
    let view = screen(&mut s, 120, 35);
    assert!(view.contains("iPod → Storyteller 10:58:45"), "{view}");
    assert!(matches!(press(&mut s, KeyCode::Enter)[..], [Command::Sync(Scope::Everything)]));
    s.handle_event(Event::Books(crate::app::BookPreview::default()));
    s.handle_event(Event::SyncDone(Outcome {
        books: crate::app::BookReport { synced: 1, ..Default::default() },
        ..Default::default()
    }));
    assert!(screen(&mut s, 100, 26).contains("1 audiobook position synced"));
}

#[test]
fn audiobook_removal_is_separate_from_song_marks_and_requires_confirmation() {
    let (mut s, _) = ready(1, 0);
    let mut event = ipod_event(vec![ipod_track(0)]);
    if let Event::Ipod { books, .. } = &mut event {
        books.push(crate::ipod::EpisodeTrack {
            dbid: 42, title: "Winter Road".into(), bookmark_ms: 39_525_424,
            size_bytes: 500_000_000, ..Default::default()
        });
    }
    s.handle_event(event);
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char('a'));
    assert!(s.marks.contains(&0));
    assert!(screen(&mut s, 100, 24).contains("Books"));
    press(&mut s, KeyCode::Char('b'));
    assert!(s.marks.is_empty());
    let view = screen(&mut s, 80, 24);
    for label in ["Audiobooks on", "Winter Road", "10:58:45", "Songs"] {
        assert!(view.contains(label), "{view}");
    }
    press(&mut s, KeyCode::Char('d'));
    assert!(screen(&mut s, 100, 24).contains("Remove “Winter Road”"));
    assert!(press(&mut s, KeyCode::Enter).is_empty());
    press(&mut s, KeyCode::Char('d'));
    assert!(matches!(&press(&mut s, KeyCode::Char('y'))[..], [Command::Remove(ids)] if ids == &[42]));
    s.handle_event(Event::Removed(1));
    s.handle_event(ipod_event(vec![ipod_track(0)]));
    assert!(screen(&mut s, 80, 24).contains("No audiobooks"));
    press(&mut s, KeyCode::Char('b'));
    assert_eq!(s.rows[0].dbid, 0);
}

pub(super) fn plan(new: u64, only: Vec<IpodTrack>) -> Event {
    Event::Plan {
        damaged: 0,
        missing_covers: 0,
        to_add: (0..new).map(server_track).collect(),
        matched: 7,
        only_on_ipod: only,
    }
}

pub(super) fn music_done(report: Report) -> Event {
    Event::SyncDone(Outcome {
        books: Default::default(),
        podcasts: None,
        music: Some(Ok(report)),
    })
}

pub(super) fn new_state() -> (State, Arc<AtomicBool>) {
    let cancel = Arc::new(AtomicBool::new(false));
    (State::new(cancel.clone()), cancel)
}

/// Started, iPod read, server connected, nothing pending.
pub(super) fn ready(tracks: u64, new: u64) -> (State, Arc<AtomicBool>) {
    let (mut s, cancel) = new_state();
    assert!(matches!(
        s.start()[..],
        [Command::OpenIpod, Command::Connect]
    ));
    s.handle_event(ipod_event((0..tracks).map(ipod_track).collect()));
    s.handle_event(Event::Connected { server_tracks: 100 });
    s.handle_event(plan(new, vec![ipod_track(1)]));
    assert!(!s.busy());
    (s, cancel)
}

/// A clock for keys and clicks: each call is a good while after the one before, so that
/// nothing is taken for a double press.
pub(super) fn later() -> Instant {
    thread_local!(static STEPS: Cell<u64> = const { Cell::new(0) });
    let n = STEPS.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    Instant::now() + Duration::from_secs(10 * n)
}

pub(super) fn press(s: &mut State, code: KeyCode) -> Vec<Command> {
    s.handle_key_at(KeyEvent::new(code, KeyModifiers::NONE), later())
}

pub(super) fn typed(s: &mut State, text: &str) -> Vec<Command> {
    text.chars()
        .flat_map(|c| press(s, KeyCode::Char(c)))
        .collect()
}

fn ctrl_c(s: &mut State) -> Vec<Command> {
    s.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
}

pub(super) fn screen_at(s: &mut State, w: u16, h: u16, now: Instant) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| s.draw_at(f, now)).unwrap();
    let buffer = t.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        let mut skip = 0;
        for x in 0..w {
            let symbol = buffer[(x, y)].symbol();
            // The cells after a wide character are not part of the text.
            if skip > 0 {
                skip -= 1;
                continue;
            }
            skip = text::width(symbol).saturating_sub(1);
            out.push_str(symbol);
        }
        out.push('\n');
    }
    out
}

pub(super) fn screen(s: &mut State, w: u16, h: u16) -> String {
    screen_at(s, w, h, Instant::now())
}

fn progress(done: usize, bytes_done: u64) -> Event {
    Event::Progress(Progress {
        covers_done: 0,
        covers_total: 0,
        stage: Stage::Downloading,
        track: "椎名林檎 - 丸ノ内サディスティック".into(),
        done,
        total: 50,
        bytes_done,
        bytes_total: 1_500_000_000,
    })
}

pub(super) fn start_sync(s: &mut State) {
    s.view = View::Sync;
    assert!(matches!(press(s, KeyCode::Char('s'))[..], [Command::Sync(Scope::Everything)]));
}

/// Every state the Sync view can be in, by name.
fn every_state() -> Vec<(&'static str, State)> {
    let mut all = Vec::new();
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::Status("Opening tunnel to demo".into()));
    all.push(("connecting", s));
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::Error("no iPod found: is it plugged in?".into()));
    s.handle_event(Event::Connected { server_tracks: 5 });
    all.push(("no ipod", s));
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(ipod_event(vec![ipod_track(1)]));
    s.handle_event(Event::Error("cannot reach the music server".into()));
    all.push(("no server", s));
    let (mut s, _) = ready(40, 12);
    s.handle_event(Event::Plan {
        to_add: (0..12).map(server_track).collect(),
        damaged: 3,
        matched: 2_800,
        missing_covers: 2_666,
        only_on_ipod: vec![ipod_track(1)],
    });
    all.push(("ready", s));
    all.push(("in sync", ready(40, 0).0));
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    all.push(("starting", s));
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    s.handle_event(progress(3, 90_000_000));
    all.push(("copying", s));
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    s.handle_event(covers(12, 2_666));
    all.push(("covers", s));
    let (mut s, _) = ready(5, 5);
    start_sync(&mut s);
    s.handle_event(music_done(Report {
        added: 124,
        replaced: 7,
        covers: 2_666,
        ..Default::default()
    }));
    all.push(("done", s));
    let (mut s, _) = ready(5, 5);
    press(&mut s, KeyCode::Char('e'));
    press(&mut s, KeyCode::Char('y'));
    s.handle_event(Event::Ejected);
    all.push(("ejected", s));
    let (mut s, _) = ready(5, 5);
    s.disconnected();
    all.push(("stopped", s));
    all
}

pub(super) fn covers(done: usize, total: usize) -> Event {
    Event::Progress(Progress {
        stage: Stage::Covers,
        track: "Marta Lind - Harbour".into(),
        done: 0,
        total: 0,
        covers_done: done,
        covers_total: total,
        bytes_done: 0,
        bytes_total: 0,
    })
}

pub(super) fn click(s: &mut State, column: u16, row: u16) -> Vec<Command> {
    let event = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    s.handle_mouse_at(event, later())
}

/// Click in the middle of the first place where `what` is drawn.
pub(super) fn click_on(s: &mut State, what: &str) -> Vec<Command> {
    let out = screen(s, 100, 30);
    let (row, line) = out
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains(what))
        .unwrap_or_else(|| panic!("{what} not on screen:\n{out}"));
    let column = text::width(&line[..line.find(what).unwrap()]) + text::width(what) / 2;
    click(s, column as u16, row as u16)
}

#[test]
fn every_view_renders_at_every_size() {
    for (w, h) in SIZES {
        let (mut s, _) = ready(500, 50);
        let out = screen(&mut s, w, h);
        for want in [
            "Demo",
            "50 songs are ready to copy (1.5 GB, about 10 min)",
            "Press Enter to start",
            "New songs, by album",
            " Enter  Start",
        ] {
            let want = if want == "Demo" { "used" } else { want };
            assert!(out.contains(want), "{want} missing at {w}x{h}\n{out}");
        }
        press(&mut s, KeyCode::Char('2'));
        let out = screen(&mut s, w, h);
        assert!(
            out.contains("500 of 500 songs")
                && out.contains("Song 00000")
                && out.contains("3:20")
                && out.contains("Jo's iPod"),
            "{out}"
        );
        press(&mut s, KeyCode::Char('3'));
        assert!(screen(&mut s, w, h).contains("Connected to the server"));
        press(&mut s, KeyCode::Char('?'));
        let out = screen(&mut s, w, h);
        assert!(out.contains("Copying never removes songs"), "{out}");
        press(&mut s, KeyCode::Char('x'));
        assert!(!s.help);

        start_sync(&mut s);
        s.handle_event(progress(3, 90_000_000));
        let out = screen(&mut s, w, h);
        assert!(
            out.contains("3 of 50 songs")
                && out.contains("Do not unplug")
                && out.contains("6%")
                && out.contains("90 MB of 1.5 GB"),
            "{w}x{h}\n{out}"
        );
        s.handle_event(music_done(Report {
            added: 48,
            failed: vec![
                ("A - B".into(), "conversion failed".into()),
                ("C - D".into(), "download: gone".into()),
            ],
            ..Default::default()
        }));
        let out = screen(&mut s, w, h);
        for want in [
            "Done, but 2 songs did not make it.",
            "48 new songs added",
            "A - B",
            "conversion failed",
            "C - D",
            "could not be downloaded",
        ] {
            assert!(out.contains(want), "{want} missing at {w}x{h}\n{out}");
        }
        press(&mut s, KeyCode::Enter);
        assert!(s.summary.is_none());
    }
}

/// Text that every state must show whatever the size.
#[test]
fn every_state_speaks_at_every_size() {
    for (name, mut s) in every_state() {
        let want: &[&str] = match name {
            "connecting" => &["Getting ready", "Opening tunnel to demo"],
            "no ipod" => &["No iPod found.", "Plug it into this computer", "press r"],
            "no server" => &[
                "server can't be reached",
                "press r",
                "cannot reach the music server",
            ],
            "ready" => &[
                "12 songs are ready to copy",
                "· 3 damaged songs will be replaced",
                "· 2,666 songs will get their cover back",
                "Press Enter to start",
            ],
            "in sync" => &["Your iPod is up to date.", "Press Enter to eject"],
            "starting" => &["Starting", "Do not unplug"],
            "copying" => &["Copying your music", "3 of 50 songs", "Do not unplug"],
            "covers" => &["Adding covers", "12 of 2,666 covers added", "Do not unplug"],
            "done" => &[
                "All done.",
                "117 new songs added",
                "7 damaged songs replaced",
                "2,666 covers added",
                "Press e to eject",
            ],
            "ejected" => &["safe to unplug"],
            "stopped" => &["Something went wrong", "Press q to quit"],
            other => panic!("{other}"),
        };
        for (w, h) in SIZES {
            let out = screen(&mut s, w, h);
            // Long sentences wrap; compare the words only, beside the player or not.
            let flat: String = out
                .lines()
                .map(|l| l.rsplit('│').find(|p| !p.trim().is_empty()).unwrap_or(""))
                .collect::<Vec<_>>()
                .join(" ");
            let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
            for want in want {
                // On a small screen the counts share one line.
                // The counts may share a line on a small screen.
                let short = want.replace("Press e to eject", "eject");
                assert!(
                    flat.contains(&short) || out.contains(&short),
                    "{name}: {short} missing at {w}x{h}\n{out}"
                );
            }
            assert!(
                out.contains("q  Quit") || name == "stopped",
                "{name}\n{out}"
            );
        }
    }
}

#[test]
fn problems_are_named_for_what_they_are() {
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::Error(
        "the iPod is mounted read-only: eject it, plug it in again and retry".into(),
    ));
    s.handle_event(Event::Connected { server_tracks: 5 });
    let out = screen(&mut s, 80, 24);
    assert!(
        out.contains("The iPod can't be used yet.") && out.contains("read-only"),
        "{out}"
    );
    assert!(!out.contains("No iPod found."), "{out}");

    let (mut s, _) = new_state();
    s.start();
    s.handle_event(ipod_event(vec![]));
    s.handle_event(Event::Error(
        "WARNING: the SSH host key of box has CHANGED or is revoked. Stop, and find out why \
         before connecting again: someone may be impersonating the server. `ssh box` shows \
         the details."
            .into(),
    ));
    for (w, h) in SIZES {
        let out = screen(&mut s, w, h);
        assert!(
            out.contains("identity could not be confirmed")
                && out.contains("CHANGED")
                && out.contains("details."),
            "{w}x{h}\n{out}"
        );
        assert!(!out.contains("switched on"), "{out}");
    }
}

#[test]
fn a_sync_that_gave_up_says_why_and_what_to_do() {
    let report = |why: &str| {
        music_done(Report {
            added: 3,
            failed: vec![
                ("A - B".into(), "copy: no room".into()),
                ("C - D".into(), "copy: no room".into()),
                ("Sync stopped early".into(), why.into()),
            ],
            ..Default::default()
        })
    };
    for (why, headline, next) in [
        (
            "the iPod is full; 9 tracks were not attempted",
            "The iPod is full.",
            "make room",
        ),
        (
            "the iPod is gone or read-only; 9 tracks were not attempted",
            "stopped answering",
            "look again",
        ),
        (
            "5 downloads in a row failed; 9 tracks were not attempted",
            "stopped before it was finished",
            "try again",
        ),
    ] {
        for (w, h) in SIZES {
            let (mut s, _) = ready(5, 5);
            start_sync(&mut s);
            s.handle_event(report(why));
            let out = screen(&mut s, w, h);
            // The reason is listed first, so it is never cut off.
            assert!(
                out.contains(headline)
                    && out.contains(next)
                    && out.contains("The sync stopped early"),
                "{w}x{h}\n{out}"
            );
            assert!(out.contains("1. A - B"), "{out}");
        }
    }
}

#[test]
fn space_warning_asks_first() {
    let (mut s, _) = ready(10, 1000);
    let out = screen(&mut s, 60, 16);
    assert!(
        out.contains("30.0 GB to copy, but only") && out.contains("more than fits"),
        "{out}"
    );
    for key in [KeyCode::Enter, KeyCode::Char('s')] {
        assert!(press(&mut s, key).is_empty());
        assert_eq!(s.confirm.as_ref().unwrap().question, Question::Sync(Scope::Everything));
        assert!(!s.confirm.as_ref().unwrap().yes);
        assert!(screen(&mut s, 60, 16).contains("Not all of them will fit"));
        press(&mut s, KeyCode::Esc);
    }
    press(&mut s, KeyCode::Char('s'));
    assert!(matches!(
        press(&mut s, KeyCode::Char('y'))[..],
        [Command::Sync(Scope::Everything)]
    ));
}

#[test]
fn enter_does_the_suggested_step() {
    // Ready: starts at once, without a question.
    let (mut s, cancel) = ready(5, 5);
    cancel.store(true, Ordering::SeqCst);
    assert!(matches!(press(&mut s, KeyCode::Enter)[..], [Command::Sync(Scope::Everything)]));
    assert!(!cancel.load(Ordering::SeqCst) && s.confirm.is_none());
    assert!(press(&mut s, KeyCode::Enter).is_empty(), "already running");

    // Only covers to add is work too.
    let (mut s, _) = ready(5, 0);
    s.handle_event(Event::Plan {
        to_add: vec![],
        damaged: 0,
        matched: 5,
        missing_covers: 1,
        only_on_ipod: vec![],
    });
    assert!(screen(&mut s, 80, 24).contains("1 song is ready to get its cover back"));
    assert!(matches!(press(&mut s, KeyCode::Enter)[..], [Command::Sync(Scope::Everything)]));

    // In sync: asks about ejecting, and a second Enter says no.
    let (mut s, _) = ready(5, 0);
    assert!(press(&mut s, KeyCode::Enter).is_empty());
    assert_eq!(s.confirm.as_ref().unwrap().question, Question::Eject);
    assert!(press(&mut s, KeyCode::Enter).is_empty() && s.confirm.is_none() && !s.busy());

    // Something missing: looks again.
    for (_, mut s) in every_state()
        .into_iter()
        .filter(|x| x.0 == "no ipod" || x.0 == "no server")
    {
        assert!(matches!(
            press(&mut s, KeyCode::Enter)[..],
            [Command::OpenIpod, Command::Connect]
        ));
    }

    // While connecting there is nothing to do.
    let (mut s, _) = new_state();
    s.start();
    assert!(press(&mut s, KeyCode::Enter).is_empty() && s.confirm.is_none());

    // On another view Enter never starts anything.
    let (mut s, _) = ready(5, 5);
    for view in ['2', '3'] {
        press(&mut s, KeyCode::Char(view));
        assert!(press(&mut s, KeyCode::Enter).is_empty() && !s.busy());
    }
}

#[test]
fn a_double_enter_or_key_repeat_does_nothing_more() {
    let enter =
        |s: &mut State, at| s.handle_key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), at);
    let ms = Duration::from_millis;
    let report = || {
        music_done(Report {
            failed: vec![("A - B".into(), "gone".into())],
            ..Default::default()
        })
    };

    let (mut s, _) = ready(5, 5);
    let t = later();
    assert_eq!(enter(&mut s, t).len(), 1);
    // The sync ends at once, while Enter is still held down.
    s.handle_event_at(report(), t + ms(100));
    for i in 0..100 {
        assert!(enter(&mut s, t + ms(500 + 30 * i)).is_empty());
    }
    assert!(s.summary.is_some() && !s.busy() && s.confirm.is_none());

    // An Enter just as the result appears is ignored too.
    let t = later();
    s.handle_event_at(report(), t);
    enter(&mut s, t + ms(50));
    assert!(s.summary.is_some());
    // Later it closes the result, and the next quick one starts nothing.
    let t = t + ENTER_GAP * 2;
    assert!(enter(&mut s, t).is_empty() && s.summary.is_none());
    assert!(enter(&mut s, t + ms(120)).is_empty() && !s.busy());
    assert_eq!(enter(&mut s, t + ms(120) + ENTER_GAP).len(), 1);

    // Held on the eject question, it neither answers nor reopens it.
    let (mut s, _) = ready(5, 0);
    let t = later();
    enter(&mut s, t);
    for i in 0..20 {
        assert!(enter(&mut s, t + ms(500 + 30 * i)).is_empty());
        assert!(s.confirm.is_some());
    }
}

#[test]
fn albums_open_and_close() {
    let song = |n: u32, artist: &str, album: &str| ServerTrack {
        id: n.to_string(),
        title: format!("Track {n}"),
        artist: artist.into(),
        album: album.into(),
        track_no: Some(n),
        size_bytes: 42_000_000,
        ..Default::default()
    };
    let plan = || Event::Plan {
        to_add: (1..=12)
            .rev()
            .map(|n| match n {
                1..=10 => song(n, "Marta Lind", "Small Hours"),
                _ => song(n, "Aunt Margo", "Postcards"),
            })
            .collect(),
        damaged: 0,
        matched: 0,
        missing_covers: 0,
        only_on_ipod: vec![],
    };
    let (mut s, _) = ready(0, 0);
    s.handle_event(plan());
    let out = screen(&mut s, 80, 24);
    assert!(
        out.contains("▸ Aunt Margo: Postcards") && out.contains("▸ Marta Lind: Small Hours"),
        "{out}"
    );
    assert!(
        out.contains("10 songs   420 MB") && !out.contains("Track 1"),
        "{out}"
    );
    assert!(!s.list_focus);

    // Down takes the keyboard to the list; Enter then opens instead of starting.
    press(&mut s, KeyCode::Down);
    assert!(s.list_focus);
    press(&mut s, KeyCode::Down);
    assert!(press(&mut s, KeyCode::Enter).is_empty() && !s.busy());
    let out = screen(&mut s, 120, 35);
    assert!(out.contains("▾ Marta Lind: Small Hours"), "{out}");
    let at = |n: &str| out.find(n).unwrap();
    assert!(
        at("Track 1 ") < at("Track 2 ") && at("Track 2 ") < at("Track 10"),
        "track order"
    );
    // Left on a song closes its album and selects it.
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Left);
    assert_eq!(s.new_scroll.selected, 1);
    assert_eq!(
        s.plan.as_ref().unwrap().lines,
        [ListRow::Album(0), ListRow::Album(1)]
    );
    // Right opens, and comparing again keeps it open.
    press(&mut s, KeyCode::Right);
    s.handle_event(plan());
    assert_eq!(s.plan.as_ref().unwrap().lines.len(), 12);
    // Esc, or Up from the first line, gives the keyboard back to the start button.
    press(&mut s, KeyCode::Esc);
    assert!(!s.list_focus);
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Home);
    press(&mut s, KeyCode::Up);
    assert!(!s.list_focus);
    assert!(matches!(press(&mut s, KeyCode::Enter)[..], [Command::Sync(Scope::Everything)]));
}

#[test]
fn covers_and_count_progress() {
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    let t = Instant::now();
    let sec = Duration::from_secs;
    s.handle_event_at(progress(50, 1_500_000_000), t);
    // The covers come after the songs and are measured by number.
    s.handle_event_at(covers(0, 2_000), t + sec(1));
    assert!(s.rate(t + sec(1)).is_none(), "the song speed is forgotten");
    s.handle_event_at(covers(500, 2_000), t + sec(11));
    let (speed, left) = s.rate(t + sec(11)).unwrap();
    assert_eq!((speed as u64, left.as_secs()), (50, 30));
    let out = screen_at(&mut s, 80, 24, t + sec(11));
    for want in ["500 of 2,000 covers added", "25%", "About 30 s left"] {
        assert!(out.contains(want), "{want}\n{out}");
    }
    // The last save belongs to the covers.
    s.handle_event(Event::Progress(Progress {
        stage: Stage::Saving,
        track: String::new(),
        done: 50,
        total: 50,
        covers_done: 2_000,
        covers_total: 2_000,
        bytes_done: 1_500_000_000,
        bytes_total: 1_500_000_000,
    }));
    let out = screen(&mut s, 80, 24);
    assert!(
        out.contains("2,000 of 2,000 covers added") && out.contains("100%"),
        "{out}"
    );
    assert!(out.contains("The songs are done."), "{out}");

    // Without sizes the songs are counted.
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    s.handle_event(Event::Progress(Progress {
        stage: Stage::Copying,
        track: "A - B".into(),
        done: 25,
        total: 50,
        covers_done: 0,
        covers_total: 9,
        bytes_done: 0,
        bytes_total: 0,
    }));
    let out = screen(&mut s, 80, 24);
    assert!(
        out.contains("50%") && out.contains("25 of 50 songs") && out.contains("9 covers to add"),
        "{out}"
    );
}

#[test]
fn finished_songs_are_listed() {
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    let step = |s: &mut State, stage, track: &str, done| {
        s.handle_event(Event::Progress(Progress {
            stage,
            track: track.into(),
            done,
            total: 3,
            covers_done: 0,
            covers_total: 0,
            bytes_done: 0,
            bytes_total: 0,
        }))
    };
    // As the sync reports it: the count moves on with the name of the finished song.
    step(&mut s, Stage::Downloading, "A - One", 0);
    step(&mut s, Stage::Copying, "A - One", 0);
    step(&mut s, Stage::Copying, "A - One", 1);
    // This one never got as far as the copy, so it is not claimed.
    step(&mut s, Stage::Downloading, "B - Broken", 1);
    step(&mut s, Stage::Copying, "B - Broken", 2);
    step(&mut s, Stage::Downloading, "C - Three", 2);
    step(&mut s, Stage::Copying, "C - Three", 2);
    step(&mut s, Stage::Saving, "", 2);
    step(&mut s, Stage::Copying, "C - Three", 3);
    assert_eq!(
        s.recent,
        ["A - One"],
        "a save in between loses the name, never invents one"
    );
    let out = screen(&mut s, 100, 30);
    assert!(
        out.contains("Songs just finished") && out.contains("· A - One"),
        "{out}"
    );
    s.handle_event(music_done(Report::default()));
    assert!(s.recent.is_empty());
}

#[test]
fn mouse_hit_areas() {
    let (mut s, _) = ready(20, 5);
    // Tabs.
    click_on(&mut s, "2 iPod");
    assert_eq!(s.view, View::Ipod);
    // A second click on a song marks it, the box marks at once.
    click_on(&mut s, "Song 00003");
    assert!(s.marks.is_empty() && s.ipod_scroll.selected == 3);
    click_on(&mut s, "Song 00003");
    assert!(s.marks.contains(&3));
    let out = screen(&mut s, 100, 30);
    let row = out.lines().position(|l| l.contains("Song 00005")).unwrap() as u16;
    click(&mut s, 5, row);
    assert!(s.marks.contains(&5), "{:?}", s.marks);
    // The key buttons.
    assert!(click_on(&mut s, "Remove").is_empty());
    assert!(s.confirm.is_some());
    // Only the two answers can be clicked while the question is open.
    let out = screen(&mut s, 100, 30);
    let row = out.lines().position(|l| l.contains("> No <")).unwrap() as u16;
    click(&mut s, 2, 0);
    assert!(s.view == View::Ipod && s.confirm.is_some());
    let yes = out.lines().nth(row as usize).unwrap();
    let column = text::width(&yes[..yes.find("Yes").unwrap()]) as u16;
    assert!(matches!(&click(&mut s, column + 1, row)[..], [Command::Remove(d)] if d.len() == 2));
    s.handle_event(Event::Removed(2));

    // The wheel.
    let wheel = |s: &mut State, kind| {
        s.handle_mouse_at(
            MouseEvent {
                kind,
                column: 10,
                row: 10,
                modifiers: KeyModifiers::NONE,
            },
            later(),
        )
    };
    let before = s.ipod_scroll.selected;
    wheel(&mut s, MouseEventKind::ScrollDown);
    assert_eq!(s.ipod_scroll.selected, before + 3);
    wheel(&mut s, MouseEventKind::ScrollUp);
    assert_eq!(s.ipod_scroll.selected, before);

    // The start button, once; a double click does not start twice.
    click_on(&mut s, "1 Sync");
    assert!(matches!(
        click_on(&mut s, "Press Enter to start")[..],
        [Command::Sync(Scope::Everything)]
    ));
    screen(&mut s, 100, 30);
    assert!(click(&mut s, 30, 5).is_empty());

    // A click right after the question opened was meant for what was under it.
    let (mut s, _) = ready(5, 0);
    screen(&mut s, 100, 30);
    let at = later();
    s.handle_key_at(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), at);
    let out = screen(&mut s, 100, 30);
    let row = out.lines().position(|l| l.contains("> No <")).unwrap();
    let line = out.lines().nth(row).unwrap();
    let column = text::width(&line[..line.find("Yes").unwrap()]) as u16;
    let event = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: row as u16,
        modifiers: KeyModifiers::NONE,
    };
    assert!(s
        .handle_mouse_at(event, at + Duration::from_millis(100))
        .is_empty());
    assert!(s.confirm.is_some() && !s.busy());

    // Nothing hidden is clickable.
    let (mut s, _) = ready(5, 5);
    screen(&mut s, 100, 30);
    screen(&mut s, 40, 10);
    assert!(click(&mut s, 30, 5).is_empty() && !s.busy());
}

#[test]
fn a_click_opens_an_album() {
    let (mut s, _) = ready(5, 5);
    click_on(&mut s, "Unknown album");
    assert!(s.list_focus && s.plan.as_ref().unwrap().lines.len() == 1);
    click_on(&mut s, "Unknown album");
    assert_eq!(s.plan.as_ref().unwrap().lines.len(), 6);
}

#[test]
fn damaged_and_coverless_songs_are_labelled() {
    let (mut s, _) = new_state();
    s.start();
    let mut tracks: Vec<IpodTrack> = (0..4).map(ipod_track).collect();
    tracks[0].damaged = true;
    tracks[2].has_cover = false;
    s.handle_event(ipod_event(tracks));
    s.handle_event(Event::Connected { server_tracks: 3 });
    s.handle_event(plan(0, vec![ipod_track(1), ipod_track(3)]));
    press(&mut s, KeyCode::Char('2'));
    for (w, h) in SIZES {
        let out = screen(&mut s, w, h);
        for (song, note) in [
            ("00000", "damaged"),
            ("00001", "only iPod"),
            ("00002", "no cover"),
        ] {
            let line = out.lines().find(|l| l.contains(&format!("Song {song}")));
            // Narrow screens cut the title, never the note.
            let line = line.or_else(|| {
                out.lines()
                    .filter(|l| l.contains("[ ]"))
                    .nth(song.parse().unwrap())
            });
            assert!(line.unwrap().contains(note), "{w}x{h}\n{out}");
        }
    }
    // One key marks what the server does not have, among the songs shown.
    press(&mut s, KeyCode::Char('o'));
    assert_eq!(s.marks, [1, 3].into_iter().collect());
    press(&mut s, KeyCode::Char('u'));
    press(&mut s, KeyCode::Char('/'));
    typed(&mut s, "00003");
    press(&mut s, KeyCode::Enter);
    press(&mut s, KeyCode::Char('o'));
    assert_eq!(s.marks, [3].into_iter().collect());
}

#[test]
fn no_color_means_no_color() {
    for (name, mut s) in every_state() {
        s.color = false;
        for extra in [None, Some('2'), Some('3'), Some('?')] {
            if let Some(key) = extra {
                press(&mut s, KeyCode::Char(key));
            }
            let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
            t.draw(|f| s.draw(f)).unwrap();
            assert!(
                t.backend()
                    .buffer()
                    .content
                    .iter()
                    .all(|c| c.fg == Color::Reset && c.bg == Color::Reset),
                "{name} {extra:?}"
            );
        }
    }
}

#[test]
fn only_something_happening_animates() {
    for (name, mut s) in every_state() {
        screen(&mut s, 100, 30);
        let busy = matches!(name, "connecting" | "starting" | "copying" | "covers");
        assert_eq!(s.animating(), busy, "{name}");
        let t = Instant::now();
        let a = screen_at(&mut s, 100, 30, t);
        let b = screen_at(&mut s, 100, 30, t + Duration::from_millis(600));
        assert_eq!(a != b, busy, "{name}\n{a}\n{b}");
    }
}

#[test]
fn numbers_read_well() {
    assert_eq!(text::count(0), "0");
    assert_eq!(text::count(2_666), "2,666");
    assert_eq!(text::count(1_234_567), "1,234,567");
    assert_eq!(text::songs(1), "1 song");
    assert_eq!(text::songs(12_000), "12,000 songs");
    assert_eq!(text::size(999_999_999), "1.0 GB");
    assert_eq!(
        text::estimate(Duration::from_secs(40 * 60 + 5)),
        "about 40 min"
    );
    assert_eq!(text::estimate(Duration::from_secs(2 * 3600)), "about 2 h");
    assert_eq!(text::estimate(Duration::from_secs(20)), "about a minute");
    for width in [0, 1, 7, 40] {
        for ratio in [0.0, 0.001, 0.5, 0.999, 1.0, 7.0] {
            assert_eq!(
                text::width(&text::bar(ratio, width)),
                width,
                "{ratio} {width}"
            );
        }
    }
}

#[test]
fn password_is_never_shown_or_kept() {
    let podcasts = |user: Option<&str>| Login::Audiobookshelf {
        user: user.map(String::from),
    };
    let all = [
        Login::Navidrome,
        Login::Ssh,
        podcasts(Some("alice")),
        podcasts(None),
    ];
    for which in all {
        let (mut s, _) = new_state();
        s.start();
        s.handle_event(Event::Error("no iPod".into()));
        s.handle_event(Event::NeedPassword {
            which: which.clone(),
            retry: true,
        });
        // Letters that are commands elsewhere, and spaces, all go into the password.
        assert!(typed(&mut s, "Zq s3 rÿ界").is_empty());
        assert!(!s.should_quit() && s.confirm.is_none());
        for (w, h) in SIZES {
            let out = screen(&mut s, w, h);
            assert!(
                !out.contains("Zq") && !out.contains('ÿ') && !out.contains('界'),
                "{out}"
            );
            assert_eq!(out.matches('•').count(), 9);
            assert!(
                out.contains("refused, try again") && out.contains("[ ] Remember"),
                "{out}"
            );
            assert_eq!(
                out.contains("An SSH key is safer than a stored password."),
                which == Login::Ssh
            );
        }
        press(&mut s, KeyCode::Tab);
        press(&mut s, KeyCode::Char(' '));
        assert!(screen(&mut s, 60, 16).contains("[x] Remember"));
        match &press(&mut s, KeyCode::Enter)[..] {
            [Command::Password {
                which: got,
                value,
                remember: true,
            }] => {
                assert_eq!((got, value.as_str()), (&which, "Zq s3 rÿ界"));
            }
            _ => panic!("expected a password command"),
        }
        assert!(s.prompt.is_none() && s.busy());
        assert!(!s.log.iter().any(|l| l.text.contains("Zq")));
    }
}

#[test]
fn password_dismiss_allows_retry_and_length_is_bounded() {
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::Error("no iPod".into()));
    s.handle_event(Event::NeedPassword {
        which: Login::Navidrome,
        retry: false,
    });
    for _ in 0..MAX_PASSWORD + 10 {
        press(&mut s, KeyCode::Char('a'));
    }
    let prompt = s.prompt.as_ref().unwrap();
    assert!(!prompt.remember);
    assert_eq!(
        (prompt.value.len(), prompt.value.capacity()),
        (MAX_PASSWORD, MAX_PASSWORD)
    );
    assert!(press(&mut s, KeyCode::Esc).is_empty());
    assert!(!s.busy() && s.message.as_ref().unwrap().1.contains("Press r"));
    assert!(matches!(
        press(&mut s, KeyCode::Char('r'))[..],
        [Command::OpenIpod, Command::Connect]
    ));
}

#[test]
fn confirmations_default_to_no() {
    let (mut s, _) = ready(20, 5);
    for (view, key) in [('1', 'e'), ('2', 'd')] {
        press(&mut s, KeyCode::Char(view));
        assert!(press(&mut s, KeyCode::Char(key)).is_empty());
        assert!(!s.confirm.as_ref().unwrap().yes);
        assert!(screen(&mut s, 60, 16).contains("> No <"));
        assert!(
            press(&mut s, KeyCode::Enter).is_empty(),
            "Enter must mean No"
        );
        assert!(s.confirm.is_none() && !s.busy());
    }
    press(&mut s, KeyCode::Char('d'));
    assert!(screen(&mut s, 60, 16).contains("Remove 1 song from the iPod? This cannot be undone."));
    press(&mut s, KeyCode::Right);
    assert!(matches!(&press(&mut s, KeyCode::Enter)[..], [Command::Remove(d)] if d[..] == [0]));
    s.handle_event(Event::Removed(1));
    assert!(!s.busy());
    press(&mut s, KeyCode::Char('e'));
    assert!(matches!(
        press(&mut s, KeyCode::Char('y'))[..],
        [Command::Eject]
    ));
    s.handle_event(Event::Ejected);
    assert!(s.ipod.is_none() && s.plan.is_none() && s.rows.is_empty() && !s.busy());
    press(&mut s, KeyCode::Char('1'));
    assert!(screen(&mut s, 60, 16).contains("safe to unplug"));
    assert!(
        press(&mut s, KeyCode::Enter).is_empty(),
        "nothing is suggested after ejecting"
    );
}

#[test]
fn nothing_is_started_while_busy() {
    let (mut s, _) = new_state();
    s.start();
    for key in ['r', 'e', 's', 'y'] {
        assert!(press(&mut s, KeyCode::Char(key)).is_empty(), "{key}");
        assert!(s.confirm.is_none());
    }
    assert!(press(&mut s, KeyCode::Enter).is_empty());
    s.handle_event(ipod_event(vec![ipod_track(1)]));
    press(&mut s, KeyCode::Char('2'));
    // Connect is still running.
    assert!(press(&mut s, KeyCode::Char('d')).is_empty() && s.confirm.is_none());
    s.handle_event(Event::Connected { server_tracks: 1 });
    press(&mut s, KeyCode::Char('d'));
    assert!(s.confirm.is_some());

    let (mut s, _) = ready(5, 5);
    start_sync(&mut s);
    for view in ['1', '2'] {
        press(&mut s, KeyCode::Char(view));
        for key in ['r', 'e', 's', 'd', 'y'] {
            assert!(press(&mut s, KeyCode::Char(key)).is_empty());
            assert!(s.confirm.is_none());
        }
        assert!(press(&mut s, KeyCode::Enter).is_empty());
        let out = screen(&mut s, 100, 30);
        for button in [
            " e  Eject",
            " r  Check again",
            " d  Remove",
            " Enter  Start",
        ] {
            assert!(!out.contains(button), "{button}\n{out}");
        }
    }
}

#[test]
fn only_presses_count() {
    let (mut s, _) = ready(5, 5);
    for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
        s.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            kind,
        ));
        assert!(!s.should_quit());
    }
}

#[test]
fn cancel_and_reset() {
    let (mut s, cancel) = ready(5, 5);
    cancel.store(true, Ordering::SeqCst);
    start_sync(&mut s);
    assert!(!cancel.load(Ordering::SeqCst), "reset before a sync");
    s.handle_event(progress(1, 1));
    press(&mut s, KeyCode::Esc);
    assert!(cancel.load(Ordering::SeqCst));
    assert!(screen(&mut s, 60, 16).contains("finishing the current step"));
    s.handle_event(music_done(Report {
        added: 1,
        cancelled: true,
        ..Default::default()
    }));
    assert!(!s.busy() && !s.cancelling);
    assert!(screen(&mut s, 60, 16).contains("Stopped. What was already copied stays"));
}

#[test]
fn quitting() {
    let (mut s, _) = ready(5, 5);
    press(&mut s, KeyCode::Char('q'));
    assert!(s.should_quit());

    // During a sync: ask, cancel, wait for the report.
    let (mut s, cancel) = ready(5, 5);
    start_sync(&mut s);
    press(&mut s, KeyCode::Char('q'));
    assert_eq!(s.confirm.as_ref().unwrap().question, Question::Quit);
    press(&mut s, KeyCode::Enter);
    assert!(!cancel.load(Ordering::SeqCst) && !s.quitting);
    ctrl_c(&mut s);
    press(&mut s, KeyCode::Char('y'));
    assert!(cancel.load(Ordering::SeqCst) && !s.should_quit());
    s.handle_event(progress(2, 2));
    assert!(!s.should_quit());
    s.handle_event(music_done(Report {
        cancelled: true,
        ..Default::default()
    }));
    assert!(s.should_quit());

    // A removal is finished first, without a question.
    let (mut s, _) = ready(5, 5);
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char('d'));
    press(&mut s, KeyCode::Char('y'));
    press(&mut s, KeyCode::Char('q'));
    assert!(!s.should_quit());
    s.handle_event(Event::Removed(1));
    assert!(s.should_quit());

    // A connection attempt is not worth waiting for.
    let (mut s, _) = new_state();
    s.start();
    press(&mut s, KeyCode::Char('q'));
    assert!(s.should_quit());
}

#[test]
fn errors_and_a_dead_worker() {
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::Error("no iPod found".into()));
    s.handle_event(Event::Error("no route".into()));
    assert!(!s.busy() && s.server == Server::Failed && s.home() == Home::NoIpod);
    let out = screen(&mut s, 60, 16);
    assert!(
        out.contains("No iPod found.") && out.contains("no route"),
        "{out}"
    );
    press(&mut s, KeyCode::Char('2'));
    assert!(screen(&mut s, 60, 16).contains("Error: no route"));

    let (mut s, _) = ready(5, 5);
    start_sync(&mut s);
    s.disconnected();
    s.disconnected();
    assert!(screen(&mut s, 60, 16).contains("wheelsync ran into a problem"));
    assert!(press(&mut s, KeyCode::Char('r')).is_empty());
    press(&mut s, KeyCode::Char('q'));
    assert!(s.should_quit());
}

#[test]
fn filter_and_marks() {
    let (mut s, _) = ready(300, 5);
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char(' '));
    assert_eq!(s.marks.len(), 1);
    press(&mut s, KeyCode::Char('/'));
    // Command letters and digits are text here.
    typed(&mut s, "ARTIST 002");
    // Each word may match anywhere: 100 by that artist, one title, ten on "Album 0002".
    assert_eq!(s.filtered.len(), 111);
    assert!(!s.should_quit() && s.view == View::Ipod);
    press(&mut s, KeyCode::Enter);
    press(&mut s, KeyCode::Char('a'));
    assert_eq!(s.marks.len(), 112);
    press(&mut s, KeyCode::Char('d'));
    let out = screen(&mut s, 60, 16);
    assert!(
        out.contains("Remove 112 songs from the iPod") && out.contains("1 of them hidden"),
        "{out}"
    );
    press(&mut s, KeyCode::Char('n'));
    press(&mut s, KeyCode::Esc);
    assert_eq!((s.filtered.len(), s.marks.len()), (300, 112));
    // The same songs again keeps the marks; a changed list clears them.
    s.handle_event(ipod_event((0..300).map(ipod_track).collect()));
    assert_eq!(s.marks.len(), 112);
    s.handle_event(ipod_event((0..299).map(ipod_track).collect()));
    assert!(s.marks.is_empty());
    press(&mut s, KeyCode::Char('/'));
    typed(&mut s, "zzz");
    assert!(screen(&mut s, 60, 16).contains("Nothing matches \"zzz\""));
    press(&mut s, KeyCode::Enter);
    assert!(press(&mut s, KeyCode::Char('d')).is_empty() && s.confirm.is_none());
}

#[test]
fn only_on_ipod_is_marked() {
    let (mut s, _) = ready(3, 1);
    press(&mut s, KeyCode::Char('2'));
    let out = screen(&mut s, 80, 24);
    let lines: Vec<&str> = out.lines().filter(|l| l.contains("Song 0")).collect();
    assert_eq!(
        lines
            .iter()
            .map(|l| l.contains("only iPod"))
            .collect::<Vec<_>>(),
        [false, true, false]
    );
}

#[test]
fn large_library_scrolls() {
    let (mut s, _) = ready(20_000, 20_000);
    press(&mut s, KeyCode::Char('2'));
    screen(&mut s, 80, 24);
    press(&mut s, KeyCode::End);
    assert!(screen(&mut s, 80, 24).contains("Song 19999"));
    press(&mut s, KeyCode::PageUp);
    press(&mut s, KeyCode::Home);
    assert!(screen(&mut s, 80, 24).contains("Song 00000"));
    let start = Instant::now();
    for _ in 0..100 {
        press(&mut s, KeyCode::PageDown);
        screen(&mut s, 80, 24);
    }
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    // The same for the list of new songs, every album open.
    press(&mut s, KeyCode::Char('1'));
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Right);
    screen(&mut s, 80, 24);
    assert_eq!(s.plan.as_ref().unwrap().lines.len(), 20_001);
    let start = Instant::now();
    for _ in 0..100 {
        press(&mut s, KeyCode::PageDown);
        screen(&mut s, 80, 24);
    }
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn too_small() {
    let (mut s, _) = ready(5, 5);
    for (w, h) in [(59, 16), (60, 15), (20, 5), (1, 1), (0, 0)] {
        let out = screen(&mut s, w, h);
        if w >= 20 {
            assert!(out.contains("too small"), "{out}");
        }
    }
    // Invisible screens cannot be operated.
    assert!(press(&mut s, KeyCode::Char('e')).is_empty() && s.confirm.is_none());
    screen(&mut s, 80, 24);
    start_sync(&mut s);
    screen(&mut s, 40, 10);
    press(&mut s, KeyCode::Char('q'));
    assert!(screen(&mut s, 40, 10).contains("quit? y/n"));
    press(&mut s, KeyCode::Char('y'));
    assert!(s.quitting);
}

#[test]
fn empty_library() {
    let (mut s, _) = ready(0, 0);
    for (w, h) in SIZES {
        press(&mut s, KeyCode::Char('1'));
        assert!(screen(&mut s, w, h).contains("Nothing new"));
        assert!(press(&mut s, KeyCode::Char('s')).is_empty());
        assert!(s.confirm.is_none());
        press(&mut s, KeyCode::Char('2'));
        assert!(screen(&mut s, w, h).contains("No songs on this iPod yet."));
        for key in [
            KeyCode::Down,
            KeyCode::End,
            KeyCode::PageDown,
            KeyCode::Char(' '),
            KeyCode::Char('a'),
            KeyCode::Char('d'),
        ] {
            assert!(press(&mut s, key).is_empty());
        }
        screen(&mut s, w, h);
    }
}

#[test]
fn hostile_text_is_stripped() {
    let evil = "a\u{1b}[2J\u{1b}]0;x\u{7}b\u{9b}31m\r\n\u{202e}c";
    assert_eq!(text::clean(evil), "a[2J]0;xb31m c");
    let (mut s, _) = new_state();
    s.start();
    let track = IpodTrack {
        dbid: 1,
        title: evil.into(),
        artist: evil.into(),
        album: evil.into(),
        ..Default::default()
    };
    s.handle_event(Event::Ipod {
        name: evil.into(),
        model: evil.into(),
        space: Space::default(),
        tracks: vec![track],
        books: Vec::new(),
    });
    s.handle_event(Event::Connected { server_tracks: 1 });
    let song = ServerTrack {
        title: evil.into(),
        artist: evil.into(),
        album: evil.into(),
        album_artist: Some(evil.into()),
        ..Default::default()
    };
    s.handle_event(Event::Plan {
        damaged: 0,
        missing_covers: 0,
        to_add: vec![song],
        matched: 0,
        only_on_ipod: vec![],
    });
    s.handle_event(Event::Status(evil.into()));
    let check = |s: &mut State| {
        let out = screen(s, 80, 24);
        assert!(
            !out.chars()
                .any(|c| c != '\n' && (c.is_control() || c == '\u{202e}')),
            "{out:?}"
        );
    };
    for view in ['1', '2', '3'] {
        press(&mut s, KeyCode::Char(view));
        check(&mut s);
    }
    press(&mut s, KeyCode::Char('1'));
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Right);
    check(&mut s);
    start_sync(&mut s);
    s.handle_event(Event::Progress(Progress {
        covers_done: 0,
        covers_total: 0,
        stage: Stage::Copying,
        track: evil.into(),
        done: 0,
        total: 1,
        bytes_done: 0,
        bytes_total: 0,
    }));
    check(&mut s);
    s.handle_event(Event::Progress(Progress {
        covers_done: 0,
        covers_total: 1,
        stage: Stage::Copying,
        track: evil.into(),
        done: 1,
        total: 1,
        bytes_done: 0,
        bytes_total: 0,
    }));
    check(&mut s);
    s.handle_event(music_done(Report {
        failed: vec![(evil.into(), evil.into())],
        ..Default::default()
    }));
    check(&mut s);
    s.handle_event(Event::Error(evil.into()));
    check(&mut s);
    assert!(s.log.iter().all(|l| !l.text.chars().any(char::is_control)));
}

#[test]
fn wide_and_long_text_stays_in_its_column() {
    for width in 0..12 {
        for sample in [
            "日本語のとても長い題名",
            "🎵🎶 emoji 👨‍👩‍👧",
            "plain ascii text",
        ] {
            assert_eq!(
                text::width(&text::pad(sample, width)),
                width,
                "{sample} {width}"
            );
            assert!(text::wrap(sample, width)
                .iter()
                .all(|l| text::width(l) <= width.max(2)));
        }
    }
    let (mut s, _) = new_state();
    s.start();
    let wide = IpodTrack {
        dbid: 1,
        title: "長".repeat(300),
        artist: "日本".repeat(50),
        album: "🎵".repeat(50),
        ..Default::default()
    };
    s.handle_event(ipod_event(vec![wide, ipod_track(2)]));
    press(&mut s, KeyCode::Char('2'));
    let out = screen(&mut s, 80, 24);
    // Both rows end with their length in the same column.
    let ends: Vec<usize> = out
        .lines()
        .filter(|l| l.contains("[ ]"))
        .map(|l| text::width(l.trim_end()))
        .collect();
    assert_eq!(ends, [80, 80], "{out}");
}

#[test]
fn speed_only_once_meaningful() {
    let (mut s, _) = ready(5, 50);
    start_sync(&mut s);
    let t = Instant::now();
    let sec = Duration::from_secs;
    s.handle_event_at(progress(0, 0), t);
    s.handle_event_at(progress(1, 10_000_000), t + sec(2));
    assert!(s.rate(t + sec(2)).is_none());
    s.handle_event_at(progress(2, 100_000_000), t + sec(10));
    let (speed, left) = s.rate(t + sec(10)).unwrap();
    assert_eq!((speed as u64, left.as_secs()), (10_000_000, 140));
    assert!(screen_at(&mut s, 60, 16, t + sec(10)).contains("10 MB/s, about 2 min left"));
    assert_eq!(s.last_speed.map(|x| x as u64), Some(10_000_000));
    s.handle_event(music_done(Report::default()));
    assert!(s.rate(t + sec(20)).is_none());
    assert!(!s.running(Op::Sync));
}

/// `SIZE=80x24 cargo test print_screens -- --ignored --nocapture`
#[test]
#[ignore]
fn print_screens() {
    let size = std::env::var("SIZE").unwrap_or_else(|_| "80x24".into());
    let (w, h) = size.split_once('x').unwrap();
    let (w, h): (u16, u16) = (w.parse().unwrap(), h.parse().unwrap());
    let show = |name: &str, s: &mut State, at: Instant| {
        println!("=== {name} {w}x{h}\n{}", screen_at(s, w, h, at));
    };
    let songs = [
        "Paper Boats",
        "Morning Light",
        "Slow River",
        "Amber Station",
        "Winter Letters",
        "Copper Road",
        "Open Window",
        "Little Parade",
        "Distant Signal",
        "Blue Fields",
    ];
    let albums = [
        ("Aunt Margo", "Postcards"),
        ("Café Meridian", "Northbound"),
        ("Juniper & the Fox", "Glass Gardens"),
        ("Low Tide Society", "The Long Way Round"),
        ("Marta Lind", "Small Hours"),
        ("Nils Aker", "Tin Roof Weather"),
        ("The Paper Lanterns", "Harbour Lights"),
        ("白川ゆき", "夜の地図"),
    ];
    let new: Vec<ServerTrack> = (0..124)
        .map(|n| ServerTrack {
            id: n.to_string(),
            artist: albums[n / 16].0.into(),
            album: albums[n / 16].1.into(),
            title: songs[n % 10].into(),
            track_no: Some(n as u32 % 16 + 1),
            size_bytes: 45_000_000,
            ..Default::default()
        })
        .collect();
    let mut tracks: Vec<IpodTrack> = (0..2_800u64)
        .map(|n| IpodTrack {
            dbid: n,
            title: songs[n as usize % 10].into(),
            artist: albums[n as usize / 350].0.into(),
            album: albums[n as usize / 350].1.into(),
            duration_ms: 150_000 + n as u32 * 977 % 200_000,
            has_cover: true,
            ..Default::default()
        })
        .collect();
    tracks[1].damaged = true;
    tracks[3].has_cover = false;
    let only = vec![tracks[0].clone(), tracks[4].clone()];
    let fill = |only: Vec<IpodTrack>| Event::Plan {
        to_add: new.clone(),
        damaged: 7,
        matched: 2_800,
        missing_covers: 2_666,
        only_on_ipod: only,
    };

    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::Status("Opening tunnel to musicbox".into()));
    show("connecting", &mut s, Instant::now());
    s.handle_event(ipod_event(tracks.clone()));
    s.handle_event(Event::Connected {
        server_tracks: 2_931,
    });
    s.handle_event(fill(only));
    show("ready", &mut s, Instant::now());
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Enter);
    show("ready, album open", &mut s, Instant::now());
    press(&mut s, KeyCode::Esc);
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Down);
    press(&mut s, KeyCode::Char(' '));
    show("ipod", &mut s, Instant::now());
    press(&mut s, KeyCode::Char('3'));
    show("history", &mut s, Instant::now());
    press(&mut s, KeyCode::Char('?'));
    show("help", &mut s, Instant::now());
    press(&mut s, KeyCode::Esc);
    press(&mut s, KeyCode::Char('1'));
    start_sync(&mut s);
    let t = Instant::now();
    let send = |s: &mut State, stage, done: usize, covers_done, track: &str, at| {
        s.handle_event_at(
            Event::Progress(Progress {
                stage,
                track: track.into(),
                done,
                total: 124,
                covers_done,
                covers_total: 2_666,
                bytes_done: done as u64 * 45_000_000,
                bytes_total: 124 * 45_000_000,
            }),
            at,
        )
    };
    for i in 0..23 {
        let name = format!("{} - {}", albums[i / 16].0, songs[i % 10]);
        let at = t + Duration::from_secs(i as u64 * 19);
        send(&mut s, Stage::Copying, i, 0, &name, at);
        send(&mut s, Stage::Copying, i + 1, 0, &name, at);
    }
    let at = t + Duration::from_secs(23 * 19);
    send(
        &mut s,
        Stage::Downloading,
        23,
        0,
        "Café Meridian - Amber Station",
        at,
    );
    show("copying", &mut s, at);
    send(&mut s, Stage::Covers, 124, 0, "Marta Lind - Slow River", at);
    let at = at + Duration::from_secs(120);
    send(
        &mut s,
        Stage::Covers,
        124,
        812,
        "Nils Aker - Copper Road",
        at,
    );
    show("covers", &mut s, at);
    s.handle_event(music_done(Report {
        added: 124,
        replaced: 7,
        covers: 2_666,
        ..Default::default()
    }));
    show("done", &mut s, Instant::now());
    s.handle_event(music_done(Report {
        added: 121,
        failed: vec![
            (
                "Marta Lind - Slow River".into(),
                "download: incomplete download: got 12 of 45 bytes".into(),
            ),
            (
                "Nils Aker - Copper Road".into(),
                "convert: ffmpeg could not read the file".into(),
            ),
        ],
        ..Default::default()
    }));
    show("done with failures", &mut s, Instant::now());
    press(&mut s, KeyCode::Enter);
    s.handle_event(Event::Plan {
        to_add: vec![],
        damaged: 0,
        matched: 2_931,
        missing_covers: 0,
        only_on_ipod: vec![],
    });
    show("in sync", &mut s, Instant::now());
    press(&mut s, KeyCode::Char('e'));
    show("eject question", &mut s, Instant::now());
    for (name, mut s) in every_state() {
        if ["no ipod", "no server", "ejected"].contains(&name) {
            show(name, &mut s, Instant::now());
        }
    }
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::NeedPassword {
        which: Login::Ssh,
        retry: true,
    });
    typed(&mut s, "secret");
    show("password", &mut s, Instant::now());
}

#[test]
fn ctrl_c_gets_past_a_password_prompt_during_a_sync() {
    let (mut s, cancel) = ready(5, 5);
    start_sync(&mut s);
    s.handle_event(Event::NeedPassword {
        which: Login::Ssh,
        retry: false,
    });
    ctrl_c(&mut s);
    assert!(s.prompt.is_none() && s.confirm.is_some());
    press(&mut s, KeyCode::Char('y'));
    assert!(cancel.load(Ordering::SeqCst) && s.quitting);
}
