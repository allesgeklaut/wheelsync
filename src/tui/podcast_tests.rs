use super::podcasts::{Link, PodLine, PodPlan};
use super::state::{Home, Question, Server, State, View};
use super::tests::{
    click_on, ipod_event, ipod_track, new_state, plan, press, screen, screen_at, typed,
};
use crate::app::{Command, Event, Login, Outcome, Scope};
use crate::podcast_sync::{self, Position, Preview, Removal, Stage, Why};
use crate::podcasts::{AudioFile, Episode};
use crate::sync::{Progress, Report};
use ratatui::crossterm::event::KeyCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SIZES: [(u16, u16); 3] = [(60, 16), (80, 24), (120, 35)];

fn episode(podcast: &str, title: &str, minutes: u64, codec: &str) -> Episode {
    Episode {
        item_id: podcast.into(),
        episode_id: title.into(),
        podcast: podcast.into(),
        title: title.into(),
        duration_ms: minutes * 60_000,
        size: minutes * 1_000_000,
        file: Some(AudioFile {
            codec: codec.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn position(title: &str, ms: u64, finished: bool) -> Position {
    Position {
        podcast: "Night Shift".into(),
        title: title.into(),
        position_ms: ms,
        finished,
    }
}

fn removal(title: &str, why: Why) -> Removal {
    Removal {
        podcast: "Old Stories".into(),
        title: title.into(),
        why,
    }
}

fn preview() -> Preview {
    Preview {
        to_server: vec![
            position("Lost Property", 754_000, false),
            position("Ferry", 0, true),
        ],
        to_ipod: vec![position("Moss", 3_723_000, false)],
        to_add: vec![
            episode("Harbour Tales", "Lighthouse", 48, "mp3"),
            episode("Slow Science", "Rivers", 112, "opus"),
            episode("Harbour Tales", "Fog", 52, "mp3"),
        ],
        to_remove: vec![
            removal("Rope", Why::Finished),
            removal("Snow", Why::Finished),
            removal("Bus", Why::Superseded),
        ],
        ..Default::default()
    }
}

/// Configured, everything read. `new` songs are to be copied.
fn ready(new: u64, preview: Preview) -> (State, Arc<AtomicBool>) {
    let (mut s, cancel) = new_state();
    s.start();
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(ipod_event((0..20).map(ipod_track).collect()));
    s.handle_event(Event::Connected { server_tracks: 100 });
    s.handle_event(plan(new, vec![]));
    assert!(s.busy(), "the podcasts are still being read");
    s.handle_event(Event::Podcasts(Some(preview)));
    assert!(!s.busy());
    (s, cancel)
}

fn step(stage: Stage, episode: &str, done: usize, total: usize, bytes: u64) -> Event {
    Event::PodcastProgress(podcast_sync::Progress {
        stage,
        episode: episode.into(),
        done,
        total,
        bytes_done: bytes,
        bytes_total: if total > 0 { 200_000_000 } else { 0 },
    })
}

fn report() -> podcast_sync::Report {
    podcast_sync::Report {
        updated_on_server: 2,
        updated_on_ipod: 1,
        added: 3,
        removed: 3,
        ..Default::default()
    }
}

fn finished(podcasts: podcast_sync::Report, music: Option<Report>) -> Event {
    Event::SyncDone(Outcome {
        books: Default::default(),
        podcasts: Some(Ok(podcasts)),
        music: music.map(Ok),
    })
}

/// Words that must be on screen, whatever wraps where.
fn says(s: &mut State, w: u16, h: u16, wanted: &[&str]) {
    let out = screen(s, w, h);
    // Lines beside the player are joined, so that a wrapped sentence is found again.
    let flat = out
        .lines()
        .map(|line| {
            line.split_once("│  ")
                .or_else(|| line.split_once("╯  "))
                .map_or(line, |halves| halves.1)
                .trim()
        })
        .collect::<Vec<_>>()
        .join(" ");
    for want in wanted {
        assert!(
            out.contains(want) || flat.contains(want),
            "{want:?} missing at {w}x{h}\n{out}"
        );
    }
}

#[test]
fn screens_are_numbered_with_and_without_podcasts() {
    // Without: three, as before.
    let (mut s, _) = super::tests::ready(5, 5);
    for (w, h) in SIZES {
        let out = screen(&mut s, w, h);
        assert!(
            out.contains("2 iPod") && out.contains("3 History") && !out.contains("Podcasts"),
            "{out}"
        );
    }
    for (key, view) in [('2', View::Ipod), ('3', View::Log), ('1', View::Sync)] {
        press(&mut s, KeyCode::Char(key));
        assert_eq!(s.view, view);
    }
    press(&mut s, KeyCode::Char('4'));
    assert_eq!(s.view, View::Sync);
    press(&mut s, KeyCode::BackTab);
    assert_eq!(s.view, View::Log);
    // The only trace of them is how to add them.
    press(&mut s, KeyCode::Char('?'));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["[audiobookshelf]", "screen 2", "Copying never"]);
    }

    let (mut s, _) = ready(5, preview());
    for (w, h) in SIZES {
        let out = screen(&mut s, w, h);
        for tab in ["1 Sync", "2 Podcasts", "3 iPod", "4 History"] {
            assert!(out.contains(tab), "{tab} at {w}x{h}\n{out}");
        }
    }
    for (key, view) in [
        ('2', View::Podcasts),
        ('3', View::Ipod),
        ('4', View::Log),
        ('1', View::Sync),
    ] {
        press(&mut s, KeyCode::Char(key));
        assert_eq!(s.view, view);
    }
    for view in [View::Podcasts, View::Ipod, View::Log, View::Sync] {
        press(&mut s, KeyCode::Tab);
        assert_eq!(s.view, view);
    }
    press(&mut s, KeyCode::BackTab);
    assert_eq!(s.view, View::Log);
    click_on(&mut s, "2 Podcasts");
    assert_eq!(s.view, View::Podcasts);
    press(&mut s, KeyCode::Char('?'));
    for (w, h) in SIZES {
        says(
            &mut s,
            w,
            h,
            &["sync just the podcasts", "screen 3", "Copying never"],
        );
        let out = screen(&mut s, w, h);
        assert!(!out.contains("[audiobookshelf]"), "{out}");
    }
}

#[test]
fn the_headline_counts_songs_and_episodes() {
    let (mut s, _) = ready(5, preview());
    for (w, h) in SIZES {
        says(
            &mut s,
            w,
            h,
            &[
                "5 songs and 3 episodes are ready to copy",
                "2 listening positions go to Audiobookshelf, 1 comes",
                "2 finished episodes and 1 old one will leave the iPod",
                "Press Enter to start",
            ],
        );
    }
    // Only podcasts: the music is up to date.
    let (mut s, _) = ready(0, preview());
    for (w, h) in SIZES {
        says(&mut s, w, h, &["3 episodes are ready to copy", "Press Enter to start"]);
    }
    let out = screen(&mut s, 120, 35);
    assert!(out.contains("New episodes, by podcast") && out.contains("Harbour Tales"), "{out}");
    // Only positions, or only episodes that leave.
    let positions = Preview {
        to_server: preview().to_server,
        ..Default::default()
    };
    let (mut s, _) = ready(0, positions);
    says(&mut s, 80, 24, &["Your listening positions are ready to sync"]);
    let leaving = Preview {
        to_remove: vec![removal("Rope", Why::Finished)],
        ..Default::default()
    };
    let (mut s, _) = ready(0, leaving);
    says(
        &mut s,
        80,
        24,
        &["1 episode is ready to leave your iPod", "1 finished episode will leave the iPod"],
    );
    assert_eq!(s.home(), Home::Ready);
    // Nothing at all.
    let (mut s, _) = ready(0, Preview::default());
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Your iPod is up to date.", "podcasts are up to date", "Press Enter to eject"]);
    }
}

#[test]
fn the_podcasts_view_says_what_will_happen() {
    let mut p = preview();
    p.unreadable = vec![("Broken Feed".into(), "server error".into())];
    let (mut s, _) = ready(5, p);
    press(&mut s, KeyCode::Char('2'));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["3 episodes are ready to copy", "Press Enter to sync podcasts only"]);
        assert!(screen(&mut s, w, h).contains("What will happen"));
    }
    // Everything, in this order, however little fits at once.
    let lines = &s.pod_plan().unwrap().lines;
    let at = |needle: &str| {
        lines
            .iter()
            .position(|l| match l {
                PodLine::Heading(t) | PodLine::Problem(t) => t.contains(needle),
                PodLine::Group(a, b) | PodLine::Entry(a, b) => {
                    a.contains(needle) || b.contains(needle)
                }
                PodLine::Blank => false,
            })
            .unwrap_or_else(|| panic!("{needle} not listed"))
    };
    let order = [
        "sent to Audiobookshelf",
        "up to 12:34",
        "to the end",
        "set on the iPod",
        "up to 1:02:03",
        "To copy: 3 episodes",
        "Harbour Tales",
        "Lighthouse",
        "Fog",
        "Slow Science",
        "Rivers",
        "Leaving the iPod: 3 episodes",
        "finished",
        "newer ones are out",
        "Could not be read",
        "Broken Feed: server error",
    ];
    let found: Vec<usize> = order.iter().map(|n| at(n)).collect();
    assert!(found.windows(2).all(|w| w[0] < w[1]), "{found:?}");
    // No check marks: there is nothing to pick.
    let out = screen(&mut s, 120, 60);
    assert!(!out.contains("[x]") && !out.contains("[ ]"), "{out}");
    assert!(out.contains("1 h 52 min") && out.contains("112 MB"), "{out}");
}

#[test]
fn converted_episodes_are_counted_at_their_size_on_the_ipod() {
    let plan = PodPlan::new(&preview());
    // 48 MB and 52 MB copied as they are; 112 minutes of Opus at 16 kB a second
    // would be less than its 112 MB, so that stays.
    assert_eq!(plan.bytes, 212_000_000);
    assert_eq!(plan.convert_ms, 112 * 60_000);
    let mut small = preview();
    small.to_add[1].size = 10_000_000;
    assert_eq!(PodPlan::new(&small).bytes, 100_000_000 + 112 * 60_000 * 16);
}

#[test]
fn removed_episode_with_unsaved_progress_is_a_warning() {
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Enter);
    let mut result = report();
    result.unsaved_positions.push("Winter Road".into());
    s.handle_event(finished(result, None));
    says(&mut s, 80, 24, &["bookmark warning", "History"]);
    press(&mut s, KeyCode::Char('4'));
    says(&mut s, 80, 24, &["Winter Road"]);
}

#[test]
fn enter_syncs_what_the_screen_shows() {
    let (mut s, _) = ready(5, preview());
    assert!(matches!(
        press(&mut s, KeyCode::Enter)[..],
        [Command::Sync(Scope::Everything)]
    ));
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Char('2'));
    assert!(matches!(
        press(&mut s, KeyCode::Enter)[..],
        [Command::Sync(Scope::Podcasts)]
    ));
    // Progress is shown on the first screen.
    assert_eq!(s.view, View::Sync);
    assert!(press(&mut s, KeyCode::Enter).is_empty() && press(&mut s, KeyCode::Char('s')).is_empty());

    // A second Enter right after the first does nothing, here as on the other screen.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Char('2'));
    let now = Instant::now() + Duration::from_secs(10_000);
    let enter = ratatui::crossterm::event::KeyEvent::new(KeyCode::Enter, ratatui::crossterm::event::KeyModifiers::NONE);
    assert_eq!(s.handle_key_at(enter, now).len(), 1);
    s.handle_event_at(finished(report(), None), now);
    s.view = View::Podcasts;
    assert!(s.handle_key_at(enter, now + Duration::from_millis(100)).is_empty());
    assert!(s.confirm.is_none());

    // Nothing to do there: Enter offers to eject, and No is the default.
    let (mut s, _) = ready(5, Preview::default());
    press(&mut s, KeyCode::Char('2'));
    assert!(press(&mut s, KeyCode::Char('s')).is_empty());
    assert!(press(&mut s, KeyCode::Enter).is_empty());
    let confirm = s.confirm.as_ref().unwrap();
    assert!(confirm.question == Question::Eject && !confirm.yes);
}

#[test]
fn trouble_on_one_side_never_blocks_the_other() {
    // No music server, podcasts fine.
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(ipod_event(vec![ipod_track(1)]));
    s.handle_event(Event::Error("cannot reach the music server".into()));
    s.handle_event(Event::Podcasts(Some(preview())));
    assert_eq!(s.home(), Home::Ready);
    for (w, h) in SIZES {
        says(&mut s, w, h, &["3 episodes are ready to copy", "music server can't be reached"]);
    }
    assert!(matches!(
        press(&mut s, KeyCode::Enter)[..],
        [Command::Sync(Scope::Everything)]
    ));

    // No podcast server, music fine.
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(ipod_event(vec![ipod_track(1)]));
    s.handle_event(Event::Connected { server_tracks: 5 });
    s.handle_event(plan(5, vec![]));
    s.handle_event(Event::PodcastsFailed("Audiobookshelf answered with HTTP status 500".into()));
    assert!(!s.busy());
    for (w, h) in SIZES {
        says(&mut s, w, h, &["5 songs are ready to copy", "Podcasts could not be checked. Press 2"]);
    }
    press(&mut s, KeyCode::Char('2'));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["podcasts can't be reached", "music is not affected", "Audiobookshelf is switched on", "Press Enter to try again"]);
    }
    says(&mut s, 120, 35, &["HTTP status 500"]);
    // Enter there tries again; on the first screen it copies the music.
    press(&mut s, KeyCode::Char('1'));
    assert!(matches!(
        press(&mut s, KeyCode::Enter)[..],
        [Command::Sync(Scope::Everything)]
    ));
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Char('2'));
    s.handle_event(Event::PodcastsFailed("down".into()));
    assert!(matches!(
        press(&mut s, KeyCode::Enter)[..],
        [Command::OpenIpod, Command::Connect]
    ));
    assert!(s.pod.as_ref().unwrap().link == Link::Connecting && s.busy());
}

#[test]
fn one_password_box_at_a_time() {
    let abs = Login::Audiobookshelf {
        user: Some("alice".into()),
    };
    let asking = |s: &mut State| {
        s.start();
        s.handle_event(Event::PodcastsConfigured);
        s.handle_event(ipod_event(vec![ipod_track(1)]));
        s.handle_event(Event::NeedPassword {
            which: Login::Navidrome,
            retry: false,
        });
    };
    let (mut s, _) = new_state();
    asking(&mut s);
    typed(&mut s, "mus");
    s.handle_event(Event::NeedPassword {
        which: abs.clone(),
        retry: false,
    });
    // The half-typed one is not thrown away, and the notice is about it.
    typed(&mut s, "ic");
    let out = screen(&mut s, 80, 24);
    assert!(out.contains("music server password is needed") && out.matches('•').count() == 5, "{out}");
    match &press(&mut s, KeyCode::Enter)[..] {
        [Command::Password { which, value, .. }] => {
            assert!(*which == Login::Navidrome && value == "music")
        }
        _ => panic!("expected a password"),
    }
    let out = screen(&mut s, 80, 24);
    assert!(out.contains("Password for alice (your podcasts)") && out.matches('•').count() == 0, "{out}");
    // Skipping the podcasts leaves the music to carry on.
    assert!(press(&mut s, KeyCode::Esc).is_empty());
    s.handle_event(Event::Connected { server_tracks: 5 });
    s.handle_event(plan(5, vec![]));
    assert!(!s.busy() && s.pod.as_ref().unwrap().link == Link::NotSignedIn);
    for (w, h) in SIZES {
        says(&mut s, w, h, &["5 songs are ready to copy", "Not signed in to Audiobookshelf"]);
    }

    // And the other way round.
    let (mut s, _) = new_state();
    asking(&mut s);
    s.handle_event(Event::NeedPassword {
        which: abs.clone(),
        retry: false,
    });
    press(&mut s, KeyCode::Esc);
    assert_eq!(s.prompt.as_ref().unwrap().which, abs);
    typed(&mut s, "pod");
    assert_eq!(press(&mut s, KeyCode::Enter).len(), 1);
    s.handle_event(Event::Podcasts(Some(preview())));
    assert!(!s.busy() && s.server == Server::Failed);
    says(&mut s, 80, 24, &["3 episodes are ready to copy", "Not signed in to your music server"]);

    // Without the tunnel there is neither.
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(ipod_event(vec![ipod_track(1)]));
    s.handle_event(Event::NeedPassword {
        which: Login::Ssh,
        retry: false,
    });
    press(&mut s, KeyCode::Esc);
    assert!(!s.busy() && s.pod.as_ref().unwrap().link == Link::NotSignedIn);
}

#[test]
fn free_space_counts_both() {
    let (mut s, _) = ready(5, preview());
    let free = s.ipod.as_ref().unwrap().space.free;
    // Songs and episodes fit one by one, not together.
    s.ipod.as_mut().unwrap().space.free = 250_000_000;
    assert!(s.bytes_for(Scope::Podcasts) < 250_000_000 && s.bytes_for(Scope::Everything) > 250_000_000);
    assert!(press(&mut s, KeyCode::Enter).is_empty());
    let confirm = s.confirm.as_ref().unwrap();
    assert!(confirm.question == Question::Sync(Scope::Everything) && !confirm.yes);
    says(&mut s, 80, 24, &["Not all of them will fit: 362 MB to copy"]);
    assert!(matches!(
        press(&mut s, KeyCode::Char('y'))[..],
        [Command::Sync(Scope::Everything)]
    ));
    s.handle_event(finished(report(), Some(Report::default())));
    s.summary = None;
    s.ipod.as_mut().unwrap().space.free = free;
}

#[test]
fn podcasts_come_first_and_then_the_music() {
    let (mut s, cancel) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    says(&mut s, 80, 24, &["Starting", "Podcasts come first."]);
    s.handle_event(step(Stage::Positions, "Night Shift - Lost Property", 0, 0, 0));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Syncing your listening positions", "Night Shift - Lost Property", "Do not unplug"]);
    }
    says(&mut s, 120, 35, &["Still to come: 3 episodes and 5 songs."]);
    let covers = Event::Plan {
        to_add: vec![],
        damaged: 0,
        matched: 7,
        missing_covers: 9,
        only_on_ipod: vec![],
    };
    let (mut t, _) = ready(5, preview());
    t.handle_event(covers);
    press(&mut t, KeyCode::Enter);
    t.handle_event(step(Stage::Positions, "A - B", 0, 0, 0));
    says(&mut t, 120, 35, &["Still to come: 3 episodes and 9 covers."]);
    s.handle_event(step(Stage::Downloading, "Harbour Tales - Lighthouse", 0, 3, 50_000_000));
    for (w, h) in SIZES {
        says(
            &mut s,
            w,
            h,
            &["Copying your podcasts", "Downloading from Audiobookshelf", "25%", "0 of 3 episodes"],
        );
    }
    says(&mut s, 120, 35, &["50 MB of 200 MB downloaded", "Still to come: 5 songs."]);
    assert!(screen(&mut s, 120, 35).contains("((o))"));

    // A long conversion is explained once it lasts, and the clock moves.
    let start = Instant::now();
    s.handle_event_at(step(Stage::Converting, "Slow Science - Rivers", 1, 3, 90_000_000), start);
    assert!(!screen_at(&mut s, 80, 24, start + Duration::from_secs(1)).contains("so far"));
    let later = screen_at(&mut s, 120, 35, start + Duration::from_secs(95));
    assert!(later.contains("1:35 so far") && later.contains("Converting for the iPod"), "{later}");
    assert!(s.animating());

    s.handle_event(step(Stage::Copying, "Slow Science - Rivers", 1, 3, 90_000_000));
    s.handle_event(step(Stage::Copying, "Slow Science - Rivers", 2, 3, 120_000_000));
    says(&mut s, 120, 35, &["Episodes just finished", "Slow Science - Rivers"]);
    assert!(s.recent.len() == 1);

    s.handle_event(Event::Progress(Progress {
        stage: crate::sync::Stage::Downloading,
        track: "Artist - Song".into(),
        done: 0,
        total: 5,
        covers_done: 0,
        covers_total: 0,
        bytes_done: 0,
        bytes_total: 150_000_000,
    }));
    assert!(s.recent.is_empty());
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Copying your music", "0 of 5 songs"]);
    }
    says(&mut s, 120, 35, &["The podcasts are done."]);
    // Stopping covers both.
    assert!(press(&mut s, KeyCode::Char('c')).is_empty());
    assert!(cancel.load(Ordering::SeqCst));
}

#[test]
fn the_done_screen_tells_both_stories() {
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    s.handle_event(finished(
        report(),
        Some(Report {
            added: 5,
            ..Default::default()
        }),
    ));
    for (w, h) in SIZES {
        says(
            &mut s,
            w,
            h,
            &[
                "All done. Enjoy your music and podcasts.",
                "2 listening positions sent to Audiobookshelf",
                "1 listening position brought to the iPod",
                "3 episodes added",
                "3 episodes removed",
                "5 new songs added",
                "Press e to eject",
            ],
        );
    }

    // What the user may not do is explained once, with what to do about it.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Enter);
    let mut refused = report();
    refused.added = 0;
    refused.failed = vec![(
        "Harbour Tales - Fog".into(),
        "download: this Audiobookshelf user may not download: allow \"Can Download\" for the user \
         in Audiobookshelf's settings"
            .into(),
    )];
    s.handle_event(finished(refused, None));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Audiobookshelf did not let wheelsync download.", "Can\u{a0}Download"]);
    }
    says(&mut s, 100, 35, &["In Audiobookshelf open Settings, Users", "Press s to try again"]);
    // Trying again is for what was tried.
    assert!(matches!(
        press(&mut s, KeyCode::Char('s'))[..],
        [Command::Sync(Scope::Podcasts)]
    ));

    // One episode missed; a failure that is not about an episode.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    let mut one = report();
    one.failed = vec![("Harbour Tales - Fog".into(), "download: reset".into())];
    s.handle_event(finished(one, Some(Report::default())));
    says(&mut s, 80, 24, &["Done, but 1 episode did not make it.", "downloaded from Audiobookshelf"]);
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    let mut broken = report();
    broken.failed = vec![("Night Shift - Moss".into(), "send the position: status 500".into())];
    s.handle_event(finished(broken, Some(Report::default())));
    says(&mut s, 80, 24, &["not everything worked", "Your place could not be synced"]);

    // A whole part that could not run, while the other did.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    s.handle_event(Event::SyncDone(Outcome {
        books: Default::default(),
        podcasts: Some(Err("Audiobookshelf rejected the user name or password".into())),
        music: Some(Ok(Report {
            added: 5,
            ..Default::default()
        })),
    }));
    says(&mut s, 120, 35, &["5 new songs added", "did not accept the sign-in. Press r"]);
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    s.handle_event(Event::SyncDone(Outcome {
        books: Default::default(),
        podcasts: Some(Ok(report())),
        music: Some(Err("saving the iPod database failed".into())),
    }));
    says(&mut s, 120, 35, &["3 episodes added", "The music was not copied. Press r"]);

    // Stopped during the podcasts: the music did not get its turn.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    press(&mut s, KeyCode::Char('c'));
    let mut stopped = report();
    stopped.cancelled = true;
    s.handle_event(finished(stopped, None));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Stopped.", "Your music was not copied this time."]);
    }

    // The iPod filled up with episodes.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Enter);
    let mut full = report();
    full.failed = vec![("Not enough space on the iPod".into(), "1 episodes were not copied".into())];
    s.handle_event(finished(full, Some(Report::default())));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["The iPod is full.", "Press 3 to make room"]);
    }
    press(&mut s, KeyCode::Char('3'));
    assert_eq!(s.view, View::Ipod);
}

#[test]
fn nothing_is_started_while_the_podcasts_are_read() {
    let (mut s, _) = ready(5, preview());
    s.handle_event(Event::PodcastsChecking);
    assert!(s.busy());
    for key in ['s', 'e', 'r'] {
        assert!(press(&mut s, KeyCode::Char(key)).is_empty());
    }
    assert!(press(&mut s, KeyCode::Enter).is_empty());
    press(&mut s, KeyCode::Char('2'));
    assert!(press(&mut s, KeyCode::Enter).is_empty() && press(&mut s, KeyCode::Char('s')).is_empty());
    s.handle_event(Event::Podcasts(Some(preview())));
    assert!(!s.busy());
    // Removing songs is followed by another look, without an idle moment between.
    press(&mut s, KeyCode::Char('3'));
    press(&mut s, KeyCode::Char('d'));
    assert!(matches!(press(&mut s, KeyCode::Char('y'))[..], [Command::Remove(_)]));
    s.handle_event(Event::PodcastsChecking);
    s.handle_event(Event::Removed(1));
    assert!(s.busy());
    s.handle_event(Event::Podcasts(Some(preview())));
    assert!(!s.busy());
}

#[test]
fn a_long_list_scrolls_and_stays_in_bounds() {
    let p = Preview {
        to_add: (0..500)
            .map(|n| episode("Daily", &format!("Number {n:03}"), 10, "mp3"))
            .collect(),
        ..Default::default()
    };
    let (mut s, _) = ready(0, p);
    press(&mut s, KeyCode::Char('2'));
    assert!(screen(&mut s, 80, 24).contains("more lines below"));
    press(&mut s, KeyCode::End);
    let out = screen(&mut s, 80, 24);
    assert!(out.contains("Number 499") && out.contains("back up"), "{out}");
    for _ in 0..5 {
        press(&mut s, KeyCode::Down);
    }
    press(&mut s, KeyCode::Up);
    let out = screen(&mut s, 80, 24);
    assert!(out.contains("Number 498") && !out.contains("Number 499"), "{out}");
    press(&mut s, KeyCode::Home);
    assert!(screen(&mut s, 80, 24).contains("Number 000"));
}

#[test]
fn podcast_text_cannot_draw_on_the_terminal() {
    let hostile = "bad\u{1b}[2J\u{202e}name\n";
    let mut p = preview();
    p.to_add = vec![episode(hostile, hostile, 5, "mp3")];
    p.to_server = vec![position(hostile, 1_000, false)];
    p.to_remove = vec![removal(hostile, Why::Gone)];
    p.unreadable = vec![(hostile.into(), hostile.into())];
    let (mut s, _) = ready(0, p);
    let clean = |out: String| {
        assert!(!out.contains('\u{1b}') && !out.contains('\u{202e}'), "{out}");
    };
    clean(screen(&mut s, 120, 35));
    press(&mut s, KeyCode::Char('2'));
    clean(screen(&mut s, 120, 40));
    press(&mut s, KeyCode::Char('1'));
    press(&mut s, KeyCode::Enter);
    s.handle_event(step(Stage::Downloading, hostile, 0, 1, 1));
    clean(screen(&mut s, 120, 35));
    s.handle_event(step(Stage::Copying, hostile, 0, 1, 1));
    s.handle_event(step(Stage::Copying, hostile, 1, 1, 1));
    clean(screen(&mut s, 120, 35));
    let mut failed = report();
    failed.failed = vec![(hostile.into(), hostile.into())];
    s.handle_event(finished(failed, None));
    clean(screen(&mut s, 120, 35));
    s.handle_event(Event::PodcastsFailed(hostile.into()));
    press(&mut s, KeyCode::Char('2'));
    clean(screen(&mut s, 120, 35));
    press(&mut s, KeyCode::Char('4'));
    clean(screen(&mut s, 120, 35));
    assert!(s.log.iter().all(|l| !l.text.contains('\u{1b}')));
}

#[test]
fn waiting_for_the_podcasts_is_shown() {
    let (mut s, _) = new_state();
    s.start();
    s.handle_event(Event::PodcastsConfigured);
    s.handle_event(ipod_event(vec![ipod_track(1)]));
    s.handle_event(Event::Connected { server_tracks: 5 });
    s.handle_event(plan(5, vec![]));
    assert_eq!(s.home(), Home::Working);
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Getting ready", "Podcasts"]);
    }
    press(&mut s, KeyCode::Char('2'));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Looking at your podcasts"]);
    }
    assert!(s.animating());
    s.handle_event(Event::Podcasts(None));
    assert!(!s.busy() && !s.animating());
    // An eject forgets what was compared with that iPod.
    let (mut s, _) = ready(5, preview());
    press(&mut s, KeyCode::Char('e'));
    press(&mut s, KeyCode::Char('y'));
    s.handle_event(Event::Ejected);
    assert!(s.pod_plan().is_none());
    press(&mut s, KeyCode::Char('2'));
    says(&mut s, 80, 24, &["No iPod to compare with yet."]);
    // Finished with a plain quit, too.
    press(&mut s, KeyCode::Char('q'));
    assert!(s.should_quit());
}

/// `SIZE=100x30 cargo test print_podcast_screens -- --ignored --nocapture`
#[test]
#[ignore = "prints screens to look at"]
fn print_podcast_screens() {
    let size = std::env::var("SIZE").unwrap_or_else(|_| "100x30".into());
    let (w, h) = size.split_once('x').unwrap();
    let (w, h): (u16, u16) = (w.parse().unwrap(), h.parse().unwrap());
    let show = |name: &str, s: &mut State| println!("===== {name} {size}\n{}", screen(s, w, h));
    let many = || {
        let mut p = preview();
        p.to_add.push(episode("Night Shift", "Signals from the Ring Road", 58, "mp3"));
        p
    };
    let (mut s, _) = ready(131, many());
    show("home", &mut s);
    press(&mut s, KeyCode::Char('2'));
    show("podcasts view", &mut s);
    press(&mut s, KeyCode::Char('1'));
    press(&mut s, KeyCode::Enter);
    s.handle_event(step(Stage::Positions, "Night Shift - Lost Property", 0, 0, 0));
    show("positions", &mut s);
    s.handle_event(step(Stage::Downloading, "Harbour Tales - Lighthouse", 0, 4, 30_000_000));
    s.handle_event(step(Stage::Copying, "Harbour Tales - Lighthouse", 0, 4, 48_000_000));
    s.handle_event(step(Stage::Copying, "Harbour Tales - Lighthouse", 1, 4, 48_000_000));
    let start = Instant::now();
    s.handle_event_at(step(Stage::Converting, "Slow Science - Rivers", 1, 4, 100_000_000), start);
    println!("===== converting {size}\n{}", screen_at(&mut s, w, h, start + Duration::from_secs(95)));
    s.handle_event(finished(report(), Some(Report { added: 131, covers: 2_666, ..Default::default() })));
    show("done", &mut s);
    let mut bad = report();
    bad.added = 1;
    bad.failed = vec![
        ("Harbour Tales - Fog".into(), "download: this Audiobookshelf user may not download: allow \"Can Download\" for the user in Audiobookshelf's settings".into()),
    ];
    let (mut s, _) = ready(5, many());
    press(&mut s, KeyCode::Enter);
    s.handle_event(finished(bad, Some(Report::default())));
    show("done, not allowed", &mut s);
    let (mut s, _) = ready(0, many());
    show("home, podcasts only", &mut s);
    let (mut s, _) = ready(5, preview());
    s.handle_event(Event::PodcastsFailed("cannot reach Audiobookshelf (the login check): connection refused".into()));
    show("home, podcasts down", &mut s);
    press(&mut s, KeyCode::Char('2'));
    show("view, podcasts down", &mut s);
    let (mut s, _) = ready(0, Preview::default());
    show("in sync", &mut s);
}

fn other(dbid: u64) -> podcast_sync::Other {
    podcast_sync::Other {
        dbid,
        podcast: "Attic Radio".into(),
        title: format!("Tape {dbid}"),
        size: 40_000_000,
    }
}

#[test]
fn episodes_from_elsewhere_are_listed_and_removed_only_after_a_yes() {
    let others = Preview { others: vec![other(901), other(902)], ..Default::default() };
    let (mut s, _) = ready(0, others);
    assert_eq!(s.home(), Home::InSync, "they are no work for a sync");
    press(&mut s, KeyCode::Char('2'));
    for (w, h) in SIZES {
        says(&mut s, w, h, &["Your podcasts are up to date.", "2 episodes are not from Audiobookshelf"]);
    }
    says(&mut s, 120, 35, &["Attic Radio: Tape 901", "Remove others"]);

    assert!(press(&mut s, KeyCode::Char('d')).is_empty());
    says(&mut s, 80, 24, &["Remove 2 episodes that are not from Audiobookshelf"]);
    assert!(press(&mut s, KeyCode::Char('n')).is_empty(), "no means no");
    assert!(!s.busy());

    press(&mut s, KeyCode::Char('d'));
    let commands = press(&mut s, KeyCode::Char('y'));
    assert!(matches!(&commands[..], [Command::Remove(ids)] if *ids == [901, 902]), "{commands:?}");

    let (mut s, _) = ready(0, preview());
    press(&mut s, KeyCode::Char('2'));
    press(&mut s, KeyCode::Char('d'));
    assert!(s.confirm.is_none(), "nothing to remove");
}
