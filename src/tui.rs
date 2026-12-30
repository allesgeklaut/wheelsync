//! Terminal interface. Draws state and sends commands; does no I/O of its own.
use crate::app::{Command, Event};
use anyhow::{Context, Result};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, DisableMouseCapture, Event as TermEvent, MouseEventKind};
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::crossterm::{cursor, execute};
use ratatui::Terminal;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod podcasts;
mod state;
mod text;
mod view;

#[cfg(test)]
mod podcast_tests;
#[cfg(test)]
mod tests;

use state::State;

/// How often the worker's messages are looked for.
const BUSY_WAIT: Duration = Duration::from_millis(100);
const IDLE_WAIT: Duration = Duration::from_millis(250);
/// Report button presses and the wheel, in the SGR form. Unlike the usual "mouse
/// capture" this leaves out movement, so a moving mouse costs nothing.
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1006h";

pub fn run(
    commands: Sender<Command>,
    events: Receiver<Event>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let guard = TerminalGuard::new().context("cannot set up the terminal")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = event_loop(&mut terminal, &commands, &events, cancel.clone(), &guard);
    if result.is_err() {
        // The screen is gone; let a running sync stop cleanly.
        cancel.store(true, Ordering::SeqCst);
    }
    let _ = commands.send(Command::Quit);
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    commands: &Sender<Command>,
    events: &Receiver<Event>,
    cancel: Arc<AtomicBool>,
    guard: &TerminalGuard,
) -> Result<()> {
    let mut state = State::new(cancel);
    state.color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut outgoing = state.start();
    // Something changed since the last drawing, and whether it was the user's doing.
    let (mut dirty, mut urgent) = (true, true);
    let mut drawn = Instant::now();
    loop {
        for command in outgoing.drain(..) {
            if commands.send(command).is_err() {
                state.disconnected();
                dirty = true;
            }
        }
        // Bounded, so a flood of events cannot stop drawing and key handling.
        for _ in 0..1000 {
            match events.try_recv() {
                Ok(e) => state.handle_event(e),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !state.dead {
                        state.disconnected();
                        dirty = true;
                    }
                    break;
                }
            }
            dirty = true;
        }
        if let Some(message) = guard.background_panic() {
            state.log_error(message);
            dirty = true;
        }
        if state.should_quit() {
            return Ok(());
        }
        if state.animating() && drawn.elapsed() >= view::FRAME {
            dirty = true;
        }
        // News from the worker redraws at most once per frame; keys are answered at once.
        if dirty && (urgent || drawn.elapsed() >= view::FRAME) {
            terminal.draw(|f| state.draw(f))?;
            drawn = Instant::now();
            (dirty, urgent) = (false, false);
        }
        let wait = if dirty || state.busy() {
            BUSY_WAIT
        } else {
            IDLE_WAIT
        };
        if event::poll(wait)? {
            // Take everything queued (a paste arrives as many keys) before drawing again.
            loop {
                let acted = match event::read()? {
                    TermEvent::Key(key) => {
                        outgoing.extend(state.handle_key(key));
                        true
                    }
                    TermEvent::Mouse(mouse) if mouse.kind != MouseEventKind::Moved => {
                        outgoing.extend(state.handle_mouse(mouse));
                        true
                    }
                    TermEvent::Resize(..) => true,
                    _ => false,
                };
                dirty |= acted;
                urgent |= acted;
                if state.should_quit() || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
    }
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

/// Raw mode, the alternate screen and mouse reports, undone on drop and on a panic of this thread.
///
/// A panic in another thread (the worker) must not restore the terminal under the
/// running interface, so it is only recorded and shown in the log.
struct TerminalGuard {
    previous: Arc<PanicHook>,
    background: Arc<Mutex<Option<String>>>,
}

/// The terminal is in our hands and still has to be given back.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// Only the first call does anything: leaving the alternate screen a second time would
/// move the cursor back over a panic message.
fn restore_terminal() {
    if !TAKEN.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = execute!(
        io::stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        cursor::Show
    );
    let _ = disable_raw_mode();
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        let previous: Arc<PanicHook> = Arc::new(std::panic::take_hook());
        let background = Arc::new(Mutex::new(None));
        let guard = Self {
            previous: previous.clone(),
            background: background.clone(),
        };
        let ui = std::thread::current().id();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == ui {
                restore_terminal();
                previous(info);
            } else if let Ok(mut slot) = background.lock() {
                *slot = Some(format!("Something went wrong inside wheelsync: {info}"));
            }
        }));
        TAKEN.store(true, Ordering::SeqCst);
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Clear(ClearType::All),
            cursor::Hide
        )?;
        io::stdout().write_all(MOUSE_ON)?;
        io::stdout().flush()?;
        Ok(guard)
    }

    fn background_panic(&self) -> Option<String> {
        self.background.lock().ok()?.take()
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
        // The hook cannot be changed while panicking.
        if !std::thread::panicking() {
            let previous = self.previous.clone();
            std::panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}
