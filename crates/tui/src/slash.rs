//! Completion from the command catalog of the current managed recipient.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use axel_acp::socket::{self, Command, Reply, SkillRef, SlashCommand};
use axel_store::{Harness, SessionRuntime, SessionState, Store};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::{Line, Span};

use crate::input::TextInput;
use crate::mention;
use crate::{theme, util};

const REFRESH: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(crate) struct SlashMenu {
    session: Option<String>,
    commands: Vec<SlashCommand>,
    pending: Option<Receiver<Vec<SlashCommand>>>,
    refresh_after: Option<Instant>,
    opened: Option<usize>,
    selected: usize,
}

impl Clone for SlashMenu {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            commands: self.commands.clone(),
            opened: self.opened,
            selected: self.selected,
            ..Self::default()
        }
    }
}

impl SlashMenu {
    pub(crate) fn refresh(&mut self, store: &Store, session: Option<String>, completing: bool) {
        if self.session != session {
            *self = Self {
                session,
                ..Self::default()
            };
        }
        if !completing {
            self.opened = None;
        }
        if let Some(pending) = &self.pending {
            let commands = match pending.try_recv() {
                Ok(commands) => commands,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Vec::new(),
            };
            if self.commands != commands {
                self.opened = None;
                self.selected = 0;
                self.commands = commands;
            }
            self.pending = None;
        }
        let Some(id) = &self.session else { return };
        let now = Instant::now();
        if self
            .refresh_after
            .is_some_and(|deadline| now < deadline || !completing)
        {
            return;
        }
        self.refresh_after = Some(now + REFRESH);
        let Some(path) = store
            .get_session(id)
            .ok()
            .flatten()
            .filter(|s| {
                s.ended_at.is_none()
                    && s.runtime == SessionRuntime::Managed
                    && s.state != SessionState::Paused
                    && matches!(s.harness, Harness::Claude | Harness::Codex)
            })
            .and_then(|s| s.socket_path)
        else {
            self.opened = None;
            self.commands.clear();
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let commands = match socket::send(&path, &Command::Commands) {
                Ok(Reply::Commands { commands }) => commands,
                _ => Vec::new(),
            };
            let _ = tx.send(commands);
        });
    }

    fn matches(&self, query: &str, commands: bool) -> Vec<&SlashCommand> {
        let eligible = self.commands.iter().filter(|c| match &c.skill_path {
            None => commands,
            Some(_) => !commands || c.name != "swarm",
        });
        let mut names = Vec::new();
        for c in eligible.clone() {
            if !names.iter().any(|(name, _)| name == &c.name) {
                names.push((c.name.clone(), None));
            }
        }
        mention::matches(query, &names)
            .into_iter()
            .flat_map(|(name, _)| eligible.clone().filter(move |c| c.name == name))
            .collect()
    }

    fn options(&self, input: &TextInput) -> Vec<&SlashCommand> {
        match input.slash_at_cursor() {
            Some((at, _, query, commands)) if self.opened == Some(at) => self.matches(&query, commands),
            _ => Vec::new(),
        }
    }

    pub(crate) fn can_open(&self, input: &TextInput) -> bool {
        input.slash_at_cursor()
            .is_some_and(|(_, _, query, commands)| !self.matches(&query, commands).is_empty())
    }

    pub(crate) fn row_count(&self, input: &TextInput) -> usize {
        self.options(input).len().min(mention::MAX_ROWS)
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent, input: &mut TextInput) -> bool {
        let Some((at, end, query, commands)) = input.slash_at_cursor() else {
            self.opened = None;
            return false;
        };
        if self.opened != Some(at) {
            self.opened = None;
        }
        if self.opened.is_none() && key.code == KeyCode::Tab && key.modifiers.is_empty() {
            if self.matches(&query, commands).is_empty() {
                return false;
            }
            self.opened = Some(at);
            self.selected = 0;
            return true;
        }
        if self.opened.is_none() {
            return false;
        }
        let options = self.matches(&query, commands);
        let count = options.len();
        if count == 0 {
            self.opened = None;
            return false;
        }
        if key.modifiers.is_empty() {
            let selected = self.selected.min(count - 1);
            match key.code {
                KeyCode::Up => self.selected = selected.checked_sub(1).unwrap_or(count - 1),
                KeyCode::Down => self.selected = (selected + 1) % count,
                KeyCode::Esc => self.opened = None,
                KeyCode::Tab | KeyCode::Enter => {
                    let command = options[selected];
                    if let Some(path) = &command.skill_path {
                        input.complete_skill(at, end, SkillRef { name: command.name.clone(), path: path.clone() });
                    } else {
                        input.complete_token(at, end, '/', &command.name);
                    }
                    self.opened = None;
                }
                _ => {
                    self.selected = 0;
                    return false;
                }
            }
            return true;
        }
        false
    }

    pub(crate) fn lines(
        &self,
        input: &TextInput,
        indent: usize,
        width: usize,
        rows: usize,
    ) -> Vec<Line<'static>> {
        let options = self.options(input);
        let selected = self.selected.min(options.len().saturating_sub(1));
        let first = selected.saturating_sub(rows.saturating_sub(1));
        options
            .into_iter()
            .enumerate()
            .skip(first)
            .take(rows)
            .map(|(i, command)| {
                let hint = command
                    .hint
                    .as_deref()
                    .map_or(String::new(), |hint| format!(" {hint}"));
                let path = command.skill_path.as_ref()
                    .filter(|_| self.commands.iter().filter(|c| c.name == command.name).count() > 1)
                    .map_or(String::new(), |path| format!("  [{}]", path.display()));
                let label = format!("/{}{hint}{path}  {}", command.name, command.description)
                    .replace(['\n', '\r', '\t'], " ");
                let style = if i == selected {
                    theme::pill()
                } else {
                    theme::dim()
                };
                Line::from(vec![
                    Span::raw(" ".repeat(indent)),
                    Span::styled(util::ellipsize(&label, width.saturating_sub(indent)), style),
                ])
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn duplicate_skills_can_be_picked_by_path_inside_a_prompt() {
        let skill = |path: &str| SlashCommand {
            name: "notes".into(),
            description: format!("Notes from {path}"),
            hint: None,
            skill_path: Some(path.into()),
        };
        let mut menu = SlashMenu {
            commands: vec![skill("/project/SKILL.md"), skill("/personal/SKILL.md")],
            ..SlashMenu::default()
        };
        let mut input = TextInput::with_text("Format with $no");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(menu.handle_key(key(KeyCode::Tab), &mut input));
        assert_eq!(menu.row_count(&input), 2);
        assert!(menu.handle_key(key(KeyCode::Down), &mut input));
        assert!(menu.handle_key(key(KeyCode::Enter), &mut input));
        assert_eq!(input.text(), "Format with $notes ");
        assert_eq!(input.skills()[0].path, std::path::Path::new("/personal/SKILL.md"));
        input.undo();
        assert!(input.skills().is_empty());
        input.redo();
        assert_eq!(input.skills()[0].path, std::path::Path::new("/personal/SKILL.md"));
    }

    #[test]
    fn recipient_changes_drop_open_menus_and_in_flight_catalogs() {
        let (tx, rx) = mpsc::channel();
        let mut menu = SlashMenu {
            session: Some("claude".into()),
            pending: Some(rx),
            opened: Some(0),
            ..SlashMenu::default()
        };
        let store = Store::open_memory().unwrap();
        menu.refresh(&store, Some("codex".into()), true);
        assert!(tx.send(vec![]).is_err());
        assert!(menu.opened.is_none());
        assert_eq!(menu.session.as_deref(), Some("codex"));
    }

    #[test]
    fn completes_only_the_command_token_and_keeps_arguments() {
        let mut menu = SlashMenu {
            commands: vec![SlashCommand {
                name: "review".into(),
                description: "Inspect changes".into(),
                hint: Some("instructions".into()),
                skill_path: None,
            }],
            ..SlashMenu::default()
        };
        let mut input = TextInput::new();
        input.set_text("@codex /rev text");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!menu.handle_key(key(KeyCode::Tab), &mut input));
        for _ in " text".chars() {
            input.handle_key(key(KeyCode::Left));
        }
        assert!(menu.handle_key(key(KeyCode::Tab), &mut input));
        assert_eq!(menu.row_count(&input), 1);
        assert_eq!(menu.lines(&input, 2, 10, 1).len(), 1);
        assert!(menu.handle_key(key(KeyCode::Esc), &mut input));
        assert_eq!(menu.row_count(&input), 0);
        assert!(menu.handle_key(key(KeyCode::Tab), &mut input));
        assert!(menu.handle_key(key(KeyCode::Enter), &mut input));
        assert_eq!(input.text(), "@codex /review text");
        assert_eq!(menu.row_count(&input), 0);
        assert!(!menu.handle_key(key(KeyCode::Enter), &mut input));
    }
}
