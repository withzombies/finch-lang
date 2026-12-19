//! Only this type crosses the generated bridge. Finch owns the conversation,
//! policy, file tools and HTTP calls. This side owns one interactive terminal.

mod view;

#[cfg(test)]
mod tests;

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use futures_core::Stream;
use ratatui::DefaultTerminal;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::{self, IsTerminal};
use std::pin::Pin;
use std::task::Poll;
use unicode_segmentation::UnicodeSegmentation;

use view::{Entry, View, literal};

/// Opaque to Finch. Releasing the last reference also restores the terminal.
pub struct Screen {
    terminal: Option<DefaultTerminal>,
    events: Option<EventStream>,
    view: View,
}

impl Screen {
    /// Open one screen. Rust errors become an ordinary Finch Result.
    pub fn open(model: &str, directory: &str, true_color: bool) -> Result<Self, String> {
        let mut screen = Self {
            terminal: None,
            events: None,
            view: View {
                model: literal(model),
                true_color,
                directory: literal(directory),
                entries: VecDeque::new(),
                ..View::default()
            },
        };
        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            screen.terminal = ratatui::try_init().ok();
            if screen.terminal.is_none() {
                ratatui::restore();
            } else if execute!(io::stdout(), EnableBracketedPaste).is_err() {
                screen.close();
            }
        }
        if screen.ready() {
            Ok(screen)
        } else {
            Err("Finch Agent needs an interactive terminal for input and output.".into())
        }
    }

    pub fn ready(&self) -> bool {
        self.terminal.is_some()
    }

    /// The visible history is independent of the messages sent to the provider.
    pub fn append(&mut self, speaker: &str, text: &str) {
        if self.view.entries.len() >= 80 {
            self.view.entries.pop_front();
        }
        self.view.entries.push_back(Entry::new(speaker, text));
        self.view.scroll = 0;
    }

    pub fn reset(&mut self) {
        self.view.entries.clear();
        self.view.scroll = 0;
    }

    /// Flush the status before Finch enters a potentially slow operation.
    pub fn status(&mut self, text: &str) {
        self.view.status = literal(text);
        self.draw();
    }

    /// An empty result closes the session. Whitespace alone never submits.
    pub async fn prompt(&mut self) -> Option<String> {
        self.view.status.clear();
        self.view.input.clear();
        self.view.input_rejected = false;
        self.view.scroll = 0;
        while let Some(event) = self.next_event(false).await {
            match event {
                Event::Paste(text) => self.view.insert(&text),
                Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Char('d' | 'c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        break;
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.view.input.clear();
                        self.view.input_rejected = false;
                    }
                    KeyCode::Enter | KeyCode::Esc if self.view.input_rejected => {
                        self.view.input_rejected = false;
                    }
                    KeyCode::Enter if self.view.page > 0 && !self.view.input.trim().is_empty() => {
                        return Some(std::mem::take(&mut self.view.input));
                    }
                    KeyCode::Esc => self.view.input.clear(),
                    KeyCode::Backspace => {
                        self.view.input_rejected = false;
                        if let Some((offset, _)) =
                            self.view.input.grapheme_indices(true).next_back()
                        {
                            self.view.input.truncate(offset);
                        }
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        self.view.insert(&c.to_string());
                    }
                    KeyCode::PageUp => {
                        self.view.scroll = self.view.scroll.saturating_add(self.view.page)
                    }
                    KeyCode::PageDown => {
                        self.view.scroll = self.view.scroll.saturating_sub(self.view.page)
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        None
    }

    /// Require a fresh key press. A paste, repeat event or Enter cannot consent.
    pub async fn confirm(&mut self, question: &str, preview: &str) -> bool {
        self.view.confirmation = Some(Entry::new(question, preview));
        self.view.scroll = 0;
        let mut allowed = false;
        // After drawing the preview, discard input that was already queued.
        // Only events received after the first Pending can authorize a tool.
        let mut fresh = true;
        while let Some(event) = self.next_event(fresh).await {
            fresh = false;
            match review_command(&event, self.view.page > 0) {
                Review::Approve => {
                    allowed = true;
                    break;
                }
                Review::Quit => {
                    self.close();
                    break;
                }
                Review::Deny => break,
                Review::Next => self.view.scroll = self.view.scroll.saturating_add(self.view.page),
                Review::Previous => {
                    self.view.scroll = self.view.scroll.saturating_sub(self.view.page)
                }
                Review::Ignore => {}
            }
        }
        self.view.confirmation = None;
        self.view.scroll = 0;
        allowed
    }

    /// Idempotent so an ordinary return and the generated Drop bridge agree.
    pub fn close(&mut self) {
        self.events = None;
        if self.terminal.take().is_some() {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
            ratatui::restore();
        }
    }

    fn draw(&mut self) -> bool {
        let Some(terminal) = self.terminal.as_mut() else {
            return false;
        };
        if terminal.draw(|frame| self.view.draw(frame)).is_err() {
            self.close();
            return false;
        }
        true
    }

    async fn next_event(&mut self, discard_queued: bool) -> Option<Event> {
        if !self.draw() {
            return None;
        }
        // Reuse one Crossterm helper across completed reads. If Finch
        // cancels a pending read, drop the stream and its old waker too.
        // A cancelled review must not leave the preview on the next screen.
        let preview = self.view.confirmation.take();
        let mut events = self.events.take().unwrap_or_default();
        let result = read_next(&mut events, discard_queued).await;
        self.view.confirmation = preview;
        if let Some(Ok(event)) = result {
            self.events = Some(events);
            Some(event)
        } else {
            self.close();
            None
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Review {
    Approve,
    Deny,
    Next,
    Previous,
    Quit,
    Ignore,
}

fn review_command(input: &Event, visible: bool) -> Review {
    let Event::Key(key) = input else {
        return Review::Ignore;
    };
    if key.kind != KeyEventKind::Press {
        return Review::Ignore;
    }
    match key.code {
        KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => Review::Quit,
        KeyCode::Char('y' | 'Y') if (key.modifiers - KeyModifiers::SHIFT).is_empty() => {
            if visible {
                Review::Approve
            } else {
                Review::Ignore
            }
        }
        KeyCode::PageDown => Review::Next,
        KeyCode::PageUp => Review::Previous,
        _ => Review::Deny,
    }
}

/// Drain and wait in one poll loop. The first Pending must register the
/// real caller's waker so the next key wakes this specific Finch task.
async fn read_next(
    events: &mut (impl Stream<Item = io::Result<Event>> + Unpin),
    mut discard_queued: bool,
) -> Option<io::Result<Event>> {
    poll_fn(|cx| {
        loop {
            match Pin::new(&mut *events).poll_next(cx) {
                Poll::Ready(Some(Ok(event))) if discard_queued => {
                    if review_command(&event, false) == Review::Quit {
                        return Poll::Ready(None);
                    }
                }
                Poll::Pending => {
                    discard_queued = false;
                    return Poll::Pending;
                }
                ready => return ready,
            }
        }
    })
    .await
}
