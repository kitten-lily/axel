//! What the composer's completion menus (slash commands, `@name` mentions,
//! workspace files) share: the keys that move through an open list, and the
//! plain one-row-per-option rendering.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};

use crate::{theme, util};

/// What a key did to an open list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Nav {
    /// ↑/↓ (or ^P/^N) moved the pick.
    Moved,
    /// Tab or Enter took this row.
    Accept(usize),
    /// Esc hid the list.
    Dismiss,
    /// Not the list's key: the caller's, and the pick starts over at the top.
    Pass,
}

/// Feed a key to a list of `count` rows with `selected` picked. ↑/↓ wrap.
pub(crate) fn nav(key: KeyEvent, selected: &mut usize, count: usize) -> Nav {
    if count == 0 {
        return Nav::Pass;
    }
    let sel = (*selected).min(count - 1);
    let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
    let ctrl = key.modifiers == KeyModifiers::CONTROL;
    let up = || sel.checked_sub(1).unwrap_or(count - 1);
    match key.code {
        KeyCode::Up if plain => *selected = up(),
        KeyCode::Char('p') if ctrl => *selected = up(),
        KeyCode::Down if plain => *selected = (sel + 1) % count,
        KeyCode::Char('n') if ctrl => *selected = (sel + 1) % count,
        KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => {
            *selected = 0;
            return Nav::Accept(sel);
        }
        KeyCode::Esc => {
            *selected = 0;
            return Nav::Dismiss;
        }
        _ => {
            *selected = 0;
            return Nav::Pass;
        }
    }
    Nav::Moved
}

/// One row per label, `width` wide and indented by `indent`: the picked one
/// highlighted, scrolled to keep it among the `rows` shown.
pub(crate) fn lines(labels: Vec<String>, selected: usize, indent: usize, width: usize, rows: usize) -> Vec<Line<'static>> {
    let selected = selected.min(labels.len().saturating_sub(1));
    let first = selected.saturating_sub(rows.saturating_sub(1));
    labels
        .into_iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, label)| {
            let label = label.replace(['\n', '\r', '\t'], " ");
            let style = if i == selected { theme::pill() } else { theme::dim() };
            Line::from(vec![
                Span::raw(" ".repeat(indent)),
                Span::styled(util::ellipsize(&label, width.saturating_sub(indent)), style),
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn arrows_wrap_accept_takes_the_pick_and_other_keys_pass() {
        let mut sel = 0;
        assert_eq!(nav(key(KeyCode::Up, KeyModifiers::NONE), &mut sel, 3), Nav::Moved);
        assert_eq!(sel, 2);
        assert_eq!(nav(key(KeyCode::Char('n'), KeyModifiers::CONTROL), &mut sel, 3), Nav::Moved);
        assert_eq!(sel, 0);
        assert_eq!(nav(key(KeyCode::Down, KeyModifiers::SHIFT), &mut sel, 3), Nav::Moved);
        assert_eq!(nav(key(KeyCode::Enter, KeyModifiers::NONE), &mut sel, 3), Nav::Accept(1));
        assert_eq!(sel, 0);
        assert_eq!(nav(key(KeyCode::Tab, KeyModifiers::CONTROL), &mut sel, 3), Nav::Pass);
        assert_eq!(nav(key(KeyCode::Esc, KeyModifiers::NONE), &mut sel, 3), Nav::Dismiss);
        assert_eq!(nav(key(KeyCode::Down, KeyModifiers::NONE), &mut sel, 0), Nav::Pass, "an empty list takes nothing");
    }

    #[test]
    fn rows_scroll_to_keep_the_pick_in_view() {
        let labels: Vec<String> = (0..8).map(|i| format!("row {i}")).collect();
        let shown = lines(labels, 6, 2, 20, 3);
        assert_eq!(shown.len(), 3);
        assert!(shown[2].spans[1].content.contains("row 6"));
    }
}
