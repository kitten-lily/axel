//! Recent threads: the pane under the launcher's prompt.  Pure: it consumes
//! [`KeyEvent`]s and produces [`PickAction`]s.  Type to filter, ↑↓ to move,
//! Enter to open; ↑ on the first row goes back to the prompt.  Ctrl+S
//! settles (or reopens), Ctrl+X archives, Ctrl+D twice deletes. Tab marks rows.

use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use axel_i18n::t;
use crate::input::TextInput;
use crate::ThreadOp;
use crate::model::ThreadRow;
use crate::util::fuzzy_score;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickAction {
    None,
    Quit,
    /// Open this thread.
    Open(String),
    /// Move to the prompt pane above.
    FocusPrompt,
    /// Settle, reopen, archive or delete this thread.
    Manage(String, ThreadOp),
    ManageMany(Vec<String>, ThreadOp),
}

/// Caps one bulk operation to keep selection memory and work bounded.
pub const PICK_SELECTION_MAX: usize = 1000;

#[derive(Clone, Debug, Default)]
pub struct ThreadPicker {
    pub threads: Vec<ThreadRow>,
    pub filter: TextInput,
    /// Index into [`ThreadPicker::visible`].
    pub sel: usize,
    /// Thread waiting for a second Ctrl+D.
    pub confirm_delete: Option<Vec<String>>,
    pub marked: BTreeSet<String>,
    /// One line about the last action, or what the next key will do.
    pub notice: Option<String>,
    /// Whether settle/archive/delete are available.
    pub can_manage: bool,
}

impl ThreadPicker {
    pub fn new(threads: Vec<ThreadRow>) -> Self {
        Self { threads, ..Default::default() }
    }

    /// Replace the rows, keeping the cursor on the same thread when it's still there.
    pub fn set_threads(&mut self, threads: Vec<ThreadRow>) {
        let current = self.selected().map(|t| t.id.clone());
        self.threads = threads;
        self.marked.retain(|id| self.threads.iter().any(|t| &t.id == id));
        let visible = self.visible();
        self.sel = current
            .and_then(|id| visible.iter().position(|&i| self.threads[i].id == id))
            .unwrap_or_else(|| self.sel.min(visible.len().saturating_sub(1)));
    }

    /// Indices of the threads matching the filter: recency order, or best
    /// match first while filtering.
    pub fn visible(&self) -> Vec<usize> {
        let needle = self.filter.text();
        let mut scored: Vec<(u32, usize)> = self
            .threads
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let hay = format!("{} {} {}", t.title, t.projects.join(" "), t.agents.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(" "));
                fuzzy_score(&needle, &hay).map(|s| (s, i))
            })
            .collect();
        if !needle.is_empty() {
            scored.sort_by_key(|(score, i)| (std::cmp::Reverse(*score), *i));
        }
        scored.into_iter().map(|(_, i)| i).collect()
    }

    pub fn selected(&self) -> Option<&ThreadRow> {
        self.visible().get(self.sel).map(|&i| &self.threads[i])
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PickAction {
        if key.kind == crossterm::event::KeyEventKind::Release { return PickAction::None; }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('d') && key.kind == crossterm::event::KeyEventKind::Repeat {
            return PickAction::None;
        }
        if ctrl && key.code == KeyCode::Char('c') {
            return PickAction::Quit;
        }
        let n = self.visible().len();
        let armed = self.confirm_delete.take();
        if !(ctrl && key.code == KeyCode::Char('d')) {
            self.notice = None;
        }
        if self.can_manage {
            if key.code == KeyCode::Tab {
                if let Some(id) = self.selected().map(|t| t.id.clone())
                    && !self.marked.remove(&id) && self.marked.len() < PICK_SELECTION_MAX {
                    self.marked.insert(id);
                }
                self.sel = (self.sel + 1).min(n.saturating_sub(1));
                return PickAction::None;
            }
            if ctrl && key.code == KeyCode::Char('a') {
                for i in self.visible() {
                    if self.marked.len() == PICK_SELECTION_MAX { break; }
                    self.marked.insert(self.threads[i].id.clone());
                }
                return PickAction::None;
            }
            if ctrl && matches!(key.code, KeyCode::Char('s' | 'x' | 'd')) {
                return self.manage_key(key.code, armed);
            }
        }
        match key.code {
            KeyCode::Up if self.sel == 0 => return PickAction::FocusPrompt,
            KeyCode::BackTab => return PickAction::FocusPrompt,
            KeyCode::Up => self.sel -= 1,
            KeyCode::Char('p') if ctrl => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('n') if ctrl => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(10),
            KeyCode::PageDown => self.sel = (self.sel + 10).min(n.saturating_sub(1)),
            KeyCode::Enter => {
                if let Some(t) = self.selected() {
                    return PickAction::Open(t.id.clone());
                }
            }
            KeyCode::Esc if !self.marked.is_empty() => { self.marked.clear(); }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.sel = 0;
            }
            KeyCode::Esc => return PickAction::Quit,
            _ => {
                if self.filter.handle_key(key) {
                    self.sel = 0;
                }
            }
        }
        PickAction::None
    }

    fn manage_key(&mut self, code: KeyCode, armed: Option<Vec<String>>) -> PickAction {
        assert!(self.marked.len() <= PICK_SELECTION_MAX);
        let ids: Vec<String> = if self.marked.is_empty() {
            self.selected().map(|t| vec![t.id.clone()]).unwrap_or_default()
        } else { self.marked.iter().cloned().collect() };
        if ids.is_empty() { return PickAction::None; }
        let op = match code {
            KeyCode::Char('s') => {
                let all_settled = ids.iter().all(|id| self.threads.iter().any(|t| &t.id == id && t.settled));
                if all_settled { ThreadOp::Reopen } else { ThreadOp::Settle }
            }
            KeyCode::Char('x') => ThreadOp::Archive,
            KeyCode::Char('d') => {
                if armed.as_ref() != Some(&ids) {
                    self.notice = Some(if ids.len() == 1 {
                        let title = &self.threads.iter().find(|t| t.id == ids[0]).expect("selected thread exists").title;
                        t!("Ctrl+D again deletes “{title}”", title = title)
                    } else { t!("Ctrl+D again deletes {n} threads and stops their sessions", n = ids.len()) });
                    self.confirm_delete = Some(ids);
                    return PickAction::None;
                }
                self.notice = None;
                ThreadOp::Delete
            }
            _ => unreachable!("only management shortcuts reach manage_key"),
        };
        assert!(ids.len() <= PICK_SELECTION_MAX);
        if self.marked.is_empty() { PickAction::Manage(ids[0].clone(), op) }
        else { PickAction::ManageMany(ids, op) }
    }

    pub fn help(&self) -> Vec<(&'static str, &'static str)> {
        let esc = if self.filter.is_empty() { t!("close") } else { t!("clear") };
        let mut v = vec![("Enter", t!("open"))];
        if self.can_manage {
            let all_settled = if self.marked.is_empty() { self.selected().is_some_and(|t| t.settled) }
                else { self.threads.iter().filter(|t| self.marked.contains(&t.id)).all(|t| t.settled) };
            let settle = if all_settled { t!("reopen") } else { t!("settle") };
            v.extend([("Tab", t!("toggle")), ("^D", t!("delete")), ("^X", t!("archive")), ("^S", settle), ("^A", t!("select all"))]);
        }
        v.extend([(t!("type"), t!("filter")), ("Esc", esc)]);
        v
    }

    /// Open and settled counts, for the title line.
    pub fn counts(&self) -> (usize, usize) {
        let settled = self.threads.iter().filter(|t| t.settled).count();
        (self.threads.len() - settled, settled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn row(id: &str, title: &str, updated_at: i64) -> ThreadRow {
        ThreadRow { id: id.into(), title: title.into(), updated_at, ..Default::default() }
    }

    fn picker() -> ThreadPicker {
        ThreadPicker::new(vec![row("t1", "Fix the login bug", 30), row("t2", "Remote hosts", 20), row("t3", "Composer polish", 10)])
    }

    #[test]
    fn enter_opens_the_selected_thread_and_up_at_the_top_goes_to_the_prompt() {
        let mut p = picker();
        assert_eq!(p.handle_key(key(KeyCode::Up)), PickAction::FocusPrompt);
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PickAction::Open("t2".into()));
        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.sel, 2, "clamped at the last row");
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickAction::Quit);
    }

    #[test]
    fn typing_filters_and_esc_clears_the_filter_first() {
        let mut p = picker();
        for c in "remote".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(p.visible(), vec![1]);
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PickAction::Open("t2".into()));
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickAction::None);
        assert_eq!(p.visible().len(), 3);
        for c in "zzz".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(p.handle_key(key(KeyCode::Enter)), PickAction::None, "nothing to open");
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn settle_archive_and_a_confirmed_delete() {
        let mut p = picker();
        p.can_manage = true;
        assert_eq!(p.handle_key(ctrl('s')), PickAction::Manage("t1".into(), ThreadOp::Settle));
        p.threads[0].settled = true;
        assert_eq!(p.handle_key(ctrl('s')), PickAction::Manage("t1".into(), ThreadOp::Reopen), "settled: reopens");
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(ctrl('x')), PickAction::Manage("t2".into(), ThreadOp::Archive));
        assert_eq!(p.handle_key(ctrl('d')), PickAction::None, "first Ctrl+D only asks");
        assert!(p.notice.as_deref().is_some_and(|n| n.contains("Remote hosts")));
        assert_eq!(p.handle_key(ctrl('d')), PickAction::Manage("t2".into(), ThreadOp::Delete));
        // Any other key disarms it.
        p.handle_key(ctrl('d'));
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(ctrl('d')), PickAction::None);
        assert!(p.notice.as_deref().is_some_and(|n| n.contains("Composer")));
        // Without the callback, the keys do nothing to threads.
        let mut p = picker();
        assert_eq!(p.handle_key(ctrl('x')), PickAction::None);
    }

    #[test]
    fn a_refresh_keeps_the_cursor_on_the_same_thread() {
        let mut p = picker();
        p.handle_key(key(KeyCode::Down));
        p.set_threads(vec![row("t9", "New one", 40), row("t1", "Fix the login bug", 30), row("t2", "Remote hosts", 20)]);
        assert_eq!(p.selected().map(|t| t.id.as_str()), Some("t2"));
    }
    #[test]
    fn selection_survives_filter_and_refresh_but_confirmation_tracks_exact_ids() {
        let mut p = picker();
        p.can_manage = true;
        p.handle_key(key(KeyCode::Tab));
        p.handle_key(key(KeyCode::Tab));
        assert_eq!(p.marked.len(), 2);
        p.handle_key(key(KeyCode::Char('z')));
        assert!(p.visible().is_empty());
        assert_eq!(p.handle_key(ctrl('d')), PickAction::None);
        assert_eq!(p.handle_key(ctrl('d')), PickAction::ManageMany(vec!["t1".into(), "t2".into()], ThreadOp::Delete));
        p.handle_key(ctrl('d'));
        p.set_threads(vec![row("t1", "Fix", 30)]);
        assert_eq!(p.marked.len(), 1);
        assert_eq!(p.handle_key(ctrl('d')), PickAction::None, "removed row changes confirmed set");
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickAction::None);
        assert!(p.marked.is_empty());
        assert!(!p.filter.is_empty(), "first escape clears selection only");
    }

    #[test]
    fn select_all_is_filtered_bounded_and_mixed_selection_settles() {
        let mut p = picker();
        p.can_manage = true;
        p.threads[0].settled = true;
        p.handle_key(ctrl('a'));
        assert!(matches!(p.handle_key(ctrl('s')), PickAction::ManageMany(_, ThreadOp::Settle)));
        for t in &mut p.threads { t.settled = true; }
        assert!(matches!(p.handle_key(ctrl('s')), PickAction::ManageMany(_, ThreadOp::Reopen)));
        p.handle_key(key(KeyCode::Esc));
        for c in "remote".chars() { p.handle_key(key(KeyCode::Char(c))); }
        p.handle_key(ctrl('a'));
        assert_eq!(p.marked, BTreeSet::from(["t2".into()]));
        p.filter.clear();
        p.set_threads((0..PICK_SELECTION_MAX + 1).map(|i| row(&i.to_string(), "thread", 0)).collect());
        p.handle_key(ctrl('a'));
        assert_eq!(p.marked.len(), PICK_SELECTION_MAX);
    }

    #[test]
    fn held_delete_does_not_confirm_and_navigation_disarms() {
        let mut p = picker();
        p.can_manage = true;
        p.handle_key(ctrl('a'));
        p.handle_key(ctrl('d'));
        let mut repeat = ctrl('d');
        repeat.kind = crossterm::event::KeyEventKind::Repeat;
        assert_eq!(p.handle_key(repeat), PickAction::None);
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.handle_key(ctrl('d')), PickAction::None);
        assert!(matches!(p.handle_key(ctrl('d')), PickAction::ManageMany(_, ThreadOp::Delete)));
    }

}
