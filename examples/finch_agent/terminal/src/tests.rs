use super::*;
use crossterm::event::KeyEvent;
use ratatui::{Terminal, backend::TestBackend};

fn draw(view: &mut View, width: u16, height: u16) -> String {
    let Ok(mut screen) = Terminal::new(TestBackend::new(width, height));
    let Ok(_) = screen.draw(|frame| view.draw(frame));
    screen
        .backend()
        .buffer()
        .content()
        .chunks(usize::from(width))
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn only_a_visible_review_and_a_plain_press_can_approve() {
    let press = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
    let yes = press(KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(review_command(&yes, true), Review::Approve);
    assert_eq!(review_command(&yes, false), Review::Ignore);
    let shifted = press(KeyCode::Char('Y'), KeyModifiers::SHIFT);
    assert_eq!(review_command(&shifted, true), Review::Approve);
    for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
        let held = KeyEvent::new_with_kind(KeyCode::Char('y'), KeyModifiers::NONE, kind);
        assert_eq!(review_command(&Event::Key(held), true), Review::Ignore);
    }
    assert_eq!(
        review_command(&Event::Paste("y".into()), true),
        Review::Ignore
    );
    for key in [
        press(KeyCode::Enter, KeyModifiers::NONE),
        press(KeyCode::Char('n'), KeyModifiers::NONE),
        press(KeyCode::Char('y'), KeyModifiers::CONTROL),
        press(KeyCode::Char('y'), KeyModifiers::ALT),
    ] {
        assert_eq!(review_command(&key, true), Review::Deny);
    }
    for ch in ['c', 'd'] {
        assert_eq!(
            review_command(&press(KeyCode::Char(ch), KeyModifiers::CONTROL), false),
            Review::Quit
        );
    }
}

#[test]
fn review_replaces_history_and_scrolls_from_the_top() {
    let mut view = View::default();
    view.entries.push_back(Entry::new("Finch", "prior text"));
    view.confirmation = Some(Entry::new("Send contents?", "a.md\n1\n2\n3\n4\n5\n6\nlast"));
    assert!(draw(&mut view, 30, 6).contains("Resize"));
    assert_eq!(view.page, 0);
    let first = draw(&mut view, 38, 10);
    assert!(first.contains("Send contents?") && first.contains("a.md"));
    assert!(first.contains("[y/N]") && !first.contains("prior text") && !first.contains("last"));
    assert!(view.page > 0 && view.page <= 4);
    view.scroll = u16::MAX;
    assert!(draw(&mut view, 38, 10).contains("last"));
}

#[test]
fn paste_is_all_or_nothing_and_the_caret_preserves_clusters() {
    let mut view = View::default();
    view.insert("first\nsecond");
    view.insert(&"🐦".repeat(4096));
    assert!(view.input_rejected);
    assert_eq!(view.input, "first\nsecond");
    assert!(draw(&mut view, 60, 16).contains("Input unchanged"));
    view.insert(&format!("{}cafe\u{301} 👩‍💻!", "x".repeat(16_300)));
    assert!(!view.input_rejected);
    let rendered = draw(&mut view, 40, 10);
    // The backend stores a blank cell after a double-width glyph.
    assert!(
        rendered.contains("cafe\u{301} 👩‍💻") && rendered.contains("!▋"),
        "{rendered}"
    );
    assert_eq!(view::visible_tail("xo\u{301}👩‍💻", 3), "o\u{301}👩‍💻");
    assert_eq!(view::visible_tail("x👩‍💻", 1), "");
}

#[test]
fn file_and_model_text_cannot_issue_terminal_commands() {
    assert_eq!(
        literal("\x1b[2J\u{202e}123\u{2069}\tend\n"),
        "�[2J�123� end\n"
    );
}
