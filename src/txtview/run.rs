use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseButton,
        MouseEventKind,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};

use super::TxtView;
use crate::surface::{Gesture, Request};

const PAGE_JUMP_COOLDOWN: Duration = Duration::from_millis(200);

/// Restores the terminal when dropped, so raw mode, the alternate screen,
/// the hidden cursor and mouse capture are attempted on every exit, even
/// when a panic unwinds through the viewer. The restore runs once: the
/// return path calls [`RestoreTerminal::restore`] so its failure (a restore
/// itself can fail) is reported when the session succeeded, and the `Drop`
/// fallback only handles a panic unwind, where failure cannot be reported.
struct RestoreTerminal {
    restore_attempted: bool,
}

impl RestoreTerminal {
    fn new() -> Self {
        Self {
            restore_attempted: false,
        }
    }

    /// Leave raw mode, exit the alternate screen, restore the cursor and
    /// disable mouse capture, reporting the first failure. Both steps run
    /// even when the first one fails, since leaving a terminal stuck in
    /// raw mode is the worst outcome.
    fn restore(&mut self) -> io::Result<()> {
        self.restore_attempted = true;
        let mut stdout = io::stdout();
        let screen = execute!(stdout, DisableMouseCapture, LeaveAlternateScreen, Show);
        let raw_mode = terminal::disable_raw_mode();
        if screen.is_err() { screen } else { raw_mode }
    }
}

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        if !self.restore_attempted {
            let _ = self.restore();
        }
    }
}

impl TxtView {
    /// Show the viewer and block until the user quits.
    ///
    /// This takes over the terminal: it enters raw mode, switches to an
    /// alternate screen, hides the cursor, and enables mouse capture. A
    /// restore is attempted before every return: on the normal path a
    /// restore that itself fails is reported, on an error path the session
    /// error is the one returned, and when a panic unwinds the `Drop` guard
    /// cleans up as best it can, where a failure cannot be reported.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] with [`io::ErrorKind::NotConnected`] when stdout
    /// is not a terminal (for example when output is piped), and
    /// propagates I/O errors from the terminal itself, the event loop or
    /// the teardown restore.
    ///
    /// # Keybindings
    ///
    /// | Key               | Action                 |
    /// | ----------------- | ---------------------- |
    /// | `q`, `Esc`, `Ctrl+C` | Quit                |
    /// | `↑`/`↓`, `j`/`k`  | Scroll one line        |
    /// | `PgUp`/`PgDn`      | Scroll one page        |
    /// | `Home`/`g`, `End`/`G` | Jump to start / end |
    /// | Mouse wheel       | Scroll one line per tick |
    /// | Scrollbar track/thumb | Click to jump to position, drag to scroll |
    pub fn run(&mut self) -> io::Result<()> {
        if !io::stdout().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "txtview requires an interactive terminal: stdout must be a terminal",
            ));
        }

        terminal::enable_raw_mode()?;
        let mut guard = RestoreTerminal::new();
        let mut stdout = io::BufWriter::with_capacity(256 * 1024, io::stdout());

        let result = (|| {
            execute!(stdout, EnterAlternateScreen, Hide, EnableMouseCapture)?;
            self.event_loop(&mut stdout)?;
            // Flush the final frame before the writer is dropped, so a write
            // failure at teardown is reported instead of vanishing with the
            // buffer. On the error path the event_loop error is the useful one
            stdout.flush()
        })();
        // Drop the writer before restoring so the restore's own writes see
        // the flushed frame and report cleanly
        drop(stdout);

        let restore = guard.restore();
        if result.is_err() {
            // The session error is the useful one, so a failed restore
            // reports through it when both fail
            let _ = restore;
            result
        } else {
            restore
        }
    }

    fn event_loop(&mut self, stdout: &mut impl io::Write) -> io::Result<()> {
        self.draw(stdout)?;

        let mut last_page_up_jump = Instant::now()
            .checked_sub(PAGE_JUMP_COOLDOWN)
            .unwrap_or_else(Instant::now);
        let mut last_page_down_jump = Instant::now()
            .checked_sub(PAGE_JUMP_COOLDOWN)
            .unwrap_or_else(Instant::now);

        let mut pending: Option<Event> = None;
        loop {
            // A coalesced resize may have left the first non-resize event
            // ready. Handle it before blocking on the terminal again
            let event = match pending.take() {
                Some(event) => event,
                None => event::read()?,
            };
            match event {
                Event::Key(key) if key.kind == event::KeyEventKind::Press => {
                    match (key.code, key.modifiers) {
                        (KeyCode::Char('q'), KeyModifiers::NONE)
                        | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                        | (KeyCode::Esc, _) => {
                            break;
                        }
                        (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                            let delta = self.scroll_down(1);
                            self.apply_scroll(stdout, delta)?;
                        }
                        (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                            let delta = self.scroll_up(1);
                            self.apply_scroll(stdout, delta)?;
                        }
                        (KeyCode::PageDown, _) => {
                            if last_page_down_jump.elapsed() >= PAGE_JUMP_COOLDOWN {
                                let delta = self.scroll_down(usize::from(self.visible_rows()));
                                self.apply_scroll(stdout, delta)?;
                                last_page_down_jump = Instant::now();
                            }
                        }
                        (KeyCode::PageUp, _) => {
                            if last_page_up_jump.elapsed() >= PAGE_JUMP_COOLDOWN {
                                let delta = self.scroll_up(usize::from(self.visible_rows()));
                                self.apply_scroll(stdout, delta)?;
                                last_page_up_jump = Instant::now();
                            }
                        }
                        (KeyCode::Home, _) | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                            let delta = self.jump_to_start();
                            self.apply_scroll(stdout, delta)?;
                        }
                        (KeyCode::End, _)
                        | (KeyCode::Char('G'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                            let delta = self.jump_to_end();
                            self.apply_scroll(stdout, delta)?;
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        let delta = self.scroll_up(1);
                        self.apply_scroll(stdout, delta)?;
                    }
                    MouseEventKind::ScrollDown => {
                        let delta = self.scroll_down(1);
                        self.apply_scroll(stdout, delta)?;
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let request = self.compose().press(
                            mouse.column,
                            mouse.row,
                            self.max_offset,
                            Gesture::Press,
                        );
                        match request {
                            Some(Request::Grab { grab_position }) => {
                                self.drag_grab_position = Some(grab_position);
                                self.draw(stdout)?;
                            }
                            Some(Request::DragTo {
                                target,
                                grab_position,
                            }) => {
                                self.drag_grab_position = Some(grab_position);
                                let delta = self.scroll_to(target);
                                self.apply_scroll(stdout, delta)?;
                                if delta == 0 {
                                    // A press already at the target offset
                                    // leaves the position untouched but arms
                                    // the grab, so repaint for the fill
                                    self.draw(stdout)?;
                                }
                            }
                            None => {}
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                        if self.drag_grab_position.is_some() =>
                    {
                        let request = self.compose().press(
                            mouse.column,
                            mouse.row,
                            self.max_offset,
                            Gesture::Drag,
                        );
                        if let Some(Request::DragTo { target, .. }) = request {
                            let delta = self.scroll_to(target);
                            self.apply_scroll(stdout, delta)?;
                        }
                    }
                    MouseEventKind::Up(_) if self.drag_grab_position.is_some() => {
                        self.drag_grab_position = None;
                        self.draw(stdout)?;
                    }
                    _ => {}
                },
                Event::Resize(cols, rows) => {
                    let (size, buffered) =
                        coalesce_resize((cols, rows), || event::poll(Duration::ZERO), event::read)?;
                    pending = buffered;
                    self.draw_at(stdout, size)?;
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn apply_scroll(&mut self, stdout: &mut impl io::Write, delta: isize) -> io::Result<()> {
        if delta != 0 {
            self.draw_scroll(stdout, delta)?;
        }
        Ok(())
    }
}

/// Drain a burst of resize events and return the settled size.
///
/// A terminal emits one [`Event::Resize`] per intermediate size while a window
/// is dragged, and each one would otherwise trigger a full relayout. Starting
/// from the first reported size, keep consuming events while `poll` reports one
/// ready, tracking the newest size, and stop at the first event that is not a
/// resize, returning it so the caller can handle it without dropping it. `poll`
/// is expected to be non-blocking (`Duration::ZERO`). `read` pulls the next
/// event once `poll` has reported one. With nothing queued the first size is
/// returned unchanged and `read` is never called.
fn coalesce_resize(
    first: (u16, u16),
    mut poll: impl FnMut() -> io::Result<bool>,
    mut read: impl FnMut() -> io::Result<Event>,
) -> io::Result<((u16, u16), Option<Event>)> {
    let mut size = first;
    while poll()? {
        match read()? {
            Event::Resize(cols, rows) => size = (cols, rows),
            other => return Ok((size, Some(other))),
        }
    }
    Ok((size, None))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    use super::coalesce_resize;

    #[test]
    fn coalesce_takes_the_newest_size_and_buffers_the_first_non_resize() {
        let key = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let mut queued = vec![Event::Resize(30, 40), Event::Resize(50, 60), key];
        let steps = Cell::new(queued.len());
        let mut poll = || Ok(steps.get() > 0);
        let mut read = || {
            steps.set(steps.get() - 1);
            Ok(queued.remove(0))
        };

        let (size, buffered) = coalesce_resize((10, 20), &mut poll, &mut read).unwrap();

        assert_eq!(size, (50, 60), "the newest size wins");
        match buffered {
            Some(Event::Key(k)) => assert_eq!(k.code, KeyCode::Char('q')),
            other => panic!("expected the non-resize event to be handed back, got {other:?}"),
        }
    }

    #[test]
    fn coalesce_drains_a_burst_with_no_pending_event() {
        let steps = Cell::new(1usize);
        let mut resize = Some(Event::Resize(4, 5));
        let mut poll = || Ok(steps.get() > 0);
        let mut read = || {
            steps.set(steps.get() - 1);
            Ok(resize.take().unwrap())
        };

        let (size, buffered) = coalesce_resize((1, 2), &mut poll, &mut read).unwrap();

        assert_eq!(size, (4, 5));
        assert!(buffered.is_none());
    }

    #[test]
    fn coalesce_returns_the_first_size_when_nothing_is_queued() {
        let mut poll = || Ok(false);
        let mut read =
            || -> std::io::Result<Event> { unreachable!("read must not run when poll is false") };

        let (size, buffered) = coalesce_resize((7, 8), &mut poll, &mut read).unwrap();

        assert_eq!(size, (7, 8));
        assert!(buffered.is_none());
    }
}
