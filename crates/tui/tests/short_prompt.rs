use std::path::PathBuf;

use axel_tui::{launcher::Launcher, view::launcher_view};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

#[test]
fn prompt_remains_visible_and_editable_after_split_shrinks_it() {
    // Rex can leave only one or two terminal rows after splitting the launcher.
    for height in 1..=3 {
        let mut launcher = Launcher::new(PathBuf::from("."), vec![], vec![], vec![]);
        launcher.pane_grows = true;
        let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
        let frame = terminal.draw(|frame| launcher_view::render(frame, &launcher, 0)).unwrap();
        assert!(frame.buffer.content.iter().any(|cell| cell.symbol() == "›"));
        for character in "hello".chars() {
            launcher.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        let frame = terminal.draw(|frame| launcher_view::render(frame, &launcher, 0)).unwrap();
        let text: String = frame.buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("hello"), "missing typed text at height {height}: {text}");
        assert_eq!(launcher.title.text(), "hello");
    }
}
