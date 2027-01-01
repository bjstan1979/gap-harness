use super::{AppState, CompletionItem, SLASH_COMMANDS, TextSelection};
use crate::tui::selection::editor_selection_range;
use std::ops::Range;

pub(in crate::tui) struct FoldedPaste {
    /// Position of the actual marker in the editor's UTF-8 buffer.
    bytes: Range<usize>,
    body: String,
}

impl AppState {
    pub fn record_history(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.input_history.last().map(|s| s.as_str()) != Some(trimmed) {
            self.input_history.push(trimmed.to_string());
        }
        self.reset_history_navigation();
    }

    pub fn reset_history_navigation(&mut self) {
        self.history_index = None;
        self.history_draft = Default::default();
    }

    pub fn history_prev(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        let next_idx = match self.history_index {
            None => {
                self.history_draft = (
                    std::mem::take(&mut self.input),
                    std::mem::take(&mut self.pastes),
                );
                self.input_history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_index = Some(next_idx);
        let entry = self.input_history[next_idx].clone();
        self.set_input(entry);
        self.slash_dismissed = true;
        self.slash_selected = 0;
    }

    pub fn history_next(&mut self) {
        let Some(idx) = self.history_index else {
            return;
        };
        if idx + 1 < self.input_history.len() {
            let next_idx = idx + 1;
            self.history_index = Some(next_idx);
            let entry = self.input_history[next_idx].clone();
            self.set_input(entry);
            self.slash_dismissed = true;
            self.slash_selected = 0;
        } else {
            self.history_index = None;
            let (draft, pastes) = std::mem::take(&mut self.history_draft);
            self.set_input(draft);
            self.pastes = pastes;
        }
    }

    pub fn pop_queued_for_edit(&mut self) -> bool {
        let Some(last) = self.follow_up_queue.pop_back() else {
            return false;
        };
        if self.follow_up_queue.is_empty() {
            self.queue_paused = false;
        }
        if self.input.trim().is_empty() {
            self.set_input(last);
        } else {
            self.cursor_chars = 0;
            self.insert_text(&format!("{last}\n"));
            self.cursor_chars = self.input.chars().count();
        }
        true
    }

    fn insert(&mut self, text: &str) -> usize {
        let mut at = char_to_byte_idx(&self.input, self.cursor_chars);
        for paste in &mut self.pastes {
            if paste.bytes.start < at && at < paste.bytes.end {
                at = paste.bytes.end;
            } else if paste.bytes.start >= at {
                paste.bytes.start += text.len();
                paste.bytes.end += text.len();
            }
        }
        self.cursor_chars = self.input[..at].chars().count() + text.chars().count();
        self.input.insert_str(at, text);
        at
    }

    pub fn insert_text(&mut self, text: &str) {
        self.insert(text);
        self.slash_dismissed = false;
        self.slash_selected = 0;
        self.ctrl_c_armed_until = None;
    }

    /// Large pastes are shown as a marker and expanded when sent.
    pub fn paste(&mut self, text: &str) {
        let lines = text.lines().count();
        if lines < 10 && text.chars().count() < 1_500 {
            self.insert_text(text);
            return;
        }
        // Removing a marker in the middle does not renumber later markers.
        let mut id = self.pastes.len() + 1;
        let marker = loop {
            let candidate = format!("[Pasted text #{id}: {lines} lines]");
            if !self.input.contains(&candidate) {
                break candidate;
            }
            id += 1;
        };
        let start = self.insert(&marker);
        self.slash_dismissed = false;
        self.slash_selected = 0;
        self.ctrl_c_armed_until = None;
        let index = self.pastes.partition_point(|p| p.bytes.start < start);
        self.pastes.insert(
            index,
            FoldedPaste {
                bytes: start..start + marker.len(),
                body: text.to_owned(),
            },
        );
    }

    /// Expand only actual folds fully contained in the requested byte range.
    /// A partial selection copies the visible part of a marker verbatim.
    fn expand_range(&self, bytes: Range<usize>) -> String {
        let Some(raw) = self.input.get(bytes.clone()) else {
            return String::new();
        };
        let mut out = String::with_capacity(raw.len());
        let mut pos = bytes.start;
        for paste in &self.pastes {
            if paste.bytes.start >= bytes.start && paste.bytes.end <= bytes.end {
                out.push_str(&self.input[pos..paste.bytes.start]);
                out.push_str(&paste.body);
                pos = paste.bytes.end;
            }
        }
        out.push_str(&self.input[pos..bytes.end]);
        out
    }

    pub fn copy_input_selection(&self, selection: &TextSelection) -> String {
        editor_selection_range(&self.input_rows, selection)
            .map_or_else(String::new, |bytes| self.expand_range(bytes))
    }

    fn cut(&mut self, from: usize, to: usize) -> String {
        if from >= to {
            return String::new();
        }
        let mut start = char_to_byte_idx(&self.input, from);
        let mut end = char_to_byte_idx(&self.input, to);
        // A deletion touching a fold takes the whole marker. Kill/yank uses
        // the original body rather than its label.
        for paste in &self.pastes {
            if paste.bytes.start < end && paste.bytes.end > start {
                start = start.min(paste.bytes.start);
                end = end.max(paste.bytes.end);
            }
        }
        let removed = self.expand_range(start..end);
        self.pastes.retain_mut(|paste| {
            if paste.bytes.start >= end {
                paste.bytes.start -= end - start;
                paste.bytes.end -= end - start;
            } else if paste.bytes.end > start {
                return false;
            }
            true
        });
        self.cursor_chars = self.input[..start].chars().count();
        self.slash_dismissed = false;
        self.slash_selected = 0;
        self.input.drain(start..end);
        removed
    }

    fn kill(&mut self, from: usize, to: usize) {
        if from < to {
            self.killed = self.cut(from, to);
        }
    }

    pub fn yank(&mut self) {
        let text = self.killed.clone();
        self.insert_text(&text);
    }

    /// Start and end of the logical line the cursor is on.
    fn line_bounds(&self) -> (usize, usize) {
        let chars: Vec<char> = self.input.chars().collect();
        let at = self.cursor_chars.min(chars.len());
        let start = chars[..at]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1);
        let end = chars[at..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(chars.len(), |i| at + i);
        (start, end)
    }

    fn word_boundary(&self, back: bool) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let mut at = self.cursor_chars.min(chars.len());
        let word = |c: char| c.is_alphanumeric() || c == '_';
        if back {
            while at > 0 && !word(chars[at - 1]) {
                at -= 1;
            }
            while at > 0 && word(chars[at - 1]) {
                at -= 1;
            }
        } else {
            while at < chars.len() && !word(chars[at]) {
                at += 1;
            }
            while at < chars.len() && word(chars[at]) {
                at += 1;
            }
        }
        at
    }

    pub fn move_word(&mut self, back: bool) {
        self.cursor_chars = self.word_boundary(back);
    }

    pub fn move_line_edge(&mut self, start: bool) {
        let (from, to) = self.line_bounds();
        self.cursor_chars = if start { from } else { to };
    }

    pub fn kill_word(&mut self, back: bool) {
        let (at, to) = (self.cursor_chars, self.word_boundary(back));
        self.kill(at.min(to), at.max(to));
    }

    pub fn kill_line(&mut self, to_start: bool) {
        let (from, to) = self.line_bounds();
        let at = self.cursor_chars;
        if to_start {
            self.kill(from, at);
        } else if at == to {
            // At the end of a line, take the line break.
            self.kill(at, (at + 1).min(self.input.chars().count()));
        } else {
            self.kill(at, to);
        }
    }

    /// The `@path` being typed: where it starts, and what follows the `@`.
    pub fn file_query(&self) -> Option<(usize, String)> {
        if self.overlay.is_some() || self.slash_dismissed {
            return None;
        }
        let before: Vec<char> = self.input.chars().take(self.cursor_chars).collect();
        let start = before
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        (before.get(start) == Some(&'@')).then(|| (start, before[start + 1..].iter().collect()))
    }

    pub fn completions(&self) -> Vec<CompletionItem> {
        let Some((start, query)) = self.file_query() else {
            return self.slash_completions();
        };
        if let Some(cached) = self.completion_cache.borrow().as_ref()
            && cached.files_version == self.files_version
            && cached.start == start
            && cached.query == query
        {
            return cached.items.clone();
        }
        let files = self.files.as_deref().map(Vec::as_slice).unwrap_or_default();
        let items: Vec<CompletionItem> = crate::tui::files::matching(files, &query, 50)
            .into_iter()
            .map(|file| CompletionItem {
                label: crate::tui::text::clean(file).into_owned(),
                usage: String::new(),
                description: String::new(),
                category: None,
                fill_text: if file.contains(char::is_whitespace) {
                    format!("\"{file}\" ")
                } else {
                    format!("{file} ")
                },
                run_text: String::new(),
                submit_on_enter: false,
                is_argument: false,
                replaces_from: Some(start),
            })
            .collect();
        *self.completion_cache.borrow_mut() = Some(crate::tui::app::CompletionCache {
            files_version: self.files_version,
            start,
            query,
            items: items.clone(),
        });
        items
    }

    pub fn accept_completion(&mut self, item: &CompletionItem) {
        match item.replaces_from {
            Some(start) => {
                self.cut(start, self.cursor_chars);
                self.insert_text(&item.fill_text);
            }
            None => self.set_input(item.fill_text.clone()),
        }
    }

    pub fn ends_with_backslash(&self) -> bool {
        self.cursor_chars == self.input.chars().count() && self.input.ends_with('\\')
    }

    pub fn insert_char(&mut self, c: char) {
        self.insert(c.encode_utf8(&mut [0; 4]));
        self.slash_dismissed = false;
        self.slash_selected = 0;
    }

    pub fn backspace(&mut self) {
        let at = self.cursor_chars;
        self.cut(at.saturating_sub(1), at);
    }

    pub fn delete(&mut self) {
        let at = self.cursor_chars;
        self.cut(at, (at + 1).min(self.input.chars().count()));
    }

    pub fn set_input(&mut self, text: String) {
        self.pastes.clear();
        self.cursor_chars = text.chars().count();
        self.input = text;
        self.slash_dismissed = false;
        self.slash_selected = 0;
    }

    pub fn slash_completions(&self) -> Vec<CompletionItem> {
        if self.overlay.is_some()
            || self.slash_dismissed
            || self.input.contains('\n')
            || !self.input.starts_with('/')
        {
            return Vec::new();
        }

        if let Some(ws_idx) = self.input.find(char::is_whitespace) {
            let cmd_token = &self.input[..ws_idx];
            let arg_raw = self.input[ws_idx..].trim_start();
            // Hide subcommand popup once the user starts typing a second argument token.
            if arg_raw.contains(char::is_whitespace) {
                return Vec::new();
            }
            if let Some(spec) = SLASH_COMMANDS
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(cmd_token))
            {
                if spec.subcommands.is_empty() {
                    return Vec::new();
                }
                let needle = arg_raw.to_ascii_lowercase();
                let mut prefix = Vec::new();
                let mut substr = Vec::new();
                for sub in spec.subcommands {
                    let lower = sub.name.to_ascii_lowercase();
                    if needle.is_empty() || lower.starts_with(&needle) {
                        prefix.push(sub);
                    } else if lower.contains(&needle) {
                        substr.push(sub);
                    }
                }
                return prefix
                    .into_iter()
                    .chain(substr)
                    .map(|sub| {
                        let full = format!("{} {}", spec.name, sub.name);
                        CompletionItem {
                            label: sub.name.to_string(),
                            usage: String::new(),
                            description: sub.description.to_string(),
                            category: None,
                            fill_text: full.clone(),
                            run_text: full,
                            submit_on_enter: true,
                            is_argument: true,
                            replaces_from: None,
                        }
                    })
                    .collect();
            }
            let Some(pcmd) = self
                .plugin_commands
                .iter()
                .find(|c| c.invoked_name.eq_ignore_ascii_case(cmd_token))
            else {
                return Vec::new();
            };
            if pcmd.subcommands.is_empty() {
                return Vec::new();
            }
            let needle = arg_raw.to_ascii_lowercase();
            let mut prefix = Vec::new();
            let mut substr = Vec::new();
            for sub in &pcmd.subcommands {
                let lower = sub.name.to_ascii_lowercase();
                if needle.is_empty() || lower.starts_with(&needle) {
                    prefix.push(sub);
                } else if lower.contains(&needle) {
                    substr.push(sub);
                }
            }
            return prefix
                .into_iter()
                .chain(substr)
                .map(|sub| {
                    let full = format!("{} {}", pcmd.invoked_name, sub.name);
                    CompletionItem {
                        label: sub.name.clone(),
                        usage: String::new(),
                        description: sub.description.clone(),
                        category: None,
                        fill_text: full.clone(),
                        run_text: full,
                        submit_on_enter: true,
                        is_argument: true,
                        replaces_from: None,
                    }
                })
                .collect();
        }

        let query = self.input.to_ascii_lowercase();
        let needle = query.trim_start_matches('/');
        let mut prefix = Vec::new();
        let mut substr = Vec::new();
        for cmd in SLASH_COMMANDS {
            // Hide the /exit alias from the unfiltered root list; still match when typed.
            if needle.is_empty() && cmd.name == "/exit" {
                continue;
            }
            let item = CompletionItem {
                label: cmd.name.to_string(),
                usage: cmd.usage.to_string(),
                description: cmd.description.to_string(),
                category: Some(cmd.category),
                fill_text: if cmd.takes_arg {
                    format!("{} ", cmd.name)
                } else {
                    cmd.name.to_string()
                },
                run_text: cmd.name.to_string(),
                submit_on_enter: !cmd.requires_arg,
                is_argument: false,
                replaces_from: None,
            };
            if cmd.name.starts_with(&query) {
                prefix.push(item);
            } else if !needle.is_empty() && cmd.name[1..].contains(needle) {
                substr.push(item);
            }
        }
        for pcmd in &self.plugin_commands {
            let lower = pcmd.invoked_name.to_ascii_lowercase();
            let item = CompletionItem {
                label: pcmd.invoked_name.clone(),
                usage: pcmd.usage.clone(),
                description: format!("[{}] {}", pcmd.plugin_id, pcmd.description),
                category: Some(crate::tui::slash::CommandCategory::Interface),
                fill_text: if pcmd.takes_arg {
                    format!("{} ", pcmd.invoked_name)
                } else {
                    pcmd.invoked_name.clone()
                },
                run_text: pcmd.invoked_name.clone(),
                submit_on_enter: !pcmd.requires_arg,
                is_argument: false,
                replaces_from: None,
            };
            if lower.starts_with(&query) {
                prefix.push(item);
            } else if !needle.is_empty() && lower[1..].contains(needle) {
                substr.push(item);
            }
        }
        prefix.into_iter().chain(substr).collect()
    }

    /// Move to the corresponding column of the previous or next logical line.
    /// Returns false when there is none.
    pub fn move_input_line(&mut self, up: bool) -> bool {
        let chars: Vec<char> = self.input.chars().collect();
        let cursor = self.cursor_chars.min(chars.len());
        let start = chars[..cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1);
        let column = cursor - start;
        let target = if up {
            if start == 0 {
                return false;
            }
            let end = start - 1;
            let begin = chars[..end]
                .iter()
                .rposition(|c| *c == '\n')
                .map_or(0, |i| i + 1);
            (begin, end)
        } else {
            let Some(end) = chars[cursor..].iter().position(|c| *c == '\n') else {
                return false;
            };
            let begin = cursor + end + 1;
            let end = chars[begin..]
                .iter()
                .position(|c| *c == '\n')
                .map_or(chars.len(), |i| begin + i);
            (begin, end)
        };
        self.cursor_chars = (target.0 + column).min(target.1);
        true
    }

    pub fn move_left(&mut self) {
        self.cursor_chars = self.cursor_chars.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.input.chars().count();
        if self.cursor_chars < len {
            self.cursor_chars += 1;
        }
    }

    pub fn take_input(&mut self) -> String {
        self.cursor_chars = 0;
        self.slash_selected = 0;
        self.slash_dismissed = false;
        self.reset_history_navigation();
        if self.pastes.is_empty() {
            return std::mem::take(&mut self.input);
        }
        let text = self.expand_range(0..self.input.len());
        self.pastes.clear();
        self.input.clear();
        text
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}
