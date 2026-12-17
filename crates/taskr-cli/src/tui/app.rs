//! The TUI's state machine: what is shown and selected, and what each key does. No terminal,
//! store or engine here: keys turn into [`Effect`]s that the runtime ([`super::run`]) carries
//! out, and new results arrive through [`App::set_view`]. So all of it is testable as is.

use std::collections::{BTreeMap, BTreeSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use taskr_model::DocUrl;

use super::view::{BoardChoice, BoardView, Card, ComponentView, sort_cards};

/// A change to one task that a key asks for. The runtime applies it to the task document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEdit {
    /// Moved into lane `lane`: apply its drop edit (field -> value).
    Drop {
        lane: String,
        fields: BTreeMap<String, String>,
    },
    Title(String),
    Status(String),
    AssignMe,
    Claim,
    Release,
}

/// What the runtime must do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Edit {
        task: DocUrl,
        edit: TaskEdit,
    },
    /// The filter text changed: evaluate it and call [`App::set_filter`].
    Filter(String),
    /// Fill [`App::detail`] for this task.
    Detail(DocUrl),
    /// Open board `n` of [`App::boards`] and call [`App::set_board`].
    Board(usize),
    Quit,
}

/// What a text prompt edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Title,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Typing a filter; `before` is restored by Esc.
    Filter {
        before: String,
    },
    Prompt {
        kind: PromptKind,
        task: DocUrl,
        input: String,
    },
    Detail {
        task: DocUrl,
        scroll: u16,
    },
    Help,
    Picker {
        selected: usize,
    },
}

/// The whole UI state.
#[derive(Debug)]
pub struct App {
    /// The project's name, for the header.
    pub project: String,
    /// How the store is reached, for the header (`store` or `via taskr serve`).
    pub link: String,
    pub boards: Vec<BoardChoice>,
    /// Index into [`App::boards`] of the board shown.
    pub board: usize,
    pub view: BoardView,
    /// The component shown.
    pub component: usize,
    /// Per component: the selected (lane, row); tables use lane 0.
    cursors: Vec<(usize, usize)>,
    /// Per component: a sort chosen with `o`/`O` (column index, descending) over the board's.
    table_sort: Vec<Option<(usize, bool)>>,
    pub mode: Mode,
    /// The live filter's text.
    pub filter: String,
    /// Its parse errors, as a plain-text report.
    pub filter_error: Option<String>,
    /// The tasks the filter matches; `None` when there's no filter.
    matches: Option<BTreeSet<DocUrl>>,
    /// A one-line message for the status bar.
    pub message: Option<String>,
    /// The detail pane's lines, filled by the runtime.
    pub detail: Vec<String>,
    /// The workflow's status ids (for the status prompt).
    pub statuses: Vec<String>,
    pub quit: bool,
}

impl App {
    pub fn new(project: impl Into<String>, boards: Vec<BoardChoice>) -> Self {
        Self {
            project: project.into(),
            link: "store".to_owned(),
            boards,
            board: 0,
            view: BoardView::default(),
            component: 0,
            cursors: Vec::new(),
            table_sort: Vec::new(),
            mode: Mode::Normal,
            filter: String::new(),
            filter_error: None,
            matches: None,
            message: None,
            detail: Vec::new(),
            statuses: Vec::new(),
            quit: false,
        }
    }

    /// Start in the board picker (several boards and none chosen).
    pub fn pick_board(&mut self) {
        self.mode = Mode::Picker {
            selected: self.board,
        };
    }

    /// Show board `index` with `view`, from its first component.
    pub fn set_board(&mut self, index: usize, view: BoardView) {
        self.board = index;
        self.component = 0;
        self.cursors.clear();
        self.table_sort.clear();
        self.set_view(view);
    }

    /// New results for the board shown. The selection follows the selected task (into another
    /// lane, if it moved), else stays where it was.
    pub fn set_view(&mut self, view: BoardView) {
        let selected = self.selected().map(|c| c.url);
        self.view = view;
        let n = self.view.components.len();
        self.cursors.resize(n, (0, 0));
        self.table_sort.resize(n, None);
        if self.component >= n {
            self.component = n.saturating_sub(1);
        }
        if let Some(url) = selected {
            self.select_task(url);
        }
        self.clamp();
    }

    /// Set the filter's outcome: the matching tasks, or the error report. An error keeps the
    /// last good result, so the board doesn't flicker while typing.
    pub fn set_filter(&mut self, result: Result<Option<BTreeSet<DocUrl>>, String>) {
        match result {
            Ok(matches) => {
                self.matches = matches;
                self.filter_error = None;
            }
            Err(report) => self.filter_error = Some(report),
        }
        self.clamp();
    }

    fn visible(&self, card: &Card) -> bool {
        self.matches.as_ref().is_none_or(|m| m.contains(&card.url))
    }

    /// The number of lanes of component `c` (1 for a table).
    fn lanes(&self, c: usize) -> usize {
        match self.view.components.get(c) {
            Some(ComponentView::Kanban { lanes, .. }) => lanes.len(),
            _ => 1,
        }
    }

    /// The cards of lane `lane` of component `c`, filtered, in display order.
    pub fn lane_cards(&self, c: usize, lane: usize) -> Vec<&Card> {
        match self.view.components.get(c) {
            Some(ComponentView::Kanban { lanes, .. }) => lanes
                .get(lane)
                .map(|l| l.cards.iter().filter(|c| self.visible(c)).collect())
                .unwrap_or_default(),
            Some(ComponentView::Table { .. }) => self.table_rows(c).0,
            _ => Vec::new(),
        }
    }

    /// The sort keys table `c` uses: the one chosen with `o`, else the board's.
    pub fn table_sort_keys(&self, c: usize) -> Vec<String> {
        let Some(ComponentView::Table { columns, sort, .. }) = self.view.components.get(c) else {
            return Vec::new();
        };
        match self.table_sort.get(c).copied().flatten() {
            Some((col, desc)) => columns
                .get(col)
                .map(|name| vec![format!("{}{name}", if desc { "-" } else { "" })])
                .unwrap_or_default(),
            None => sort.clone(),
        }
    }

    /// The rows table `c` shows (filtered, sorted, limited), and how many matched before the
    /// limit.
    pub fn table_rows(&self, c: usize) -> (Vec<&Card>, usize) {
        let Some(ComponentView::Table { rows, limit, .. }) = self.view.components.get(c) else {
            return (Vec::new(), 0);
        };
        let mut sorted: Vec<Card> = rows.iter().filter(|r| self.visible(r)).cloned().collect();
        sort_cards(&mut sorted, &self.table_sort_keys(c));
        let total = sorted.len();
        let limit = limit.map_or(usize::MAX, |l| l as usize);
        // Map back to the view's own cards, keeping the order.
        let shown = sorted
            .iter()
            .take(limit)
            .filter_map(|s| rows.iter().find(|r| r.url == s.url))
            .collect();
        (shown, total)
    }

    /// The selected (lane, row) of component `c`.
    pub fn cursor(&self, c: usize) -> (usize, usize) {
        self.cursors.get(c).copied().unwrap_or((0, 0))
    }

    /// The selected task, if any.
    pub fn selected(&self) -> Option<&Card> {
        let (lane, row) = self.cursor(self.component);
        self.lane_cards(self.component, lane).get(row).copied()
    }

    fn select_task(&mut self, url: DocUrl) {
        let c = self.component;
        for lane in 0..self.lanes(c) {
            let found = self.lane_cards(c, lane).iter().position(|x| x.url == url);
            if let Some(row) = found {
                if let Some(cursor) = self.cursors.get_mut(c) {
                    *cursor = (lane, row);
                }
                return;
            }
        }
    }

    /// Keeps every cursor inside its lane.
    fn clamp(&mut self) {
        for c in 0..self.cursors.len() {
            let lanes = self.lanes(c);
            let (mut lane, mut row) = self.cursors[c];
            lane = lane.min(lanes.saturating_sub(1));
            row = row.min(self.lane_cards(c, lane).len().saturating_sub(1));
            self.cursors[c] = (lane, row);
        }
    }

    fn move_cursor(&mut self, dlane: isize, drow: isize) {
        let c = self.component;
        let lanes = self.lanes(c);
        let Some(&(lane, row)) = self.cursors.get(c) else {
            return;
        };
        let lane = lane
            .saturating_add_signed(dlane)
            .min(lanes.saturating_sub(1));
        let len = self.lane_cards(c, lane).len();
        let row = row.saturating_add_signed(drow).min(len.saturating_sub(1));
        self.cursors[c] = (lane, row);
    }

    // --- Keys -----------------------------------------------------------------------------

    /// Handles one key press; returns what the runtime must do, if anything.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return Some(Effect::Quit);
        }
        match self.mode.clone() {
            Mode::Normal => self.normal_key(key),
            Mode::Filter { before } => self.filter_key(key, before),
            Mode::Prompt { kind, task, input } => self.prompt_key(key, kind, task, input),
            Mode::Detail { task, scroll } => {
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => self.mode = Mode::Normal,
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.mode = Mode::Detail {
                            task,
                            scroll: scroll.saturating_add(1),
                        };
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.mode = Mode::Detail {
                            task,
                            scroll: scroll.saturating_sub(1),
                        };
                    }
                    _ => {}
                }
                None
            }
            Mode::Help => {
                self.mode = Mode::Normal;
                None
            }
            Mode::Picker { selected } => self.picker_key(key, selected),
        }
    }

    fn normal_key(&mut self, key: KeyEvent) -> Option<Effect> {
        self.message = None;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('q') => {
                self.quit = true;
                return Some(Effect::Quit);
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                return Some(Effect::Filter(String::new()));
            }
            KeyCode::Left if shift => return self.move_card(-1),
            KeyCode::Right if shift => return self.move_card(1),
            KeyCode::Char('H') => return self.move_card(-1),
            KeyCode::Char('L') => return self.move_card(1),
            KeyCode::Left | KeyCode::Char('h') => self.move_cursor(-1, 0),
            KeyCode::Right | KeyCode::Char('l') => self.move_cursor(1, 0),
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(0, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(0, 1),
            KeyCode::PageUp => self.move_cursor(0, -10),
            KeyCode::PageDown => self.move_cursor(0, 10),
            KeyCode::Home | KeyCode::Char('g') => self.move_cursor(0, isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.move_cursor(0, isize::MAX / 2),
            KeyCode::Tab => return self.next_component(),
            KeyCode::BackTab => {
                let n = self.view.components.len().max(1);
                self.component = (self.component + n - 1) % n;
            }
            KeyCode::Char('b') => self.pick_board(),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('/') => {
                self.mode = Mode::Filter {
                    before: self.filter.clone(),
                };
            }
            KeyCode::Char('o') => self.cycle_sort(),
            KeyCode::Char('O') => self.reverse_sort(),
            KeyCode::Enter => {
                let task = self.selected()?.url;
                self.mode = Mode::Detail { task, scroll: 0 };
                return Some(Effect::Detail(task));
            }
            KeyCode::Char('e') => {
                let card = self.selected()?;
                self.mode = Mode::Prompt {
                    kind: PromptKind::Title,
                    task: card.url,
                    input: card.title.clone(),
                };
            }
            KeyCode::Char('s') => {
                let card = self.selected()?;
                self.mode = Mode::Prompt {
                    kind: PromptKind::Status,
                    task: card.url,
                    input: card.status.clone(),
                };
            }
            KeyCode::Char('a') => return self.edit_selected(TaskEdit::AssignMe),
            KeyCode::Char('c') => return self.edit_selected(TaskEdit::Claim),
            KeyCode::Char('r') => return self.edit_selected(TaskEdit::Release),
            _ => {}
        }
        None
    }

    fn edit_selected(&mut self, edit: TaskEdit) -> Option<Effect> {
        let Some(card) = self.selected() else {
            self.message = Some("no task selected".to_owned());
            return None;
        };
        Some(Effect::Edit {
            task: card.url,
            edit,
        })
    }

    /// `H`/`L`: move the selected card to the previous/next lane by applying that lane's edit.
    fn move_card(&mut self, by: isize) -> Option<Effect> {
        let Some(ComponentView::Kanban { lanes, .. }) = self.view.components.get(self.component)
        else {
            self.message = Some("only kanban cards move between lanes".to_owned());
            return None;
        };
        let Some(card) = self.selected() else {
            self.message = Some("no card selected".to_owned());
            return None;
        };
        let task = card.url;
        let (lane, _) = self.cursor(self.component);
        let Some(target) = lane.checked_add_signed(by).and_then(|t| lanes.get(t)) else {
            self.message = Some("no lane that way".to_owned());
            return None;
        };
        match &target.drop {
            Ok(fields) => Some(Effect::Edit {
                task,
                edit: TaskEdit::Drop {
                    lane: target.title.clone(),
                    fields: fields.clone(),
                },
            }),
            Err(why) => {
                self.message = Some(why.clone());
                None
            }
        }
    }

    fn next_component(&mut self) -> Option<Effect> {
        let n = self.view.components.len();
        if self.component + 1 < n {
            self.component += 1;
            return None;
        }
        if self.boards.len() > 1 {
            return Some(Effect::Board((self.board + 1) % self.boards.len()));
        }
        self.component = 0;
        None
    }

    fn cycle_sort(&mut self) {
        let c = self.component;
        let Some(ComponentView::Table { columns, .. }) = self.view.components.get(c) else {
            self.message = Some("only tables sort (o: next column, O: reverse)".to_owned());
            return;
        };
        let n = columns.len();
        let next = match self.table_sort[c] {
            None => Some((0, false)),
            Some((col, _)) if col + 1 < n => Some((col + 1, false)),
            Some(_) => None,
        };
        self.table_sort[c] = next;
        self.message = Some(match next {
            Some((col, _)) => format!("sorted by {}", columns[col]),
            None => "the board's sort".to_owned(),
        });
    }

    fn reverse_sort(&mut self) {
        let c = self.component;
        if let Some(Some((col, desc))) = self.table_sort.get(c).copied() {
            self.table_sort[c] = Some((col, !desc));
        } else if matches!(
            self.view.components.get(c),
            Some(ComponentView::Table { .. })
        ) {
            self.table_sort[c] = Some((0, true));
        }
    }

    fn filter_key(&mut self, key: KeyEvent, before: String) -> Option<Effect> {
        match key.code {
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                None
            }
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.filter = before;
                Some(Effect::Filter(self.filter.clone()))
            }
            KeyCode::Backspace => {
                self.filter.pop();
                Some(Effect::Filter(self.filter.clone()))
            }
            KeyCode::Char(ch) => {
                self.filter.push(ch);
                Some(Effect::Filter(self.filter.clone()))
            }
            _ => None,
        }
    }

    fn prompt_key(
        &mut self,
        key: KeyEvent,
        kind: PromptKind,
        task: DocUrl,
        mut input: String,
    ) -> Option<Effect> {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                None
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                let value = input.trim().to_owned();
                let edit = match kind {
                    PromptKind::Title => TaskEdit::Title(value),
                    PromptKind::Status => TaskEdit::Status(value),
                };
                Some(Effect::Edit { task, edit })
            }
            KeyCode::Backspace => {
                input.pop();
                self.mode = Mode::Prompt { kind, task, input };
                None
            }
            KeyCode::Tab if kind == PromptKind::Status && !self.statuses.is_empty() => {
                // Cycle through the workflow's statuses.
                let at = self.statuses.iter().position(|s| *s == input);
                let next = at.map_or(0, |i| (i + 1) % self.statuses.len());
                input = self.statuses[next].clone();
                self.mode = Mode::Prompt { kind, task, input };
                None
            }
            KeyCode::Char(ch) => {
                input.push(ch);
                self.mode = Mode::Prompt { kind, task, input };
                None
            }
            _ => None,
        }
    }

    fn picker_key(&mut self, key: KeyEvent, selected: usize) -> Option<Effect> {
        let n = self.boards.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.mode = Mode::Picker {
                    selected: selected.saturating_sub(1),
                };
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.mode = Mode::Picker {
                    selected: (selected + 1).min(n.saturating_sub(1)),
                };
            }
            KeyCode::Enter if selected < n => {
                self.mode = Mode::Normal;
                return Some(Effect::Board(selected));
            }
            KeyCode::Char('q') => {
                self.quit = true;
                return Some(Effect::Quit);
            }
            KeyCode::Esc if !self.view.components.is_empty() => self.mode = Mode::Normal,
            _ => {}
        }
        None
    }
}
