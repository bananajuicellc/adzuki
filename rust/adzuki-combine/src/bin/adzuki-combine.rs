use adzuki_combine::{
    CandidateMatch, CombineKind, CombineWorkspace, ErrorCandidateMatch, MatchReason, short_path,
};
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Interactively combine pending income deposits, link outstanding expense/payment pairs, and fix duplicate-posting errors"
)]
struct Cli {
    /// Path to the root Beancount ledger file.
    beancount_path: PathBuf,

    /// Optional exact transient account to filter by (defaults to Assets:*:Pending* and Liabilities:*:Outstanding*).
    #[arg(long, alias = "account")]
    pending_account: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusLevel {
    Info,
    Success,
    Warning,
    Error,
}

struct StatusMessage {
    level: StatusLevel,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListEntry {
    Error(usize),
    Link(usize),
    Combine(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CandidateEntry {
    Clearing(CandidateMatch),
    LinkClearing(CandidateMatch),
    Direct(ErrorCandidateMatch),
}

struct App {
    workspace: CombineWorkspace,
    entries: Vec<ListEntry>,
    tx_list_state: ListState,
    candidate_list_state: ListState,
    current_candidates: Vec<CandidateEntry>,
    status: StatusMessage,
    should_quit: bool,
}

fn build_entries(workspace: &CombineWorkspace) -> Vec<ListEntry> {
    let mut entries = Vec::with_capacity(
        workspace.potential_errors.len()
            + workspace.linkable_txs.len()
            + workspace.pending_txs.len(),
    );
    for err in &workspace.potential_errors {
        entries.push(ListEntry::Error(err.id));
    }
    for link in &workspace.linkable_txs {
        entries.push(ListEntry::Link(link.id));
    }
    for tx in &workspace.pending_txs {
        entries.push(ListEntry::Combine(tx.id));
    }
    entries
}

fn loaded_status(workspace: &CombineWorkspace, verb: &str) -> StatusMessage {
    let pending = workspace.pending_txs.len();
    let clearings = workspace.clearings.len();
    let errors = workspace.potential_errors.len();
    let links = workspace.linkable_txs.len();
    if pending == 0 && errors == 0 && links == 0 {
        StatusMessage {
            level: StatusLevel::Info,
            text: "No pending deposits, linkable pairs, or potential errors found.".to_string(),
        }
    } else if errors > 0 || links > 0 {
        let mut parts = Vec::new();
        if errors > 0 {
            parts.push(format!("{errors} potential error(s)"));
        }
        if links > 0 {
            parts.push(format!("{links} linkable pair(s)"));
        }
        if pending > 0 || clearings > 0 {
            parts.push(format!("{pending} pending deposit(s)"));
            parts.push(format!("{clearings} clearing(s)"));
        }
        StatusMessage {
            level: if errors > 0 {
                StatusLevel::Warning
            } else {
                StatusLevel::Info
            },
            text: format!("{verb}: {}.", parts.join(", ")),
        }
    } else {
        StatusMessage {
            level: StatusLevel::Info,
            text: format!(
                "{verb}: {pending} pending deposit(s) and {clearings} clearing transaction(s)."
            ),
        }
    }
}

impl App {
    fn new(workspace: CombineWorkspace) -> Self {
        let entries = build_entries(&workspace);
        let mut tx_list_state = ListState::default();
        if !entries.is_empty() {
            tx_list_state.select(Some(0));
        }

        let initial_status = loaded_status(&workspace, "Loaded");

        let mut app = Self {
            workspace,
            entries,
            tx_list_state,
            candidate_list_state: ListState::default(),
            current_candidates: Vec::new(),
            status: initial_status,
            should_quit: false,
        };
        app.refresh_candidates();
        app
    }

    fn set_status(&mut self, level: StatusLevel, text: impl Into<String>) {
        self.status = StatusMessage {
            level,
            text: text.into(),
        };
    }

    fn selected_entry(&self) -> Option<ListEntry> {
        let idx = self.tx_list_state.selected()?;
        self.entries.get(idx).copied()
    }

    #[cfg(test)]
    fn selected_pending_id(&self) -> Option<usize> {
        match self.selected_entry()? {
            ListEntry::Combine(id) => Some(id),
            ListEntry::Error(_) | ListEntry::Link(_) => None,
        }
    }

    fn selected_candidate(&self) -> Option<&CandidateEntry> {
        let idx = self.candidate_list_state.selected()?;
        self.current_candidates.get(idx)
    }

    fn is_entry_staged(&self, entry: ListEntry) -> bool {
        match entry {
            ListEntry::Error(eid) => self.workspace.staged_direct_for_error(eid).is_some(),
            ListEntry::Link(lid) => self.workspace.staged_clearing_for_link(lid).is_some(),
            ListEntry::Combine(pid) => self.workspace.staged_clearing_for(pid).is_some(),
        }
    }

    fn refresh_candidates(&mut self) {
        let Some(entry) = self.selected_entry() else {
            self.current_candidates.clear();
            self.candidate_list_state.select(None);
            return;
        };

        if self.is_entry_staged(entry) {
            self.current_candidates.clear();
            self.candidate_list_state.select(None);
            return;
        }

        self.current_candidates = match entry {
            ListEntry::Error(error_id) => self
                .workspace
                .error_candidates_for(error_id)
                .into_iter()
                .map(CandidateEntry::Direct)
                .collect(),
            ListEntry::Link(linkable_id) => self
                .workspace
                .link_candidates_for(linkable_id)
                .into_iter()
                .map(CandidateEntry::LinkClearing)
                .collect(),
            ListEntry::Combine(pending_id) => self
                .workspace
                .candidates_for(pending_id)
                .into_iter()
                .map(CandidateEntry::Clearing)
                .collect(),
        };

        if self.current_candidates.is_empty() {
            self.candidate_list_state.select(None);
        } else {
            let clamped = self
                .candidate_list_state
                .selected()
                .map_or(0, |i| i.min(self.current_candidates.len() - 1));
            self.candidate_list_state.select(Some(clamped));
        }
    }

    fn next_tx(&mut self) {
        let len = self.entries.len();
        if len == 0 {
            return;
        }
        let next = match self.tx_list_state.selected() {
            Some(i) => (i + 1).min(len - 1),
            None => 0,
        };
        if self.tx_list_state.selected() != Some(next) {
            self.tx_list_state.select(Some(next));
            self.candidate_list_state.select(Some(0));
            self.refresh_candidates();
        }
    }

    fn previous_tx(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let prev = match self.tx_list_state.selected() {
            Some(i) => i.saturating_sub(1),
            None => 0,
        };
        if self.tx_list_state.selected() != Some(prev) {
            self.tx_list_state.select(Some(prev));
            self.candidate_list_state.select(Some(0));
            self.refresh_candidates();
        }
    }

    fn next_candidate(&mut self) {
        let len = self.current_candidates.len();
        if len <= 1 {
            return;
        }
        let next = match self.candidate_list_state.selected() {
            Some(i) => (i + 1) % len,
            None => 0,
        };
        self.candidate_list_state.select(Some(next));
    }

    fn previous_candidate(&mut self) {
        let len = self.current_candidates.len();
        if len <= 1 {
            return;
        }
        let prev = match self.candidate_list_state.selected() {
            Some(i) => (i + len - 1) % len,
            None => 0,
        };
        self.candidate_list_state.select(Some(prev));
    }

    fn advance_to_next_unstaged(&mut self) {
        let len = self.entries.len();
        if len == 0 {
            return;
        }
        let start = self.tx_list_state.selected().unwrap_or(0);
        for offset in 1..=len {
            let idx = (start + offset) % len;
            let entry = self.entries[idx];
            if !self.is_entry_staged(entry) {
                self.tx_list_state.select(Some(idx));
                self.candidate_list_state.select(Some(0));
                self.refresh_candidates();
                return;
            }
        }
        self.refresh_candidates();
    }

    fn toggle_stage_selected(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };

        if self.is_entry_staged(entry) {
            self.unstage_selected();
            return;
        }

        match entry {
            ListEntry::Error(error_id) => {
                let Some(CandidateEntry::Direct(candidate)) = self.selected_candidate().cloned()
                else {
                    self.set_status(
                        StatusLevel::Warning,
                        "No candidate duplicate transaction available for this error.",
                    );
                    return;
                };
                let label = format!(
                    "{} ({})",
                    self.workspace.potential_errors[error_id].counterpart_short_name(),
                    self.workspace.potential_errors[error_id].format_signed_amount()
                );
                let direct_date = self.workspace.direct_txs[candidate.direct_id].date;
                match self.workspace.stage_fix(error_id, candidate.direct_id) {
                    Ok(link) => {
                        self.set_status(
                            StatusLevel::Success,
                            format!(
                                "Staged fix for {label} with {direct_date} (^{link}; {} staged total). Press 'w' to write.",
                                self.workspace.staged_count()
                            ),
                        );
                        self.advance_to_next_unstaged();
                    }
                    Err(err) => {
                        self.set_status(StatusLevel::Error, format!("Could not stage fix: {err}"));
                    }
                }
            }
            ListEntry::Link(linkable_id) => {
                let Some(CandidateEntry::LinkClearing(candidate)) =
                    self.selected_candidate().cloned()
                else {
                    self.set_status(
                        StatusLevel::Warning,
                        "No candidate clearing transaction available to link.",
                    );
                    return;
                };
                let label = format!(
                    "{} ({})",
                    self.workspace.linkable_txs[linkable_id].counterpart_short_name(),
                    self.workspace.linkable_txs[linkable_id].format_signed_amount()
                );
                let clearing_date = self.workspace.linkable_clearings[candidate.clearing_id].date;
                match self.workspace.stage_link(linkable_id, candidate.clearing_id) {
                    Ok(link) => {
                        self.set_status(
                            StatusLevel::Success,
                            format!(
                                "Staged link for {label} with {clearing_date} (^{link}; {} staged total). Press 'w' to write.",
                                self.workspace.staged_count()
                            ),
                        );
                        self.advance_to_next_unstaged();
                    }
                    Err(err) => {
                        self.set_status(StatusLevel::Error, format!("Could not stage link: {err}"));
                    }
                }
            }
            ListEntry::Combine(pending_id) => {
                let Some(CandidateEntry::Clearing(candidate)) = self.selected_candidate().cloned()
                else {
                    self.set_status(
                        StatusLevel::Warning,
                        "No candidate clearing transaction available for this transaction.",
                    );
                    return;
                };

                let tx_label = format!(
                    "{} ({})",
                    self.workspace.pending_txs[pending_id].counterpart_short_name(),
                    self.workspace.pending_txs[pending_id].format_signed_amount()
                );
                let clearing_date = self.workspace.clearings[candidate.clearing_id].date;

                match self.workspace.stage(pending_id, candidate.clearing_id) {
                    Ok(()) => {
                        self.set_status(
                            StatusLevel::Success,
                            format!(
                                "Staged {tx_label} with {clearing_date} clearing ({} staged total). Press 'w' to write.",
                                self.workspace.staged_count()
                            ),
                        );
                        self.advance_to_next_unstaged();
                    }
                    Err(err) => {
                        self.set_status(StatusLevel::Error, format!("Could not stage: {err}"));
                    }
                }
            }
        }
    }

    fn unstage_selected(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        match entry {
            ListEntry::Error(error_id) => {
                if self.workspace.unstage_error(error_id) {
                    let label = self.workspace.potential_errors[error_id].counterpart_short_name();
                    self.set_status(
                        StatusLevel::Info,
                        format!(
                            "Unstaged fix for {label} ({} staged remaining).",
                            self.workspace.staged_count()
                        ),
                    );
                    self.refresh_candidates();
                }
            }
            ListEntry::Link(linkable_id) => {
                if self.workspace.unstage_link(linkable_id) {
                    let label = self.workspace.linkable_txs[linkable_id].counterpart_short_name();
                    self.set_status(
                        StatusLevel::Info,
                        format!(
                            "Unstaged link for {label} ({} staged remaining).",
                            self.workspace.staged_count()
                        ),
                    );
                    self.refresh_candidates();
                }
            }
            ListEntry::Combine(pending_id) => {
                if self.workspace.unstage_pending(pending_id) {
                    let label = self.workspace.pending_txs[pending_id].counterpart_short_name();
                    self.set_status(
                        StatusLevel::Info,
                        format!(
                            "Unstaged {label} ({} staged remaining).",
                            self.workspace.staged_count()
                        ),
                    );
                    self.refresh_candidates();
                }
            }
        }
    }

    fn auto_stage_exact(&mut self) {
        let added = self.workspace.auto_stage_exact_matches();
        self.refresh_candidates();
        if added > 0 {
            self.set_status(
                StatusLevel::Success,
                format!(
                    "Auto-staged {added} unambiguous exact deposit-date match(es) ({} staged total). Press 'w' to write.",
                    self.workspace.staged_count()
                ),
            );
        } else {
            self.set_status(
                StatusLevel::Info,
                "No additional unambiguous exact deposit-date matches to auto-stage.",
            );
        }
    }

    fn rebuild_after_reload(&mut self, preserve_selection: bool) {
        self.entries = build_entries(&self.workspace);
        if self.entries.is_empty() {
            self.tx_list_state.select(None);
        } else if preserve_selection {
            let clamped = self
                .tx_list_state
                .selected()
                .map_or(0, |i| i.min(self.entries.len() - 1));
            self.tx_list_state.select(Some(clamped));
        } else {
            self.tx_list_state.select(Some(0));
        }
        self.candidate_list_state.select(Some(0));
        self.refresh_candidates();
    }

    fn write_staged(&mut self) {
        if self.workspace.staged_count() == 0 {
            self.set_status(StatusLevel::Info, "Nothing staged to write.");
            return;
        }

        match self.workspace.apply_staged() {
            Ok(summary) => {
                let file_count = summary.modified_files.len();
                let combined_count = summary.combined_count;
                let fixed_count = summary.fixed_count;
                let linked_count = summary.linked_count;
                match self.workspace.reload() {
                    Ok(()) => {
                        self.rebuild_after_reload(true);
                        let mut parts = Vec::new();
                        if combined_count > 0 {
                            parts.push(format!("{combined_count} combined transaction(s)"));
                        }
                        if fixed_count > 0 {
                            parts.push(format!("{fixed_count} error fix(es)"));
                        }
                        if linked_count > 0 {
                            parts.push(format!("{linked_count} linked pair(s)"));
                        }
                        let summary_msg = format!(
                            "Wrote {} across {file_count} file(s) and reloaded.",
                            parts.join(", ")
                        );
                        self.set_status(StatusLevel::Success, summary_msg);
                    }
                    Err(err) => {
                        self.set_status(
                            StatusLevel::Error,
                            format!("Wrote files, but reload failed: {err}"),
                        );
                    }
                }
            }
            Err(err) => {
                self.set_status(StatusLevel::Error, format!("Write aborted: {err}"));
            }
        }
    }

    fn reload_ledger(&mut self, force: bool) {
        if !force && self.workspace.staged_count() > 0 {
            self.set_status(
                StatusLevel::Warning,
                format!(
                    "{} staged change(s) would be discarded. Press 'w' to write or 'R' to discard and reload.",
                    self.workspace.staged_count()
                ),
            );
            return;
        }
        match self.workspace.reload() {
            Ok(()) => {
                self.rebuild_after_reload(false);
                self.status = loaded_status(&self.workspace, "Reloaded");
            }
            Err(err) => {
                self.set_status(StatusLevel::Error, format!("Reload failed: {err}"));
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if self.workspace.staged_count() > 0 {
                    self.set_status(
                        StatusLevel::Warning,
                        format!(
                            "{} staged change(s) not written yet! Press 'w' to write or 'Q' to quit without saving.",
                            self.workspace.staged_count()
                        ),
                    );
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Char('Q') => {
                self.should_quit = true;
            }
            KeyCode::Char('j') | KeyCode::Char('n') | KeyCode::Down => self.next_tx(),
            KeyCode::Char('k') | KeyCode::Char('p') | KeyCode::Up => self.previous_tx(),
            KeyCode::Tab | KeyCode::Char(']') | KeyCode::Char('l') | KeyCode::Right => {
                self.next_candidate()
            }
            KeyCode::BackTab | KeyCode::Char('[') | KeyCode::Char('h') | KeyCode::Left => {
                self.previous_candidate()
            }
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('c') => {
                self.toggle_stage_selected()
            }
            KeyCode::Char('u') | KeyCode::Backspace => self.unstage_selected(),
            KeyCode::Char('a') => self.auto_stage_exact(),
            KeyCode::Char('w') => self.write_staged(),
            KeyCode::Char('r') => self.reload_ledger(false),
            KeyCode::Char('R') => self.reload_ledger(true),
            _ => {}
        }
    }

    fn run(mut self, mut terminal: DefaultTerminal) -> color_eyre::Result<()> {
        while !self.should_quit {
            terminal.draw(|frame| self.draw(frame))?;
            if let Event::Key(key) = event::read()? {
                self.handle_key(key);
            }
        }
        Ok(())
    }

    fn draw(&mut self, frame: &mut Frame) {
        let root_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(2)])
            .split(frame.area());

        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(root_chunks[0]);

        self.draw_tx_list(frame, columns[0]);

        let right_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(7),
                Constraint::Percentage(48),
                Constraint::Min(0),
            ])
            .split(columns[1]);

        self.draw_candidates(frame, right_chunks[0]);
        self.draw_before_panel(frame, right_chunks[1]);
        self.draw_preview_panel(frame, right_chunks[2]);
        self.draw_footer(frame, root_chunks[1]);
    }

    fn draw_tx_list(&mut self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let items: Vec<ListItem> = self
            .entries
            .iter()
            .map(|&entry| match entry {
                ListEntry::Error(error_id) => {
                    let err_tx = &self.workspace.potential_errors[error_id];
                    let (badge, badge_style) =
                        if self.workspace.staged_direct_for_error(error_id).is_some() {
                            (
                                "[FIX]".to_string(),
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD),
                            )
                        } else {
                            let count = self.workspace.error_candidates_for(error_id).len();
                            match count {
                                0 => (
                                    "[ERR:0]".to_string(),
                                    Style::default().fg(Color::DarkGray),
                                ),
                                n => (
                                    format!("[ERR:{n}]"),
                                    Style::default()
                                        .fg(Color::Red)
                                        .add_modifier(Modifier::BOLD),
                                ),
                            }
                        };

                    let amount_style = match err_tx.kind {
                        CombineKind::PendingIncome => Style::default().fg(Color::Green),
                        CombineKind::OutstandingPayment => Style::default().fg(Color::Magenta),
                    };

                    let narration = if err_tx.narration.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", err_tx.narration)
                    };

                    let line = Line::from(vec![
                        Span::styled(format!("{badge:<8} "), badge_style),
                        Span::raw(format!("{} {} ", err_tx.date, err_tx.counterpart_short_name())),
                        Span::styled(err_tx.format_signed_amount(), amount_style),
                        Span::raw(narration),
                    ]);
                    ListItem::new(line)
                }
                ListEntry::Link(linkable_id) => {
                    let link_tx = &self.workspace.linkable_txs[linkable_id];
                    let (badge, badge_style) =
                        if self.workspace.staged_clearing_for_link(linkable_id).is_some() {
                            (
                                "[LINKED]".to_string(),
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD),
                            )
                        } else {
                            let count = self.workspace.link_candidates_for(linkable_id).len();
                            match count {
                                0 => (
                                    "[LINK:0]".to_string(),
                                    Style::default().fg(Color::DarkGray),
                                ),
                                n => (
                                    format!("[LINK:{n}]"),
                                    Style::default()
                                        .fg(Color::Blue)
                                        .add_modifier(Modifier::BOLD),
                                ),
                            }
                        };

                    let amount_style = match link_tx.kind {
                        CombineKind::PendingIncome => Style::default().fg(Color::Green),
                        CombineKind::OutstandingPayment => Style::default().fg(Color::Magenta),
                    };

                    let narration = if link_tx.narration.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", link_tx.narration)
                    };

                    let line = Line::from(vec![
                        Span::styled(format!("{badge:<8} "), badge_style),
                        Span::raw(format!(
                            "{} {} ",
                            link_tx.date,
                            link_tx.counterpart_short_name()
                        )),
                        Span::styled(link_tx.format_signed_amount(), amount_style),
                        Span::raw(narration),
                    ]);
                    ListItem::new(line)
                }
                ListEntry::Combine(pending_id) => {
                    let tx = &self.workspace.pending_txs[pending_id];
                    let (badge, badge_style) =
                        if self.workspace.staged_clearing_for(tx.id).is_some() {
                            (
                                "[STAGED]".to_string(),
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD),
                            )
                        } else {
                            let count = self.workspace.candidates_for(tx.id).len();
                            match count {
                                0 => ("[0]".to_string(), Style::default().fg(Color::DarkGray)),
                                1 => ("[1]".to_string(), Style::default().fg(Color::Cyan)),
                                n => (format!("[{n}]"), Style::default().fg(Color::Yellow)),
                            }
                        };

                    let amount_style = match tx.kind {
                        CombineKind::PendingIncome => Style::default().fg(Color::Green),
                        CombineKind::OutstandingPayment => Style::default().fg(Color::Magenta),
                    };

                    let narration = if tx.narration.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", tx.narration)
                    };

                    let line = Line::from(vec![
                        Span::styled(format!("{badge:<8} "), badge_style),
                        Span::raw(format!("{} {} ", tx.date, tx.counterpart_short_name())),
                        Span::styled(tx.format_signed_amount(), amount_style),
                        Span::raw(narration),
                    ]);
                    ListItem::new(line)
                }
            })
            .collect();

        let title = if self.workspace.potential_errors.is_empty()
            && self.workspace.linkable_txs.is_empty()
        {
            format!(
                "Pending Deposits ({} total, {} staged)",
                self.workspace.pending_txs.len(),
                self.workspace.staged_count()
            )
        } else {
            let mut parts = Vec::new();
            if !self.workspace.potential_errors.is_empty() {
                parts.push(format!("{} error(s)", self.workspace.potential_errors.len()));
            }
            if !self.workspace.linkable_txs.is_empty() {
                parts.push(format!("{} link(s)", self.workspace.linkable_txs.len()));
            }
            if !self.workspace.pending_txs.is_empty() {
                parts.push(format!("{} pending", self.workspace.pending_txs.len()));
            }
            parts.push(format!("{} staged", self.workspace.staged_count()));
            format!("Transactions ({})", parts.join(", "))
        };

        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(title))
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        frame.render_stateful_widget(list, area, &mut self.tx_list_state);
    }

    fn reason_style(reason: &MatchReason) -> Style {
        match reason {
            MatchReason::ExactDepositDate | MatchReason::SameExpenseDate { .. } => {
                Style::default().fg(Color::Green)
            }
            MatchReason::NearDepositDate(_) => Style::default().fg(Color::Cyan),
            MatchReason::OnOrAfterTxDate {
                shared_keyword: Some(_),
                ..
            } => Style::default().fg(Color::Green),
            MatchReason::OnOrAfterTxDate {
                shared_keyword: None,
                ..
            } => Style::default().fg(Color::Yellow),
            MatchReason::BeforeTxDate(_) => Style::default().fg(Color::Red),
        }
    }

    fn draw_candidates(&mut self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let Some(entry) = self.selected_entry() else {
            let empty = Paragraph::new("No transaction selected.").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Candidate Transactions"),
            );
            frame.render_widget(empty, area);
            return;
        };

        match entry {
            ListEntry::Error(error_id) => self.draw_error_candidates(frame, area, error_id),
            ListEntry::Link(linkable_id) => self.draw_link_candidates(frame, area, linkable_id),
            ListEntry::Combine(pending_id) => self.draw_combine_candidates(frame, area, pending_id),
        }
    }

    fn draw_link_candidates(
        &mut self,
        frame: &mut Frame,
        area: ratatui::layout::Rect,
        linkable_id: usize,
    ) {
        if let Some((staged_cid, link)) = self.workspace.staged_clearing_for_link(linkable_id) {
            let clearing = &self.workspace.linkable_clearings[staged_cid];
            let file_ref = format!(
                "{}:{}",
                short_path(&clearing.location.path, &self.workspace.root_path),
                clearing.location.line
            );
            let lines = vec![
                Line::from(vec![
                    Span::styled(
                        "STAGED LINK: ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(
                        "{} \"{}\" ({}) -> ^{link}  [{file_ref}]",
                        clearing.date,
                        clearing.narration,
                        clearing.format_amount(),
                    )),
                ]),
                Line::from(Span::styled(
                    "Press Enter or 'u' to unstage, or 'w' to write all staged changes to disk.",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            let widget = Paragraph::new(lines)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Separate Transaction Link (Staged)"),
                )
                .wrap(Wrap { trim: false });
            frame.render_widget(widget, area);
            return;
        }

        if self.current_candidates.is_empty() {
            let empty = Paragraph::new(
                "No remaining unstaged clearing transactions available to link.",
            )
            .style(Style::default().fg(Color::DarkGray))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Candidate Clearing Transactions to Link (0)"),
            )
            .wrap(Wrap { trim: false });
            frame.render_widget(empty, area);
            return;
        }

        let items: Vec<ListItem> = self
            .current_candidates
            .iter()
            .filter_map(|cand| {
                let CandidateEntry::LinkClearing(cand) = cand else {
                    return None;
                };
                let clearing = &self.workspace.linkable_clearings[cand.clearing_id];
                let file_ref = format!(
                    "{}:{}",
                    short_path(&clearing.location.path, &self.workspace.root_path),
                    clearing.location.line
                );
                let desc = match &clearing.payee {
                    Some(payee) => format!("\"{payee}\" \"{}\"", clearing.narration),
                    None => format!("\"{}\"", clearing.narration),
                };
                let line = Line::from(vec![
                    Span::raw(format!("{} ", clearing.date)),
                    Span::raw(format!("{desc} ")),
                    Span::styled(
                        format!("[{}] ", cand.reason.label()),
                        Self::reason_style(&cand.reason),
                    ),
                    Span::styled(file_ref, Style::default().fg(Color::DarkGray)),
                ]);
                Some(ListItem::new(line))
            })
            .collect();

        let title = format!(
            "Candidate Clearing Transactions to Link ({} — Tab/[/] to cycle)",
            self.current_candidates.len()
        );
        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(title))
            .highlight_style(
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        frame.render_stateful_widget(list, area, &mut self.candidate_list_state);
    }

    fn draw_error_candidates(
        &mut self,
        frame: &mut Frame,
        area: ratatui::layout::Rect,
        error_id: usize,
    ) {
        if let Some((staged_did, link)) = self.workspace.staged_direct_for_error(error_id) {
            let direct = &self.workspace.direct_txs[staged_did];
            let file_ref = format!(
                "{}:{}",
                short_path(&direct.location.path, &self.workspace.root_path),
                direct.location.line
            );
            let lines = vec![
                Line::from(vec![
                    Span::styled(
                        "STAGED FIX: ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(
                        "{} \"{}\" ({}) -> ^{link}  [{file_ref}]",
                        direct.date,
                        direct.narration,
                        direct.format_amount(),
                    )),
                ]),
                Line::from(Span::styled(
                    "Press Enter or 'u' to unstage, or 'w' to write all staged changes to disk.",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            let widget = Paragraph::new(lines)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Duplicate-Posting Error Fix (Staged)"),
                )
                .wrap(Wrap { trim: false });
            frame.render_widget(widget, area);
            return;
        }

        if self.current_candidates.is_empty() {
            let empty = Paragraph::new(
                "No remaining unstaged duplicate direct transactions for this error.",
            )
            .style(Style::default().fg(Color::DarkGray))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Potential Duplicate-Posting Transactions (0)"),
            )
            .wrap(Wrap { trim: false });
            frame.render_widget(empty, area);
            return;
        }

        let items: Vec<ListItem> = self
            .current_candidates
            .iter()
            .filter_map(|cand| {
                let CandidateEntry::Direct(cand) = cand else {
                    return None;
                };
                let direct = &self.workspace.direct_txs[cand.direct_id];
                let file_ref = format!(
                    "{}:{}",
                    short_path(&direct.location.path, &self.workspace.root_path),
                    direct.location.line
                );
                let desc = match &direct.payee {
                    Some(payee) => format!("\"{payee}\" \"{}\"", direct.narration),
                    None => format!("\"{}\"", direct.narration),
                };
                let line = Line::from(vec![
                    Span::raw(format!("{} ", direct.date)),
                    Span::raw(format!("{desc} ")),
                    Span::styled(
                        format!("[{}] ", cand.reason.label()),
                        Self::reason_style(&cand.reason),
                    ),
                    Span::styled(file_ref, Style::default().fg(Color::DarkGray)),
                ]);
                Some(ListItem::new(line))
            })
            .collect();

        let title = format!(
            "Potential Duplicate-Posting Transactions ({} — Tab/[/] to cycle)",
            self.current_candidates.len()
        );
        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(title))
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        frame.render_stateful_widget(list, area, &mut self.candidate_list_state);
    }

    fn draw_combine_candidates(
        &mut self,
        frame: &mut Frame,
        area: ratatui::layout::Rect,
        pending_id: usize,
    ) {
        if let Some(staged_cid) = self.workspace.staged_clearing_for(pending_id) {
            let clearing = &self.workspace.clearings[staged_cid];
            let file_ref = format!(
                "{}:{}",
                short_path(&clearing.location.path, &self.workspace.root_path),
                clearing.location.line
            );
            let lines = vec![
                Line::from(vec![
                    Span::styled(
                        "STAGED WITH: ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(
                        "{} \"{}\" ({})  [{}]",
                        clearing.date,
                        clearing.narration,
                        clearing.format_amount(),
                        file_ref
                    )),
                ]),
                Line::from(Span::styled(
                    "Press Enter or 'u' to unstage, or 'w' to write all staged changes to disk.",
                    Style::default().fg(Color::DarkGray),
                )),
            ];
            let widget = Paragraph::new(lines)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Candidate Clearing Transaction (Staged)"),
                )
                .wrap(Wrap { trim: false });
            frame.render_widget(widget, area);
            return;
        }

        if self.current_candidates.is_empty() {
            let empty = Paragraph::new(
                "No matching unstaged clearing transactions found (same transient account & amount).",
            )
            .style(Style::default().fg(Color::DarkGray))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Candidate Clearing Transactions (0)"),
            )
            .wrap(Wrap { trim: false });
            frame.render_widget(empty, area);
            return;
        }

        let items: Vec<ListItem> = self
            .current_candidates
            .iter()
            .filter_map(|cand| {
                let CandidateEntry::Clearing(cand) = cand else {
                    return None;
                };
                let clearing = &self.workspace.clearings[cand.clearing_id];
                let file_ref = format!(
                    "{}:{}",
                    short_path(&clearing.location.path, &self.workspace.root_path),
                    clearing.location.line
                );
                let desc = match &clearing.payee {
                    Some(payee) => format!("\"{payee}\" \"{}\"", clearing.narration),
                    None => format!("\"{}\"", clearing.narration),
                };
                let line = Line::from(vec![
                    Span::raw(format!("{} ", clearing.date)),
                    Span::raw(format!("{desc} ")),
                    Span::styled(
                        format!("[{}] ", cand.reason.label()),
                        Self::reason_style(&cand.reason),
                    ),
                    Span::styled(file_ref, Style::default().fg(Color::DarkGray)),
                ]);
                Some(ListItem::new(line))
            })
            .collect();

        let title = format!(
            "Candidate Clearing Transactions ({} — Tab/[/] to cycle)",
            self.current_candidates.len()
        );
        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(title))
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        frame.render_stateful_widget(list, area, &mut self.candidate_list_state);
    }

    fn active_clearing_id(&self, pending_id: usize) -> Option<usize> {
        self.workspace
            .staged_clearing_for(pending_id)
            .or_else(|| match self.selected_candidate() {
                Some(CandidateEntry::Clearing(c)) => Some(c.clearing_id),
                _ => None,
            })
    }

    fn active_direct_id(&self, error_id: usize) -> Option<usize> {
        self.workspace
            .staged_direct_for_error(error_id)
            .map(|(did, _)| did)
            .or_else(|| match self.selected_candidate() {
                Some(CandidateEntry::Direct(d)) => Some(d.direct_id),
                _ => None,
            })
    }

    fn active_link_clearing_id(&self, linkable_id: usize) -> Option<usize> {
        self.workspace
            .staged_clearing_for_link(linkable_id)
            .map(|(cid, _)| cid)
            .or_else(|| match self.selected_candidate() {
                Some(CandidateEntry::LinkClearing(c)) => Some(c.clearing_id),
                _ => None,
            })
    }

    fn draw_before_panel(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let mut lines: Vec<Line> = Vec::new();

        match self.selected_entry() {
            Some(ListEntry::Error(error_id)) => {
                let err_tx = &self.workspace.potential_errors[error_id];
                let err_loc = format!(
                    "{}:{}",
                    short_path(&err_tx.location.path, &self.workspace.root_path),
                    err_tx.location.line
                );
                lines.push(Line::from(vec![
                    Span::styled(
                        "Transient transaction ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("({err_loc}) [KEPT SEPARATE, WILL BE LINKED]"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                for raw_line in err_tx.raw_text.lines() {
                    let style = if raw_line.contains(&err_tx.transient_account) {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                }

                if let Some(did) = self.active_direct_id(error_id) {
                    let direct = &self.workspace.direct_txs[did];
                    let direct_loc = format!(
                        "{}:{}",
                        short_path(&direct.location.path, &self.workspace.root_path),
                        direct.location.line
                    );
                    let dup_acct = direct.duplicate_account_for(err_tx.kind);
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled(
                            "Duplicate direct transaction ",
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("({direct_loc}) [POTENTIAL ERROR — DUPLICATES {dup_acct}]"),
                            Style::default().fg(Color::Red),
                        ),
                    ]));
                    for raw_line in direct.raw_text.lines() {
                        let style = if raw_line.contains(dup_acct) {
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                    }
                }
            }
            Some(ListEntry::Link(linkable_id)) => {
                let link_tx = &self.workspace.linkable_txs[linkable_id];
                let link_loc = format!(
                    "{}:{}",
                    short_path(&link_tx.location.path, &self.workspace.root_path),
                    link_tx.location.line
                );
                lines.push(Line::from(vec![
                    Span::styled(
                        "Transient transaction ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("({link_loc}) [KEPT SEPARATE, WILL BE LINKED]"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                for raw_line in link_tx.raw_text.lines() {
                    let style = if raw_line.contains(&link_tx.transient_account) {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                }

                if let Some(cid) = self.active_link_clearing_id(linkable_id) {
                    let clearing = &self.workspace.linkable_clearings[cid];
                    let clearing_loc = format!(
                        "{}:{}",
                        short_path(&clearing.location.path, &self.workspace.root_path),
                        clearing.location.line
                    );
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled(
                            "Clearing transaction ",
                            Style::default()
                                .fg(Color::Blue)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("({clearing_loc}) [KEPT SEPARATE, WILL BE LINKED]"),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]));
                    for raw_line in clearing.raw_text.lines() {
                        let style = if raw_line.contains(&clearing.transient_account) {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default()
                        };
                        lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                    }
                }
            }
            Some(ListEntry::Combine(pending_id)) => {
                let primary = &self.workspace.pending_txs[pending_id];
                let primary_loc = format!(
                    "{}:{}",
                    short_path(&primary.location.path, &self.workspace.root_path),
                    primary.location.line
                );
                let primary_label = match primary.kind {
                    CombineKind::PendingIncome => "Pending income transaction ",
                    CombineKind::OutstandingPayment => "Outstanding payment transaction ",
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        primary_label,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("({primary_loc})"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                for raw_line in primary.raw_text.lines() {
                    let style = if raw_line.contains(&primary.transient_account) {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                }

                if let Some(cid) = self.active_clearing_id(pending_id) {
                    let clearing = &self.workspace.clearings[cid];
                    let clearing_loc = format!(
                        "{}:{}",
                        short_path(&clearing.location.path, &self.workspace.root_path),
                        clearing.location.line
                    );
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled(
                            "Clearing transaction ",
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("({clearing_loc}) [WILL BE REMOVED]"),
                            Style::default().fg(Color::Red),
                        ),
                    ]));
                    for raw_line in clearing.raw_text.lines() {
                        lines.push(Line::from(Span::styled(
                            raw_line.to_string(),
                            Style::default().fg(Color::Red),
                        )));
                    }
                }
            }
            None => {
                lines.push(Line::from("No transaction selected."));
            }
        }

        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Before (Original Transactions)"),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    fn draw_preview_panel(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let mut lines: Vec<Line> = Vec::new();
        let mut title = "After (Combined Transaction Preview)";

        match self.selected_entry() {
            Some(ListEntry::Error(error_id)) => {
                title = "After (Fixed Transactions Preview — Kept Separate)";
                if let Some(did) = self.active_direct_id(error_id) {
                    if let Some(fixed) = self.workspace.preview_error_fix(error_id, did) {
                        let err_tx = &self.workspace.potential_errors[error_id];
                        let link_token = format!("^{}", fixed.link);

                        for (idx, raw_line) in fixed.transient_tx.lines().enumerate() {
                            if idx == 0 {
                                lines.push(highlight_token(raw_line, &link_token));
                            } else {
                                lines.push(Line::from(raw_line.to_string()));
                            }
                        }

                        lines.push(Line::from(""));

                        for (idx, raw_line) in fixed.fixed_direct_tx.lines().enumerate() {
                            if idx == 0 {
                                lines.push(highlight_token(raw_line, &link_token));
                                continue;
                            }
                            let trimmed = raw_line.trim_start();
                            let style = if trimmed.starts_with("venmo-description:")
                                || raw_line.contains(&err_tx.transient_account)
                            {
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default()
                            };
                            lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                        }
                    }
                } else {
                    lines.push(Line::from(Span::styled(
                        "Select a duplicate direct transaction to preview the fix.",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            Some(ListEntry::Link(linkable_id)) => {
                title = "After (Linked Transactions Preview — Kept Separate)";
                if let Some(cid) = self.active_link_clearing_id(linkable_id) {
                    if let Some(linked) = self.workspace.preview_link(linkable_id, cid) {
                        let link_token = format!("^{}", linked.link);

                        for (idx, raw_line) in linked.transient_tx.lines().enumerate() {
                            if idx == 0 {
                                lines.push(highlight_token(raw_line, &link_token));
                            } else {
                                lines.push(Line::from(raw_line.to_string()));
                            }
                        }

                        lines.push(Line::from(""));

                        for (idx, raw_line) in linked.linked_clearing_tx.lines().enumerate() {
                            if idx == 0 {
                                lines.push(highlight_token(raw_line, &link_token));
                                continue;
                            }
                            let trimmed = raw_line.trim_start();
                            let style = if trimmed.starts_with("venmo-description:")
                                || trimmed.starts_with("expense-date:")
                            {
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default()
                            };
                            lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                        }
                    }
                } else {
                    lines.push(Line::from(Span::styled(
                        "Select a clearing transaction to preview the linked result.",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            Some(ListEntry::Combine(pending_id)) => {
                if let Some(cid) = self.active_clearing_id(pending_id) {
                    if let Some(combined) = self.workspace.preview_combined(pending_id, cid) {
                        let clearing = &self.workspace.clearings[cid];
                        let date_str = clearing.date.to_string();
                        for (idx, raw_line) in combined.lines().enumerate() {
                            if idx == 0
                                && let Some(rest) = raw_line.strip_prefix(&date_str)
                            {
                                lines.push(Line::from(vec![
                                    Span::styled(
                                        date_str.clone(),
                                        Style::default()
                                            .fg(Color::Green)
                                            .add_modifier(Modifier::BOLD),
                                    ),
                                    Span::raw(rest.to_string()),
                                ]));
                                continue;
                            }
                            let trimmed = raw_line.trim_start();
                            let style = if trimmed.starts_with("donation-date:")
                                || trimmed.starts_with("expense-date:")
                                || trimmed.starts_with("bank-description:")
                                || raw_line.contains(&clearing.cleared_account)
                            {
                                Style::default()
                                    .fg(Color::Green)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default()
                            };
                            lines.push(Line::from(Span::styled(raw_line.to_string(), style)));
                        }
                    }
                } else {
                    lines.push(Line::from(Span::styled(
                        "Select a matching clearing transaction to preview the combined result.",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            None => {}
        }

        let widget = Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let status_style = match self.status.level {
            StatusLevel::Info => Style::default().fg(Color::White),
            StatusLevel::Success => Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            StatusLevel::Warning => Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            StatusLevel::Error => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        };

        let help_line = Line::from(vec![
            Span::styled("j/k", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Tx  "),
            Span::styled("Tab/[/]", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Candidate  "),
            Span::styled("Enter/Space", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Stage/Unstage  "),
            Span::styled("a", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Auto-stage exact  "),
            Span::styled("w", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Write  "),
            Span::styled("r", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Reload  "),
            Span::styled("q", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Quit"),
        ]);

        let footer = Paragraph::new(vec![
            Line::from(Span::styled(&self.status.text, status_style)),
            help_line,
        ]);
        frame.render_widget(footer, area);
    }
}

fn highlight_token(line: &str, token: &str) -> Line<'static> {
    if let Some(pos) = line.rfind(token) {
        let end = pos + token.len();
        Line::from(vec![
            Span::raw(line[..pos].to_string()),
            Span::styled(
                line[pos..end].to_string(),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(line[end..].to_string()),
        ])
    } else {
        Line::from(line.to_string())
    }
}

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();
    let workspace = CombineWorkspace::from_beancount(cli.beancount_path, cli.pending_account)
        .map_err(|e| color_eyre::eyre::eyre!(e))?;

    let terminal = ratatui::init();
    let app = App::new(workspace);
    let result = app.run(terminal);
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_test_data_path(filename: &str) -> PathBuf {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests");
        path.push("data");
        path.push(filename);
        path
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn test_app_navigation_and_staging_workflow() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");
        let mut app = App::new(ws);

        // Index 0 is AFSC outstanding check ($150) as a linkable pair with 2 $150 clearing candidates (AFSC ranked #1).
        assert_eq!(app.selected_entry(), Some(ListEntry::Link(0)));
        assert_eq!(app.current_candidates.len(), 2);

        // Cycle candidates with Tab.
        assert_eq!(app.candidate_list_state.selected(), Some(0));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.candidate_list_state.selected(), Some(1));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.candidate_list_state.selected(), Some(0));

        // Press Enter to stage AFSC link and auto-advance to next unstaged transaction (ComEd link).
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.workspace.staged_count(), 1);
        assert_eq!(app.workspace.staged_link_count(), 1);
        assert_eq!(app.selected_entry(), Some(ListEntry::Link(1)));
        // ComEd now has only 1 remaining $150 clearing candidate.
        assert_eq!(app.current_candidates.len(), 1);

        // Navigating to index 2 reaches the first combinable pending income donation.
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_pending_id(), Some(0));

        // Attempting to quit with 'q' warns instead of quitting while staged items exist.
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.status.level, StatusLevel::Warning);

        // Navigate back to index 0 and unstage with 'u'.
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected_entry(), Some(ListEntry::Link(0)));
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.workspace.staged_count(), 0);

        // Quitting with 'q' succeeds when nothing is staged.
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn test_app_force_quit_with_staged_items() {
        let ws = CombineWorkspace::from_beancount(get_test_data_path("standalone.beancount"), None)
            .expect("should load standalone.beancount");
        let mut app = App::new(ws);

        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.workspace.staged_count(), 1);

        app.handle_key(key(KeyCode::Char('Q')));
        assert!(app.should_quit);
    }

    #[test]
    fn test_app_error_fix_staging_and_write_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("errors.beancount");
        std::fs::write(
            &file,
            "\
2026-01-01 open Assets:OperatingFund:Venmo:Balance USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:PendingChecking USD
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:FacilitiesCoordinator:EslerKyr USD

2026-10-26 * \"transfer\" #cleared
  deposit-date: 2026-10-28
  Assets:OperatingFund:Venmo:Balance     -294.10 USD
  Assets:OperatingFund:FifthThirdBank:PendingChecking 294.10 USD

2026-10-28 * \"venmo transfer\"
  Assets:OperatingFund:Venmo:Balance         -294.10 USD
  Assets:OperatingFund:FifthThirdBank:Checking 294.10 USD

2026-12-10 * \"facilities coordinator, november 2026, paid via venmo\"
  expense-date: 2026-11-30
  Expenses:FacilitiesCoordinator:EslerKyr              371.30 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -371.30 USD

2026-12-11 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX4431 121126\"
  expense-date: 2026-11-30
  Assets:OperatingFund:FifthThirdBank:Checking -371.30 USD
  Expenses:FacilitiesCoordinator:EslerKyr       371.30 USD
",
        )
        .unwrap();

        let ws = CombineWorkspace::from_beancount(file.clone(), None).unwrap();
        let mut app = App::new(ws);

        assert_eq!(app.status.level, StatusLevel::Warning);
        assert_eq!(app.entries.len(), 2);
        assert_eq!(app.selected_entry(), Some(ListEntry::Error(0)));
        assert_eq!(app.current_candidates.len(), 1);

        // Stage first fix with Enter -> advances to second error.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.workspace.staged_fix_count(), 1);
        assert_eq!(app.selected_entry(), Some(ListEntry::Error(1)));

        // Stage second fix with Space.
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.workspace.staged_fix_count(), 2);

        // Write both fixes and reload.
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.status.level, StatusLevel::Success);
        assert!(app.entries.is_empty());
        assert!(app.workspace.potential_errors.is_empty());
        assert!(app.workspace.pending_txs.is_empty());

        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("^venmo-2026-10-26"));
        assert!(written.contains("^venmo-2026-12-10"));
        assert!(written.contains("venmo-description: \"transfer\""));
        assert!(
            written.contains(
                "venmo-description: \"facilities coordinator, november 2026, paid via venmo\""
            )
        );
    }

    #[test]
    fn test_app_link_staging_and_write_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let main_file = dir.path().join("main.beancount");
        let venmo_file = dir.path().join("venmo.beancount");
        let bank_file = dir.path().join("fifththird.beancount");

        std::fs::write(
            &main_file,
            "\
2026-01-01 open Assets:OperatingFund:FifthThirdBank:Checking USD
2026-01-01 open Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking USD
2026-01-01 open Expenses:CommunityCareFund USD
include \"venmo.beancount\"
include \"fifththird.beancount\"
",
        )
        .unwrap();
        std::fs::write(
            &venmo_file,
            "\
2026-10-30 * \"NFM community care\"
  Expenses:CommunityCareFund 840 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking -840 USD
",
        )
        .unwrap();
        std::fs::write(
            &bank_file,
            "\
2026-11-02 * \"Web Initiated Payment At Venmo Payment XXXXXXXXX0249 110226\"
  Assets:OperatingFund:FifthThirdBank:Checking -840.00 USD
  Liabilities:OperatingFund:FifthThirdBank:OutstandingChecking 840.00 USD
",
        )
        .unwrap();

        let ws = CombineWorkspace::from_beancount(main_file, None).unwrap();
        let mut app = App::new(ws);

        assert_eq!(app.entries, vec![ListEntry::Link(0)]);
        assert_eq!(app.selected_entry(), Some(ListEntry::Link(0)));
        assert_eq!(app.current_candidates.len(), 1);

        // Stage link with Enter and write with 'w'.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.workspace.staged_link_count(), 1);

        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.status.level, StatusLevel::Success);
        assert!(app.entries.is_empty());

        let venmo_out = std::fs::read_to_string(&venmo_file).unwrap();
        let bank_out = std::fs::read_to_string(&bank_file).unwrap();
        assert!(venmo_out.contains("^venmo-2026-10-30"));
        assert!(bank_out.contains("^venmo-2026-10-30"));
        assert!(bank_out.contains("venmo-description: \"NFM community care\""));
    }
}
