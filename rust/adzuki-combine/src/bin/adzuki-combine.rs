use adzuki_combine::{CandidateMatch, CombineKind, CombineWorkspace, MatchReason, short_path};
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
    about = "Interactively combine pending income and outstanding check transactions with their clearing entries"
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

struct App {
    workspace: CombineWorkspace,
    tx_list_state: ListState,
    candidate_list_state: ListState,
    current_candidates: Vec<CandidateMatch>,
    status: StatusMessage,
    should_quit: bool,
}

impl App {
    fn new(workspace: CombineWorkspace) -> Self {
        let mut tx_list_state = ListState::default();
        if !workspace.pending_txs.is_empty() {
            tx_list_state.select(Some(0));
        }

        let initial_status = if workspace.pending_txs.is_empty() {
            StatusMessage {
                level: StatusLevel::Info,
                text: "No pending/outstanding transactions found.".to_string(),
            }
        } else {
            StatusMessage {
                level: StatusLevel::Info,
                text: format!(
                    "Loaded {} pending/outstanding transaction(s) and {} clearing transaction(s).",
                    workspace.pending_txs.len(),
                    workspace.clearings.len()
                ),
            }
        };

        let mut app = Self {
            workspace,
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

    fn selected_pending_id(&self) -> Option<usize> {
        let idx = self.tx_list_state.selected()?;
        self.workspace.pending_txs.get(idx).map(|t| t.id)
    }

    fn selected_candidate(&self) -> Option<&CandidateMatch> {
        let idx = self.candidate_list_state.selected()?;
        self.current_candidates.get(idx)
    }

    fn refresh_candidates(&mut self) {
        let Some(pending_id) = self.selected_pending_id() else {
            self.current_candidates.clear();
            self.candidate_list_state.select(None);
            return;
        };

        if self.workspace.staged_clearing_for(pending_id).is_some() {
            self.current_candidates.clear();
            self.candidate_list_state.select(None);
            return;
        }

        self.current_candidates = self.workspace.candidates_for(pending_id);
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
        let len = self.workspace.pending_txs.len();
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
        if self.workspace.pending_txs.is_empty() {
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
        let len = self.workspace.pending_txs.len();
        if len == 0 {
            return;
        }
        let start = self.tx_list_state.selected().unwrap_or(0);
        for offset in 1..=len {
            let idx = (start + offset) % len;
            let pending_id = self.workspace.pending_txs[idx].id;
            if self.workspace.staged_clearing_for(pending_id).is_none() {
                self.tx_list_state.select(Some(idx));
                self.candidate_list_state.select(Some(0));
                self.refresh_candidates();
                return;
            }
        }
        self.refresh_candidates();
    }

    fn toggle_stage_selected(&mut self) {
        let Some(pending_id) = self.selected_pending_id() else {
            return;
        };

        if self.workspace.staged_clearing_for(pending_id).is_some() {
            self.unstage_selected();
            return;
        }

        let Some(candidate) = self.selected_candidate().cloned() else {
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

    fn unstage_selected(&mut self) {
        let Some(pending_id) = self.selected_pending_id() else {
            return;
        };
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

    fn write_staged(&mut self) {
        if self.workspace.staged_count() == 0 {
            self.set_status(StatusLevel::Info, "Nothing staged to write.");
            return;
        }

        match self.workspace.apply_staged() {
            Ok(summary) => {
                let file_count = summary.modified_files.len();
                let combined_count = summary.combined_count;
                match self.workspace.reload() {
                    Ok(()) => {
                        if self.workspace.pending_txs.is_empty() {
                            self.tx_list_state.select(None);
                        } else {
                            let clamped = self
                                .tx_list_state
                                .selected()
                                .map_or(0, |i| i.min(self.workspace.pending_txs.len() - 1));
                            self.tx_list_state.select(Some(clamped));
                        }
                        self.candidate_list_state.select(Some(0));
                        self.refresh_candidates();
                        self.set_status(
                            StatusLevel::Success,
                            format!(
                                "Wrote {combined_count} combined transaction(s) across {file_count} file(s) and reloaded."
                            ),
                        );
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
                    "{} staged combine(s) would be discarded. Press 'w' to write or 'R' to discard and reload.",
                    self.workspace.staged_count()
                ),
            );
            return;
        }
        match self.workspace.reload() {
            Ok(()) => {
                if self.workspace.pending_txs.is_empty() {
                    self.tx_list_state.select(None);
                } else {
                    self.tx_list_state.select(Some(0));
                }
                self.candidate_list_state.select(Some(0));
                self.refresh_candidates();
                self.set_status(
                    StatusLevel::Info,
                    format!(
                        "Reloaded: {} pending/outstanding transaction(s), {} clearing transaction(s).",
                        self.workspace.pending_txs.len(),
                        self.workspace.clearings.len()
                    ),
                );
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
                            "{} staged combine(s) not written yet! Press 'w' to write or 'Q' to quit without saving.",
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
            .workspace
            .pending_txs
            .iter()
            .map(|tx| {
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
            })
            .collect();

        let title = format!(
            "Pending / Outstanding Transactions ({} total, {} staged)",
            self.workspace.pending_txs.len(),
            self.workspace.staged_count()
        );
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

    fn draw_candidates(&mut self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let Some(pending_id) = self.selected_pending_id() else {
            let empty = Paragraph::new("No transaction selected.").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Candidate Clearing Transactions"),
            );
            frame.render_widget(empty, area);
            return;
        };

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
                    "Press Enter or 'u' to unstage, or 'w' to write all staged combines to disk.",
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
            .map(|cand| {
                let clearing = &self.workspace.clearings[cand.clearing_id];
                let file_ref = format!(
                    "{}:{}",
                    short_path(&clearing.location.path, &self.workspace.root_path),
                    clearing.location.line
                );
                let reason_style = match &cand.reason {
                    MatchReason::ExactDepositDate => Style::default().fg(Color::Green),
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
                };
                let desc = match &clearing.payee {
                    Some(payee) => format!("\"{payee}\" \"{}\"", clearing.narration),
                    None => format!("\"{}\"", clearing.narration),
                };
                let line = Line::from(vec![
                    Span::raw(format!("{} ", clearing.date)),
                    Span::raw(format!("{desc} ")),
                    Span::styled(format!("[{}] ", cand.reason.label()), reason_style),
                    Span::styled(file_ref, Style::default().fg(Color::DarkGray)),
                ]);
                ListItem::new(line)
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
            .or_else(|| self.selected_candidate().map(|c| c.clearing_id))
    }

    fn draw_before_panel(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let mut lines: Vec<Line> = Vec::new();

        if let Some(pending_id) = self.selected_pending_id() {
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
        } else {
            lines.push(Line::from("No transaction selected."));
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

        if let Some(pending_id) = self.selected_pending_id() {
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

        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("After (Combined Transaction Preview)"),
            )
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

        // Index 0 is AFSC outstanding check ($150) with 2 $150 clearing candidates (AFSC ranked #1).
        assert_eq!(app.selected_pending_id(), Some(0));
        assert_eq!(app.current_candidates.len(), 2);

        // Cycle candidates with Tab.
        assert_eq!(app.candidate_list_state.selected(), Some(0));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.candidate_list_state.selected(), Some(1));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.candidate_list_state.selected(), Some(0));

        // Press Enter to stage AFSC and auto-advance to next unstaged transaction (ComEd).
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.workspace.staged_count(), 1);
        assert_eq!(app.selected_pending_id(), Some(1));
        // ComEd now has only 1 remaining $150 clearing candidate.
        assert_eq!(app.current_candidates.len(), 1);

        // Attempting to quit with 'q' warns instead of quitting while staged items exist.
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.status.level, StatusLevel::Warning);

        // Navigate back to index 0 and unstage with 'u'.
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected_pending_id(), Some(0));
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
}
