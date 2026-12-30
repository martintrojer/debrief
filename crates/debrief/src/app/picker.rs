//! `<leader>rl`: a picker over the whole batch (ramble's comments too),
//! `<leader>rs`: the same picker over the repo's saved review sessions,
//! and `<leader>rr`: the hand-back.
//!
//! Typed text filters (case-insensitive substring over label and body);
//! `C-n`/`C-p` or Down/Up move; Enter goes to the comment (opens the
//! session's commit); `C-d` removes it (deletes the session); `C-e` edits
//! a comment's body in `$EDITOR`; Esc closes.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use debrief_review::Comment;
use debrief_review::handback::{self, Sent};

use super::keys::{Action, KeyResult};
use super::launch::Effect;
use super::{App, Mode, Screen};

/// The picker's title.
pub const PICKER_TITLE: &str = "Review comments";
/// The keys shown under the list.
pub const PICKER_FOOTER: &str = "Enter go  C-d remove  C-e edit  Esc close";
/// The session list's title.
pub const SESSIONS_TITLE: &str = "Review sessions";
/// The keys shown under the session list.
pub const SESSIONS_FOOTER: &str = "Enter open  C-d delete  Esc close";

/// What the picker lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PickerKind {
    /// `<leader>rl`: the batch's comments.
    #[default]
    Comments,
    /// `<leader>rs`: the saved review sessions.
    Sessions,
    /// `<leader>b`: the branches (jj bookmarks) the log can list.
    Branches,
}
/// The branch list's title.
pub const BRANCHES_TITLE: &str = "Branches";
/// The keys shown under the branch list.
pub const BRANCHES_FOOTER: &str = "Enter list it  Esc close";
/// Status when `<leader>rr` finds an empty batch.
pub const NOTHING_TO_SEND: &str = "No comments to send";
/// Status when Enter picks a diff comment whose commit isn't listed.
pub const NOT_IN_LOG: &str = "Comment's revision is not in the log";

/// Keys while the picker is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerAction {
    Input(char),
    Backspace,
    Next,
    Prev,
    Accept,
    Close,
    Remove,
    Edit,
}

/// One row of the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerItem {
    /// The comment's id (0 for a session).
    pub id: u64,
    /// The session's key: its commit ID or `working-copy` (empty for a
    /// comment).
    pub key: String,
    /// `path:lines` and, for diff comments, ` @<short commit>` and the side.
    pub label: String,
    /// The kind (`[ISSUE] `) and the body's first line.
    pub detail: String,
}

/// Picker state owned by [`App`].
#[derive(Debug, Clone, Default)]
pub(super) struct Picker {
    kind: PickerKind,
    items: Vec<PickerItem>,
    /// Indices into `items` matching `input`.
    filtered: Vec<usize>,
    selected: usize,
    input: String,
    /// The batch's [`Review::revision`](debrief_review::Review::revision)
    /// a comment list's `items` were built from.
    review_revision: Option<u64>,
}

/// What the UI draws for the open picker.
#[derive(Debug, Clone)]
pub struct PickerView<'a> {
    pub kind: PickerKind,
    pub title: &'static str,
    pub input: &'a str,
    pub items: Vec<&'a PickerItem>,
    pub selected: usize,
    pub footer: &'static str,
}

impl PickerView<'_> {
    /// The first item drawn in a list `h` rows tall: the least that
    /// shows the selection.
    pub fn skip(&self, h: usize) -> usize {
        (self.selected + 1).saturating_sub(h)
    }
}

impl Picker {
    fn refilter(&mut self) {
        let q = self.input.to_lowercase();
        self.filtered = (0..self.items.len())
            .filter(|&i| {
                let it = &self.items[i];
                q.is_empty()
                    || it.label.to_lowercase().contains(&q)
                    || it.detail.to_lowercase().contains(&q)
            })
            .collect();
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
    }

    fn selected_id(&self) -> Option<u64> {
        self.filtered.get(self.selected).map(|&i| self.items[i].id)
    }

    fn selected_key(&self) -> Option<String> {
        self.filtered
            .get(self.selected)
            .map(|&i| self.items[i].key.clone())
    }
}

fn item(c: &Comment) -> PickerItem {
    let (a, b) = c.lines;
    let lines = if a == b {
        a.to_string()
    } else {
        format!("{a}-{b}")
    };
    let rev = c.rev.as_ref().map_or(String::new(), |r| {
        let short: String = r.commit.chars().take(8).collect();
        let side = match c.side {
            Some(debrief_review::Side::Old) => " (old)",
            _ => "",
        };
        format!(" @{short}{side}")
    });
    PickerItem {
        id: c.id,
        key: String::new(),
        label: format!("{}:{lines}{rev}", c.path),
        detail: format!(
            "{}{}",
            super::review::kind_tag(c),
            c.body.lines().next().unwrap_or("")
        ),
    }
}

/// Keys in the picker: typed text filters, no counts.
pub(super) fn picker_keymap(keys: &[KeyEvent]) -> KeyResult {
    use PickerAction as P;
    let Some(key) = keys.last() else {
        return KeyResult::None;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let a = match key.code {
        KeyCode::Char('n') if ctrl => P::Next,
        KeyCode::Char('p') if ctrl => P::Prev,
        KeyCode::Char('d') if ctrl => P::Remove,
        KeyCode::Char('e') if ctrl => P::Edit,
        KeyCode::Down => P::Next,
        KeyCode::Up => P::Prev,
        KeyCode::Enter => P::Accept,
        KeyCode::Esc => P::Close,
        KeyCode::Backspace => P::Backspace,
        KeyCode::Char(c) if !ctrl => P::Input(c),
        _ => return KeyResult::None,
    };
    KeyResult::Action(Action::Picker(a))
}

impl App {
    /// The open picker, for drawing and tests.
    pub fn picker(&self) -> Option<PickerView<'_>> {
        let p = self.picker.as_ref()?;
        let (title, footer) = match p.kind {
            PickerKind::Comments => (PICKER_TITLE, PICKER_FOOTER),
            PickerKind::Sessions => (SESSIONS_TITLE, SESSIONS_FOOTER),
            PickerKind::Branches => (BRANCHES_TITLE, BRANCHES_FOOTER),
        };
        Some(PickerView {
            kind: p.kind,
            title,
            input: &p.input,
            items: p.filtered.iter().map(|&i| &p.items[i]).collect(),
            selected: p.selected,
            footer,
        })
    }

    /// `<leader>rl`: re-read the batch and list it.
    pub(super) fn picker_open(&mut self) {
        if self.review.is_none() {
            return self.set_status(super::review::NO_BATCH);
        }
        self.review_reload();
        self.picker_open_kind(PickerKind::Comments);
    }

    pub(super) fn picker_open_kind(&mut self, kind: PickerKind) {
        self.picker = Some(Picker {
            kind,
            ..Picker::default()
        });
        self.picker_rebuild();
        self.mode = Mode::Picker;
    }

    /// The batch may have changed: rebuild an open comment list unless it
    /// was built from the batch's current revision (the session list
    /// doesn't follow the batch).
    pub(super) fn picker_refresh(&mut self) {
        let revision = self.review_revision();
        if self
            .picker
            .as_ref()
            .is_some_and(|p| p.kind == PickerKind::Comments && p.review_revision != revision)
        {
            self.picker_rebuild();
        }
    }

    fn review_revision(&self) -> Option<u64> {
        self.review.as_ref().map(|r| r.revision())
    }

    /// Rebuild the items, keeping the filter and, as near as it can, the
    /// selection.
    fn picker_rebuild(&mut self) {
        let Some(kind) = self.picker.as_ref().map(|p| p.kind) else {
            return;
        };
        let items: Vec<PickerItem> = match kind {
            PickerKind::Comments => self
                .review
                .as_ref()
                .map(|r| r.comments().iter().map(item).collect())
                .unwrap_or_default(),
            PickerKind::Sessions => self.session_items(),
            PickerKind::Branches => self.branch_items(),
        };
        let revision = self.review_revision();
        if let Some(p) = &mut self.picker {
            p.items = items;
            p.review_revision = revision;
            p.refilter();
        }
    }

    /// Select item `i` of the filtered list (clamped).
    pub(super) fn picker_select(&mut self, i: usize) {
        if let Some(p) = &mut self.picker {
            p.selected = i.min(p.filtered.len().saturating_sub(1));
        }
    }

    /// Move the selection `delta` items, stopping at the ends.
    pub(super) fn picker_step(&mut self, delta: isize) {
        if let Some(p) = &self.picker {
            self.picker_select(p.selected.saturating_add_signed(delta));
        }
    }

    fn picker_close(&mut self) {
        self.picker = None;
        if self.mode == Mode::Picker {
            self.mode = Mode::Normal;
        }
    }

    /// Pasted text (one line) appended to the filter.
    pub(super) fn picker_insert(&mut self, text: &str) {
        if let Some(p) = &mut self.picker {
            p.input.push_str(text);
            p.selected = 0;
            p.refilter();
        }
    }

    pub(super) fn picker_action(&mut self, a: PickerAction) {
        let Some(p) = &mut self.picker else {
            self.mode = Mode::Normal;
            return;
        };
        match a {
            PickerAction::Input(c) => {
                p.input.push(c);
                p.selected = 0;
                p.refilter();
            }
            PickerAction::Backspace => {
                p.input.pop();
                p.refilter();
            }
            PickerAction::Next if !p.filtered.is_empty() => {
                p.selected = (p.selected + 1) % p.filtered.len();
            }
            PickerAction::Prev if !p.filtered.is_empty() => {
                p.selected = (p.selected + p.filtered.len() - 1) % p.filtered.len();
            }
            PickerAction::Next | PickerAction::Prev => {}
            PickerAction::Close => self.picker_close(),
            PickerAction::Accept if p.kind == PickerKind::Branches => {
                let key = p.selected_key();
                self.picker_close();
                if let Some(key) = key {
                    self.branch_pick(&key);
                }
            }
            PickerAction::Remove | PickerAction::Edit if p.kind == PickerKind::Branches => {}
            PickerAction::Accept if p.kind == PickerKind::Sessions => {
                let key = p.selected_key();
                self.picker_close();
                if let Some(key) = key {
                    self.session_goto(&key);
                }
            }
            PickerAction::Remove if p.kind == PickerKind::Sessions => {
                let Some(key) = p.selected_key() else { return };
                self.session_delete(&key);
                self.picker_rebuild();
            }
            PickerAction::Edit if p.kind == PickerKind::Sessions => {}
            PickerAction::Accept => {
                let id = p.selected_id();
                self.picker_close();
                if let Some(id) = id {
                    self.review_goto(id);
                }
            }
            PickerAction::Remove => {
                let Some(id) = p.selected_id() else { return };
                let gone = self
                    .review
                    .as_ref()
                    .and_then(|r| r.comments().iter().find(|c| c.id == id).cloned());
                if let Some(c) = &gone {
                    self.session_touch_comment(c);
                }
                let Some(r) = &mut self.review else { return };
                let msg = match r.remove(id) {
                    Ok(_) => format!("Comment removed ({} in batch)", r.comments().len()),
                    Err(e) => format!("comment not removed: {e}"),
                };
                self.set_status(msg);
                self.picker_refresh();
            }
            PickerAction::Edit => {
                let Some(id) = p.selected_id() else { return };
                let body = self
                    .review
                    .as_ref()
                    .and_then(|r| r.comments().iter().find(|c| c.id == id))
                    .map(|c| c.body.clone());
                if let Some(initial) = body {
                    self.effect = Some(Effect::EditReviewComment { id, initial });
                }
            }
        }
    }

    /// Enter in the picker. A working-copy comment on an existing
    /// `.md` file goes to ramble at its first line; other working-copy comments only say
    /// where they are. A diff comment opens its exact commit at its first
    /// line, if that commit is in the log; another version of the change
    /// is never substituted.
    fn review_goto(&mut self, id: u64) {
        let Some(c) = self
            .review
            .as_ref()
            .and_then(|r| r.comments().iter().find(|c| c.id == id))
            .cloned()
        else {
            return self.set_status("Comment is gone");
        };
        let Some(rev) = &c.rev else {
            if c.path.ends_with(".md") && self.vcs.root().join(&c.path).is_file() {
                return self.launch_md(&c.path, c.lines.0);
            }
            return self.set_status(format!("Working-copy comment: {}:{}", c.path, c.lines.0));
        };
        // A kept log filter hiding the commit is cleared.
        if self.unfilter_for(&rev.commit) {
            self.commit_reindex();
        }
        let Some(i) = self.rows.iter().position(|r| r.info.commit == rev.commit) else {
            return self.set_status(NOT_IN_LOG);
        };
        let open =
            matches!(self.screen, Screen::Commit(_)) && self.commit_id() == Some(&rev.commit);
        if !open {
            // Known before the load starts, so its colours start there.
            self.open_at = Some(c.clone());
            self.open_index(i);
            self.open_at = None;
        }
        match &mut self.commit {
            Some(v) if v.loading => v.goto_comment = Some(c),
            _ => self.goto_comment(&c),
        }
    }

    /// Put the cursor on the first row of `c` in the open commit (its file
    /// header when no row shows its lines).
    pub(super) fn goto_comment(&mut self, c: &Comment) {
        // Side by side: the comment's side.
        let want = c.side.unwrap_or(debrief_review::Side::New);
        if let Some(v) = &mut self.commit
            && v.split_side().is_some_and(|s| s != want)
        {
            v.swap_side();
            self.refresh_search();
        }
        let n = self.commit_rows().len();
        let row = (0..n).find(|&r| self.row_in(r, c)).or_else(|| {
            let diff = self.commit_diff()?;
            let f = diff.files.iter().position(|f| {
                super::commit::file_path(f) == c.path
                    || f.old_path.as_deref() == Some(c.path.as_str())
            })?;
            self.commit.as_ref()?.header_row(f)
        });
        if let (Some(row), Some(v)) = (row, &mut self.commit) {
            v.goto_row(row);
            self.commit_follow();
        }
    }

    /// `C-e` in the picker (TUI suspended): edit comment `id`'s body. An
    /// emptied body or a failing editor changes nothing.
    pub(super) fn run_review_comment_editor(&mut self, id: u64, initial: &str) {
        let text = match self.edit_in_editor(initial) {
            Ok(t) => t,
            Err(e) => return self.set_status(format!("editor: {e}; comment not changed")),
        };
        let body = text.trim();
        if body.is_empty() {
            return self.set_status("Empty comment not saved (C-d removes it)");
        }
        let edited = self
            .review
            .as_ref()
            .and_then(|r| r.comments().iter().find(|c| c.id == id).cloned());
        if let Some(c) = &edited {
            self.session_touch_comment(c);
        }
        let Some(r) = &mut self.review else { return };
        let msg = match r.edit(id, body) {
            Ok(true) => "Comment edited".to_string(),
            Ok(false) => "Comment is gone".to_string(),
            Err(e) => format!("comment not changed: {e}"),
        };
        self.set_status(msg);
        self.picker_refresh();
    }

    /// `<leader>rr`: queue the hand-back unless there is nothing to send.
    pub(super) fn review_send(&mut self) {
        self.review_reload();
        match &self.review {
            None => self.set_status(super::review::NO_BATCH),
            Some(r) if r.comments().is_empty() => self.set_status(NOTHING_TO_SEND),
            Some(_) => self.effect = Some(Effect::SendReview),
        }
    }

    /// The hand-back (TUI suspended): re-read and export the batch, pipe it
    /// to `[send] command` (falling back to the clipboard), then remove
    /// exactly the exported comments. Comments added meanwhile stay; a
    /// failed hand-back keeps everything.
    pub(super) fn run_review_send(&mut self) {
        let Some(r) = &mut self.review else { return };
        if let Err(e) = r.reload() {
            return self.set_status(format!("Review not sent: {e}"));
        }
        let ids: Vec<u64> = r.comments().iter().map(|c| c.id).collect();
        if ids.is_empty() {
            return self.set_status(NOTHING_TO_SEND);
        }
        let n = ids.len();
        let md = r.to_markdown(
            self.config.send.preamble.as_deref(),
            &self.config.review.kinds,
        );
        let root = r.root().to_path_buf();
        let terminal = &mut self.terminal;
        let mut copy =
            |text: &str| -> std::io::Result<()> { terminal(super::osc52(text).as_bytes()) };
        let how = match handback::send(&self.config.send.command, &md, &root, &mut copy) {
            Ok(Sent::Command) => "sent",
            Ok(Sent::Clipboard) => "copied to clipboard",
            Err(e) => return self.set_status(format!("Review not sent: {e}")),
        };
        self.after_export();
        // Mark sent before leaving the batch: a comment left unmarked in
        // its session would come back on the next run.
        if let Err(e) = self.session_sent(&ids) {
            self.set_status(format!(
                "Review {how}, but the batch wasn't cleared: session not updated: {e} (sending again repeats it)"
            ));
            return self.picker_refresh();
        }
        let Some(r) = &mut self.review else { return };
        let msg = match r.remove_all(&ids) {
            Ok(_) => format!("Review {how} ({n} comments)"),
            Err(e) => format!(
                "Review {how}, but the batch wasn't cleared: {e} (sending again repeats it)"
            ),
        };
        self.set_status(msg);
        self.picker_refresh();
    }

    /// Test hook: runs between the export and the removal of a send.
    fn after_export(&mut self) {
        if let Some(f) = self.after_export.as_mut() {
            f();
        }
    }

    /// Run `f` after a send exports the batch and before it removes the
    /// sent comments (tests add a comment there from another handle).
    pub fn with_after_export(mut self, f: impl FnMut() + 'static) -> Self {
        self.after_export = Some(Box::new(f));
        self
    }

    /// Injects the terminal writer a send's clipboard copy goes through
    /// (stdout in production).
    pub fn with_terminal(mut self, w: impl FnMut(&[u8]) -> std::io::Result<()> + 'static) -> Self {
        self.terminal = Box::new(w);
        self
    }
}

#[cfg(test)]
mod tests {
    use debrief_review::{Comment, Review};

    use super::PickerKind;
    use crate::app::test_support::fake_app;

    #[test]
    fn a_refresh_rebuilds_the_comment_list_only_for_a_new_revision() {
        let (tmp, mut app) = fake_app();
        let mut other = Review::open(&tmp.path().join("cache"), &tmp.path().join("repo")).unwrap();
        other
            .add(Comment::on_file("a.txt", 1..=1, "", "one"))
            .unwrap();
        app.review_reload();
        app.picker_open_kind(PickerKind::Comments);
        let listed = |app: &crate::app::App| app.picker().unwrap().items.len();
        assert_eq!(listed(&app), 1);

        // Emptied by hand: it stays empty only if nothing rebuilds it.
        let empty = |app: &mut crate::app::App| {
            let p = app.picker.as_mut().unwrap();
            p.items.clear();
            p.filtered.clear();
        };
        empty(&mut app);
        app.review_reload();
        app.picker_refresh();
        assert_eq!(listed(&app), 0, "same revision: not rebuilt");

        other
            .add(Comment::on_file("b.txt", 1..=1, "", "two"))
            .unwrap();
        app.review_reload();
        app.picker_refresh();
        assert_eq!(listed(&app), 2, "new revision: rebuilt");
    }
}
