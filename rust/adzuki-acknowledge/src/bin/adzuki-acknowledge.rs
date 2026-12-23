use adzuki_acknowledge::{Acknowledgements, email, short_path};
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEventKind};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use ratatui_interact::{
    components::{
        ScrollableContent, ScrollableContentState, handle_scrollable_content_key,
        handle_scrollable_content_mouse,
    },
    events::{has_ctrl, is_ctrl_a},
    state::FocusManager,
    utils::{ClipboardResult, copy_to_clipboard, disable_mouse_capture, enable_mouse_capture},
};
use std::{io, path::PathBuf};

const EMAIL_SUBJECT: &str = "Contribution Acknowledgement from Northside Friends Meeting";

#[derive(Debug, Clone, PartialEq, Eq)]
struct WrappedLine {
    text: String,
    /// `true` if this line was soft-wrapped onto the next line (replacing a space),
    /// `false` if it ended at an explicit newline or the end of the text.
    soft_wrapped: bool,
}

fn wrap_text(text: &str, max_width: usize) -> Vec<WrappedLine> {
    if max_width == 0 {
        return text
            .lines()
            .map(|line| WrappedLine {
                text: line.to_string(),
                soft_wrapped: false,
            })
            .collect();
    }
    let mut wrapped = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            wrapped.push(WrappedLine {
                text: String::new(),
                soft_wrapped: false,
            });
            continue;
        }
        let mut current = String::new();
        let mut current_len = 0;
        for word in line.split_whitespace() {
            let word_len = word.chars().count();
            if current.is_empty() {
                current.push_str(word);
                current_len = word_len;
            } else if current_len + 1 + word_len <= max_width {
                current.push(' ');
                current.push_str(word);
                current_len += 1 + word_len;
            } else {
                wrapped.push(WrappedLine {
                    text: current,
                    soft_wrapped: true,
                });
                current = word.to_string();
                current_len = word_len;
            }
        }
        wrapped.push(WrappedLine {
            text: current,
            soft_wrapped: false,
        });
    }
    wrapped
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum WidgetId {
    ToBox,
    SubjectBox,
    BodyBox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TextPos {
    line: usize,
    col: usize,
}

struct SelectableBox {
    title: &'static str,
    state: ScrollableContentState,
    soft_wrapped: Vec<bool>,
    area: Rect,
    selection: Option<(TextPos, TextPos)>,
}

impl SelectableBox {
    fn new(title: &'static str) -> Self {
        Self {
            title,
            state: ScrollableContentState::empty(),
            soft_wrapped: Vec::new(),
            area: Rect::default(),
            selection: None,
        }
    }

    fn set_lines(&mut self, lines: Vec<String>) {
        self.soft_wrapped = vec![false; lines.len()];
        self.state.set_lines(lines);
    }

    fn set_wrapped_lines(&mut self, wrapped: Vec<WrappedLine>) {
        let mut lines = Vec::with_capacity(wrapped.len());
        let mut soft_wrapped = Vec::with_capacity(wrapped.len());
        for line in wrapped {
            lines.push(line.text);
            soft_wrapped.push(line.soft_wrapped);
        }
        self.soft_wrapped = soft_wrapped;
        self.state.set_lines(lines);
    }

    fn inner_area(&self) -> Rect {
        ScrollableContent::new(&self.state).inner_area(self.area)
    }

    fn contains(&self, column: u16, row: u16) -> bool {
        column >= self.area.x
            && column < self.area.x + self.area.width
            && row >= self.area.y
            && row < self.area.y + self.area.height
    }

    fn mouse_to_text_pos(&self, column: u16, row: u16) -> Option<TextPos> {
        let line_count = self.state.line_count();
        if line_count == 0 {
            return None;
        }
        let inner = self.inner_area();
        if inner.width == 0 || inner.height == 0 {
            return None;
        }

        let clamped_row = row.clamp(inner.y, inner.y + inner.height.saturating_sub(1));
        let clamped_col = column.clamp(inner.x, inner.x + inner.width.saturating_sub(1));

        let line = (self.state.scroll_offset() + (clamped_row - inner.y) as usize)
            .min(line_count.saturating_sub(1));
        let line_len = self
            .state
            .lines()
            .get(line)
            .map_or(0, |l| l.chars().count());
        let col = ((clamped_col - inner.x) as usize).min(line_len);

        Some(TextPos { line, col })
    }

    fn select_all(&mut self) {
        let lines = self.state.lines();
        if let Some(last_line) = lines.last() {
            let start = TextPos { line: 0, col: 0 };
            let end = TextPos {
                line: lines.len() - 1,
                col: last_line.chars().count(),
            };
            self.selection = Some((start, end));
        }
    }

    fn normalized_selection(&self) -> Option<(TextPos, TextPos)> {
        let (a, b) = self.selection?;
        if a == b {
            None
        } else if a < b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.normalized_selection()?;
        let lines = self.state.lines();
        if start.line >= lines.len() {
            return None;
        }
        let end_line = end.line.min(lines.len().saturating_sub(1));

        if start.line == end_line {
            let line: String = lines[start.line]
                .chars()
                .skip(start.col)
                .take(end.col.saturating_sub(start.col))
                .collect();
            return Some(line);
        }

        let mut out = String::new();
        for line_idx in start.line..=end_line {
            if line_idx > start.line {
                let prev_soft_wrapped = self
                    .soft_wrapped
                    .get(line_idx - 1)
                    .copied()
                    .unwrap_or(false);
                out.push(if prev_soft_wrapped { ' ' } else { '\n' });
            }

            if line_idx == start.line {
                out.extend(lines[line_idx].chars().skip(start.col));
            } else if line_idx == end_line {
                out.extend(lines[line_idx].chars().take(end.col));
            } else {
                out.push_str(&lines[line_idx]);
            }
        }

        Some(out)
    }

    fn render(&mut self, frame: &mut Frame, area: Rect, is_focused: bool) {
        self.area = area;
        self.state.set_focused(is_focused);

        let widget = ScrollableContent::new(&self.state).title(self.title);
        let inner = widget.inner_area(area);
        frame.render_widget(widget, area);

        if let Some((start, end)) = self.normalized_selection() {
            let scroll_offset = self.state.scroll_offset();
            let visible_height = inner.height as usize;
            let lines = self.state.lines();
            let highlight_style = Style::default().fg(Color::Black).bg(Color::Cyan);
            let buf = frame.buffer_mut();

            for row_offset in 0..visible_height {
                let line_idx = scroll_offset + row_offset;
                if line_idx < start.line || line_idx > end.line || line_idx >= lines.len() {
                    continue;
                }

                let line_len = lines[line_idx].chars().count();
                let col_start = if line_idx == start.line { start.col } else { 0 };
                let col_end = if line_idx == end.line {
                    end.col
                } else {
                    line_len
                };

                for col in col_start..col_end.min(inner.width as usize) {
                    let x = inner.x + col as u16;
                    let y = inner.y + row_offset as u16;
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_style(highlight_style);
                    }
                }
            }
        }
    }
}

struct App {
    should_quit: bool,
    focus_manager: FocusManager<WidgetId>,
    acknowledgements: Acknowledgements,
    accounts: Vec<String>,
    list_state: ListState,
    accounts_area: Rect,
    current_tx_ids: Vec<usize>,
    tx_list_state: ListState,
    tx_list_area: Rect,
    to_box: SelectableBox,
    subject_box: SelectableBox,
    body_box: SelectableBox,
    last_wrap_width: usize,
    dragging_widget: Option<WidgetId>,
    status: StatusMessage,
}

impl App {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_acknowledgements(Acknowledgements::empty())
    }

    fn with_acknowledgements(acknowledgements: Acknowledgements) -> Self {
        let mut focus_manager = FocusManager::new();
        focus_manager.register(WidgetId::ToBox);
        focus_manager.register(WidgetId::SubjectBox);
        focus_manager.register(WidgetId::BodyBox);
        focus_manager.set(WidgetId::BodyBox);

        let mut to_box = SelectableBox::new("To");
        let mut subject_box = SelectableBox::new("Subject");
        subject_box.set_lines(vec![EMAIL_SUBJECT.to_string()]);
        let mut body_box = SelectableBox::new("Email Body");

        to_box
            .state
            .set_focused(focus_manager.is_focused(&WidgetId::ToBox));
        subject_box
            .state
            .set_focused(focus_manager.is_focused(&WidgetId::SubjectBox));
        body_box
            .state
            .set_focused(focus_manager.is_focused(&WidgetId::BodyBox));

        let mut accounts: Vec<String> = acknowledgements.acknowledgements.keys().cloned().collect();
        accounts.sort();

        let mut list_state = ListState::default();
        if !accounts.is_empty() {
            list_state.select(Some(0));
        }

        let initial_status = if accounts.is_empty() {
            StatusMessage {
                level: StatusLevel::Info,
                text: "No unacknowledged donations found.".to_string(),
            }
        } else {
            StatusMessage {
                level: StatusLevel::Info,
                text: format!(
                    "Loaded {} donor(s) with {} unacknowledged transaction(s).",
                    accounts.len(),
                    acknowledgements.total_transaction_count()
                ),
            }
        };

        let mut app = Self {
            should_quit: false,
            focus_manager,
            acknowledgements,
            accounts,
            list_state,
            accounts_area: Rect::default(),
            current_tx_ids: Vec::new(),
            tx_list_state: ListState::default(),
            tx_list_area: Rect::default(),
            to_box,
            subject_box,
            body_box,
            last_wrap_width: 0,
            dragging_widget: None,
            status: initial_status,
        };
        app.refresh_current_transactions();
        app.update_current_email();
        app
    }

    fn set_status(&mut self, level: StatusLevel, text: impl Into<String>) {
        self.status = StatusMessage {
            level,
            text: text.into(),
        };
    }

    fn focused_widget_id(&self) -> WidgetId {
        if self.focus_manager.is_focused(&WidgetId::ToBox) {
            WidgetId::ToBox
        } else if self.focus_manager.is_focused(&WidgetId::SubjectBox) {
            WidgetId::SubjectBox
        } else {
            WidgetId::BodyBox
        }
    }

    fn box_for(&self, id: WidgetId) -> &SelectableBox {
        match id {
            WidgetId::ToBox => &self.to_box,
            WidgetId::SubjectBox => &self.subject_box,
            WidgetId::BodyBox => &self.body_box,
        }
    }

    fn box_for_mut(&mut self, id: WidgetId) -> &mut SelectableBox {
        match id {
            WidgetId::ToBox => &mut self.to_box,
            WidgetId::SubjectBox => &mut self.subject_box,
            WidgetId::BodyBox => &mut self.body_box,
        }
    }

    fn focused_box(&self) -> &SelectableBox {
        self.box_for(self.focused_widget_id())
    }

    fn focused_box_mut(&mut self) -> &mut SelectableBox {
        self.box_for_mut(self.focused_widget_id())
    }

    fn widget_at(&self, column: u16, row: u16) -> Option<WidgetId> {
        for id in [WidgetId::ToBox, WidgetId::SubjectBox, WidgetId::BodyBox] {
            if self.box_for(id).contains(column, row) {
                return Some(id);
            }
        }
        None
    }

    fn set_focus(&mut self, id: WidgetId) {
        self.focus_manager.set(id);
        for other in [WidgetId::ToBox, WidgetId::SubjectBox, WidgetId::BodyBox] {
            let focused = other == id;
            let b = self.box_for_mut(other);
            b.state.set_focused(focused);
            if !focused {
                b.selection = None;
            }
        }
    }

    fn clear_selections(&mut self) {
        self.to_box.selection = None;
        self.subject_box.selection = None;
        self.body_box.selection = None;
    }

    fn selected_account(&self) -> Option<&str> {
        let idx = self.list_state.selected()?;
        self.accounts.get(idx).map(String::as_str)
    }

    fn selected_acknowledgement(&self) -> Option<&adzuki_acknowledge::Acknowledgement> {
        let account = self.selected_account()?;
        self.acknowledgements.acknowledgements.get(account)
    }

    fn selected_tx_id(&self) -> Option<usize> {
        let idx = self.tx_list_state.selected()?;
        self.current_tx_ids.get(idx).copied()
    }

    fn refresh_current_transactions(&mut self) {
        let Some(account) = self
            .list_state
            .selected()
            .and_then(|idx| self.accounts.get(idx))
        else {
            self.current_tx_ids.clear();
            self.tx_list_state.select(None);
            return;
        };

        self.current_tx_ids = self.acknowledgements.donor_tx_ids(account);
        if self.current_tx_ids.is_empty() {
            self.tx_list_state.select(None);
        } else {
            let clamped = self
                .tx_list_state
                .selected()
                .map_or(0, |i| i.min(self.current_tx_ids.len() - 1));
            self.tx_list_state.select(Some(clamped));
        }
    }

    fn update_current_email(&mut self) {
        self.clear_selections();
        let width = self.body_box.inner_area().width as usize;
        self.last_wrap_width = width;
        if let Some(ack) = self.selected_acknowledgement() {
            let email_addr = ack.email.clone().unwrap_or_default();
            let rendered = email::render_email(ack);
            self.to_box.set_lines(vec![email_addr]);
            self.body_box.set_wrapped_lines(wrap_text(&rendered, width));
            let new_width = self.body_box.inner_area().width as usize;
            if new_width != width && new_width > 0 {
                self.last_wrap_width = new_width;
                self.body_box
                    .set_wrapped_lines(wrap_text(&rendered, new_width));
            }
        } else {
            self.to_box.set_lines(Vec::new());
            self.body_box.set_lines(Vec::new());
        }
        self.subject_box.set_lines(vec![EMAIL_SUBJECT.to_string()]);
    }

    fn select_account_index(&mut self, index: usize) {
        if index >= self.accounts.len() {
            return;
        }
        if self.list_state.selected() != Some(index) {
            self.list_state.select(Some(index));
            self.tx_list_state.select(Some(0));
            self.refresh_current_transactions();
            self.update_current_email();
        }
    }

    fn next_account(&mut self) {
        if self.accounts.is_empty() {
            return;
        }
        let next = match self.list_state.selected() {
            Some(i) => (i + 1).min(self.accounts.len() - 1),
            None => 0,
        };
        self.select_account_index(next);
    }

    fn previous_account(&mut self) {
        if self.accounts.is_empty() {
            return;
        }
        let prev = match self.list_state.selected() {
            Some(i) => i.saturating_sub(1),
            None => 0,
        };
        self.select_account_index(prev);
    }

    fn next_tx(&mut self) {
        let len = self.current_tx_ids.len();
        if len <= 1 {
            return;
        }
        let next = match self.tx_list_state.selected() {
            Some(i) => (i + 1) % len,
            None => 0,
        };
        self.tx_list_state.select(Some(next));
    }

    fn previous_tx(&mut self) {
        let len = self.current_tx_ids.len();
        if len <= 1 {
            return;
        }
        let prev = match self.tx_list_state.selected() {
            Some(i) => (i + len - 1) % len,
            None => 0,
        };
        self.tx_list_state.select(Some(prev));
    }

    fn advance_to_next_unstaged_donor(&mut self) {
        let len = self.accounts.len();
        if len == 0 {
            return;
        }
        let start = self.list_state.selected().unwrap_or(0);
        for offset in 1..=len {
            let idx = (start + offset) % len;
            let account = &self.accounts[idx];
            if !self.acknowledgements.is_donor_fully_staged(account) {
                self.select_account_index(idx);
                return;
            }
        }
    }

    fn advance_to_next_unstaged_tx_in_donor(&mut self) {
        let len = self.current_tx_ids.len();
        if len <= 1 {
            return;
        }
        let start = self.tx_list_state.selected().unwrap_or(0);
        for offset in 1..=len {
            let idx = (start + offset) % len;
            let tx_id = self.current_tx_ids[idx];
            if !self.acknowledgements.is_staged(tx_id) {
                self.tx_list_state.select(Some(idx));
                return;
            }
        }
    }

    fn toggle_stage_selected_donor(&mut self) {
        let Some(account) = self
            .list_state
            .selected()
            .and_then(|idx| self.accounts.get(idx))
        else {
            return;
        };
        let (staged_now, count) = self.acknowledgements.toggle_donor(account);
        let (level, msg) = if staged_now {
            (
                StatusLevel::Success,
                format!(
                    "Staged {count} transaction(s) for {account} ({} staged total). Press 'w' to write.",
                    self.acknowledgements.staged_count()
                ),
            )
        } else {
            (
                StatusLevel::Info,
                format!(
                    "Unstaged {count} transaction(s) for {account} ({} staged remaining).",
                    self.acknowledgements.staged_count()
                ),
            )
        };
        self.set_status(level, msg);
        if staged_now {
            self.advance_to_next_unstaged_donor();
        }
    }

    fn toggle_stage_selected_tx(&mut self) {
        let Some(tx_id) = self.selected_tx_id() else {
            return;
        };

        match self.acknowledgements.toggle_transaction(tx_id) {
            Ok(true) => {
                let tx = &self.acknowledgements.transactions[tx_id];
                let msg = format!(
                    "Staged {} \"{}\" ({} staged total). Press 'w' to write.",
                    tx.date,
                    tx.narration,
                    self.acknowledgements.staged_count()
                );
                self.set_status(StatusLevel::Success, msg);
                self.advance_to_next_unstaged_tx_in_donor();
            }
            Ok(false) => {
                let tx = &self.acknowledgements.transactions[tx_id];
                let msg = format!(
                    "Unstaged {} \"{}\" ({} staged remaining).",
                    tx.date,
                    tx.narration,
                    self.acknowledgements.staged_count()
                );
                self.set_status(StatusLevel::Info, msg);
            }
            Err(err) => {
                self.set_status(StatusLevel::Error, format!("Could not stage: {err}"));
            }
        }
    }

    fn unstage_selected(&mut self) {
        if let Some(tx_id) = self.selected_tx_id()
            && self.acknowledgements.unstage_transaction(tx_id)
        {
            let tx = &self.acknowledgements.transactions[tx_id];
            let msg = format!(
                "Unstaged {} \"{}\" ({} staged remaining).",
                tx.date,
                tx.narration,
                self.acknowledgements.staged_count()
            );
            self.set_status(StatusLevel::Info, msg);
            return;
        }

        if let Some(account) = self
            .list_state
            .selected()
            .and_then(|idx| self.accounts.get(idx))
        {
            let removed = self.acknowledgements.unstage_donor(account);
            if removed > 0 {
                let msg = format!(
                    "Unstaged {removed} transaction(s) for {account} ({} staged remaining).",
                    self.acknowledgements.staged_count()
                );
                self.set_status(StatusLevel::Info, msg);
            }
        }
    }

    fn stage_all(&mut self) {
        let added = self.acknowledgements.stage_all();
        if added > 0 {
            self.set_status(
                StatusLevel::Success,
                format!(
                    "Staged {added} remaining transaction(s) ({} staged total). Press 'w' to write.",
                    self.acknowledgements.staged_count()
                ),
            );
        } else {
            self.set_status(
                StatusLevel::Info,
                "All unacknowledged transactions are already staged.",
            );
        }
    }

    fn sync_after_reload(&mut self, previous_account: Option<String>, previous_idx: Option<usize>) {
        self.accounts = self
            .acknowledgements
            .acknowledgements
            .keys()
            .cloned()
            .collect();
        self.accounts.sort();

        if self.accounts.is_empty() {
            self.list_state.select(None);
        } else if let Some(prev_acct) = previous_account
            && let Some(pos) = self.accounts.iter().position(|a| a == &prev_acct)
        {
            self.list_state.select(Some(pos));
        } else {
            let clamped = previous_idx.map_or(0, |i| i.min(self.accounts.len() - 1));
            self.list_state.select(Some(clamped));
        }

        self.tx_list_state.select(Some(0));
        self.refresh_current_transactions();
        self.update_current_email();
    }

    fn write_staged(&mut self) {
        if self.acknowledgements.staged_count() == 0 {
            self.set_status(StatusLevel::Info, "Nothing staged to write.");
            return;
        }

        match self.acknowledgements.apply_staged() {
            Ok(summary) => {
                let file_count = summary.modified_files.len();
                let ack_count = summary.acknowledged_count;
                match self.acknowledgements.reload() {
                    Ok(()) => {
                        let previous_account = self.selected_account().map(str::to_string);
                        let previous_idx = self.list_state.selected();
                        self.sync_after_reload(previous_account, previous_idx);
                        self.set_status(
                            StatusLevel::Success,
                            format!(
                                "Marked {ack_count} transaction(s) as #acknowledged across {file_count} file(s) and reloaded."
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
        if !force && self.acknowledgements.staged_count() > 0 {
            self.set_status(
                StatusLevel::Warning,
                format!(
                    "{} staged transaction(s) would be discarded. Press 'w' to write or 'R' to discard and reload.",
                    self.acknowledgements.staged_count()
                ),
            );
            return;
        }

        match self.acknowledgements.reload() {
            Ok(()) => {
                let previous_account = self.selected_account().map(str::to_string);
                let previous_idx = self.list_state.selected();
                self.sync_after_reload(previous_account, previous_idx);
                self.set_status(
                    StatusLevel::Info,
                    format!(
                        "Reloaded: {} donor(s), {} unacknowledged transaction(s).",
                        self.accounts.len(),
                        self.acknowledgements.total_transaction_count()
                    ),
                );
            }
            Err(err) => {
                self.set_status(StatusLevel::Error, format!("Reload failed: {err}"));
            }
        }
    }

    fn select_all(&mut self) {
        self.focused_box_mut().select_all();
    }

    fn selected_text(&self) -> Option<String> {
        self.focused_box().selected_text()
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if is_ctrl_a(&key) {
            self.select_all();
            return;
        }

        if key.code == KeyCode::Char('c') && has_ctrl(&key) {
            if let Some(text) = self.selected_text() {
                match copy_to_clipboard(&text) {
                    ClipboardResult::Success => {
                        self.set_status(StatusLevel::Info, "Copied selection to clipboard.")
                    }
                    ClipboardResult::Error(err) => {
                        self.set_status(StatusLevel::Error, format!("Clipboard copy failed: {err}"))
                    }
                    ClipboardResult::NotAvailable => {
                        self.set_status(StatusLevel::Warning, "Clipboard is not available.")
                    }
                }
            }
            return;
        }

        if has_ctrl(&key) {
            return;
        }

        match key.code {
            KeyCode::Char('q') => {
                if self.acknowledgements.staged_count() > 0 {
                    self.set_status(
                        StatusLevel::Warning,
                        format!(
                            "{} staged transaction(s) not written yet! Press 'w' to write or 'Q' to quit without saving.",
                            self.acknowledgements.staged_count()
                        ),
                    );
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Char('Q') => {
                self.should_quit = true;
            }
            KeyCode::Char('j') | KeyCode::Char('n') => self.next_account(),
            KeyCode::Char('k') | KeyCode::Char('p') => self.previous_account(),
            KeyCode::Char(']') | KeyCode::Char('l') => self.next_tx(),
            KeyCode::Char('[') | KeyCode::Char('h') => self.previous_tx(),
            KeyCode::Enter => self.toggle_stage_selected_donor(),
            KeyCode::Char(' ') => self.toggle_stage_selected_tx(),
            KeyCode::Char('u') | KeyCode::Backspace => self.unstage_selected(),
            KeyCode::Char('a') => self.stage_all(),
            KeyCode::Char('w') => self.write_staged(),
            KeyCode::Char('r') => self.reload_ledger(false),
            KeyCode::Char('R') => self.reload_ledger(true),
            KeyCode::Tab => {
                self.focus_manager.next();
                let id = self.focused_widget_id();
                self.set_focus(id);
            }
            KeyCode::BackTab => {
                self.focus_manager.prev();
                let id = self.focused_widget_id();
                self.set_focus(id);
            }
            KeyCode::Esc => {
                self.clear_selections();
            }
            _ => {
                let focused = self.focused_box_mut();
                let visible_height = focused.inner_area().height as usize;
                handle_scrollable_content_key(&mut focused.state, &key, visible_height);
            }
        }
    }

    fn handle_mouse_event(&mut self, mouse: crossterm::event::MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(target_id) = self.widget_at(mouse.column, mouse.row) {
                    self.set_focus(target_id);
                    self.dragging_widget = Some(target_id);
                    let target_box = self.box_for_mut(target_id);
                    if let Some(pos) = target_box.mouse_to_text_pos(mouse.column, mouse.row) {
                        target_box.selection = Some((pos, pos));
                    } else {
                        target_box.selection = None;
                    }
                } else if rect_contains_inner(self.accounts_area, mouse.column, mouse.row) {
                    self.dragging_widget = None;
                    let clicked = self.list_state.offset()
                        + (mouse.row - (self.accounts_area.y + 1)) as usize;
                    if clicked < self.accounts.len() {
                        self.select_account_index(clicked);
                    }
                } else if rect_contains_inner(self.tx_list_area, mouse.column, mouse.row) {
                    self.dragging_widget = None;
                    let clicked = self.tx_list_state.offset()
                        + (mouse.row - (self.tx_list_area.y + 1)) as usize;
                    if clicked < self.current_tx_ids.len() {
                        self.tx_list_state.select(Some(clicked));
                    }
                } else {
                    self.dragging_widget = None;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(target_id) = self.dragging_widget {
                    let target_box = self.box_for_mut(target_id);
                    let inner = target_box.inner_area();
                    let visible_height = inner.height as usize;
                    if inner.height > 0 {
                        if mouse.row < inner.y {
                            target_box.state.scroll_up(1);
                        } else if mouse.row >= inner.y + inner.height {
                            target_box.state.scroll_down(1, visible_height);
                        }
                    }
                    if let (Some((anchor, _)), Some(pos)) = (
                        target_box.selection,
                        target_box.mouse_to_text_pos(mouse.column, mouse.row),
                    ) {
                        target_box.selection = Some((anchor, pos));
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging_widget = None;
            }
            _ => {
                if let Some(target_id) = self.widget_at(mouse.column, mouse.row) {
                    let target_box = self.box_for_mut(target_id);
                    let area = target_box.area;
                    let visible_height = target_box.inner_area().height as usize;
                    handle_scrollable_content_mouse(
                        &mut target_box.state,
                        &mouse,
                        area,
                        visible_height,
                    );
                }
            }
        }
    }

    fn run(mut self, mut terminal: DefaultTerminal) -> color_eyre::Result<()> {
        while !self.should_quit {
            terminal.draw(|frame| self.draw(frame))?;

            match event::read()? {
                Event::Key(key) => self.handle_key(key),
                Event::Mouse(mouse) => self.handle_mouse_event(mouse),
                _ => {}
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
            .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(root_chunks[0]);

        self.draw_accounts_list(frame, columns[0]);

        let right_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(7),
                Constraint::Length(8),
            ])
            .split(columns[1]);

        self.body_box.area = right_chunks[2];
        if self.body_box.inner_area().width as usize != self.last_wrap_width {
            let selection = self.body_box.selection;
            self.update_current_email();
            self.body_box.selection = selection;
        }

        let to_focused = self.focus_manager.is_focused(&WidgetId::ToBox);
        let subject_focused = self.focus_manager.is_focused(&WidgetId::SubjectBox);
        let body_focused = self.focus_manager.is_focused(&WidgetId::BodyBox);

        self.to_box.render(frame, right_chunks[0], to_focused);
        self.subject_box
            .render(frame, right_chunks[1], subject_focused);
        self.body_box.render(frame, right_chunks[2], body_focused);

        self.draw_transactions_panel(frame, right_chunks[3]);
        self.draw_preview_panel(frame, right_chunks[4]);
        self.draw_footer(frame, root_chunks[1]);
    }

    fn draw_accounts_list(&mut self, frame: &mut Frame, area: Rect) {
        self.accounts_area = area;

        let items: Vec<ListItem> = self
            .accounts
            .iter()
            .map(|account| {
                let (staged, total) = self.acknowledgements.donor_tx_counts(account);
                let badge_span = if total > 0 && staged == total {
                    Span::styled(
                        "[STAGED] ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    )
                } else if staged > 0 {
                    Span::styled(
                        format!("{:<8} ", format!("[{staged}/{total}]")),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled(
                        format!("{:<8} ", format!("[0/{total}]")),
                        Style::default().fg(Color::Cyan),
                    )
                };

                let line = Line::from(vec![badge_span, Span::raw(account.as_str())]);
                ListItem::new(line)
            })
            .collect();

        let title = format!(
            "Donors ({} total, {}/{} tx staged)",
            self.accounts.len(),
            self.acknowledgements.staged_count(),
            self.acknowledgements.total_transaction_count()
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
        frame.render_stateful_widget(list, area, &mut self.list_state);
    }

    fn draw_transactions_panel(&mut self, frame: &mut Frame, area: Rect) {
        self.tx_list_area = area;

        let Some(account) = self
            .list_state
            .selected()
            .and_then(|idx| self.accounts.get(idx))
        else {
            let empty = Paragraph::new("No donor selected.")
                .block(Block::default().borders(Borders::ALL).title("Transactions"));
            frame.render_widget(empty, area);
            return;
        };

        let items: Vec<ListItem> = self
            .current_tx_ids
            .iter()
            .map(|&tx_id| {
                let tx = &self.acknowledgements.transactions[tx_id];
                let staged = self.acknowledgements.is_staged(tx_id);
                let (badge, badge_style) = if staged {
                    (
                        "[STAGED] ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    ("[ ]      ", Style::default().fg(Color::DarkGray))
                };

                let amount = self
                    .acknowledgements
                    .donor_amount_summary_for_tx(account, tx_id);
                let file_ref = format!(
                    "{}:{}",
                    short_path(&tx.location.path, &self.acknowledgements.root_path),
                    tx.location.line
                );

                let line = Line::from(vec![
                    Span::styled(badge, badge_style),
                    Span::raw(format!("{} ", tx.date)),
                    Span::styled(format!("{amount} "), Style::default().fg(Color::Green)),
                    Span::raw(format!("\"{}\" ", tx.narration)),
                    Span::styled(format!("[{file_ref}]"), Style::default().fg(Color::DarkGray)),
                ]);
                ListItem::new(line)
            })
            .collect();

        let staged_for_donor = self.acknowledgements.donor_staged_count(account);
        let title = format!(
            "Transactions ({}/{} staged — [/] to cycle, Space: toggle)",
            staged_for_donor,
            self.current_tx_ids.len()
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
        frame.render_stateful_widget(list, area, &mut self.tx_list_state);
    }

    fn draw_preview_panel(&self, frame: &mut Frame, area: Rect) {
        let mut lines: Vec<Line> = Vec::new();
        let mut title = "Transaction Preview".to_string();

        if let Some(tx_id) = self.selected_tx_id()
            && let Some(tx) = self.acknowledgements.transactions.get(tx_id)
        {
            let file_ref = format!(
                "{}:{}",
                short_path(&tx.location.path, &self.acknowledgements.root_path),
                tx.location.line
            );
            let staged = self.acknowledgements.is_staged(tx_id);
            let status_tag = if staged {
                "[STAGED]"
            } else {
                "[Preview: + #acknowledged]"
            };
            title = format!("Transaction Preview ({file_ref}) {status_tag}");

            let preview = self
                .acknowledgements
                .preview_acknowledged(tx_id)
                .unwrap_or_else(|| tx.raw_text.clone());

            let mut orig_iter = tx.raw_text.lines();
            for preview_line in preview.lines() {
                if let Some(orig_line) = orig_iter.next()
                    && orig_line != preview_line
                {
                    lines.push(highlight_line_insertion(orig_line, preview_line));
                } else {
                    lines.push(Line::from(preview_line.to_string()));
                }
            }
        } else {
            lines.push(Line::from(Span::styled(
                "No transaction selected.",
                Style::default().fg(Color::DarkGray),
            )));
        }

        let widget = Paragraph::new(lines)
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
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
            Span::raw(": Donor  "),
            Span::styled("[/]", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Tx  "),
            Span::styled("Enter", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Stage donor  "),
            Span::styled("Space", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Toggle tx  "),
            Span::styled("a", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Stage all  "),
            Span::styled("u", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(": Unstage  "),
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

fn rect_contains_inner(area: Rect, column: u16, row: u16) -> bool {
    area.width > 2
        && area.height > 2
        && column > area.x
        && column < area.x + area.width - 1
        && row > area.y
        && row < area.y + area.height - 1
}

/// Highlight the inserted substring between `original` and `updated` in bold green.
fn highlight_line_insertion(original: &str, updated: &str) -> Line<'static> {
    let prefix_bytes = original
        .char_indices()
        .zip(updated.char_indices())
        .take_while(|((_, a), (_, b))| a == b)
        .map(|((_, a), (idx, _))| idx + a.len_utf8())
        .last()
        .unwrap_or(0);

    let orig_rem = &original[prefix_bytes..];
    let upd_rem = &updated[prefix_bytes..];

    let suffix_bytes = orig_rem
        .chars()
        .rev()
        .zip(upd_rem.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum::<usize>();

    let ins_start = prefix_bytes;
    let ins_end = updated.len().saturating_sub(suffix_bytes);

    if ins_start >= ins_end {
        return Line::from(updated.to_string());
    }

    let inserted = &updated[ins_start..ins_end];
    let trim_leading = inserted.len() - inserted.trim_start().len();
    let trim_trailing = inserted.len() - inserted.trim_end().len();
    let hl_start = ins_start + trim_leading;
    let hl_end = ins_end.saturating_sub(trim_trailing);

    if hl_start >= hl_end {
        return Line::from(updated.to_string());
    }

    Line::from(vec![
        Span::raw(updated[..hl_start].to_string()),
        Span::styled(
            updated[hl_start..hl_end].to_string(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(updated[hl_end..].to_string()),
    ])
}

#[derive(Parser)]
#[command(
    version,
    about = "Interactively review donor acknowledgements and mark transactions as #acknowledged"
)]
struct Cli {
    /// Path to the root Beancount ledger file.
    beancount_path: PathBuf,
}

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();
    let acknowledgements = Acknowledgements::from_beancount(cli.beancount_path)
        .map_err(|e| color_eyre::eyre::eyre!(e))?;

    let terminal = ratatui::init();
    let _ = enable_mouse_capture(&mut io::stdout());

    let app = App::with_acknowledgements(acknowledgements);
    let app_result = app.run(terminal);

    // Standard cleanup routines (restores terminal raw mode & cursor state)
    let _ = disable_mouse_capture(&mut io::stdout());
    ratatui::restore();

    app_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyModifiers, MouseEvent};
    use std::fs;
    use tempfile::tempdir;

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
    fn test_select_all_and_selected_text() {
        let mut app = App::new();
        app.body_box.state.set_lines(vec![
            "2026-01-01 open Assets:Checking USD".to_string(),
            "2026-01-02 * \"Test\"".to_string(),
            "  Assets:Checking 10.00 USD".to_string(),
        ]);

        assert_eq!(app.selected_text(), None);

        app.select_all();
        assert_eq!(
            app.selected_text().as_deref(),
            Some(
                "2026-01-01 open Assets:Checking USD\n2026-01-02 * \"Test\"\n  Assets:Checking 10.00 USD"
            )
        );
    }

    #[test]
    fn test_mouse_drag_selection() {
        let mut app = App::new();
        app.body_box.area = Rect::new(0, 0, 40, 10);
        app.body_box
            .state
            .set_lines(vec!["Hello world".to_string(), "Second line".to_string()]);

        // Inner area starts at (1, 1) due to borders
        let start = app.body_box.mouse_to_text_pos(1, 1).unwrap();
        let end = app.body_box.mouse_to_text_pos(7, 2).unwrap();
        app.body_box.selection = Some((start, end));

        assert_eq!(app.selected_text().as_deref(), Some("Hello world\nSecond"));
    }

    #[test]
    fn test_mouse_events_target_correct_box() {
        let mut app = App::new();
        app.to_box.area = Rect::new(20, 0, 50, 3);
        app.to_box
            .state
            .set_lines(vec!["Jane Smith <jane@example.com>".to_string()]);

        app.subject_box.area = Rect::new(20, 3, 50, 3);
        app.subject_box
            .state
            .set_lines(vec![EMAIL_SUBJECT.to_string()]);

        app.body_box.area = Rect::new(20, 6, 50, 15);
        app.body_box
            .state
            .set_lines(vec!["Greetings Jane,".to_string()]);

        // Click and drag in To box (row 1 is inside To box's inner area)
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 21,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focused_widget_id(), WidgetId::ToBox);

        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 26,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 26,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.selected_text().as_deref(), Some("Jane "));

        // Ctrl+A in To box selects full email address
        app.select_all();
        assert_eq!(
            app.selected_text().as_deref(),
            Some("Jane Smith <jane@example.com>")
        );

        // Clicking in Subject box focuses Subject box and clears To box selection
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 21,
            row: 4,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focused_widget_id(), WidgetId::SubjectBox);
        assert_eq!(app.to_box.selected_text(), None);

        app.select_all();
        assert_eq!(app.selected_text().as_deref(), Some(EMAIL_SUBJECT));

        // Clicking in Body box focuses Body box and clears Subject box selection
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 21,
            row: 7,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.focused_widget_id(), WidgetId::BodyBox);
        assert_eq!(app.subject_box.selected_text(), None);

        app.select_all();
        assert_eq!(app.selected_text().as_deref(), Some("Greetings Jane,"));
    }

    #[test]
    fn test_account_navigation_and_email_rendering() {
        let acks = Acknowledgements::from_beancount(get_test_data_path("standalone.beancount"))
            .expect("should load standalone.beancount");
        let mut app = App::with_acknowledgements(acks);

        assert_eq!(
            app.accounts,
            vec![
                "Income:Donor:KowalskiJan",
                "Income:Donor:PérezJuan",
                "Income:Donor:SmithJane",
            ]
        );
        assert_eq!(app.list_state.selected(), Some(0));
        assert!(app.body_box.state.lines()[0].contains("Jan Kowalski"));
        assert_eq!(
            app.to_box.state.lines(),
            &["Jan Kowalski <jan.kowalski@example.com>"],
        );
        assert_eq!(app.subject_box.state.lines(), &[EMAIL_SUBJECT]);

        app.next_account();
        assert_eq!(app.list_state.selected(), Some(1));
        assert!(app.body_box.state.lines()[0].contains("Juan Pérez"));
        assert_eq!(app.to_box.state.lines(), &[""]);

        app.next_account();
        assert_eq!(app.list_state.selected(), Some(2));
        assert!(app.body_box.state.lines()[0].contains("Income:Donor:SmithJane"));
        assert_eq!(app.to_box.state.lines(), &[""]);

        // Clamped at the end
        app.next_account();
        assert_eq!(app.list_state.selected(), Some(2));

        app.previous_account();
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn test_wrap_text() {
        let text = "Greetings Friend,\n\nThis letter gratefully acknowledges receipt of your contribution.\n\nTimothy Sweña\nTreasurer";
        let wrapped = wrap_text(text, 25);
        assert_eq!(
            wrapped,
            vec![
                WrappedLine {
                    text: "Greetings Friend,".to_string(),
                    soft_wrapped: false,
                },
                WrappedLine {
                    text: "".to_string(),
                    soft_wrapped: false,
                },
                WrappedLine {
                    text: "This letter gratefully".to_string(),
                    soft_wrapped: true,
                },
                WrappedLine {
                    text: "acknowledges receipt of".to_string(),
                    soft_wrapped: true,
                },
                WrappedLine {
                    text: "your contribution.".to_string(),
                    soft_wrapped: false,
                },
                WrappedLine {
                    text: "".to_string(),
                    soft_wrapped: false,
                },
                WrappedLine {
                    text: "Timothy Sweña".to_string(),
                    soft_wrapped: false,
                },
                WrappedLine {
                    text: "Treasurer".to_string(),
                    soft_wrapped: false,
                },
            ]
        );
    }

    #[test]
    fn test_selected_text_omits_soft_wrap_newlines_and_preserves_explicit_newlines() {
        let text = "Greetings Friend,\n\nThis letter gratefully acknowledges receipt of your contribution.\n\nTimothy Sweña\nTreasurer";
        let mut app = App::new();
        app.body_box.set_wrapped_lines(wrap_text(text, 25));

        // Ctrl+A copies the unwrapped paragraph while preserving paragraph and explicit newlines.
        app.select_all();
        assert_eq!(app.selected_text().as_deref(), Some(text));

        // Partial selection spanning soft-wrapped lines joins with spaces.
        app.body_box.selection = Some((
            TextPos { line: 2, col: 12 }, // "gratefully"
            TextPos { line: 4, col: 4 },  // "your"
        ));
        assert_eq!(
            app.selected_text().as_deref(),
            Some("gratefully acknowledges receipt of your")
        );

        // Partial selection spanning both a soft wrap and an explicit paragraph break.
        app.body_box.selection = Some((
            TextPos { line: 3, col: 13 }, // "receipt of"
            TextPos { line: 7, col: 9 },  // "Treasurer"
        ));
        assert_eq!(
            app.selected_text().as_deref(),
            Some("receipt of your contribution.\n\nTimothy Sweña\nTreasurer")
        );
    }

    #[test]
    fn test_select_all_rendered_email_omits_wrap_newlines() {
        let acks = Acknowledgements::from_beancount(get_test_data_path("standalone.beancount"))
            .expect("should load standalone.beancount");
        let mut app = App::with_acknowledgements(acks);

        app.body_box.area = Rect::new(0, 0, 40, 20);
        app.update_current_email();

        let ack = app.selected_acknowledgement().unwrap();
        let expected = email::render_email(ack);
        let expected = expected.strip_suffix('\n').unwrap_or(&expected);

        assert!(
            app.body_box.state.lines().len() > expected.lines().count(),
            "expected email body to wrap across additional lines"
        );

        app.select_all();
        assert_eq!(app.selected_text().as_deref(), Some(expected));
    }

    #[test]
    fn test_app_staging_unstage_and_quit_guard_workflow() {
        let acks = Acknowledgements::from_beancount(get_test_data_path("standalone.beancount"))
            .expect("should load standalone.beancount");
        let mut app = App::with_acknowledgements(acks);

        // Start on KowalskiJan (1 tx). Pressing Enter stages all txs for donor and advances to PérezJuan.
        assert_eq!(app.selected_account(), Some("Income:Donor:KowalskiJan"));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.acknowledgements.staged_count(), 1);
        assert_eq!(app.selected_account(), Some("Income:Donor:PérezJuan"));
        assert_eq!(app.current_tx_ids.len(), 3);

        // Press Space to stage just the first transaction of PérezJuan; advances to 2nd tx within donor.
        assert_eq!(app.tx_list_state.selected(), Some(0));
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.acknowledgements.staged_count(), 2);
        assert_eq!(app.tx_list_state.selected(), Some(1));

        // Cycle transactions with ] and [.
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.tx_list_state.selected(), Some(2));
        app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(app.tx_list_state.selected(), Some(1));

        // Attempting to quit with 'q' warns instead of quitting while staged items exist.
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.status.level, StatusLevel::Warning);

        // Unstage PérezJuan's first tx by moving back to tx 0 and pressing 'u'.
        app.handle_key(key(KeyCode::Char('[')));
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.acknowledgements.staged_count(), 1);

        // Force quit with 'Q' succeeds even with staged items.
        app.handle_key(key(KeyCode::Char('Q')));
        assert!(app.should_quit);
    }

    #[test]
    fn test_app_write_staged_across_split_files_and_reload() {
        let dir = tempdir().unwrap();
        for name in [
            "split.beancount",
            "split-accounts.beancount",
            "split-transactions-1.beancount",
            "split-transactions-2.beancount",
        ] {
            fs::copy(get_test_data_path(name), dir.path().join(name)).unwrap();
        }

        let root = dir.path().join("split.beancount");
        let acks = Acknowledgements::from_beancount(root).unwrap();
        let mut app = App::with_acknowledgements(acks);

        // Stage KowalskiJan via Enter (1 tx in split-transactions-2.beancount).
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.acknowledgements.staged_count(), 1);

        // Now on PérezJuan: stage just his first tx (in split-transactions-1.beancount) via Space.
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.acknowledgements.staged_count(), 2);

        // Write with 'w' -> modifies both split files and reloads cleanly.
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.status.level, StatusLevel::Success);
        assert_eq!(app.acknowledgements.staged_count(), 0);
        // KowalskiJan is gone; PérezJuan stays selected with 2 remaining donations.
        assert_eq!(app.selected_account(), Some("Income:Donor:PérezJuan"));
        assert_eq!(app.current_tx_ids.len(), 2);
        assert_eq!(app.accounts.len(), 2);

        let tx1 = fs::read_to_string(dir.path().join("split-transactions-1.beancount")).unwrap();
        assert!(tx1.contains("2026-10-13 * \"check # 2343\" #acknowledged"));
        let tx2 = fs::read_to_string(dir.path().join("split-transactions-2.beancount")).unwrap();
        assert!(tx2.contains("2026-10-31 * \"Meeting\" \"check # 1234\" #acknowledged"));

        // Now 'q' quits cleanly with nothing staged.
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn test_highlight_line_insertion_marks_only_added_tag() {
        let orig = "2026-10-13 * \"check\" ; note";
        let upd = "2026-10-13 * \"check\" #acknowledged ; note";
        let line = highlight_line_insertion(orig, upd);
        assert_eq!(line.spans.len(), 3);
        assert_eq!(line.spans[0].content, "2026-10-13 * \"check\" ");
        assert_eq!(line.spans[1].content, "#acknowledged");
        assert_eq!(line.spans[2].content, " ; note");

        let orig_plain = "2026-10-13 * \"check\"";
        let upd_plain = "2026-10-13 * \"check\" #acknowledged";
        let line_plain = highlight_line_insertion(orig_plain, upd_plain);
        assert_eq!(line_plain.spans[0].content, "2026-10-13 * \"check\" ");
        assert_eq!(line_plain.spans[1].content, "#acknowledged");
        assert_eq!(line_plain.spans[2].content, "");
    }
}
