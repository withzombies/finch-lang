//! Render text as data. Model output and source files must never change the terminal.

use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Wrap},
};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;

const INPUT_LIMIT: usize = 16_384;

// Walk from the caret. Measuring successively shorter prefixes instead
// makes even a modest paste slow, and can split a family emoji in two.
pub(super) fn visible_tail(value: &str, mut available: usize) -> &str {
    let mut start = value.len();
    for (i, cluster) in value.grapheme_indices(true).rev() {
        let Some(rest) = available.checked_sub(Span::raw(cluster).width()) else {
            break;
        };
        available = rest;
        start = i;
    }
    &value[start..]
}

// A low-color terminal should keep its own readable foreground colors.
#[derive(Clone, Copy)]
struct Palette {
    user: Color,
    agent: Color,
    review: Color,
    muted: Color,
}

fn palette(true_color: bool) -> Palette {
    if true_color {
        Palette {
            user: Color::Rgb(177, 159, 255),
            agent: Color::Rgb(98, 221, 206),
            review: Color::Rgb(255, 191, 107),
            muted: Color::Rgb(139, 155, 177),
        }
    } else {
        Palette {
            user: Color::Magenta,
            agent: Color::Cyan,
            review: Color::Yellow,
            muted: Color::Reset,
        }
    }
}

pub(super) fn literal(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => '\n',
            '\t' => ' ',
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '�',
            c if c.is_control() => '�',
            c => c,
        })
        .collect()
}

pub(super) struct Entry {
    label: String,
    text: String,
}

impl Entry {
    pub fn new(label: &str, text: &str) -> Self {
        Self {
            label: literal(label),
            text: literal(text),
        }
    }

    fn lines(&self, colors: Palette) -> impl Iterator<Item = Line<'_>> {
        let color = match self.label.as_str() {
            "You" => colors.user,
            "Finch" => colors.agent,
            "Tool" => colors.muted,
            _ => colors.review,
        };
        let heading = Line::from(self.label.as_str()).fg(color).bold();
        std::iter::once(heading)
            .chain(self.text.lines().map(Line::from))
            .chain(std::iter::once(Line::default()))
    }
}

#[derive(Default)]
pub(super) struct View {
    pub model: String,
    pub true_color: bool,
    pub directory: String,
    pub entries: VecDeque<Entry>,
    pub input: String,
    pub status: String,
    pub scroll: u16,
    pub confirmation: Option<Entry>,
    pub answer: super::Answer,
    pub page: u16,
    pub input_rejected: bool,
}

impl View {
    pub fn insert(&mut self, text: &str) {
        // Never submit a prompt silently shortened by a partial paste.
        self.input_rejected = text.len() > INPUT_LIMIT.saturating_sub(self.input.len());
        if !self.input_rejected {
            self.input.extend(
                text.chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
            );
        }
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        use Constraint::{Length, Min};
        let area = frame.area();
        let colors = palette(self.true_color);
        if area.height < 8 || area.width < 28 {
            self.page = 0;
            frame.render_widget("Resize to 28 × 8", area);
            return;
        }
        let [top, path, body, prompt, help] =
            Layout::vertical([Length(1), Length(1), Min(1), Length(3), Length(1)]).areas(area);
        frame.render_widget(
            Line::from(vec![
                " ◆ FINCH ".black().bg(colors.agent).bold(),
                "  OpenRouter  /  ".fg(colors.muted),
                self.model.as_str().bold(),
            ]),
            top,
        );
        frame.render_widget(
            Line::from(format!("  {}", self.directory)).fg(colors.muted),
            path,
        );

        self.page = body.height.saturating_sub(1).clamp(1, 8);
        let review = self.confirmation.is_some();
        let rows: Vec<_> = match &self.confirmation {
            Some(request) => request.lines(colors).collect(),
            None => self.entries.iter().flat_map(|e| e.lines(colors)).collect(),
        };
        let transcript = Paragraph::new(rows).wrap(Wrap { trim: false });
        let height = transcript.line_count(body.width);
        let last = height
            .saturating_sub(usize::from(body.height))
            .min(u16::MAX as usize) as u16;
        self.scroll = self.scroll.min(last);
        let start = if review {
            self.scroll
        } else {
            last - self.scroll
        };
        frame.render_widget(transcript.scroll((start, 0)), body);

        let (text, accent, hint) = if review {
            (
                self.answer.label().to_owned(),
                colors.review,
                "Esc denies    PgUp / PgDn review",
            )
        } else if self.input_rejected {
            (
                "16 KiB limit. Input unchanged.".to_owned(),
                colors.review,
                "Press Esc to keep editing",
            )
        } else if !self.status.is_empty() {
            (
                self.status.clone(),
                colors.review,
                "Waiting for the current operation",
            )
        } else {
            let value = literal(&self.input).replace('\n', " ↵ ");
            let visible = visible_tail(&value, usize::from(prompt.width.saturating_sub(7)));
            (
                format!("› {visible}▋"),
                colors.agent,
                "Enter send    PgUp / PgDn scroll    /help    Ctrl+D quit",
            )
        };
        let border = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(accent);
        frame.render_widget(Paragraph::new(text).block(border), prompt);
        frame.render_widget(Line::from(hint).fg(colors.muted), help);
    }
}
