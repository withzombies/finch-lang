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

fn key(ch: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
}

fn enter(answer: &mut Answer) -> Review {
    answer.review(
        &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        true,
    )
}

#[test]
fn a_whole_line_belongs_to_the_review() {
    for line in [
        "",
        "/result 1",
        "no",
        "nread this",
        "yes",
        "yes please",
        "ny",
        "yy",
        " y",
        "y ",
    ] {
        let mut answer = Answer::default();
        for c in line.chars() {
            assert_eq!(answer.review(&key(c), true), Review::Ignore);
        }
        assert_eq!(enter(&mut answer), Review::Deny, "{line}");
    }
    for event in [
        key('y'),
        Event::Key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT)),
    ] {
        let mut answer = Answer::default();
        assert_eq!(answer.review(&event, true), Review::Ignore);
        assert_eq!(enter(&mut answer), Review::Approve);
    }
}

#[test]
fn hidden_pasted_held_or_modified_keys_cannot_grant_consent() {
    let mut answer = Answer::default();
    answer.review(&key('y'), false);
    assert_eq!(enter(&mut answer), Review::Deny);
    for event in [
        Event::Paste("y".to_owned()),
        Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
        Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT)),
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )),
        Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )),
    ] {
        let mut answer = Answer::default();
        assert_eq!(answer.review(&event, true), Review::Ignore);
        assert_eq!(enter(&mut answer), Review::Deny);
    }
    for ch in ['c', 'd'] {
        let quit = Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
        assert_eq!(answer.review(&quit, false), Review::Quit);
    }
    assert_eq!(
        answer.review(
            &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            true
        ),
        Review::Deny
    );
}

#[test]
fn partial_stale_input_cannot_combine_with_a_fresh_approval() {
    let mut answer = Answer::default();
    assert!(answer.discard(&key('/')));
    assert_eq!(answer.review(&key('y'), true), Review::Ignore);
    assert_eq!(enter(&mut answer), Review::Deny);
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
/// One slot models a ready key or the first Pending at an empty queue.
struct Keys(VecDeque<Option<Event>>);

impl Stream for Keys {
    type Item = io::Result<Event>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        match self.0.pop_front() {
            Some(Some(key)) => Poll::Ready(Some(Ok(key))),
            Some(None) => Poll::Pending,
            None => Poll::Ready(None),
        }
    }
}

#[test]
fn only_keys_after_the_first_pending_reach_the_review() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let key = |c, mods| Some(Event::Key(KeyEvent::new(KeyCode::Char(c), mods)));
    let yes = key('y', KeyModifiers::NONE);
    let no = key('n', KeyModifiers::NONE);
    let mut cx = Context::from_waker(Waker::noop());
    let mut keys = Keys([yes.clone(), yes.clone(), None, no].into());
    let mut answer = Answer::default();
    let mut event = std::pin::pin!(read_next(&mut keys, true, &mut answer));
    assert!(event.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        event.as_mut().poll(&mut cx),
        Poll::Ready(Some(Ok(Event::Key(KeyEvent {
            code: KeyCode::Char('n'),
            ..
        }))))
    ));

    let mut quit = Keys([yes, key('c', KeyModifiers::CONTROL), None].into());
    assert!(matches!(
        std::pin::pin!(read_next(&mut quit, true, &mut Answer::default())).poll(&mut cx),
        Poll::Ready(None)
    ));
}
#[test]
fn notification_latches_coalesces_and_never_consumes_a_key() {
    use std::future::Future;
    use std::task::{Context, Waker};
    let signal = Notifier::default();
    let mut cx = Context::from_waker(Waker::noop());
    let mut keys = Keys([Some(Event::Paste("partial".into()))].into());
    signal.notify();
    signal.notify();
    assert!(matches!(
        std::pin::pin!(notice::read_or_refresh(&signal.signal, &mut keys)).poll(&mut cx),
        Poll::Ready(Some(Ok(Input::Refresh)))
    ));
    assert!(matches!(
        std::pin::pin!(notice::read_or_refresh(&signal.signal, &mut keys)).poll(&mut cx),
        Poll::Ready(Some(Ok(Input::Key(Event::Paste(text))))) if text == "partial"
    ));
}

#[test]
fn notices_wake_the_current_reader_and_release_cancelled_wakers() {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    #[derive(Default)]
    struct Counter(AtomicUsize);
    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let counter = Arc::new(Counter::default());
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut keys = Keys([None, None].into());
    let signal = Notifier::default();
    {
        let mut cancelled = std::pin::pin!(notice::read_or_refresh(&signal.signal, &mut keys));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(Arc::strong_count(&counter), 2);
    let mut read = std::pin::pin!(notice::read_or_refresh(&signal.signal, &mut keys));
    assert!(read.as_mut().poll(&mut cx).is_pending());
    std::thread::scope(|s| {
        s.spawn(|| signal.notify());
    });
    assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    assert!(matches!(
        read.as_mut().poll(&mut cx),
        Poll::Ready(Some(Ok(Input::Refresh)))
    ));
}
