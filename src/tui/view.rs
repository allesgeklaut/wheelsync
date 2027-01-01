//! Drawing. Only rows that are on screen are formatted.
use super::podcasts::{Link, PodLine};
use super::state::{
    measure, Failure, Hit, Home, ListRow, Measure, Op, Prompt, Question, Server, State, Stop, View,
    BOOKS_PART, MUSIC_PART, NO_ROOM, PODCASTS_PART, STOPPED_EARLY,
};
use super::text::{self, bar, count, fit, pad, plural, size, songs, wrap};
use crate::app::{Login, Scope};
use crate::podcast_sync;
use crate::sync::Stage;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::time::{Duration, Instant};

pub const MIN_WIDTH: u16 = 60;
pub const MIN_HEIGHT: u16 = 16;
/// Wider terminals get margins instead of longer lines.
const COLUMN: u16 = 112;
/// Body height from which there is room to spare above and below the player.
const MARGINS: u16 = 26;
/// One step of the spinner and the wheel.
pub const FRAME: Duration = Duration::from_millis(200);
/// A conversion that lasts this long is explained.
const SLOW: Duration = Duration::from_secs(3);
/// Assumed bytes per second until a sync has been measured: an old iPod over USB,
/// with downloading and converting in between.
const GUESSED_SPEED: f64 = 2.3e6;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// A key, what it does, and what a click on it presses.
type Button = (&'static str, &'static str, Option<KeyCode>);

/// The little music player: its size, and the places on its wheel, clockwise.
const ART_WIDTH: u16 = 17;
const ART: [&str; 11] = [
    "╭───────────────╮",
    "│ ╭───────────╮ │",
    "│ │           │ │",
    "│ │           │ │",
    "│ │           │ │",
    "│ ╰───────────╯ │",
    "│    ·  ·  ·    │",
    "│  ·   ╭─╮   ·  │",
    "│  ·   ╰─╯   ·  │",
    "│    ·  ·  ·    │",
    "╰───────────────╯",
];
const WHEEL: [(usize, usize); 10] = [
    (6, 5),
    (6, 8),
    (6, 11),
    (7, 13),
    (8, 13),
    (9, 11),
    (9, 8),
    (9, 5),
    (8, 3),
    (7, 3),
];

/// What the player's little screen shows.
type Screen = [String; 3];

fn screen_text(a: &str, b: &str, c: &str) -> Screen {
    [a.into(), b.into(), c.into()]
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}
fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}
fn selected() -> Style {
    Style::new().add_modifier(Modifier::REVERSED)
}

/// Draw one line at row `y` of `area`; rows outside it are ignored.
fn put<'a>(f: &mut Frame, area: Rect, y: usize, line: impl Into<Line<'a>>) {
    if y < area.height as usize {
        let row = Rect {
            y: area.y + y as u16,
            height: 1,
            ..area
        };
        f.render_widget(line.into(), row);
    }
}

fn below(area: Rect, rows: u16) -> Rect {
    let rows = rows.min(area.height);
    Rect {
        y: area.y + rows,
        height: area.height - rows,
        ..area
    }
}

fn inset(area: Rect, columns: u16) -> Rect {
    Rect {
        x: area.x + columns.min(area.width / 2),
        width: area.width.saturating_sub(2 * columns),
        ..area
    }
}

/// The text beside the player, built line by line.
struct Words {
    lines: Vec<(Line<'static>, Option<Hit>)>,
    width: usize,
    /// There is room for blank lines.
    roomy: bool,
}

impl Words {
    fn say(&mut self, text: impl AsRef<str>, style: Style) {
        for line in wrap(text.as_ref(), self.width) {
            self.lines.push((Line::styled(line, style), None));
        }
    }

    fn line(&mut self, line: impl Into<Line<'static>>) {
        self.lines.push((line.into(), None));
    }

    /// One of the things a sync will do, as a point in a list.
    fn fact(&mut self, text: impl AsRef<str>) {
        let lines = wrap(text.as_ref(), self.width.saturating_sub(2));
        for (i, line) in lines.into_iter().enumerate() {
            let mark = if i == 0 { "· " } else { "  " };
            self.lines.push((Line::raw(format!("{mark}{line}")), None));
        }
    }

    fn gap(&mut self) {
        if self.roomy {
            self.line("");
        }
    }

    fn button(&mut self, label: &str, key: KeyCode, style: Style) {
        let text = fit(&format!("  {label}  "), self.width);
        self.lines
            .push((Line::from(Span::styled(text, style)), Some(Hit::Key(key))));
    }
}

/// Why something failed, in plain words, with the technical text if it adds anything.
fn explain(f: &Failure) -> (String, Option<&str>) {
    let (name, why) = (f.name.as_str(), f.why.as_str());
    let plain = |text: &str| (text.to_string(), None);
    let with = |text: &str| (text.to_string(), Some(why));
    if name == STOPPED_EARLY {
        return with(if why.contains("full") {
            "There was no room for the rest."
        } else if why.contains("gone or read-only") {
            "The iPod could no longer be written to."
        } else if f.podcast {
            "Too much went wrong in a row. Check the network and Audiobookshelf."
        } else {
            "Too much went wrong in a row. Check the network and the iPod."
        });
    }
    if why.contains("may not download") {
        return plain("Your Audiobookshelf user is not allowed to download.");
    }
    match name {
        NO_ROOM => {
            return plain(
                "Not every episode fits. Free some space, or set \"episodes\" lower in the \
                 config file.",
            )
        }
        PODCASTS_PART
            if why.contains("rejected the user name") || why.contains("refused the API key") =>
        {
            return with("Audiobookshelf did not accept the sign-in. Press r and type it again.")
        }
        PODCASTS_PART => return with("The podcasts were not synced. Press r to check again."),
        MUSIC_PART => return with("The music was not copied. Press r to check again."),
        BOOKS_PART => return with("Audiobook sync stopped. Press r to check again."),
        "Sending positions stopped" => {
            return with("Audiobookshelf kept failing. The other positions wait for next time.")
        }
        "Saving the iPod database" | "Saving the podcast state" => {
            return with(
                "The iPod could not be written to. Eject it, plug it in again and sync once more.",
            )
        }
        _ => {}
    }
    let download = if f.podcast {
        "It could not be downloaded from Audiobookshelf."
    } else {
        "It could not be downloaded from your server."
    };
    let position = "Your place could not be synced. It is tried again next time.";
    for (prefix, plain) in [
        ("download: ", download),
        (
            "convert: ",
            "It could not be turned into something the iPod can play.",
        ),
        ("copy: ", "It could not be copied onto the iPod."),
        ("cover: ", "Its cover could not be added."),
        ("remove: ", "It could not be removed from the iPod."),
        ("remove the damaged copy: ", "The damaged copy could not be removed."),
        ("read the position: ", position),
        ("send the position: ", position),
        ("set the position: ", position),
    ] {
        if let Some(detail) = why.strip_prefix(prefix) {
            return (plain.to_string(), Some(detail));
        }
    }
    plain(why)
}

/// What to do about the one refusal that only an administrator can lift. The name of
/// the setting is kept on one line.
const CAN_DOWNLOAD: &str = "In Audiobookshelf open Settings, Users, your user, and allow \
                            \"Can\u{a0}Download\".";

impl State {
    pub fn draw(&mut self, f: &mut Frame) {
        self.draw_at(f, Instant::now());
    }

    fn color(&self, color: Color) -> Style {
        if self.color {
            Style::new().fg(color)
        } else {
            Style::new()
        }
    }
    fn accent(&self) -> Style {
        self.color(Color::Cyan)
    }
    fn good(&self) -> Style {
        self.color(Color::Green).add_modifier(Modifier::BOLD)
    }
    fn bad(&self) -> Style {
        self.color(Color::Red).add_modifier(Modifier::BOLD)
    }

    pub fn draw_at(&mut self, f: &mut Frame, now: Instant) {
        let area = f.area();
        self.hits.clear();
        self.too_small = area.width < MIN_WIDTH || area.height < MIN_HEIGHT;
        if self.too_small {
            let quit = self
                .confirm
                .as_ref()
                .is_some_and(|c| c.question == Question::Quit);
            let hint = if quit {
                "Cancel the sync and quit? y/n"
            } else {
                "q quits."
            };
            let msg = format!(
                "Terminal too small: {}x{}. Need {MIN_WIDTH}x{MIN_HEIGHT}. {hint}",
                area.width, area.height
            );
            f.render_widget(Paragraph::new(msg).wrap(Wrap { trim: true }), area);
            return;
        }
        let width = area.width.min(COLUMN);
        let column = Rect {
            x: (area.width - width) / 2,
            width,
            ..area
        };
        self.tabs(
            f,
            Rect {
                height: 1,
                ..column
            },
        );
        let body = Rect {
            y: 1,
            height: area.height - 3,
            ..column
        };
        match self.view {
            View::Books | View::Podcasts if self.picking() && !self.running(Op::Sync) => self.choice_list(f, body),
            View::Books => self.syncing(f, body, now),
            View::Sync => self.sync_view(f, body, now),
            View::Podcasts => self.podcasts_view(f, body, now),
            View::Ipod => self.ipod_view(f, body, now),
            View::Log => self.log_view(f, body),
        }
        self.message_line(f, inset(column, 1), area.height as usize - 2);
        self.key_bar(
            f,
            Rect {
                y: area.height - 1,
                height: 1,
                ..inset(column, 1)
            },
        );
        // Under a box on top, nothing else can be clicked.
        if self.help {
            self.hits.clear();
            self.help_box(f);
        }
        if self.confirm.is_some() {
            self.hits.clear();
            self.confirm_box(f);
        }
        if self.prompt.is_some() {
            self.hits.clear();
            self.prompt_box(f);
        }
    }

    fn tabs(&mut self, f: &mut Frame, area: Rect) {
        let tabs: Vec<(View, String, char)> = self
            .views()
            .iter()
            .map(|&view| {
                let name = match view {
                    View::Sync => "Sync",
                    View::Podcasts => "Podcasts",
                    View::Books => "Books",
                    View::Ipod => "iPod",
                    View::Log => "History",
                };
                let key = self.number(view);
                (view, format!("{key} {name}"), key)
            })
            .collect();
        // Each tab has a space or bracket either side and one after it; the right
        // end is kept for the word that says work is going on.
        let needed: usize = tabs.iter().map(|t| text::width(&t.1) + 3).sum::<usize>() + 10;
        let title = if needed + 14 <= area.width as usize {
            " ♫ wheelsync  "
        } else {
            " ♫ "
        };
        let mut spans = vec![Span::styled(title, self.accent().patch(bold()))];
        let mut x = area.x + spans[0].width() as u16;
        for (view, name, key) in tabs {
            let span = if view == self.view {
                Span::styled(format!("[{name}]"), self.accent().patch(selected()))
            } else {
                Span::raw(format!(" {name} "))
            };
            let w = span.width() as u16;
            self.hits.push((
                Rect {
                    x,
                    width: w,
                    ..area
                },
                Hit::Key(KeyCode::Char(key)),
            ));
            x += w + 1;
            spans.push(span);
            spans.push(Span::raw(" "));
        }
        put(f, area, 0, Line::from(spans));
        let state = if self.dead {
            "stopped"
        } else if self.quitting {
            "quitting…"
        } else if self.busy() {
            "working…"
        } else {
            ""
        };
        let right = Rect {
            x: area.right() - 11,
            width: 10,
            ..area
        };
        if !state.is_empty() && x <= right.x {
            f.render_widget(Line::styled(state, dim()).right_aligned(), right);
        }
    }

    fn message_line(&self, f: &mut Frame, area: Rect, y: usize) {
        let Some((is_error, message)) = &self.message else {
            return;
        };
        // The Sync view already says these in full.
        if self.view == View::Sync {
            let said = [&self.ipod_problem, &self.server_problem, &self.sync_problem];
            if said.iter().any(|p| p.as_ref() == Some(message))
                || (self.home() == Home::Working && self.status.as_ref() == Some(message))
                || self.home() == Home::Ejected
            {
                return;
            }
        }
        // So do the screens about the podcasts and about a server out of reach.
        let about_podcasts = self
            .pod
            .as_ref()
            .and_then(|p| p.problem.as_ref())
            .is_some_and(|p| *message == format!("Podcasts: {p}"));
        if about_podcasts
            && (self.view == View::Podcasts
                || (self.view == View::Sync && self.summary.is_none()))
        {
            return;
        }
        let (text, style) = if *is_error {
            (format!("Error: {message}"), self.bad())
        } else {
            (message.clone(), dim())
        };
        let row = Rect {
            y: y as u16,
            height: 1,
            ..area
        };
        f.render_widget(Line::styled(fit(&text, area.width as usize), style), row);
    }

    // ---------------------------------------------------------------- key buttons

    /// The keys that do something right now, the most useful first.
    fn keys(&self) -> (Vec<Button>, bool) {
        let ch = |c| Some(KeyCode::Char(c));
        let enter = Some(KeyCode::Enter);
        let esc = Some(KeyCode::Esc);
        if self.prompt.is_some() {
            return (
                vec![("Enter", "Sign in", None), ("Esc", "Cancel", None)],
                false,
            );
        }
        if self.confirm.is_some() {
            return (vec![("y", "Yes", None), ("n", "No", None)], false);
        }
        if self.help {
            return (vec![("any key", "Close help", None)], false);
        }
        if self.editing_filter {
            return (
                vec![
                    ("Enter", "Keep", enter),
                    ("Esc", "Clear", esc),
                    ("↑↓", "Move", None),
                ],
                false,
            );
        }
        if self.dead {
            return (vec![("q", "Quit", ch('q'))], false);
        }
        let idle = !self.busy();
        let mut keys = Vec::new();
        if self.picking() && idle {
            let picker = self.picker();
            if self.view == View::Podcasts && self.choosing_positions {
                return (vec![("b", "Cycle source", ch('b')), ("Enter", "Back", enter)], true);
            }
            if picker.rows.is_empty() {
                keys.push(("r", "Check again", ch('r')));
            } else {
                keys.push(("Space", "Toggle", ch(' ')));
                if self.view == View::Books && !picker.dirty() && !self.book_positions.is_empty() {
                    keys.push(("b", "Source", ch('b')));
                }
                if picker.dirty() {
                    keys.push(("Enter", "Save", enter));
                    keys.push(("Esc", "Undo", esc));
                } else if self.choosing_shows && self.view == View::Podcasts {
                    keys.push(("Esc", "Back", esc));
                } else if self.has_work(Scope::Books) {
                    keys.push(("Enter", "Sync books", enter));
                }
                keys.push(("a", "All", ch('a')));
                keys.push(("u", "None", ch('u')));
            }
            return (keys, !picker.dirty());
        }
        match self.view {
            View::Sync | View::Books | View::Podcasts if self.running(Op::Sync) => {
                if !self.cancelling {
                    keys.push(("c", "Stop copying", ch('c')));
                }
            }
            View::Sync => {
                if let Some(report) = &self.summary {
                    let again = !report.failed.is_empty() || report.cancelled;
                    let stopped = report.stopped;
                    if stopped == Some(Stop::Full) {
                        let (key, code) = self.ipod_key_label();
                        keys.push((key, "Make room", ch(code)));
                    } else if idle && stopped == Some(Stop::Gone) {
                        keys.push(("r", "Look again", ch('r')));
                    } else if idle && again && self.has_work(self.scope) {
                        keys.push(("s", "Try again", ch('s')));
                    }
                    if idle && self.ipod.is_some() {
                        keys.push(("e", "Eject", ch('e')));
                    }
                    keys.push(("Enter", "Back", enter));
                    if report.failed.len() > 1 {
                        keys.push(("↑↓", "Scroll", None));
                    }
                } else {
                    match self.home() {
                        Home::Ready if self.list_focus => {
                            keys.push(("Enter", "Open/close", enter));
                            keys.push(("Esc", "Back", esc));
                            keys.push(("s", "Start copying", ch('s')));
                        }
                        Home::Ready => {
                            keys.push(("Enter", "Start", enter));
                            if self.music_plan().is_some_and(|p| !p.lines.is_empty()) {
                                keys.push(("↓", "Look at songs", Some(KeyCode::Down)));
                            }
                            if self.pods_for(Scope::Everything).is_some()
                                || self.pod_trouble().is_some()
                            {
                                keys.push(("2", "Podcasts", ch('2')));
                            }
                            keys.push(("e", "Eject", ch('e')));
                            keys.push(("r", "Check again", ch('r')));
                        }
                        Home::InSync => {
                            keys.push(("Enter", "Eject", enter));
                            if self.pod_trouble().is_some() {
                                keys.push(("2", "Podcasts", ch('2')));
                            }
                            keys.push(("r", "Check again", ch('r')));
                        }
                        Home::NoIpod | Home::NoServer | Home::NotSignedIn | Home::Comparing => {
                            keys.push(("r", "Try again", ch('r')));
                            if self.pod_trouble().is_some() {
                                keys.push(("2", "Podcasts", ch('2')));
                            }
                            if self.ipod.is_some() {
                                keys.push(("e", "Eject", ch('e')));
                            }
                        }
                        Home::Ejected => keys.push(("r", "Look again", ch('r'))),
                        _ => {}
                    }
                }
            }
            View::Books => {}
            View::Podcasts => {
                let signed_in = self
                    .pod
                    .as_ref()
                    .is_some_and(|p| p.link == Link::SignedIn);
                if idle {
                    if !self.show_picker.rows.is_empty() {
                        keys.push(("p", "Choose shows", ch('p')));
                    }
                    if !self.episode_picker.rows.is_empty() {
                        keys.push(("b", "Bookmarks", ch('b')));
                    }
                    if self.ipod.is_none() || !signed_in {
                        keys.push(("r", "Try again", ch('r')));
                    } else if self.has_work(Scope::Podcasts) {
                        keys.push(("Enter", "Sync podcasts", enter));
                        keys.push(("↑↓", "Scroll", None));
                        keys.push(("r", "Check again", ch('r')));
                    } else {
                        keys.push(("Enter", "Eject", enter));
                        keys.push(("r", "Check again", ch('r')));
                    }
                    if self.ipod.is_some() && self.pod_plan().is_some_and(|p| !p.others.is_empty()) {
                        keys.push(("d", "Remove others", ch('d')));
                    }
                    if self.ipod.is_some() && (self.has_work(Scope::Podcasts) || !signed_in) {
                        keys.push(("e", "Eject", ch('e')));
                    }
                }
            }
            View::Ipod => {
                if self.showing_books || !self.other_rows.is_empty() {
                    keys.push(("b", if self.showing_books { "Songs" } else { "Books" }, ch('b')));
                }
                if self.ipod.is_some() && !self.rows.is_empty() {
                    let any = !self.filtered.is_empty();
                    if any {
                        keys.push(("Space", "Mark", ch(' ')));
                    }
                    if idle && (any || !self.marks.is_empty()) {
                        keys.push(("d", "Remove", ch('d')));
                    }
                    keys.push(("/", "Find", ch('/')));
                    if !self.showing_books && self.plan.as_ref().is_some_and(|p| !p.only.is_empty()) {
                        keys.push(("o", "Not on server", ch('o')));
                    }
                    if !self.filter.is_empty() {
                        keys.push(("Esc", "Show all", esc));
                    }
                    if !self.marks.is_empty() {
                        keys.push(("u", "Unmark", ch('u')));
                    }
                    if any {
                        keys.push(("a", "Mark all", ch('a')));
                    }
                }
                if idle && self.ipod.is_some() {
                    keys.push(("e", "Eject", ch('e')));
                }
                if idle {
                    keys.push(("r", "Check again", ch('r')));
                }
            }
            View::Log => {
                keys.push(("↑↓", "Scroll", None));
                if self.log_scroll > 0 {
                    keys.push(("End", "Newest", Some(KeyCode::End)));
                }
                if idle {
                    keys.push(("r", "Check again", ch('r')));
                }
            }
        }
        (keys, true)
    }

    /// The number key of the iPod view, for buttons.
    fn ipod_key_label(&self) -> (&'static str, char) {
        match self.number(View::Ipod) {
            '4' => ("4", '4'),
            '3' => ("3", '3'),
            _ => ("2", '2'),
        }
    }

    fn key_bar(&mut self, f: &mut Frame, area: Rect) {
        let (mut keys, general) = self.keys();
        let cost = |k: &Button| text::width(k.0) + text::width(k.1) + 5;
        let tail = if general {
            vec![
                ("?", "Help", Some(KeyCode::Char('?'))),
                ("q", "Quit", Some(KeyCode::Char('q'))),
            ]
        } else {
            Vec::new()
        };
        // Help and quit always fit; the others drop off the end.
        let mut room = (area.width as usize + 2).saturating_sub(tail.iter().map(&cost).sum());
        keys.retain(|k| {
            let fits = cost(k) <= room;
            room = if fits { room - cost(k) } else { 0 };
            fits
        });
        keys.extend(tail);
        let mut spans = Vec::new();
        let mut x = area.x;
        for (key, label, code) in keys {
            let key = Span::styled(format!(" {key} "), self.accent().patch(selected()));
            let label = Span::raw(format!(" {label}"));
            let width = (key.width() + label.width()) as u16;
            if let Some(code) = code {
                self.hits.push((Rect { x, width, ..area }, Hit::Key(code)));
            }
            x += width + 2;
            spans.extend([key, label, Span::raw("  ")]);
        }
        put(f, area, 0, Line::from(spans));
    }

    // ---------------------------------------------------------------- shared parts

    /// The player on the left if there is room, `words` beside it. Returns what is
    /// left below.
    fn hero(
        &mut self,
        f: &mut Frame,
        area: Rect,
        words: Words,
        screen: Screen,
        now: Instant,
    ) -> Rect {
        let art = has_art(area);
        let top = u16::from(area.height >= MARGINS);
        let inner = below(inset(area, 2), top);
        let mut text = inner;
        if art {
            self.player(f, inner, screen, now);
            text.x += ART_WIDTH + 3;
            text.width = text.width.saturating_sub(ART_WIDTH + 3);
        }
        let used = (words.lines.len() as u16).max(if art { ART.len() as u16 } else { 0 });
        for (y, (line, hit)) in words.lines.into_iter().enumerate() {
            if let (Some(hit), true) = (hit, y < text.height as usize) {
                let at = Rect {
                    y: text.y + y as u16,
                    height: 1,
                    width: (line.width() as u16).min(text.width),
                    ..text
                };
                self.hits.push((at, hit));
            }
            put(f, text, y, line);
        }
        let gap = area.height >= MARGINS || (!art && area.height > 13);
        below(area, top + used + u16::from(gap))
    }

    fn words(&self, area: Rect) -> Words {
        let taken = if has_art(area) { ART_WIDTH + 7 } else { 4 };
        Words {
            lines: Vec::new(),
            width: (area.width.saturating_sub(taken) as usize).min(68),
            roomy: area.height >= 18,
        }
    }

    fn player(&self, f: &mut Frame, area: Rect, screen: Screen, now: Instant) {
        let frame = (self.age(now).as_millis() / FRAME.as_millis()) as usize;
        for (y, row) in ART.iter().enumerate() {
            let mut spans: Vec<Span> = Vec::new();
            for (x, c) in row.chars().enumerate() {
                let moving = self.busy() && WHEEL[frame % WHEEL.len()] == (y, x);
                spans.push(if moving {
                    Span::styled("●", self.accent().patch(bold()))
                } else if c == '·' {
                    Span::styled("·", dim())
                } else {
                    Span::raw(c.to_string())
                });
            }
            put(f, area, y, Line::from(spans));
        }
        for (i, text) in screen.iter().enumerate() {
            let at = Rect {
                x: area.x + 3,
                y: area.y + 2 + i as u16,
                width: 11,
                height: 1,
            };
            if at.bottom() <= area.bottom() {
                f.render_widget(
                    Line::styled(text::center(text, 11), self.accent().patch(bold())),
                    at,
                );
            }
        }
    }

    /// A titled box, or only the title where rows are scarce. Returns the inside.
    fn panel(&self, f: &mut Frame, area: Rect, title: &str) -> Rect {
        if area.height >= 5 && area.width > 8 {
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(dim())
                .title(Line::styled(
                    fit(&format!(" {title} "), area.width as usize - 4),
                    self.accent().patch(bold()),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);
            inset(inner, 1)
        } else if area.height >= 2 {
            let title = fit(&format!("── {title}"), area.width as usize);
            put(f, area, 0, Line::styled(title, self.accent()));
            below(inset(area, 2), 1)
        } else {
            Rect { height: 0, ..area }
        }
    }

    /// How full the iPod is, and what this sync would add. Returns the rows used.
    fn storage(&self, f: &mut Frame, area: Rect) -> u16 {
        let Some(ipod) = &self.ipod else { return 0 };
        let space = ipod.space;
        if space.total == 0 || area.height == 0 {
            return 0;
        }
        let used = space.total.saturating_sub(space.free);
        let add = self.bytes_for(Scope::Everything);
        let width = (area.width as usize).min(70);
        let cells =
            |bytes: u64| (bytes as f64 / space.total as f64 * width as f64).round() as usize;
        let now = cells(used).min(width);
        let new = if add == 0 {
            0
        } else {
            cells(add.min(space.free)).max(1).min(width - now)
        };
        put(
            f,
            area,
            0,
            Line::from(vec![
                Span::raw("█".repeat(now)),
                Span::styled("▓".repeat(new), self.accent()),
                Span::styled("░".repeat(width - now - new), dim()),
            ]),
        );
        if area.height == 1 {
            return 1;
        }
        let mut legend = vec![Span::raw(format!("█ {} used   ", size(used)))];
        if add > space.free {
            legend.push(Span::styled(
                format!("▓ {} to copy: more than fits", size(add)),
                self.bad(),
            ));
            legend.push(Span::raw(format!("   {} free", size(space.free))));
        } else {
            if add > 0 {
                legend.push(Span::styled(
                    format!("▓ {} this sync   ", size(add)),
                    self.accent(),
                ));
            }
            legend.push(Span::raw(format!("░ {} free", size(space.free - add))));
        }
        put(f, area, 1, Line::from(legend));
        2
    }

    // ---------------------------------------------------------------- Sync view

    fn sync_view(&mut self, f: &mut Frame, area: Rect, now: Instant) {
        if self.running(Op::Sync) {
            self.syncing(f, area, now);
        } else if self.summary.is_some() {
            self.done(f, area, now);
        } else {
            self.home_view(f, area, now);
        }
    }

    fn spinner(&self, now: Instant) -> &'static str {
        SPINNER[(self.age(now).as_millis() / FRAME.as_millis()) as usize % SPINNER.len()]
    }

    /// Why the podcasts are not part of what is on screen, if they should be.
    fn pod_trouble(&self) -> Option<&'static str> {
        match self.pod.as_ref()?.link {
            Link::Failed => Some("Podcasts could not be checked. Press 2 to see why."),
            Link::NotSignedIn => {
                Some("Not signed in to Audiobookshelf, so no podcasts. Press r to try again.")
            }
            Link::Connecting | Link::SignedIn => None,
        }
    }

    /// A word on the podcasts where the screen is about something else.
    fn podcast_aside(&self, w: &mut Words) {
        if let Some(trouble) = self.pod_trouble() {
            w.gap();
            w.say(format!("▲ {trouble}"), self.bad());
        } else if self.pod_plan().is_some_and(|p| !p.has_work()) {
            w.gap();
            w.say("Your podcasts are up to date.", dim());
        }
    }

    fn book_status(&self, w: &mut Words) {
        let Some(books) = &self.books else { return };
        if let Some(first) = books.changes.first() {
            w.say(format!("Audiobooks: {first}"), bold());
            if books.changes.len() > 1 {
                w.say(format!("{} more to sync. See History.", books.changes.len() - 1), dim());
            }
        } else if books.problems.is_empty() {
            let status = if books.linked == 0 {
                "Audiobooks: choose titles on the Books tab.".into()
            } else {
                format!("Audiobooks: {} up to date with Storyteller.", count(books.linked))
            };
            w.say(status, Style::new());
        }
        if let Some(problem) = books.problems.first() {
            w.say(format!("▲ Audiobooks: {problem}"), self.bad());
        }
    }

    fn home_view(&mut self, f: &mut Frame, area: Rect, now: Instant) {
        let mut w = self.words(area);
        let home = self.home();
        let spin = self.spinner(now);
        let screen = match home {
            Home::Stopped => {
                w.say("Something went wrong inside wheelsync.", self.bad());
                w.gap();
                let history = self.number(View::Log);
                w.say(
                    format!(
                        "Press q to quit, then start it again. Screen {history} (History) has \
                         the details."
                    ),
                    Style::new(),
                );
                screen_text("✗", "stopped", "")
            }
            Home::Quitting => {
                w.say("Finishing the current step, then closing.", bold());
                w.gap();
                w.say("Do not unplug the iPod yet.", Style::new());
                screen_text(spin, "closing", "")
            }
            Home::Removing => {
                w.say("Removing from your iPod…", bold());
                w.gap();
                w.say("Do not unplug the iPod yet.", Style::new());
                screen_text(spin, "removing", "")
            }
            Home::Ejecting => {
                w.say("Ejecting your iPod…", bold());
                w.gap();
                w.say("Wait until it says it is safe to unplug.", Style::new());
                screen_text(spin, "ejecting", "")
            }
            Home::Working => {
                w.say("Getting ready…", bold());
                w.gap();
                let step = |w: &mut Words, done: bool, failed: bool, name: &str, text: String| {
                    let (mark, style) = match (done, failed) {
                        (true, _) => ("✓", self.good()),
                        (_, true) => ("✗", self.bad()),
                        _ => (spin, self.accent()),
                    };
                    w.line(Line::from(vec![
                        Span::styled(format!("{mark} "), style),
                        Span::raw(fit(&format!("{name:<14}{text}"), w.width.saturating_sub(2))),
                    ]));
                };
                let looking = self.running(Op::OpenIpod);
                let ipod = match &self.ipod {
                    _ if looking => "looking for it".into(),
                    Some(ipod) => ipod.name.clone(),
                    None => "not found".into(),
                };
                let found = !looking && self.ipod.is_some();
                step(&mut w, found, !looking && !found, "iPod", ipod);
                let (connected, failed, server) = match self.server {
                    Server::Connected(n) => (true, false, songs(n)),
                    Server::Failed => (false, true, "not available".into()),
                    _ => (false, false, "connecting".into()),
                };
                step(&mut w, connected, failed, "Music server", server);
                if let Some(pod) = &self.pod {
                    let waiting = self.running(Op::Podcasts);
                    let (done, failed, text) = match pod.link {
                        _ if waiting => (false, false, "checking"),
                        Link::SignedIn => (true, false, "checked"),
                        _ => (false, true, "not available"),
                    };
                    step(&mut w, done, failed, "Podcasts", text.into());
                }
                if self.checking_books || self.books.is_some() {
                    let failed = self.books.as_ref().is_some_and(|b| !b.problems.is_empty());
                    let label = if self.checking_books { "checking" } else if failed { "see History" } else { "checked" };
                    step(&mut w, !self.checking_books && !failed, failed, "Audiobooks", label.into());
                }
                if let Some(status) = &self.status {
                    w.gap();
                    w.say(status, dim());
                }
                screen_text(spin, "one moment", "")
            }
            Home::Ejected => {
                w.say("You can unplug your iPod now.", self.good());
                w.gap();
                w.say(
                    "It is safe to unplug. To carry on, plug it in again and press r.",
                    Style::new(),
                );
                screen_text("✓", "safe to", "unplug")
            }
            Home::NoIpod => {
                let problem = self.ipod_problem.as_deref().unwrap_or_default();
                // A read-only or second iPod is there, so "not found" would mislead.
                let absent = problem.is_empty() || problem.starts_with("no iPod");
                if absent {
                    w.say("No iPod found.", self.bad());
                    w.gap();
                    w.say(
                        "Plug it into this computer with its cable, wait a few seconds, \
                         then press r.",
                        Style::new(),
                    );
                } else {
                    w.say("The iPod can't be used yet.", self.bad());
                    w.gap();
                    w.say(problem, Style::new());
                }
                w.gap();
                w.button(
                    "Press Enter to look again",
                    KeyCode::Enter,
                    self.accent().patch(selected()),
                );
                if let Some(server) = &self.server_problem {
                    w.gap();
                    w.say(format!("Also, the music server: {server}"), dim());
                }
                if let Some(problem) = self.pod.as_ref().and_then(|p| p.problem.as_ref()) {
                    w.gap();
                    w.say(format!("Also, podcasts: {problem}"), dim());
                }
                screen_text("?", "no iPod", "")
            }
            Home::NoServer => {
                let problem = self.server_problem.as_deref().unwrap_or_default();
                // Not knowing who answers is not a matter of switching things on.
                if problem.contains("host key") {
                    w.say("The server's identity could not be confirmed.", self.bad());
                } else {
                    w.say("Your music server can't be reached.", self.bad());
                    w.gap();
                    w.say(
                        "Check that it is switched on and that this computer is on the same \
                         network, then press r.",
                        Style::new(),
                    );
                }
                w.gap();
                w.button(
                    "Press Enter to try again",
                    KeyCode::Enter,
                    self.accent().patch(selected()),
                );
                if !problem.is_empty() {
                    w.gap();
                    w.say(problem, Style::new());
                }
                self.podcast_aside(&mut w);
                screen_text("✗", "no server", "")
            }
            Home::NotSignedIn => {
                w.say("Not signed in to your music server.", bold());
                w.gap();
                w.say("Press r to type the password again.", Style::new());
                w.gap();
                w.button(
                    "Press Enter to try again",
                    KeyCode::Enter,
                    self.accent().patch(selected()),
                );
                self.podcast_aside(&mut w);
                screen_text("?", "password", "")
            }
            Home::Comparing => {
                w.say("Comparing your iPod with your server…", bold());
                w.gap();
                w.say("If nothing happens, press r.", Style::new());
                screen_text(spin, "comparing", "")
            }
            Home::Ready => self.ready_words(&mut w),
            Home::InSync => {
                let (matched, only) = self
                    .plan
                    .as_ref()
                    .map_or((0, 0), |p| (p.matched, p.only.len()));
                let trouble = self.pod_trouble();
                let headline = if trouble.is_some() || self.books.as_ref().is_some_and(|b| !b.problems.is_empty()) {
                    "Your music is up to date."
                } else {
                    "Your iPod is up to date."
                };
                w.say(headline, self.good());
                w.gap();
                self.book_status(&mut w);
                w.say(
                    match matched {
                        0 => "There are no songs on your server yet.".into(),
                        1 => "The 1 song from your server is on it.".into(),
                        n => format!("All {} songs from your server are on it.", count(n)),
                    },
                    Style::new(),
                );
                match self.pod_plan() {
                    Some(pods) => {
                        w.say("Your podcasts are up to date too.", Style::new());
                        if pods.unreadable > 0 {
                            w.say(
                                format!(
                                    "▲ {} could not be read. Press 2 to see which.",
                                    plural(pods.unreadable, "podcast")
                                ),
                                self.bad(),
                            );
                        }
                    }
                    None => w.say("Nothing new to copy.", Style::new()),
                }
                if let Some(trouble) = trouble {
                    w.say(format!("▲ {trouble}"), self.bad());
                }
                w.gap();
                w.button(
                    "Press Enter to eject",
                    KeyCode::Enter,
                    self.accent().patch(selected()),
                );
                only_note(&mut w, only);
                screen_text("✓", "up to date", "♪")
            }
        };
        let rest = self.hero(f, area, w, screen, now);
        if !matches!(home, Home::Ready | Home::InSync) {
            return;
        }
        let used = self.storage(f, inset(rest, 2));
        let rest = below(rest, used + u16::from(rest.height > 12));
        if home == Home::Ready {
            if self.music_plan().is_some_and(|p| !p.lines.is_empty()) {
                self.albums(f, rest);
            } else {
                self.new_episodes(f, rest);
            }
        }
    }

    /// The new episodes by podcast, where there are no songs to list.
    fn new_episodes(&self, f: &mut Frame, area: Rect) {
        let Some(pods) = self.pod_plan().filter(|p| !p.groups.is_empty()) else {
            return;
        };
        let area = self.panel(
            f,
            up_to(area, pods.groups.len() + 2),
            "New episodes, by podcast",
        );
        let width = (area.width as usize).saturating_sub(2);
        for (y, group) in pods.groups.iter().take(area.height as usize).enumerate() {
            let right = format!(
                "{:>12}  {:>7}",
                plural(group.episodes, "episode"),
                size(group.bytes)
            );
            let left = pad(&group.podcast, width.saturating_sub(right.len() + 1));
            put(f, area, y, Line::raw(format!("  {left} {right}")));
        }
    }

    /// Listening positions and episodes that leave, as points in a list.
    fn say_podcast_changes(&self, w: &mut Words) {
        let Some(pods) = self.pod_plan() else { return };
        let positions = |n: usize| plural(n, "listening position");
        let goes = |n: usize| if n == 1 { "goes" } else { "go" };
        let comes = |n: usize| if n == 1 { "comes" } else { "come" };
        let (out, back) = (pods.to_server, pods.to_ipod);
        if out > 0 && back > 0 {
            w.fact(format!(
                "{} {} to Audiobookshelf, {} {} to the iPod",
                positions(out),
                goes(out),
                count(back),
                comes(back)
            ));
        } else if out > 0 {
            w.fact(format!("{} {} to Audiobookshelf", positions(out), goes(out)));
        } else if back > 0 {
            w.fact(format!("{} {} to the iPod", positions(back), comes(back)));
        }
        let finished = plural(pods.finished, "finished episode");
        let other = pods.other_removals;
        let leaving = match (pods.finished, other) {
            (0, 0) => return,
            (_, 0) => finished,
            (0, _) => plural(other, "old episode"),
            (_, 1) => format!("{finished} and 1 old one"),
            (_, _) => format!("{finished} and {} old ones", count(other)),
        };
        w.fact(format!("{leaving} will leave the iPod"));
    }

    fn ready_words(&self, w: &mut Words) -> Screen {
        let songs_plan = self.songs_for(Scope::Everything);
        let pods = self.pods_for(Scope::Everything);
        let (to_copy, damaged, covers) = songs_plan
            .map_or((0, 0, 0), |p| (p.count, p.damaged, p.missing_covers));
        let new = to_copy.saturating_sub(damaged);
        let episodes = pods.map_or(0, |p| p.episodes);
        let downloads = self.books.as_ref().map_or(0, |b| b.downloads);
        let bytes = self.bytes_for(Scope::Everything);
        let speed = self.last_speed.unwrap_or(GUESSED_SPEED);
        let time = text::estimate(self.time_for(Scope::Everything, speed));
        let detail = format!("({}, {time})", size(bytes));
        let are = |n| if n == 1 { "is" } else { "are" };
        let mut parts = Vec::new();
        if new > 0 {
            parts.push(songs(to_copy));
        } else if damaged > 0 {
            parts.push(plural(damaged, "damaged song"));
        }
        if episodes > 0 {
            parts.push(plural(episodes, "episode"));
        }
        if downloads > 0 {
            parts.push(plural(downloads, "audiobook"));
        }
        let (headline, screen) = if !parts.is_empty() {
            let total = downloads + episodes + if new > 0 { to_copy } else { damaged };
            let what = if new == 0 && episodes == 0 && downloads == 0 {
                "to be replaced"
            } else {
                "to copy"
            };
            let music = if to_copy > 0 {
                format!("♫ {}", count(to_copy))
            } else if downloads > 0 {
                plural(downloads, "book")
            } else {
                format!("((o)) {}", count(episodes))
            };
            let second = if to_copy > 0 && episodes > 0 {
                format!("((o)) {}", count(episodes))
            } else {
                size(bytes)
            };
            (
                format!("{} {} ready {what} {detail}", parts.join(" and "), are(total)),
                screen_text(&music, &second, "ready"),
            )
        } else if covers > 0 {
            let their = if covers == 1 { "its" } else { "their" };
            (
                format!("{} {} ready to get {their} cover back", songs(covers), are(covers)),
                screen_text(&format!("♫ {}", count(covers)), "covers", "ready"),
            )
        } else {
            let books = self.book_changes(Scope::Everything);
            let positions = pods.map_or(0, |p| p.to_server + p.to_ipod) + books;
            let headline = if positions > 0 {
                "Your listening positions are ready to sync".to_string()
            } else {
                let n = pods.map_or(0, |p| p.removals());
                format!("{} {} ready to leave your iPod", plural(n, "episode"), are(n))
            };
            (headline, screen_text("((o))", if books > 0 { "positions" } else { "podcasts" }, "ready"))
        };
        w.say(headline, bold());
        w.gap();
        if new > 0 && damaged > 0 {
            w.fact(format!(
                "{} will be replaced",
                plural(damaged, "damaged song")
            ));
        }
        if (to_copy > 0 || episodes > 0) && covers > 0 {
            let their = if covers == 1 { "its" } else { "their" };
            w.fact(format!("{} will get {their} cover back", songs(covers)));
        }
        self.book_status(w);
        self.say_podcast_changes(w);
        if let (true, Some(ipod)) = (self.short_of_space(Scope::Everything), &self.ipod) {
            w.say(
                format!(
                    "▲ Not all of them will fit: {} to copy, but only {} free.",
                    size(bytes),
                    size(ipod.space.free)
                ),
                self.bad(),
            );
        }
        // One side out of order holds nothing up, but should be said.
        if self.music_plan().is_none() {
            match self.server {
                _ if self.book_changes(Scope::Everything) > 0 => w.say(
                    "▲ Music is unavailable. Press r to try again.", self.bad()
                ),
                Server::Failed if self.server_problem.is_some() => w.say(
                    "▲ Your music server can't be reached, so only podcasts are synced. \
                     Press r to try again.",
                    self.bad(),
                ),
                Server::Failed | Server::PasswordNeeded => w.say(
                    "▲ Not signed in to your music server, so only podcasts are synced. \
                     Press r to try again.",
                    self.bad(),
                ),
                _ => {}
            }
        }
        if let Some(trouble) = self.pod_trouble() {
            w.say(format!("▲ {trouble}"), self.bad());
        }
        w.gap();
        if self.list_focus {
            w.button("Press s to start", KeyCode::Char('s'), bold());
        } else {
            w.button(
                "▶ Press Enter to start",
                KeyCode::Enter,
                self.accent().patch(selected()),
            );
        }
        if let Some(problem) = &self.sync_problem {
            w.gap();
            w.say(
                format!("▲ The last sync did not finish: {problem}"),
                self.bad(),
            );
        }
        only_note(w, self.music_plan().map_or(0, |p| p.only.len()));
        screen
    }

    /// The new songs, grouped by album.
    fn albums(&mut self, f: &mut Frame, area: Rect) {
        let Some(lines) = self.plan.as_ref().map(|p| p.lines.len()).filter(|&n| n > 0) else {
            return;
        };
        let area = self.panel(f, up_to(area, lines + 2), "New songs, by album");
        let Some(plan) = &self.plan else { return };
        let (height, len) = (area.height as usize, plan.lines.len());
        let scroll = &mut self.new_scroll;
        if self.list_focus {
            scroll.follow(len, height);
        } else {
            scroll.height = height;
            scroll.selected = scroll.selected.min(len - 1);
            scroll.offset = scroll.offset.min(len.saturating_sub(height));
        }
        let width = (area.width as usize).saturating_sub(2);
        for (y, i) in (scroll.offset..len).take(height).enumerate() {
            let (left, right) = match plan.lines[i] {
                ListRow::Album(a) => {
                    let album = &plan.albums[a];
                    let mark = if album.open { "▾" } else { "▸" };
                    (
                        format!("{mark} {}: {}", album.artist, album.name),
                        format!("{:>11}  {:>7}", songs(album.songs.len()), size(album.bytes)),
                    )
                }
                ListRow::Song(a, s) => {
                    let song = &plan.albums[a].songs[s];
                    (
                        format!("     {}", song.title),
                        format!("{:>7}", size(song.size)),
                    )
                }
            };
            let line = format!(
                "{} {right}",
                pad(&left, width.saturating_sub(right.len() + 1))
            );
            let current = self.list_focus && i == scroll.selected;
            let line = if current {
                Line::styled(format!("› {line}"), selected())
            } else {
                Line::raw(format!("  {line}"))
            };
            let row = Rect {
                y: area.y + y as u16,
                height: 1,
                ..area
            };
            self.hits.push((row, Hit::Line(i)));
            put(f, area, y, line);
        }
    }

    fn syncing(&mut self, f: &mut Frame, area: Rect, now: Instant) {
        let mut w = self.words(area);
        let spin = self.spinner(now);
        let screen = if let Some(p) = &self.pod_progress {
            self.podcast_words(&mut w, p, now)
        } else if let Some(p) = &self.progress {
            let (kind, done, total) = measure(p);
            let ratio = done as f64 / total.max(1) as f64;
            let percent = (ratio.clamp(0.0, 1.0) * 100.0) as u32;
            let covers = kind == Measure::Covers;
            let (headline, step) = match p.stage {
                Stage::Downloading => ("Copying your music", "Downloading from your server"),
                Stage::Converting => ("Copying your music", "Converting for the iPod"),
                Stage::Copying => ("Copying your music", "Copying to the iPod"),
                Stage::Covers => ("Adding covers", "Giving this album its covers"),
                Stage::Saving => ("Saving", "Writing the song list to the iPod"),
            };
            w.say(headline, self.accent().patch(bold()));
            w.gap();
            if !p.track.is_empty() {
                w.line(Line::styled(fit(&p.track, w.width), bold()));
            }
            w.say(format!("{spin} {step}"), dim());
            w.gap();
            self.progress_bar(&mut w, ratio);
            w.line(if covers {
                format!(
                    "{} of {} added",
                    count(p.covers_done),
                    plural(p.covers_total, "cover")
                )
            } else if p.bytes_total > 0 {
                format!(
                    "{} of {}  ·  {} of {}",
                    count(p.done),
                    songs(p.total),
                    size(p.bytes_done),
                    size(p.bytes_total)
                )
            } else {
                format!("{} of {}", count(p.done), songs(p.total))
            });
            w.line(match self.rate(now) {
                Some((speed, left)) if kind == Measure::Bytes => format!(
                    "{}, about {} left",
                    text::speed(speed),
                    text::remaining(left)
                ),
                Some((_, left)) => format!("About {} left", text::remaining(left)),
                None => "Working out how long it takes…".into(),
            });
            if self.pods_done {
                w.say("✓ The podcasts are done.", Style::new());
            }
            if covers && p.total > 0 {
                w.say("✓ The songs are done.", Style::new());
            } else if !covers && p.covers_total > 0 {
                let what = if p.covers_total == 1 {
                    "cover"
                } else {
                    "covers"
                };
                w.say(
                    format!("After the songs: {} {what} to add.", count(p.covers_total)),
                    dim(),
                );
            }
            let title = p.track.split_once(" - ").map_or(p.track.as_str(), |t| t.1);
            let title = match p.stage {
                Stage::Saving => "saving…",
                Stage::Covers => "covers",
                _ => title,
            };
            screen_text(title, &bar(ratio, 9), &format!("{percent}%"))
        } else {
            w.say("Starting…", bold());
            if self.book_changes(self.scope) > 0 {
                w.say(self.status.as_deref().filter(|s| s.starts_with("Syncing audiobook:"))
                    .unwrap_or("Syncing audiobooks with Storyteller."), dim());
            } else if self.pods_for(self.scope).is_some() {
                w.say("Podcasts come first.", dim());
            }
            screen_text(spin, "starting", "")
        };
        w.gap();
        if self.cancelling {
            w.say("Cancelling: finishing the current step.", bold());
        }
        w.say("Do not unplug the iPod yet.", Style::new());
        let title = if self.pod_progress.is_some() {
            "Episodes just finished"
        } else {
            "Songs just finished"
        };
        let rest = self.hero(f, area, w, screen, now);
        if self.recent.is_empty() || rest.height < 2 {
            return;
        }
        let rest = self.panel(f, up_to(rest, self.recent.len() + 2), title);
        for (y, track) in self.recent.iter().take(rest.height as usize).enumerate() {
            let style = if y == 0 { Style::new() } else { dim() };
            let line = fit(&format!("· {track}"), rest.width as usize);
            put(f, rest, y, Line::styled(line, style));
        }
    }

    fn progress_bar(&self, w: &mut Words, ratio: f64) {
        let percent = (ratio.clamp(0.0, 1.0) * 100.0) as u32;
        let cells = w.width.min(60).saturating_sub(5);
        w.line(Line::from(vec![
            Span::styled(bar(ratio, cells), self.accent()),
            Span::styled(format!(" {percent:>3}%"), bold()),
        ]));
    }

    fn podcast_words(&self, w: &mut Words, p: &podcast_sync::Progress, now: Instant) -> Screen {
        use podcast_sync::Stage;
        let spin = self.spinner(now);
        let (headline, step) = match p.stage {
            Stage::Positions => (
                "Syncing your listening positions",
                "Sharing where you got to",
            ),
            Stage::Removing => ("Tidying up podcasts", "Taking this episode off the iPod"),
            Stage::Downloading => ("Copying your podcasts", "Downloading from Audiobookshelf"),
            Stage::Converting => ("Copying your podcasts", "Converting for the iPod"),
            Stage::Copying => ("Copying your podcasts", "Copying to the iPod"),
            Stage::Saving => ("Saving", "Writing the episode list to the iPod"),
        };
        w.say(headline, self.accent().patch(bold()));
        w.gap();
        if !p.episode.is_empty() {
            w.line(Line::styled(fit(&p.episode, w.width), bold()));
        }
        w.say(format!("{spin} {step}"), dim());
        if p.stage == Stage::Converting && self.step_time(now) >= SLOW {
            // Nothing else moves meanwhile, so show that time does.
            let so_far = u32::try_from(self.step_time(now).as_millis()).unwrap_or(u32::MAX);
            w.say(
                format!(
                    "{} so far. A long episode takes a few minutes.",
                    text::length(so_far)
                ),
                dim(),
            );
        }
        let mut ratio = None;
        if p.total > 0 && p.stage != Stage::Removing && p.stage != Stage::Positions {
            let r = if p.bytes_total > 0 {
                p.bytes_done as f64 / p.bytes_total as f64
            } else {
                p.done as f64 / p.total as f64
            };
            ratio = Some(r);
            w.gap();
            self.progress_bar(w, r);
            let episodes = format!("{} of {}", count(p.done), plural(p.total, "episode"));
            w.line(if p.bytes_total > 0 {
                format!(
                    "{episodes}  ·  {} of {} downloaded",
                    size(p.bytes_done.min(p.bytes_total)),
                    size(p.bytes_total)
                )
            } else {
                episodes
            });
        }
        let mut left = Vec::new();
        // Before the first download the episodes are all still ahead.
        if matches!(p.stage, Stage::Positions | Stage::Removing) {
            let episodes = self.pods_for(self.scope).map_or(0, |p| p.episodes);
            if episodes > 0 {
                left.push(plural(episodes, "episode"));
            }
        }
        if let Some(songs_plan) = self.songs_for(self.scope) {
            if songs_plan.count > 0 {
                left.push(songs(songs_plan.count));
            }
            if songs_plan.missing_covers > 0 {
                left.push(plural(songs_plan.missing_covers, "cover"));
            }
        }
        if !left.is_empty() {
            w.gap();
            let last = left.pop().unwrap_or_default();
            let list = if left.is_empty() {
                last
            } else {
                format!("{} and {last}", left.join(", "))
            };
            w.say(format!("Still to come: {list}."), dim());
        }
        match ratio {
            Some(r) => screen_text(
                "((o))",
                &bar(r, 9),
                &format!("{}%", (r.clamp(0.0, 1.0) * 100.0) as u32),
            ),
            None => screen_text("((o))", spin, "podcasts"),
        }
    }

    fn done(&mut self, f: &mut Frame, area: Rect, now: Instant) {
        let mut w = self.words(area);
        let Some(report) = &self.summary else { return };
        let stopped = report.stopped;
        let refused = report
            .failed
            .iter()
            .any(|f| f.why.contains("may not download"));
        let (missed_songs, missed_episodes, other) = report.missed();
        let success = !report.cancelled && report.failed.is_empty();
        let screen = if report.cancelled {
            w.say(
                "Stopped. What was already copied stays on your iPod.",
                bold(),
            );
            screen_text("■", "stopped", "")
        } else if refused {
            w.say("Audiobookshelf did not let wheelsync download.", self.bad());
            screen_text("✗", "not", "allowed")
        } else if let Some(stopped) = stopped {
            let (headline, short) = match stopped {
                Stop::Full => ("The iPod is full.", "full"),
                Stop::Gone => ("The iPod stopped answering.", "no iPod"),
                Stop::Other => ("The sync stopped before it was finished.", "stopped"),
            };
            w.say(headline, self.bad());
            screen_text("✗", short, "")
        } else if other {
            w.say("Done, but not everything worked.", self.bad());
            screen_text("✗", "see below", "")
        } else if missed_songs + missed_episodes > 0 {
            let mut missed = Vec::new();
            if missed_songs > 0 {
                missed.push(plural(missed_songs, "song"));
            }
            if missed_episodes > 0 {
                missed.push(plural(missed_episodes, "episode"));
            }
            w.say(
                format!("Done, but {} did not make it.", missed.join(" and ")),
                self.bad(),
            );
            screen_text(
                "✗",
                &format!("{} missed", count(missed_songs + missed_episodes)),
                "",
            )
        } else if !report.podcasts.unsaved_positions.is_empty() {
            w.say("Done with a bookmark warning. See History.", self.bad());
            screen_text("⚠", "check", "History")
        } else {
            let what = match (report.had_music, report.had_podcasts) {
                _ if report.books_synced + report.books_added > 0 => "iPod",
                (false, true) => "podcasts",
                (true, true) if report.podcasts.added > 0 => "music and podcasts",
                _ => "music",
            };
            w.say(format!("All done. Enjoy your {what}."), self.good());
            if w.roomy {
                w.line(Line::styled(
                    "·  ✦  ·  ♪  ·  ✦  ·  ♫  ·  ✦  ·",
                    self.accent(),
                ));
            }
            screen_text("✓", "all done", "♪")
        };
        let mut counts = Vec::new();
        if report.books_added > 0 {
            counts.push(format!("{} added", plural(report.books_added, "audiobook")));
        }
        if report.books_synced > 0 {
            counts.push(format!("{} synced", plural(report.books_synced, "audiobook position")));
        }
        let p = &report.podcasts;
        if !p.unsaved_positions.is_empty() {
            counts.push(format!("⚠ {} removed with unconfirmed progress (see History)", plural(p.unsaved_positions.len(), "episode")));
        }
        if p.updated_on_server > 0 {
            counts.push(format!(
                "{} sent to Audiobookshelf",
                plural(p.updated_on_server, "listening position")
            ));
        }
        if p.updated_on_ipod > 0 {
            counts.push(format!(
                "{} brought to the iPod",
                plural(p.updated_on_ipod, "listening position")
            ));
        }
        let episodes = p.added.saturating_sub(p.replaced);
        if episodes > 0 {
            counts.push(format!("{} added", plural(episodes, "episode")));
        }
        if p.replaced > 0 {
            counts.push(format!(
                "{} replaced",
                plural(p.replaced, "damaged episode")
            ));
        }
        if p.removed > 0 {
            counts.push(format!("{} removed", plural(p.removed, "episode")));
        }
        let music = &report.music;
        let new = music.added.saturating_sub(music.replaced);
        if new > 0 {
            counts.push(format!("{} added", plural(new, "new song")));
        }
        if music.replaced > 0 {
            counts.push(format!(
                "{} replaced",
                plural(music.replaced, "damaged song")
            ));
        }
        if music.covers > 0 {
            counts.push(format!("{} added", plural(music.covers, "cover")));
        }
        if music.removed > 0 {
            counts.push(format!("{} removed", songs(music.removed)));
        }
        let nothing = counts.is_empty();
        if nothing {
            counts.push(if report.had_podcasts {
                "Nothing needed to be copied.".into()
            } else {
                "Nothing was added.".into()
            });
        }
        w.gap();
        // One to a line while they and what follows them fit.
        let fits = w.lines.len() + counts.len() + 5 <= area.height as usize;
        if fits {
            for line in &counts {
                w.say(format!("✓ {line}"), Style::new());
            }
        } else {
            w.say(counts.join(" · "), Style::new());
        }
        if report.music_skipped {
            w.say("Your music was not copied this time.", bold());
        }
        w.gap();
        let button = self.accent().patch(selected());
        if refused {
            w.say(format!("{CAN_DOWNLOAD} Then try again."), Style::new());
            w.button("Press s to try again", KeyCode::Char('s'), button);
        } else if stopped == Some(Stop::Full) {
            w.say("Remove some songs to make room, then try again.", Style::new());
            let (key, code) = self.ipod_key_label();
            w.button(
                &format!("Press {key} to make room"),
                KeyCode::Char(code),
                button,
            );
        } else if stopped == Some(Stop::Gone) {
            w.say("Unplug it and plug it in again.", Style::new());
            w.button("Press r to look again", KeyCode::Char('r'), button);
        } else if !report.failed.is_empty() {
            w.say("Only what is still missing gets copied.", Style::new());
            w.button("Press s to try again", KeyCode::Char('s'), button);
        } else if report.cancelled {
            w.say("Carry on whenever you like.", Style::new());
            w.button("Press s to carry on", KeyCode::Char('s'), button);
        } else if success {
            w.button("Press e to eject your iPod", KeyCode::Char('e'), button);
            w.say("or Enter to go back.", dim());
        }
        let rest = self.hero(f, area, w, screen, now);
        let Some(report) = &self.summary else { return };
        if report.failed.is_empty() {
            return;
        }
        let failed = report.failed.len();
        // Inside the box's border and padding.
        let width = rest.width.saturating_sub(4) as usize;
        let scroll = &mut self.failed_scroll;
        // Each failure takes several rows, so scroll by failure.
        scroll.height = (rest.height.saturating_sub(2) as usize / 3).max(1);
        scroll.selected = scroll.selected.min(failed - 1);
        let first = scroll.selected;
        let mut lines: Vec<Line> = Vec::new();
        let numbered = usize::from(report.failed[0].name == STOPPED_EARLY);
        for (i, failure) in report.failed.iter().enumerate().skip(first) {
            if lines.len() >= rest.height as usize {
                break;
            }
            let title = if failure.name == STOPPED_EARLY {
                "The sync stopped early".into()
            } else {
                format!("{}. {}", i + 1 - numbered, failure.name)
            };
            lines.push(Line::styled(fit(&title, width), bold()));
            let (plain, detail) = explain(failure);
            for line in wrap(&plain, width.saturating_sub(3)).into_iter().take(4) {
                lines.push(Line::raw(format!("   {line}")));
            }
            if let Some(detail) = detail {
                for line in wrap(detail, width.saturating_sub(3)).into_iter().take(2) {
                    lines.push(Line::styled(format!("   {line}"), dim()));
                }
            }
        }
        let area = self.panel(f, up_to(rest, lines.len() + 2), "What did not work");
        for (y, line) in lines.into_iter().enumerate() {
            put(f, area, y, line);
        }
    }

    fn choice_list(&mut self, f: &mut Frame, area: Rect) {
        let books = self.view == View::Books;
        let positions = !books && self.choosing_positions;
        let heading = if books { "Books · Storyteller" } else if positions {
            "Episode bookmarks · Audiobookshelf"
        } else { "Choose shows · Audiobookshelf" };
        let area = self.panel(f, area, heading);
        let picker = self.picker();
        if picker.rows.is_empty() {
            let message = if self.ipod.is_none() {
                "Connect your iPod and press r."
            } else if self.busy() {
                "Reading library…"
            } else {
                self.books.as_ref().and_then(|b| b.problems.first()).map(String::as_str)
                    .unwrap_or("No audiobooks found.")
            };
            for (i, line) in wrap(message, area.width as usize).into_iter().enumerate() {
                put(f, area, i, line);
            }
            return;
        }
        let checked = picker.rows.iter().filter(|c| c.selected).count();
        let status = if self.running(Op::Select) { "Updating preview…" }
            else if !books { "Unchecked shows leave on next sync" }
            else if picker.dirty() { "Enter saves · Esc discards" }
            else { "Unchecked items stay on the iPod" };
        let summary = if positions {
            "Next sync only · ↑ to server · ↓ to iPod · ⚠ both changed".to_string()
        } else { format!("{checked} of {} selected  ·  {status}", picker.rows.len()) };
        put(f, area, 0, Line::styled(summary, bold()));
        if books && !self.book_positions.is_empty() {
            put(f, area, 1, Line::raw("Next sync only · ↑ to server · ↓ to iPod · ⚠ both changed"));
        }
        let list = below(area, 2);
        let picker = self.picker_mut();
        picker.scroll.follow(picker.rows.len(), list.height as usize);
        let offset = picker.scroll.offset;
        let width = list.width as usize;
        for (y, i) in (offset..self.picker().rows.len()).take(list.height as usize).enumerate() {
            let picker = self.picker();
            let row = &picker.rows[i];
            let current = picker.scroll.selected == i;
            let detail = fit(&row.detail, width.saturating_sub(16).min(52));
            let title = pad(&row.title, width.saturating_sub(8 + text::width(&detail)));
            let mark = if current { "›" } else { " " };
            let label = if positions { format!("{mark} {title}  {detail}") } else {
                format!("{mark} [{}] {title}  {detail}", if row.selected { "x" } else { " " })
            };
            put(f, list, y, Line::styled(label, if current { selected() } else { Style::new() }));
            self.hits.push((Rect { y: list.y + y as u16, height: 1, ..list }, Hit::Line(i)));
        }
    }

    // ---------------------------------------------------------------- Podcasts view

    fn podcasts_view(&mut self, f: &mut Frame, area: Rect, now: Instant) {
        if self.running(Op::Sync) {
            return self.syncing(f, area, now);
        }
        let Some(pod) = &self.pod else { return };
        let spin = self.spinner(now);
        let listed = self.ipod.is_some()
            && self
                .pod_plan()
                .is_some_and(|p| p.has_work() || !p.lines.is_empty());
        if listed {
            return self.podcast_list(f, area);
        }
        let mut w = self.words(area);
        let button = self.accent().patch(selected());
        let looking = self.running(Op::Podcasts) || self.running(Op::OpenIpod);
        let screen = if pod.link == Link::Failed && !looking {
            w.say("Your podcasts can't be reached right now.", self.bad());
            w.gap();
            w.say(
                "Your music is not affected. Check that Audiobookshelf is switched on.",
                Style::new(),
            );
            w.gap();
            w.button("Press Enter to try again", KeyCode::Enter, button);
            if let Some(problem) = &pod.problem {
                w.gap();
                w.say(problem, Style::new());
            }
            screen_text("✗", "no podcasts", "")
        } else if pod.link == Link::NotSignedIn && !looking {
            w.say("Not signed in to Audiobookshelf.", bold());
            w.gap();
            w.say("Your podcasts stay as they are until you do.", Style::new());
            w.gap();
            w.button("Press Enter to sign in", KeyCode::Enter, button);
            screen_text("?", "password", "")
        } else if looking {
            w.say("Looking at your podcasts…", bold());
            if let Some(status) = &self.status {
                w.gap();
                w.say(format!("{spin} {status}"), dim());
            }
            screen_text(spin, "((o))", "")
        } else if self.ipod.is_none() {
            w.say("No iPod to compare with yet.", bold());
            w.gap();
            w.say("Plug it in with its cable, then press r.", Style::new());
            screen_text("?", "no iPod", "")
        } else {
            w.say("Your podcasts are up to date.", self.good());
            w.gap();
            w.say("Nothing to copy, remove or send.", Style::new());
            w.gap();
            w.button("Press Enter to eject", KeyCode::Enter, button);
            screen_text("✓", "up to date", "((o))")
        };
        self.hero(f, area, w, screen, now);
    }

    /// What a podcast sync will do, as a list.
    fn podcast_list(&mut self, f: &mut Frame, area: Rect) {
        let mut w = Words {
            lines: Vec::new(),
            width: (area.width as usize).saturating_sub(4),
            roomy: area.height >= 18,
        };
        let Some(pods) = self.pod_plan() else { return };
        let are = |n| if n == 1 { "is" } else { "are" };
        if pods.episodes > 0 {
            let speed = self.last_speed.unwrap_or(GUESSED_SPEED);
            let time = text::estimate(self.time_for(Scope::Podcasts, speed));
            w.say(
                format!(
                    "{} {} ready to copy ({}, {time})",
                    plural(pods.episodes, "episode"),
                    are(pods.episodes),
                    size(pods.bytes)
                ),
                bold(),
            );
        } else if pods.to_server + pods.to_ipod > 0 {
            w.say("Your listening positions are ready to sync", bold());
        } else if pods.removals() > 0 {
            w.say(
                format!(
                    "{} {} ready to leave your iPod",
                    plural(pods.removals(), "episode"),
                    are(pods.removals())
                ),
                bold(),
            );
        } else if pods.unreadable > 0 {
            w.say("Some podcasts could not be read", self.bad());
        } else {
            w.say("Your podcasts are up to date.", self.good());
        }
        if !pods.others.is_empty() {
            let n = pods.others.len();
            w.fact(format!(
                "{} {} not from Audiobookshelf. Press d to remove {}.",
                plural(n, "episode"),
                are(n),
                if n == 1 { "it" } else { "them" }
            ));
        }
        let has_work = pods.has_work();
        self.say_podcast_changes(&mut w);
        if let (true, Some(ipod)) = (self.short_of_space(Scope::Podcasts), &self.ipod) {
            w.say(
                format!(
                    "▲ Not all of them will fit: only {} free.",
                    size(ipod.space.free)
                ),
                self.bad(),
            );
        }
        if let Some(problem) = &self.sync_problem {
            w.say(
                format!("▲ The last sync did not finish: {problem}"),
                self.bad(),
            );
        }
        if has_work {
            w.gap();
            w.button(
                "▶ Press Enter to sync podcasts only",
                KeyCode::Enter,
                self.accent().patch(selected()),
            );
        }
        let text = inset(below(area, u16::from(area.height >= MARGINS)), 2);
        // The list keeps at least five rows, its border included.
        let used = (w.lines.len() as u16).min(text.height.saturating_sub(5));
        let top = Rect {
            height: used,
            ..text
        };
        for (y, (line, hit)) in w.lines.into_iter().enumerate() {
            if let (Some(hit), true) = (hit, y < top.height as usize) {
                let at = Rect {
                    y: top.y + y as u16,
                    height: 1,
                    width: (line.width() as u16).min(top.width),
                    ..top
                };
                self.hits.push((at, hit));
            }
            put(f, top, y, line);
        }
        let rest = below(
            area,
            u16::from(area.height >= MARGINS) + used + u16::from(area.height >= 18),
        );
        let rows = self.pod_plan().map_or(0, |p| p.lines.len());
        let outer = up_to(rest, rows + 2);
        let inner = self.panel(f, outer, "What will happen");
        let height = inner.height as usize;
        let Some(pod) = &mut self.pod else { return };
        pod.height = height;
        pod.offset = pod.offset.min(rows.saturating_sub(height));
        let offset = pod.offset;
        let Some(pods) = self.pod_plan() else { return };
        let width = inner.width as usize;
        for (y, line) in pods.lines.iter().skip(offset).take(height).enumerate() {
            let line = match line {
                PodLine::Blank => continue,
                PodLine::Heading(heading) => {
                    Line::styled(fit(heading, width), self.accent().patch(bold()))
                }
                PodLine::Problem(problem) => {
                    Line::styled(fit(&format!("▲ {problem}"), width), self.bad())
                }
                PodLine::Group(left, right) => {
                    let left = pad(left, width.saturating_sub(text::width(right) + 1));
                    Line::from(vec![
                        Span::styled(left, bold()),
                        Span::raw(format!(" {right}")),
                    ])
                }
                PodLine::Entry(left, right) => {
                    let room = width.saturating_sub(text::width(right) + 4);
                    Line::from(vec![
                        Span::raw(format!("  {} ", pad(left, room))),
                        Span::styled(format!(" {right}"), dim()),
                    ])
                }
            };
            put(f, inner, y, line);
        }
        // On the lower border: what is out of sight.
        let more = rows.saturating_sub(offset + height);
        if (offset > 0 || more > 0) && outer.height >= 5 {
            let text = match more {
                0 => " ↑ back up ".to_string(),
                n => format!(" ↓ {} below ", plural(n, "more line")),
            };
            let at = Rect {
                x: outer.x + 2,
                y: outer.bottom() - 1,
                width: width_of(&text).min(outer.width.saturating_sub(4)),
                height: 1,
            };
            f.render_widget(Line::styled(text, self.accent()), at);
        }
    }

    // ---------------------------------------------------------------- iPod view

    fn ipod_view(&mut self, f: &mut Frame, area: Rect, now: Instant) {
        let Some(ipod) = &self.ipod else {
            let mut w = self.words(area);
            let screen = if self.running(Op::OpenIpod) {
                w.say("Looking for your iPod…", bold());
                screen_text(self.spinner(now), "looking", "")
            } else if self.ejected {
                w.say("Your iPod is ejected.", bold());
                w.gap();
                w.say(
                    "To see its songs again, plug it in and press r.",
                    Style::new(),
                );
                screen_text("✓", "safe to", "unplug")
            } else {
                w.say("No iPod to show yet.", bold());
                w.gap();
                w.say("Plug it in with its cable, then press r.", Style::new());
                screen_text("?", "no iPod", "")
            };
            self.hero(f, area, w, screen, now);
            return;
        };
        let kind = if self.showing_books { "Audiobooks" } else { "Songs" };
        let title = format!("{kind} on {} ({})", ipod.name, ipod.model);
        let free = format!("{} free", size(ipod.space.free));
        let area = self.panel(f, area, &title);
        let width = area.width as usize;
        let marked = if self.marks.is_empty() {
            String::new()
        } else {
            format!("  ·  {} marked", count(self.marks.len()))
        };
        let shown = format!(
            "{} of {}{marked}",
            count(self.filtered.len()),
            if self.showing_books { plural(self.rows.len(), "audiobook") } else { songs(self.rows.len()) }
        );
        put(
            f,
            area,
            0,
            Line::from(vec![
                Span::styled(pad(&shown, width.saturating_sub(free.len())), bold()),
                Span::styled(free, dim()),
            ]),
        );
        let mut top = 1;
        if self.editing_filter || !self.filter.is_empty() {
            // Show the end of a long filter, where the typing happens.
            let mut shown: &str = &self.filter;
            while text::width(shown) > width.saturating_sub(10) {
                let mut chars = shown.chars();
                chars.next();
                shown = chars.as_str();
            }
            let cursor = if self.editing_filter { "_" } else { "" };
            put(
                f,
                area,
                1,
                Line::styled(format!("Find: {shown}{cursor}"), self.accent()),
            );
            top = 2;
        }
        let noted = self.any_note;
        // "[x]", three columns, the note and the length, separated by spaces.
        let columns = |w: usize| {
            let free = w.saturating_sub(3 + 8 + 3 + if noted { 10 } else { 0 });
            let artist = free * 3 / 10;
            let album = free * 3 / 10;
            (artist, album, free - artist - album)
        };
        let (artist, album, title) = if self.showing_books {
            (0, 0, width.saturating_sub(27 + if noted { 10 } else { 0 }))
        } else {
            columns(width.saturating_sub(2))
        };
        let note_head = if noted { " Note     " } else { "" };
        if self.filtered.is_empty() {
            let text = if self.rows.is_empty() && self.showing_books {
                "No audiobooks on this iPod. Press b for songs.".into()
            } else if self.rows.is_empty() {
                "No songs on this iPod yet. Press 1 to copy music onto it.".into()
            } else {
                format!("Nothing matches \"{}\". Esc shows all {}.", self.filter, kind.to_lowercase())
            };
            for (i, line) in wrap(&text, width).into_iter().enumerate() {
                put(f, area, top + 1 + i, line);
            }
            return;
        }
        put(
            f,
            area,
            top,
            Line::styled(
                if self.showing_books {
                    format!("      {} {:>10}{note_head} Bookmark", pad("Title", title), "Size")
                } else { format!(
                    "      {} {} {}{note_head}    Time",
                    pad("Artist", artist),
                    pad("Album", album),
                    pad("Title", title)
                ) },
                Style::new().add_modifier(Modifier::UNDERLINED),
            ),
        );
        let area = below(area, top as u16 + 1);
        let (height, len) = (area.height as usize, self.filtered.len());
        self.ipod_scroll.follow(len, height);
        let only = self.plan.as_ref().map(|p| &p.only);
        for (y, i) in (self.ipod_scroll.offset..len).take(height).enumerate() {
            let row = &self.rows[self.filtered[i]];
            let current = i == self.ipod_scroll.selected;
            let (note, style) = if row.damaged {
                ("damaged", self.bad())
            } else if only.is_some_and(|o| o.contains(&row.dbid)) {
                ("only iPod", self.accent())
            } else if row.no_cover {
                ("no cover", dim())
            } else {
                ("", Style::new())
            };
            let prefix = format!(
                "{} {}",
                if current { "›" } else { " " },
                if self.marks.contains(&row.dbid) {
                    "[x]"
                } else {
                    "[ ]"
                },
            );
            let main = if let Some(bytes) = row.book_size {
                format!("{prefix} {} {:>10}", pad(&row.title, title), size(bytes))
            } else {
                format!("{prefix} {} {} {}", pad(&row.artist, artist), pad(&row.album, album), pad(&row.title, title))
            };
            let note = if noted {
                format!(" {}", pad(note, 9))
            } else {
                String::new()
            };
            let time = if self.showing_books {
                format!(" {:>8}", text::length(row.duration_ms))
            } else {
                format!(" {:>7}", text::length(row.duration_ms))
            };
            let line = if current {
                Line::styled(format!("{main}{note}{time}"), selected())
            } else {
                Line::from(vec![
                    Span::raw(main),
                    Span::styled(note, style),
                    Span::raw(time),
                ])
            };
            let at = Rect {
                y: area.y + y as u16,
                height: 1,
                ..area
            };
            self.hits.push((at, Hit::Line(i)));
            put(f, area, y, line);
        }
    }

    // ---------------------------------------------------------------- History view

    fn log_view(&mut self, f: &mut Frame, area: Rect) {
        let area = self.panel(f, area, "What has happened");
        let width = area.width as usize;
        let height = area.height as usize;
        if self.log.is_empty() {
            put(f, area, 0, "Nothing yet.");
            return;
        }
        let scroll = self.log_scroll.min(self.log.len() - 1);
        // Newest at the bottom: collect upwards until the view is full.
        let mut lines: Vec<(bool, String)> = Vec::new();
        for entry in self.log.iter().rev().skip(scroll) {
            let at = entry.at.as_secs();
            let kind = if entry.error { "Error: " } else { "" };
            let wrapped = wrap(&format!("{kind}{}", entry.text), width.saturating_sub(8));
            for (i, line) in wrapped.into_iter().enumerate().rev() {
                let time = if i == 0 {
                    format!("{:>4}:{:02}", at / 60, at % 60)
                } else {
                    " ".repeat(7)
                };
                lines.push((entry.error, format!("{time} {line}")));
            }
            if lines.len() >= height {
                break;
            }
        }
        lines.truncate(height);
        for (y, (is_error, line)) in lines.into_iter().rev().enumerate() {
            let style = if is_error { self.bad() } else { Style::new() };
            put(f, area, y, Line::styled(line, style));
        }
    }

    // ---------------------------------------------------------------- boxes on top

    /// A cleared, bordered box in the middle of the screen; returns its inside.
    fn dialog(&self, f: &mut Frame, title: &str, width: u16, height: u16) -> Rect {
        let area = f.area();
        let width = area.width.min(width);
        let height = height.min(area.height);
        let rect = Rect {
            x: (area.width - width) / 2,
            y: (area.height - height) / 2,
            width,
            height,
        };
        // A wide character cut in half by the box would shift its border.
        if rect.x > 0 {
            let buffer = f.buffer_mut();
            for y in rect.top()..rect.bottom() {
                if text::width(buffer[(rect.x - 1, y)].symbol()) > 1 {
                    buffer[(rect.x - 1, y)].set_symbol(" ");
                }
            }
        }
        f.render_widget(Clear, rect);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(self.accent())
            .title(Line::styled(title.to_string(), bold()));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        inset(inner, 1)
    }

    fn confirm_box(&mut self, f: &mut Frame) {
        let Some(confirm) = &self.confirm else { return };
        let text = match &confirm.question {
            Question::Sync(scope) => {
                let bytes = self.bytes_for(*scope);
                let free = self.ipod.as_ref().map_or(0, |i| i.space.free);
                format!(
                    "Not all of them will fit: {} to copy, {} free. Start anyway and copy as \
                     many as fit?",
                    size(bytes),
                    size(free)
                )
            }
            Question::Remove { dbids, hidden } => {
                let hidden = if *hidden > 0 {
                    format!(" ({} of them hidden by the search)", count(*hidden))
                } else {
                    String::new()
                };
                if self.showing_books {
                    let what = if dbids.len() == 1 {
                        self.rows.iter().find(|r| r.dbid == dbids[0])
                            .map(|r| format!("“{}”", fit(&r.title, 40)))
                            .unwrap_or_else(|| "1 audiobook".into())
                    } else {
                        plural(dbids.len(), "audiobook")
                    };
                    format!("Remove {what} from the iPod{hidden}? Local files and bookmarks will be lost. Storyteller stays unchanged.")
                } else { format!(
                    "Remove {} from the iPod{hidden}? This cannot be undone.",
                    songs(dbids.len())
                ) }
            }
            Question::RemoveOthers(dbids) => format!(
                "Remove {} that {} not from Audiobookshelf? This cannot be undone.",
                plural(dbids.len(), "episode"),
                if dbids.len() == 1 { "is" } else { "are" }
            ),
            Question::Eject => "Eject the iPod?".into(),
            Question::Quit => "A sync is running. Stop it and quit?".into(),
        };
        let yes = confirm.yes;
        let inner = self.dialog(f, " Please confirm ", 56, 9);
        f.render_widget(
            Paragraph::new(text).wrap(Wrap { trim: true }),
            Rect {
                height: inner.height.min(3),
                ..inner
            },
        );
        let button = |name: &str, on: bool| {
            if on {
                Span::styled(
                    format!("> {name} <"),
                    self.accent().patch(selected()).patch(bold()),
                )
            } else {
                Span::raw(format!("  {name}  "))
            }
        };
        let row = Line::from(vec![
            button("No", !yes),
            Span::raw("   "),
            button("Yes", yes),
        ]);
        put(f, inner, 4, row);
        put(
            f,
            inner,
            6,
            Line::styled("y yes, n no, or ← → and then Enter", dim()),
        );
        let at = |x: u16, width: u16| Rect {
            x: inner.x + x,
            y: inner.y + 4,
            width,
            height: 1,
        };
        self.hits.push((at(0, 6), Hit::Answer(false)));
        self.hits.push((at(9, 7), Hit::Answer(true)));
    }

    fn prompt_box(&mut self, f: &mut Frame) {
        let Some(Prompt {
            which,
            retry,
            value,
            remember,
            on_checkbox,
        }) = &self.prompt
        else {
            return;
        };
        let (title, label, thing, extra) = match which {
            Login::Navidrome => (
                " Music server password ",
                "Password for your music server:".to_string(),
                "password",
                None,
            ),
            Login::Ssh => (
                " SSH password ",
                "Password to log in to the server computer:".to_string(),
                "password",
                Some("An SSH key is safer than a stored password."),
            ),
            Login::Audiobookshelf { user: Some(user) } => (
                " Audiobookshelf password ",
                format!("Password for {} (your podcasts):", text::clean(user)),
                "password",
                None,
            ),
            Login::Audiobookshelf { user: None } => (
                " Audiobookshelf API key ",
                "API key for your podcasts:".to_string(),
                "API key",
                Some("Make one in Audiobookshelf: Settings, API Keys."),
            ),
        };
        let height = 9 + u16::from(*retry) + u16::from(extra.is_some());
        let podcasts = matches!(which, Login::Audiobookshelf { .. });
        let inner = self.dialog(f, title, 56, height);
        let mut lines = Vec::new();
        if *retry {
            lines.push(Line::styled(
                format!("That {thing} was refused, try again."),
                self.bad(),
            ));
        }
        lines.push(Line::raw(fit(&label, inner.width as usize)));
        // Only the number of characters is shown.
        let dots = value
            .chars()
            .count()
            .min((inner.width as usize).saturating_sub(4));
        let cursor = if *on_checkbox { "" } else { "_" };
        lines.push(Line::raw(format!("> {}{cursor}", "•".repeat(dots))));
        lines.push(Line::raw(""));
        let checkbox = lines.len();
        lines.push(Line::styled(
            format!(
                "[{}] Remember it on this computer",
                if *remember { "x" } else { " " }
            ),
            if *on_checkbox {
                selected()
            } else {
                Style::new()
            },
        ));
        if let Some(extra) = extra {
            lines.push(Line::raw(extra));
        }
        lines.push(Line::raw(""));
        let esc = if podcasts {
            "Enter signs in, Esc leaves the podcasts out."
        } else {
            "Enter signs in, Esc cancels."
        };
        lines.push(Line::styled(esc, dim()));
        lines.push(Line::styled("To remember it: Tab, then Space.", dim()));
        for (y, line) in lines.into_iter().enumerate() {
            put(f, inner, y, line);
        }
        if checkbox < inner.height as usize {
            self.hits.push((
                Rect {
                    y: inner.y + checkbox as u16,
                    height: 1,
                    ..inner
                },
                Hit::Remember,
            ));
        }
    }

    fn help_box(&self, f: &mut Frame) {
        let mut lines: Vec<(&str, &str)> = vec![
            ("Copy to the iPod", ""),
            ("  Enter, s", "start copying"),
            ("  c, Esc", "stop (what was copied stays)"),
            ("  ↓ ↑, Enter", "look through new songs, open an album"),
        ];
        if self.books_configured {
            if self.pod.is_some() {
                lines.push(("  Podcasts: p", "choose shows"));
            }
            lines.push(("  Books", "Space selects, Enter saves or syncs"));
            lines.push(("Tidy up the iPod", ""));
        } else if self.pod.is_some() {
            lines.extend([
                ("Podcasts only (screen 2)", ""),
                ("  Enter, s", "sync just the podcasts   p  choose shows"),
                ("Tidy up the iPod (screen 3)", ""),
            ]);
        } else {
            lines.push(("Tidy up the iPod (screen 2)", ""));
        }
        lines.extend([
            ("  b, /", "switch books and songs; find"),
            ("  Space, a, u", "mark one, all shown, none"),
            ("  o, d", "mark those not on the server; remove"),
            ("Anywhere", ""),
        ]);
        if self.pod.is_some() {
            lines.extend([
                (if self.books_configured { "  1-5, Tab" } else { "  1-4, Tab" }, "screens        r  check again"),
                ("  e", "eject          q  quit (Ctrl+C)"),
                ("Copying never removes songs. Finished episodes leave.", ""),
            ]);
        } else {
            lines.extend([
                (if self.books_configured { "  1-4, Tab" } else { "  1 2 3, Tab" }, "screens        r  check again"),
                ("  e", "eject          q  quit (Ctrl+C)"),
                ("Copying never removes songs; damaged ones are renewed.", ""),
                ("Podcasts? Add [audiobookshelf] to the config file.", ""),
            ]);
        }
        let headings = lines.iter().filter(|l| !l.0.starts_with(' ')).count();
        let roomy = f.area().height as usize > lines.len() + headings;
        let height = lines.len() + if roomy { headings + 1 } else { 2 };
        let inner = self.dialog(f, " Help · any key closes ", 60, height as u16);
        let mut y = 0;
        for (key, what) in lines {
            // A heading starts at the margin.
            if roomy && y > 0 && !key.starts_with(' ') {
                y += 1;
            }
            let line = if what.is_empty() {
                Line::styled(key, self.accent().patch(bold()))
            } else {
                Line::from(vec![Span::styled(pad(key, 17), bold()), Span::raw(what)])
            };
            put(f, inner, y, line);
            y += 1;
        }
    }
}

/// The top of `area`, at most `rows` high but never so low that a box loses its border.
fn up_to(area: Rect, rows: usize) -> Rect {
    Rect {
        height: area.height.min(rows.max(5).min(u16::MAX as usize) as u16),
        ..area
    }
}

fn width_of(s: &str) -> u16 {
    text::width(s) as u16
}

/// Whether the player fits beside the text.
fn has_art(area: Rect) -> bool {
    area.width >= 72 && area.height >= 18
}

fn only_note(w: &mut Words, only: usize) {
    if only == 0 {
        return;
    }
    let (are, they) = if only == 1 {
        ("is", "It stays")
    } else {
        ("are", "They stay")
    };
    w.gap();
    w.say(
        format!("{} {are} only on this iPod. {they}.", songs(only)),
        dim(),
    );
}
