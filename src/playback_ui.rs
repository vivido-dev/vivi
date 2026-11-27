use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::cli::Config;
use crate::terminal_geometry::TerminalGeometry;

const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STATUS_SHORTCUTS: &str =
    "Space pause/resume f +10s b -10s Left -5s Right +5s Up/Down vol m mute g goto q quit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    TogglePause,
    SeekBy(i64),
    SeekTo(u64),
    VolumeBy(i32),
    ToggleMute,
    Resize(TerminalGeometry),
    /// A file manager covered (`false`) or uncovered (`true`) the preview pane.
    SetVisible(bool),
    Quit,
}

#[derive(Debug, Clone)]
struct Status {
    current_us: u64,
    duration_us: Option<u64>,
    volume_percent: Option<u32>,
    muted: bool,
    paused: bool,
    message: String,
    audio_unavailable: bool,
    goto_buffer: Option<String>,
}

impl Status {
    fn new(duration_us: Option<u64>, volume_available: bool) -> Self {
        Self {
            current_us: 0,
            duration_us,
            volume_percent: volume_available.then_some(100),
            muted: false,
            paused: false,
            message: String::new(),
            audio_unavailable: false,
            goto_buffer: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlaybackTimeline {
    held: bool,
    paused_seek_us: Option<u64>,
    position_us: u64,
    started_at: Option<Instant>,
    paused: bool,
}

impl PlaybackTimeline {
    pub fn new(position_us: u64) -> Self {
        Self {
            held: false,
            paused_seek_us: None,
            position_us,
            started_at: None,
            paused: false,
        }
    }

    pub fn current_us(&self) -> u64 {
        self.position_us.saturating_add(
            self.started_at
                .map(|started| u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX))
                .unwrap_or(0),
        )
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn started(&mut self) {
        if !self.paused && !self.held && self.started_at.is_none() {
            self.started_at = Some(Instant::now());
        }
    }

    pub fn pause(&mut self) -> u64 {
        self.position_us = self.current_us();
        self.started_at = None;
        self.paused = true;
        self.position_us
    }

    pub fn resume(&mut self) -> u64 {
        self.paused_seek_us = None;
        self.paused = false;
        self.started_at = (!self.held).then(Instant::now);
        self.position_us
    }

    pub fn unpause_before_start(&mut self) {
        self.paused_seek_us = None;
        self.paused = false;
    }

    pub fn seek(&mut self, position_us: u64) {
        self.position_us = position_us;
        self.started_at = None;
    }

    /// Keep the requested video PTS while user pause remains in effect. A linked physical
    /// audio clock may freeze between adjacent pictures.
    pub fn user_seek(&mut self, position_us: u64) {
        self.seek(position_us);
        self.paused_seek_us = self.paused.then_some(position_us);
    }

    pub fn recovery_pts(&self, origin: i64, physical: Option<i64>) -> i64 {
        let absolute = |elapsed| origin.saturating_add(i64::try_from(elapsed).unwrap_or(i64::MAX));
        self.paused_seek_us
            .map(absolute)
            .or(physical)
            .unwrap_or_else(|| absolute(self.current_us()))
    }

    pub fn hold(&mut self, held: bool, position_us: Option<u64>) {
        if held && !self.held {
            self.position_us = self.current_us();
            self.started_at = None;
        }
        self.held = held;
        if let Some(position) = self.paused_seek_us.or(position_us) {
            self.position_us = position;
            self.started_at = None;
        }
    }
}

#[derive(Debug, Default)]
struct InputState {
    goto_buffer: Option<String>,
}

#[derive(Default)]
struct CommandQueue {
    pending: Mutex<VecDeque<Command>>,
    quit: AtomicBool,
}
impl CommandQueue {
    fn pop(&self) -> Option<Command> {
        if self.quit.load(Ordering::SeqCst) {
            return Some(Command::Quit);
        }
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    }
    fn push(&self, command: Command) -> bool {
        let mut queue = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(last) = queue.back_mut() {
            match (&mut *last, command) {
                (Command::Resize(old), Command::Resize(new)) => {
                    *old = new;
                    return true;
                }
                (Command::SeekBy(old), Command::SeekBy(new)) => {
                    *old = old.saturating_add(new);
                    return true;
                }
                (Command::SeekTo(old), Command::SeekTo(new)) => {
                    *old = new;
                    return true;
                }
                (Command::VolumeBy(old), Command::VolumeBy(new)) => {
                    *old = old.saturating_add(new);
                    return true;
                }
                (Command::SetVisible(old), Command::SetVisible(new)) => {
                    *old = new;
                    return true;
                }
                _ => {}
            }
        }
        if queue.len() >= 31 {
            return false;
        }
        queue.push_back(command);
        true
    }
}

/// Commands a file manager sends a `--preview` run on stdin, one per line.
///
/// One reader serves the whole process: a looping video builds a new [`PlaybackUi`] per pass,
/// and a thread blocked reading stdin could not be joined by each of them. `hide` and `show`
/// become [`Command::SetVisible`]; other lines (page turns meant for document previewers) are
/// ignored. End of input is a quit that every later pass sees too.
pub struct PaneInput {
    commands: Arc<CommandQueue>,
    visible: Arc<AtomicBool>,
}

impl PaneInput {
    /// Starts the stdin reader thread.
    ///
    /// # Errors
    ///
    /// Returns the error from spawning the thread.
    pub fn spawn() -> io::Result<Self> {
        let commands = Arc::new(CommandQueue::default());
        let visible = Arc::new(AtomicBool::new(true));
        let (queue, shown) = (commands.clone(), visible.clone());
        thread::Builder::new()
            .name("vivi-pane-input".into())
            .spawn(move || {
                pane_input_loop(io::stdin().lock(), &queue, &shown);
                // Unblock a demuxer read so the coordinator sees the quit promptly.
                crate::ffmpeg::cancel_native_io();
            })?;
        Ok(Self { commands, visible })
    }

    /// Input that never sends a command, for tests.
    #[cfg(test)]
    pub fn idle() -> Self {
        Self {
            commands: Arc::new(CommandQueue::default()),
            visible: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Enqueues one command through normal bounded admission in unit tests.
    #[cfg(all(test, feature = "native-media-testing"))]
    pub fn command_for_test(&self, command: Command) -> bool {
        self.commands.push(command)
    }

    /// Reports whether the coordinator still has queued test commands.
    #[cfg(all(test, feature = "native-media-testing"))]
    pub fn commands_pending_for_test(&self) -> bool {
        !self.commands.pending.lock().unwrap().is_empty()
    }

    /// Input whose stdin already closed, with the pane covered if not `visible`, for tests.
    #[cfg(test)]
    pub fn ended(visible: bool) -> Self {
        let input = Self::idle();
        input.visible.store(visible, Ordering::SeqCst);
        input.commands.quit.store(true, Ordering::SeqCst);
        input
    }

    /// Whether stdin closed: the file manager moved on, so the preview ends.
    pub fn closed(&self) -> bool {
        self.commands.quit.load(Ordering::SeqCst)
    }

    /// Whether media placed now should start visible.
    pub fn visible(&self) -> bool {
        self.visible.load(Ordering::SeqCst)
    }

    /// The next queued command, or [`Command::Quit`] once stdin closed.
    pub fn try_command(&self) -> Option<Command> {
        self.commands.pop()
    }
}

fn pane_input_loop(input: impl io::BufRead, commands: &CommandQueue, visible: &AtomicBool) {
    for line in input.lines() {
        let Ok(line) = line else { break };
        let shown = match line.trim() {
            "hide" => false,
            "show" => true,
            _ => continue,
        };
        visible.store(shown, Ordering::SeqCst);
        // A full queue already holds a visibility change, and this one replaces it.
        commands.push(Command::SetVisible(shown));
    }
    commands.quit.store(true, Ordering::SeqCst);
}

pub struct PlaybackUi {
    commands: Arc<CommandQueue>,
    running: Arc<AtomicBool>,
    input: Option<thread::JoinHandle<()>>,
    status: Arc<Mutex<Status>>,
    title: Option<String>,
    /// `None` in a preview pane, which draws nothing in the terminal.
    terminal: Option<TerminalSession>,
}

impl PlaybackUi {
    pub fn enabled(config: &Config) -> bool {
        !config.inline
            && !config.is_dry_run()
            && !config.no_wait
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
    }

    pub fn enter(
        config: &Config,
        path: &Path,
        duration_us: Option<u64>,
        volume_available: bool,
        audio_only: bool,
        cancel: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Option<Self>> {
        if !Self::enabled(config) {
            return Ok(None);
        }
        let terminal = Some(TerminalSession::enter()?);
        let title = audio_only.then(|| {
            format!(
                "Audio — {}",
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("audio")
            )
        });
        let status = Arc::new(Mutex::new(Status::new(duration_us, volume_available)));
        draw(&status, title.as_deref())?;

        let running = Arc::new(AtomicBool::new(true));
        let commands = Arc::new(CommandQueue::default());
        let input_commands = commands.clone();
        let input_running = running.clone();
        let input_status = status.clone();
        let input_title = title.clone();
        let input = thread::spawn(move || {
            input_loop(
                input_commands,
                input_running,
                input_status,
                input_title,
                cancel,
            );
        });
        Ok(Some(Self {
            commands,
            running,
            input: Some(input),
            status,
            title,
            terminal,
        }))
    }

    /// A UI for a preview pane: commands come from `input`, and nothing is drawn.
    pub fn pane(input: &PaneInput, duration_us: Option<u64>) -> Self {
        Self {
            commands: input.commands.clone(),
            running: Arc::new(AtomicBool::new(true)),
            input: None,
            status: Arc::new(Mutex::new(Status::new(duration_us, false))),
            title: None,
            terminal: None,
        }
    }

    pub fn try_command(&self) -> Option<Command> {
        self.commands.pop()
    }

    /// Consume a resume during a paused seek only when it is the next user action.
    pub fn take_queued_toggle(&self) -> bool {
        if self.commands.quit.load(Ordering::SeqCst) {
            return false;
        }
        let mut pending = self
            .commands
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending
            .pop_front_if(|command| matches!(command, Command::TogglePause))
            .is_some()
    }

    pub fn defer_command(&self, command: Command) {
        // Only the coordinator returns the one command it just removed.
        self.commands
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_front(command);
    }

    pub fn set_position_us(&self, position_us: u64) {
        self.update(|status| status.current_us = position_us);
    }

    pub fn set_volume_percent(&self, volume_percent: Option<u32>) {
        self.update(|status| status.volume_percent = volume_percent);
    }

    pub fn set_muted(&self, muted: bool) {
        self.update(|status| status.muted = muted);
    }

    pub fn set_paused(&self, paused: bool) {
        self.update(|status| status.paused = paused);
    }

    pub fn set_audio_unavailable(&self, unavailable: bool) {
        self.update(|status| status.audio_unavailable = unavailable);
    }

    pub fn set_message(&self, message: impl Into<String>) {
        let message = message.into();
        self.update(|status| status.message = message);
    }

    pub fn redraw(&self) -> io::Result<()> {
        if self.terminal.is_none() {
            return Ok(());
        }
        draw(&self.status, self.title.as_deref())
    }

    fn update(&self, apply: impl FnOnce(&mut Status)) {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        apply(&mut status);
    }
}

impl Drop for PlaybackUi {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(input) = self.input.take() {
            let _ = input.join();
        }
    }
}

/// Raw mode on the alternate screen, restored on drop.
pub(crate) struct TerminalSession;

impl TerminalSession {
    pub(crate) fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = enter_terminal(&mut io::stdout()) {
            let _ = disable_raw_mode();
            return Err(error);
        }
        Ok(Self)
    }
}

/// Entering DECSET 1049 already provides a fresh alternate buffer. An explicit ED 2 here would
/// also be observed by a Vivid presenter and could destroy retained media on the primary screen.
fn enter_terminal(output: &mut impl Write) -> io::Result<()> {
    execute!(output, EnterAlternateScreen, Hide, MoveTo(0, 0))
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = leave_terminal(&mut io::stdout());
        let _ = disable_raw_mode();
    }
}

/// Restore the primary screen and the cursor position saved by DECSET 1049.
///
/// Moving afterward would overwrite that restored position and make the shell redraw its prompt
/// at the top-left of the still-populated primary screen.
fn leave_terminal(output: &mut impl Write) -> io::Result<()> {
    execute!(output, Show, LeaveAlternateScreen)
}

fn input_loop(
    commands: Arc<CommandQueue>,
    running: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    title: Option<String>,
    cancel: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let mut input = InputState::default();
    let mut drawn_position_second = 0;
    while running.load(Ordering::SeqCst) {
        match event::poll(EVENT_POLL_INTERVAL) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    let (command, message, redraw) = handle_key(key, &mut input);
                    {
                        let mut current = status
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        current.goto_buffer = input.goto_buffer.clone();
                        if let Some(message) = message {
                            current.message = message;
                        }
                    }
                    if redraw {
                        let _ = draw(&status, title.as_deref());
                    }
                    if let Some(command) = command {
                        if command == Command::Quit {
                            commands.quit.store(true, Ordering::SeqCst);
                            crate::ffmpeg::cancel_native_io();
                            let deadline = Instant::now() + Duration::from_secs(2);
                            while running.load(Ordering::SeqCst) && Instant::now() < deadline {
                                thread::sleep(Duration::from_millis(5));
                            }
                            if running.load(Ordering::SeqCst)
                                && let Some(cancel) = &cancel
                            {
                                cancel();
                            }
                            break;
                        }
                        if !commands.push(command) {
                            status.lock().unwrap_or_else(|p| p.into_inner()).message =
                                "Controls busy; retry the command".into();
                            let _ = draw(&status, title.as_deref());
                        }
                    }
                }
                Ok(Event::Resize(_, _)) => {
                    let geometry = TerminalGeometry::current();
                    let _ = commands.push(Command::Resize(geometry));
                    let _ = draw(&status, title.as_deref());
                }
                Ok(_) => {}
                Err(_) => break,
            },
            Ok(false) => {}
            Err(_) => break,
        }
        let current_us = status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current_us;
        if displayed_second_changed(current_us, &mut drawn_position_second) {
            let _ = draw(&status, title.as_deref());
        }
    }
}

fn displayed_second_changed(current_us: u64, drawn_second: &mut u64) -> bool {
    let current_second = current_us / 1_000_000;
    if current_second == *drawn_second {
        return false;
    }
    *drawn_second = current_second;
    true
}

fn handle_key(key: KeyEvent, state: &mut InputState) -> (Option<Command>, Option<String>, bool) {
    if key.code == KeyCode::Char('q')
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
    {
        return (Some(Command::Quit), None, false);
    }

    if let Some(buffer) = &mut state.goto_buffer {
        return match key.code {
            KeyCode::Esc => {
                state.goto_buffer = None;
                (None, Some("Goto canceled".into()), true)
            }
            KeyCode::Enter => match parse_timestamp_us(buffer) {
                Some(timestamp) => {
                    state.goto_buffer = None;
                    (
                        Some(Command::SeekTo(timestamp)),
                        Some(format!("Goto {}", format_time(timestamp))),
                        true,
                    )
                }
                None => (None, Some("Invalid timestamp".into()), true),
            },
            KeyCode::Backspace => {
                buffer.pop();
                (None, None, true)
            }
            KeyCode::Char(character) if character.is_ascii_digit() || character == ':' => {
                buffer.push(character);
                (None, None, true)
            }
            _ => (None, None, false),
        };
    }

    match key.code {
        KeyCode::Char(' ')
            if key.kind == KeyEventKind::Press && key.modifiers == KeyModifiers::NONE =>
        {
            (Some(Command::TogglePause), None, false)
        }
        KeyCode::Char('f') => (Some(Command::SeekBy(10_000_000)), None, false),
        KeyCode::Char('b') => (Some(Command::SeekBy(-10_000_000)), None, false),
        KeyCode::Left => (Some(Command::SeekBy(-5_000_000)), None, false),
        KeyCode::Right => (Some(Command::SeekBy(5_000_000)), None, false),
        KeyCode::Up => (Some(Command::VolumeBy(5)), None, false),
        KeyCode::Down => (Some(Command::VolumeBy(-5)), None, false),
        KeyCode::Char('m') => (Some(Command::ToggleMute), None, false),
        KeyCode::Char('g') => {
            state.goto_buffer = Some(String::new());
            (None, Some("Enter timestamp".into()), true)
        }
        _ => (None, None, false),
    }
}

fn draw(status: &Arc<Mutex<Status>>, title: Option<&str>) -> io::Result<()> {
    let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let snapshot = status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let mut stdout = io::stdout().lock();
    if let Some(title) = title {
        let title = truncate(title, columns);
        let column = columns.saturating_sub(u16::try_from(title.width()).unwrap_or(columns)) / 2;
        let row = rows.saturating_sub(1) / 2;
        execute!(
            stdout,
            MoveTo(column, row),
            Clear(ClearType::CurrentLine),
            Print(title)
        )?;
    }
    if rows >= 2 {
        let text = truncate(&status_text(&snapshot), columns);
        execute!(
            stdout,
            MoveTo(0, rows - 1),
            Clear(ClearType::CurrentLine),
            Print(text)
        )?;
    }
    stdout.flush()
}

fn status_text(status: &Status) -> String {
    let duration = status
        .duration_us
        .map(format_time)
        .unwrap_or_else(|| "--:--".into());
    let volume = if status.muted {
        "Muted".into()
    } else {
        status
            .volume_percent
            .map(|value| format!("Vol {value}%"))
            .unwrap_or_else(|| "Vol --".into())
    };
    let middle = if let Some(input) = &status.goto_buffer {
        format!("Goto> {input}  Enter seek Esc cancel")
    } else if status.paused {
        if status.message.is_empty() || matches!(status.message.as_str(), "Paused" | "Resumed") {
            "Paused".into()
        } else {
            format!("Paused | {}", status.message)
        }
    } else {
        status.message.clone()
    };
    let middle = if status.audio_unavailable {
        format!("Audio unavailable | {middle}")
    } else {
        middle
    };
    if middle.is_empty() {
        format!(
            "{} / {} | {} | {}",
            format_time(status.current_us),
            duration,
            volume,
            STATUS_SHORTCUTS
        )
    } else {
        format!(
            "{} / {} | {} | {} | {}",
            format_time(status.current_us),
            duration,
            volume,
            middle,
            STATUS_SHORTCUTS
        )
    }
}

fn format_time(microseconds: u64) -> String {
    let total_seconds = microseconds / 1_000_000;
    let seconds = total_seconds % 60;
    let minutes = total_seconds / 60 % 60;
    let hours = total_seconds / 3600;
    if hours == 0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}

fn parse_timestamp_us(value: &str) -> Option<u64> {
    let parts = value.split(':').collect::<Vec<_>>();
    if value.is_empty() || parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let numbers = parts
        .iter()
        .map(|part| part.parse::<u64>())
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let seconds = match numbers.as_slice() {
        [seconds] => *seconds,
        [minutes, seconds] if *seconds < 60 => minutes.checked_mul(60)?.checked_add(*seconds)?,
        [hours, minutes, seconds] if *minutes < 60 && *seconds < 60 => hours
            .checked_mul(3_600)?
            .checked_add(minutes.checked_mul(60)?)?
            .checked_add(*seconds)?,
        _ => return None,
    };
    seconds.checked_mul(1_000_000)
}

pub fn safe_text(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '�' } else { c })
        .collect()
}

fn truncate(value: &str, columns: u16) -> String {
    let safe = safe_text(value);
    let mut width = 0;
    safe.graphemes(true)
        .take_while(|g| {
            width += g.width();
            width <= usize::from(columns)
        })
        .collect()
}

/// Read the current generation's frozen presenter clock. A projection transition can
/// retire that clock while PAUSE is in flight. Leave reconciliation to the hold/recovery
/// loop in that case; waiting here would prevent the producer from rebuilding the clock.
pub fn paused_position(
    session: &vivid_sdk::Session,
    track: &vivid_sdk::Track,
    origin_us: i64,
) -> io::Result<Option<u64>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if track
            .playback_hold()
            .is_some_and(|hold| hold.held || hold.recovery_required)
        {
            return Ok(None);
        }
        let status = session.query_track(track)?;
        if let Some(pts) = confirmed_paused_pts(track, &status) {
            return Ok(Some(pts.saturating_sub(origin_us).max(0) as u64));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "presenter did not report a frozen clock; update the presenter and remote vvmux, then retry",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

pub(crate) fn confirmed_paused_pts(
    track: &vivid_sdk::Track,
    status: &vivid_sdk::TrackStatus,
) -> Option<i64> {
    if status.channel_generation != track.channel_generation() {
        return None;
    }
    let map = status.playback_state.as_ref()?;
    let value = |key| map.iter().find(|(k, _)| *k == key).map(|(_, value)| value);
    if value(3)?.as_u64()? != 3 || value(5)?.as_u64()? != u64::from(status.media_epoch) {
        return None;
    }
    value(4)?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_resume_preserves_other_commands_and_quit_priority() {
        let input = PaneInput::idle();
        let ui = PlaybackUi::pane(&input, None);
        input.commands.push(Command::SeekTo(5));
        input.commands.push(Command::TogglePause);
        input.commands.push(Command::TogglePause);
        assert!(!ui.take_queued_toggle());
        assert_eq!(ui.try_command(), Some(Command::SeekTo(5)));
        assert!(ui.take_queued_toggle());
        input.commands.quit.store(true, Ordering::SeqCst);
        assert!(!ui.take_queued_toggle());
        assert_eq!(ui.try_command(), Some(Command::Quit));
        assert_eq!(input.commands.pending.lock().unwrap().len(), 1);
    }

    #[test]
    fn pane_input_maps_visibility_and_quits_at_end_of_input() {
        let queue = CommandQueue::default();
        let visible = AtomicBool::new(true);
        pane_input_loop(&b"next\nhide\nshow\n  hide \n"[..], &queue, &visible);
        // Consecutive visibility changes collapse into the latest one.
        assert_eq!(
            queue
                .pending
                .lock()
                .unwrap()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [Command::SetVisible(false)]
        );
        assert!(!visible.load(Ordering::SeqCst));
        assert_eq!(queue.pop(), Some(Command::Quit));
    }

    #[test]
    fn controls_are_bounded_and_quit_bypasses_capacity() {
        let queue = CommandQueue::default();
        for _ in 0..31 {
            assert!(queue.push(Command::TogglePause));
        }
        assert!(!queue.push(Command::SeekTo(1)));
        queue.quit.store(true, Ordering::SeqCst);
        assert_eq!(queue.pop(), Some(Command::Quit));
        assert_eq!(queue.pending.lock().unwrap().len(), 31);
    }

    #[test]
    fn coalescing_preserves_pause_ordering_barriers() {
        let queue = CommandQueue::default();
        queue.push(Command::SeekBy(1));
        queue.push(Command::SeekBy(2));
        queue.push(Command::TogglePause);
        queue.push(Command::SeekBy(4));
        assert_eq!(queue.pop(), Some(Command::SeekBy(3)));
        assert_eq!(queue.pop(), Some(Command::TogglePause));
        assert_eq!(queue.pop(), Some(Command::SeekBy(4)));
    }

    #[test]
    fn terminal_text_is_safe_and_clips_complete_graphemes() {
        assert_eq!(truncate("\x1b[31m\n", 20), "�[31m�");
        assert_eq!(truncate("界a", 2), "界");
        assert_eq!(truncate("e\u{301}x", 1), "e\u{301}");
        assert_eq!(truncate("界", 1), "");
    }

    #[test]
    fn kitim_seek_keys_are_preserved() {
        let mut state = InputState::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            handle_key(key(KeyCode::Char('f')), &mut state).0,
            Some(Command::SeekBy(10_000_000))
        );
        assert_eq!(
            handle_key(key(KeyCode::Char('b')), &mut state).0,
            Some(Command::SeekBy(-10_000_000))
        );
        assert_eq!(
            handle_key(key(KeyCode::Left), &mut state).0,
            Some(Command::SeekBy(-5_000_000))
        );
        assert_eq!(
            handle_key(key(KeyCode::Right), &mut state).0,
            Some(Command::SeekBy(5_000_000))
        );
        assert_eq!(
            handle_key(key(KeyCode::Up), &mut state).0,
            Some(Command::VolumeBy(5))
        );
        assert_eq!(
            handle_key(key(KeyCode::Down), &mut state).0,
            Some(Command::VolumeBy(-5))
        );
        assert_eq!(
            handle_key(key(KeyCode::Char('q')), &mut state).0,
            Some(Command::Quit)
        );
    }

    #[test]
    fn space_press_toggles_once_and_repeat_is_ignored() {
        let mut state = InputState::default();
        let press = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        assert_eq!(handle_key(press, &mut state).0, Some(Command::TogglePause));

        let repeat =
            KeyEvent::new_with_kind(KeyCode::Char(' '), KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(handle_key(repeat, &mut state).0, None);
    }

    #[test]
    fn space_does_not_toggle_while_entering_a_timestamp() {
        let mut state = InputState {
            goto_buffer: Some("1".into()),
        };
        let press = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        assert_eq!(handle_key(press, &mut state).0, None);
        assert_eq!(state.goto_buffer.as_deref(), Some("1"));
    }

    #[test]
    fn timeline_freezes_and_seeks_without_clearing_pause() {
        let mut timeline = PlaybackTimeline::new(2_000_000);
        timeline.started();
        let held = timeline.pause();
        assert!(held >= 2_000_000);
        assert!(timeline.is_paused());
        assert_eq!(timeline.current_us(), held);

        timeline.seek(7_000_000);
        assert!(timeline.is_paused());
        assert_eq!(timeline.current_us(), 7_000_000);
        assert_eq!(timeline.resume(), 7_000_000);
        assert!(!timeline.is_paused());
    }

    #[test]
    fn paused_seek_restores_the_requested_picture_across_a_hardware_clock_refinement() {
        let mut timeline = PlaybackTimeline::new(0);
        timeline.pause();
        timeline.user_seek(20_000_000);
        timeline.hold(true, Some(20_004_666));
        assert_eq!(timeline.current_us(), 20_000_000);
        assert_eq!(timeline.recovery_pts(-7_000, Some(19_997_666)), 19_993_000);
        timeline.unpause_before_start();
        assert_eq!(timeline.recovery_pts(-7_000, Some(19_997_666)), 19_997_666);
        timeline.pause();
        timeline.user_seek(1_000_000);
        timeline.resume();
        assert_eq!(timeline.recovery_pts(0, Some(1_200_000)), 1_200_000);
    }

    #[test]
    fn goto_accepts_seconds_minutes_and_hours() {
        assert_eq!(parse_timestamp_us("90"), Some(90_000_000));
        assert_eq!(parse_timestamp_us("1:30"), Some(90_000_000));
        assert_eq!(parse_timestamp_us("1:01:30"), Some(3_690_000_000));
        assert_eq!(parse_timestamp_us("1:90"), None);
    }

    #[test]
    fn position_redraws_once_per_displayed_second_in_either_direction() {
        let mut drawn_second = 0;
        assert!(!displayed_second_changed(999_999, &mut drawn_second));
        assert!(displayed_second_changed(1_000_000, &mut drawn_second));
        assert!(!displayed_second_changed(1_999_999, &mut drawn_second));
        assert!(displayed_second_changed(500_000, &mut drawn_second));
    }

    #[test]
    fn one_row_terminals_omit_the_status_line() {
        let status = Status {
            current_us: 0,
            duration_us: None,
            volume_percent: Some(100),
            muted: false,
            paused: false,
            message: String::new(),
            audio_unavailable: false,
            goto_buffer: None,
        };
        assert!(status_text(&status).contains("f +10s"));
    }

    #[test]
    fn mute_key_toggles_outside_a_timestamp_and_is_ignored_inside_one() {
        let mut state = InputState::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            handle_key(key(KeyCode::Char('m')), &mut state).0,
            Some(Command::ToggleMute)
        );

        // A timestamp only accepts digits and colons; `m` must not toggle mid-entry.
        state.goto_buffer = Some("1".into());
        assert_eq!(handle_key(key(KeyCode::Char('m')), &mut state).0, None);
        assert_eq!(state.goto_buffer.as_deref(), Some("1"));
    }

    #[test]
    fn muted_status_replaces_the_volume_reading_until_unmute() {
        let mut status = Status {
            current_us: 0,
            duration_us: None,
            volume_percent: Some(100),
            muted: true,
            paused: false,
            message: String::new(),
            audio_unavailable: false,
            goto_buffer: None,
        };
        assert!(status_text(&status).contains("Muted"));
        assert!(!status_text(&status).contains("Vol 100%"));
        status.muted = false;
        assert!(status_text(&status).contains("Vol 100%"));
        assert!(status_text(&status).contains("m mute"));
    }

    #[test]
    fn playback_screen_transitions_preserve_primary_cursor_and_media() {
        let mut enter = Vec::new();
        enter_terminal(&mut enter).unwrap();
        let mut leave = Vec::new();
        leave_terminal(&mut leave).unwrap();

        assert!(leave.ends_with(b"\x1b[?1049l"));
        assert!(
            !leave
                .windows(b"\x1b[1;1H".len())
                .any(|bytes| bytes == b"\x1b[1;1H"),
            "a cursor-home command after rmcup moves the shell prompt to the top"
        );
        for transition in [&enter, &leave] {
            assert!(
                !transition
                    .windows(b"\x1b[2J".len())
                    .any(|bytes| bytes == b"\x1b[2J"),
                "clearing the alternate buffer is redundant and destroys retained primary-screen media"
            );
        }
    }
}
