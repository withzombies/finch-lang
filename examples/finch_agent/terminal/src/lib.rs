//! Only this type crosses the generated bridge. Finch owns the conversation,
//! policy, file tools and HTTP calls. This side owns one interactive terminal.

mod notice;
mod view;

use notice::Input;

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

/// Cloneable notification handle. Worker tasks cannot access the terminal.
#[derive(Clone, Default)]
pub struct Notifier {
    signal: notice::Shared,
}

impl Notifier {
    /// Interrupt an idle prompt after publishing work to the Finch inbox.
    pub fn notify(&self) {
        notice::notify(&self.signal);
    }
}

/// Opaque to Finch. Releasing the last reference also restores the terminal.
pub struct Screen {
    terminal: Option<DefaultTerminal>,
    events: Option<EventStream>,
    view: View,
    notifier: Notifier,
}

impl Screen {
    /// Open one screen. Rust errors become an ordinary Finch Result.
    pub fn open(model: &str, directory: &str, true_color: bool) -> Result<Self, String> {
        let mut screen = Self {
            terminal: None,
            events: None,
            notifier: Notifier::default(),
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

    /// Hand off only the ability to wake this screen, never the screen itself.
    pub fn notifier(&self) -> Notifier {
        self.notifier.clone()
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

    /// None closes the session. An empty string means a worker has news.
    /// Preserve partial input and scroll position across a refresh.
    pub async fn prompt(&mut self) -> Option<String> {
        self.view.status.clear();
        while let Some(input) = self.next_event(None).await {
            let Input::Key(event) = input else {
                return Some(String::new());
            };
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
                        self.view.scroll = 0;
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
        while let Some(Input::Key(event)) = self.next_event(Some(fresh)).await {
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

    async fn next_event(&mut self, review: Option<bool>) -> Option<Input> {
        if !self.draw() {
            return None;
        }
        // Reuse one Crossterm helper across completed reads. If Finch
        // cancels a pending read, drop the stream and its old waker too.
        // A cancelled review must not leave the preview on the next screen.
        let preview = self.view.confirmation.take();
        let mut events = self.events.take().unwrap_or_default();
        // A job cannot interrupt or answer an approval dialog. Its notice
        // stays latched until the next ordinary prompt.
        let result = match review {
            Some(discard) => read_next(&mut events, discard)
                .await
                .map(|e| e.map(Input::Key)),
            None => notice::read_or_refresh(&self.notifier.signal, &mut events).await,
        };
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
