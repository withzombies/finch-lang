//! An approval owns an entire input line. If a worker opens a review as
//! someone begins typing, neither a leading slash nor an accidental "y"
//! should close it and deliver the remaining characters to chat.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Review {
    Approve,
    Deny,
    Next,
    Previous,
    Quit,
    Ignore,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    #[default]
    Empty,
    Yes,
    Decline,
}

impl Answer {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Empty => "Allow? [y/N] then Enter",
            Self::Yes => "Enter to allow, Esc to deny",
            Self::Decline => "Enter or Esc to deny",
        }
    }

    pub(super) fn review(&mut self, event: &Event, visible: bool) -> Review {
        if !visible {
            *self = Self::Decline;
        }
        if matches!(event, Event::Paste(_)) {
            *self = Self::Decline;
        }
        let Event::Key(key) = event else {
            return Review::Ignore;
        };
        if key.kind == KeyEventKind::Release {
            return Review::Ignore;
        }
        let fresh = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Review::Quit
            }
            KeyCode::Esc => Review::Deny,
            KeyCode::Enter if fresh => {
                if *self == Self::Yes && visible && key.modifiers.is_empty() {
                    Review::Approve
                } else {
                    Review::Deny
                }
            }
            KeyCode::Char('y' | 'Y')
                if fresh
                    && *self == Self::Empty
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                *self = Self::Yes;
                Review::Ignore
            }
            KeyCode::PageDown => Review::Next,
            KeyCode::PageUp => Review::Previous,
            _ => {
                // Once extra text has arrived the entire line is a refusal,
                // even if it ends in "y". Never pass that text to prompt().
                *self = Self::Decline;
                Review::Ignore
            }
        }
    }

    // Ignore complete lines from before the preview. A partial line still
    // belongs to the previous prompt, so its suffix must not grant consent.
    pub(super) fn discard(&mut self, event: &Event) -> bool {
        match self.review(event, true) {
            Review::Quit => return false,
            Review::Approve | Review::Deny => *self = Self::Empty,
            _ if *self == Self::Yes => *self = Self::Decline,
            _ => {}
        }
        true
    }
}
