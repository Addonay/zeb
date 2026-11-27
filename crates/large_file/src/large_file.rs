pub mod paged_file;
pub mod piece_tree;
pub mod syntax;

use crate::paged_file::{DEFAULT_MAX_CACHED_PAGES, PagedFile, SparseLineIndex};
use crate::piece_tree::{LineSlice, PieceTree, SearchMatch};
use crate::syntax::{FileSyntaxKind, TokenStyle, detect_syntax_kind, highlight_line, parse_csv_row};

use anyhow::Result;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels, Render, ScrollDelta,
    ScrollEvent, SharedString, Styled, StyledText, Subscription,
    Task, TextRun, Window, actions, div, px,
};
use icons::file_icons::FileIcons;
use parking_lot::RwLock;
use project::{Project, ProjectEntryId, ProjectPath};
use settings::Settings as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use theme::ActiveTheme as _;
use theme::theme_settings::ThemeSettings;
use ui::{ButtonStyle, Icon, IconName, IconSize, Label, LabelSize, h_flex, prelude::*, v_flex};
use workspace::editor::Editor;
use workspace::item::{Item, ItemEvent, ProjectItem, SaveOptions, TabContentParams};
use workspace::{ItemSettings, Pane};

pub const DEFAULT_LARGE_FILE_THRESHOLD_BYTES: u64 = 20 * 1024 * 1024;
const INDEX_BATCH_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SEARCH_MATCHES: usize = 2_000;
const DEFAULT_VISIBLE_ROWS: usize = 48;

actions!(
    large_file,
    [
        ToggleFind,
        ToggleGoToLine,
        ToggleTableView,
        NextMatch,
        PrevMatch,
        Undo,
        Redo,
        Save,
        EditSelectedLine,
        CancelOverlay,
        PageUp,
        PageDown,
        ScrollTop,
        ScrollBottom
    ]
);

pub fn large_file_threshold_bytes() -> u64 {
    std::env::var("ZED_LARGE_FILE_THRESHOLD_MB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_LARGE_FILE_THRESHOLD_BYTES)
}

pub fn init(cx: &mut App) {
    workspace::register_project_item::<LargeFileView>(cx);
}

pub struct LargeFileDocument {
    abs_path: PathBuf,
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    piece_tree: Arc<RwLock<PieceTree>>,
    syntax_kind: FileSyntaxKind,
    cancel_index: Arc<AtomicBool>,
    _index_task: Task<()>,
}

impl Drop for LargeFileDocument {
    fn drop(&mut self) {
        self.cancel_index.store(true, Ordering::Relaxed);
    }
}

impl LargeFileDocument {
    pub fn from_paged(
        abs_path: PathBuf,
        project_path: ProjectPath,
        entry_id: Option<ProjectEntryId>,
        paged: Arc<PagedFile>,
        cx: &mut Context<Self>,
    ) -> Self {
        let file_handle = paged.file_handle();
        let total_bytes = paged.len();
        let line_index = Arc::new(RwLock::new(SparseLineIndex::new(total_bytes)));
        let piece_tree = Arc::new(RwLock::new(PieceTree::new(
            Arc::clone(&paged),
            Arc::clone(&line_index),
        )));
        let syntax_kind = detect_syntax_kind(&abs_path);
        let cancel_index = Arc::new(AtomicBool::new(false));

        let index_task = Self::spawn_indexing_task(
            file_handle,
            Arc::clone(&line_index),
            Arc::clone(&piece_tree),
            Arc::clone(&cancel_index),
            cx,
        );

        Self {
            abs_path,
            project_path,
            entry_id,
            piece_tree,
            syntax_kind,
            cancel_index,
            _index_task: index_task,
        }
    }

    fn spawn_indexing_task(
        file_handle: Arc<std::fs::File>,
        line_index: Arc<RwLock<SparseLineIndex>>,
        piece_tree: Arc<RwLock<PieceTree>>,
        cancel_index: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                if cancel_index.load(Ordering::Relaxed) {
                    return;
                }
                let batch_result = cx
                    .background_spawn({
                        let file_handle = Arc::clone(&file_handle);
                        let line_index = Arc::clone(&line_index);
                        let cancel_index = Arc::clone(&cancel_index);
                        async move {
                            let mut index = line_index.write();
                            index.index_batch(&file_handle, INDEX_BATCH_BYTES, &cancel_index)
                        }
                    })
                    .await;

                match batch_result {
                    Ok(done) => {
                        if done {
                            if let Err(error) = piece_tree.write().sync_line_index() {
                                log::error!("large_file: failed to sync line index: {error:#}");
                            }
                            if this.update(cx, |_, cx| cx.notify()).is_err() {
                                return;
                            }
                            return;
                        }
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        log::error!("large_file: background indexing failed: {error:#}");
                        return;
                    }
                }
            }
        })
    }

    pub fn abs_path(&self) -> &Path {
        &self.abs_path
    }

    pub fn piece_tree(&self) -> &Arc<RwLock<PieceTree>> {
        &self.piece_tree
    }

    pub fn syntax_kind(&self) -> FileSyntaxKind {
        self.syntax_kind
    }

    pub fn reload_after_save(&mut self, cx: &mut Context<Self>) -> Result<()> {
        self.cancel_index.store(true, Ordering::Relaxed);
        let paged = Arc::new(PagedFile::open(&self.abs_path, DEFAULT_MAX_CACHED_PAGES)?);
        let file_handle = paged.file_handle();
        let line_index = Arc::new(RwLock::new(SparseLineIndex::new(paged.len())));
        let new_tree = PieceTree::new(Arc::clone(&paged), Arc::clone(&line_index));
        *self.piece_tree.write() = new_tree;
        let cancel_index = Arc::new(AtomicBool::new(false));
        self.cancel_index = Arc::clone(&cancel_index);
        self._index_task = Self::spawn_indexing_task(
            file_handle,
            line_index,
            Arc::clone(&self.piece_tree),
            cancel_index,
            cx,
        );
        cx.notify();
        Ok(())
    }
}

impl project::ProjectItem for LargeFileDocument {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let project_read = project.read(cx);
        if !project_read.is_local() {
            return None;
        }
        let abs_path = project_read.absolute_path(path, cx)?;
        let metadata = std::fs::metadata(&abs_path).ok()?;
        if !metadata.is_file() || metadata.len() < large_file_threshold_bytes() {
            return None;
        }

        let entry_id = project_read.entry_for_path(path, cx).map(|entry| entry.id);
        let project_path = path.clone();

        Some(cx.spawn(async move |cx| {
            let paged = cx
                .background_spawn({
                    let abs_path = abs_path.clone();
                    async move { PagedFile::open(&abs_path, DEFAULT_MAX_CACHED_PAGES) }
                })
                .await?;
            let paged = Arc::new(paged);
            Ok(cx.update(|cx| {
                cx.new(|cx| {
                    LargeFileDocument::from_paged(abs_path, project_path, entry_id, paged, cx)
                })
            }))
        }))
    }

    fn entry_id(&self, _cx: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _cx: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        self.piece_tree.read().is_dirty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveOverlay {
    None,
    Find,
    GoToLine,
    EditLine(u64),
}

pub struct LargeFileView {
    document: Entity<LargeFileDocument>,
    _project: Entity<Project>,
    focus_handle: FocusHandle,
    top_line: u64,
    selected_line: Option<u64>,
    visible_rows: usize,
    table_mode: bool,
    csv_headers: Option<Vec<String>>,
    overlay: ActiveOverlay,
    find_editor: Entity<Editor>,
    goto_editor: Entity<Editor>,
    line_editor: Entity<Editor>,
    editing_byte_range: Option<std::ops::Range<u64>>,
    search_matches: Vec<SearchMatch>,
    last_search_query: String,
    active_match_index: Option<usize>,
    search_in_progress: bool,
    search_scanned_bytes: Arc<AtomicU64>,
    search_cancel: Arc<AtomicBool>,
    _search_task: Option<Task<()>>,
    status_message: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for LargeFileView {
    fn drop(&mut self) {
        self.search_cancel.store(true, Ordering::Relaxed);
    }
}

impl LargeFileView {
    pub fn new(
        document: Entity<LargeFileDocument>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let find_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Streaming search across file...", window, cx);
            editor
        });
        let goto_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Line number (1-based)...", window, cx);
            editor
        });
        let line_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Edit line contents...", window, cx);
            editor
        });

        let csv_headers = {
            let doc = document.read(cx);
            if let Some(delimiter) = doc.syntax_kind().delimiter() {
                doc.piece_tree()
                    .read()
                    .read_lines(0, 1)
                    .ok()
                    .and_then(|lines| lines.into_iter().next())
                    .map(|first| parse_csv_row(&first.text, delimiter))
            } else {
                None
            }
        };

        let doc_sub = cx.observe(&document, |_, _, cx| cx.notify());

        Self {
            document,
            _project: project,
            focus_handle,
            top_line: 0,
            selected_line: Some(0),
            visible_rows: DEFAULT_VISIBLE_ROWS,
            table_mode: false,
            csv_headers,
            overlay: ActiveOverlay::None,
            find_editor,
            goto_editor,
            line_editor,
            editing_byte_range: None,
            search_matches: Vec::new(),
            last_search_query: String::new(),
            active_match_index: None,
            search_in_progress: false,
            search_scanned_bytes: Arc::new(AtomicU64::new(0)),
            search_cancel: Arc::new(AtomicBool::new(false)),
            _search_task: None,
            status_message: None,
            _subscriptions: vec![doc_sub],
        }
    }

    fn total_lines(&self, cx: &App) -> u64 {
        self.document.read(cx).piece_tree().read().line_count().max(1)
    }

    fn max_top_line(&self, cx: &App) -> u64 {
        self.total_lines(cx).saturating_sub(1)
    }

    fn scroll_to_line(&mut self, line: u64, cx: &mut Context<Self>) {
        let max_line = self.max_top_line(cx);
        self.top_line = line.min(max_line);
        cx.notify();
    }

    fn jump_to_line(&mut self, line: u64, cx: &mut Context<Self>) {
        let max_line = self.max_top_line(cx);
        let clamped = line.min(max_line);
        self.selected_line = Some(clamped);
        self.top_line = clamped.saturating_sub((self.visible_rows / 4) as u64);
        cx.notify();
    }

    fn toggle_find(&mut self, _: &ToggleFind, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay == ActiveOverlay::Find {
            self.overlay = ActiveOverlay::None;
            self.focus_handle.focus(window, cx);
        } else {
            self.overlay = ActiveOverlay::Find;
            self.find_editor.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn toggle_goto_line(
        &mut self,
        _: &ToggleGoToLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay == ActiveOverlay::GoToLine {
            self.overlay = ActiveOverlay::None;
            self.focus_handle.focus(window, cx);
        } else {
            self.overlay = ActiveOverlay::GoToLine;
            self.goto_editor.update(cx, |editor, cx| {
                editor.set_text("", window, cx);
            });
            self.goto_editor.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn toggle_table_view(
        &mut self,
        _: &ToggleTableView,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.document.read(cx).syntax_kind().is_tabular() {
            self.table_mode = !self.table_mode;
            cx.notify();
        }
    }

    fn start_editing_line(&mut self, line_number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let slice = self
            .document
            .read(cx)
            .piece_tree()
            .read()
            .read_lines(line_number, 1)
            .ok()
            .and_then(|mut lines| lines.pop());
        let Some(slice) = slice else {
            return;
        };
        if slice.truncated {
            self.status_message = Some(
                "Line exceeds 8 KiB inline edit preview limit; editing disabled for this mega-line"
                    .into(),
            );
            cx.notify();
            return;
        }
        self.selected_line = Some(line_number);
        self.editing_byte_range = Some(slice.byte_range);
        self.overlay = ActiveOverlay::EditLine(line_number);
        self.line_editor.update(cx, |editor, cx| {
            editor.set_text(slice.text, window, cx);
        });
        self.line_editor.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn commit_line_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(range) = self.editing_byte_range.take() else {
            return;
        };
        let new_text = self.line_editor.read(cx).text(cx);
        let result = self
            .document
            .read(cx)
            .piece_tree()
            .write()
            .replace_range(range, &new_text);
        match result {
            Ok(()) => {
                self.status_message = Some("Line edited in piece tree (Ctrl+S to save)".into());
                cx.emit(ItemEvent::Edit);
                cx.emit(ItemEvent::UpdateTab);
            }
            Err(error) => {
                self.status_message = Some(format!("Edit failed: {error:#}").into());
            }
        }
        self.overlay = ActiveOverlay::None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn run_streaming_search(&mut self, cx: &mut Context<Self>) {
        let query = self.find_editor.read(cx).text(cx);
        self.search_cancel.store(true, Ordering::Relaxed);
        self.search_matches.clear();
        self.active_match_index = None;

        if query.is_empty() {
            self.last_search_query.clear();
            self.search_in_progress = false;
            cx.notify();
            return;
        }

        self.last_search_query = query.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let scanned = Arc::new(AtomicU64::new(0));
        self.search_cancel = Arc::clone(&cancel);
        self.search_scanned_bytes = Arc::clone(&scanned);
        self.search_in_progress = true;
        self.status_message = Some(format!("Streaming search for \"{query}\"...").into());
        cx.notify();

        let tree = Arc::clone(self.document.read(cx).piece_tree());
        self._search_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn({
                    let tree = Arc::clone(&tree);
                    let cancel = Arc::clone(&cancel);
                    let scanned = Arc::clone(&scanned);
                    let query = query.clone();
                    async move {
                        let guard = tree.read();
                        guard.search_streaming(
                            &query,
                            false,
                            MAX_SEARCH_MATCHES,
                            &cancel,
                            |done, _total| {
                                scanned.store(done, Ordering::Relaxed);
                            },
                        )
                    }
                })
                .await;

            if this
                .update(cx, |this, cx| {
                    this.search_in_progress = false;
                    match result {
                        Ok(matches) => {
                            let count = matches.len();
                            let capped = if count >= MAX_SEARCH_MATCHES { "+" } else { "" };
                            this.search_matches = matches;
                            if let Some(first) = this.search_matches.first() {
                                let target_line = first.line_number;
                                this.active_match_index = Some(0);
                                this.jump_to_line(target_line, cx);
                            }
                            this.status_message = Some(
                                format!("Found {count}{capped} matches for \"{query}\"").into(),
                            );
                        }
                        Err(error) => {
                            this.status_message = Some(format!("Search error: {error:#}").into());
                        }
                    }
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        }));
    }

    fn step_match(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        let len = self.search_matches.len();
        let next_ix = match self.active_match_index {
            Some(ix) if forward => (ix + 1) % len,
            Some(ix) => (ix + len - 1) % len,
            None => 0,
        };
        self.active_match_index = Some(next_ix);
        let line = self.search_matches[next_ix].line_number;
        self.jump_to_line(line, cx);
    }

    fn undo(&mut self, _: &Undo, _window: &mut Window, cx: &mut Context<Self>) {
        if self.document.read(cx).piece_tree().write().undo() {
            self.status_message = Some("Undid last edit".into());
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    fn redo(&mut self, _: &Redo, _window: &mut Window, cx: &mut Context<Self>) {
        if self.document.read(cx).piece_tree().write().redo() {
            self.status_message = Some("Redid edit".into());
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    fn save_document(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let doc = self.document.clone();
        let abs_path = doc.read(cx).abs_path().to_path_buf();
        let tree = Arc::clone(doc.read(cx).piece_tree());
        self.status_message = Some("Saving via streaming atomic write...".into());
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_spawn({
                let abs_path = abs_path.clone();
                let tree = Arc::clone(&tree);
                async move { tree.read().save_atomic(&abs_path) }
            })
            .await?;

            doc.update(cx, |doc, cx| doc.reload_after_save(cx))?;
            if this
                .update(cx, |this, cx| {
                    this.status_message = Some("Saved cleanly".into());
                    cx.emit(ItemEvent::UpdateTab);
                    cx.notify();
                })
                .is_err()
            {
                return Ok(());
            }
            Ok(())
        })
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
        let shift = event.keystroke.modifiers.shift;

        if ctrl {
            match key {
                "f" => {
                    self.toggle_find(&ToggleFind, window, cx);
                    cx.stop_propagation();
                    return;
                }
                "g" => {
                    self.toggle_goto_line(&ToggleGoToLine, window, cx);
                    cx.stop_propagation();
                    return;
                }
                "s" => {
                    self.save_document(cx).detach_and_log_err(cx);
                    cx.stop_propagation();
                    return;
                }
                "z" if shift => {
                    self.redo(&Redo, window, cx);
                    cx.stop_propagation();
                    return;
                }
                "z" => {
                    self.undo(&Undo, window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        if key == "escape" && self.overlay != ActiveOverlay::None {
            self.overlay = ActiveOverlay::None;
            self.editing_byte_range = None;
            self.focus_handle.focus(window, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }

        if key == "enter" {
            match self.overlay {
                ActiveOverlay::Find => {
                    let current_query = self.find_editor.read(cx).text(cx);
                    if !self.search_in_progress
                        && !self.search_matches.is_empty()
                        && current_query == self.last_search_query
                    {
                        self.step_match(!shift, cx);
                    } else {
                        self.run_streaming_search(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                ActiveOverlay::GoToLine => {
                    let raw = self.goto_editor.read(cx).text(cx);
                    if let Ok(one_based) = raw.trim().replace([',', '_'], "").parse::<u64>() {
                        self.jump_to_line(one_based.saturating_sub(1), cx);
                        self.overlay = ActiveOverlay::None;
                        self.focus_handle.focus(window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                ActiveOverlay::EditLine(_) => {
                    self.commit_line_edit(window, cx);
                    cx.stop_propagation();
                    return;
                }
                ActiveOverlay::None => {
                    if let Some(line) = self.selected_line {
                        self.start_editing_line(line, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                }
            }
        }

        if self.overlay != ActiveOverlay::None {
            return;
        }

        match key {
            "f3" => {
                self.step_match(!shift, cx);
                cx.stop_propagation();
            }
            "down" | "j" => {
                let next = self
                    .selected_line
                    .unwrap_or(self.top_line)
                    .saturating_add(1)
                    .min(self.max_top_line(cx));
                self.selected_line = Some(next);
                if next >= self.top_line + self.visible_rows as u64 {
                    self.top_line = next.saturating_sub(self.visible_rows.saturating_sub(1) as u64);
                }
                cx.notify();
                cx.stop_propagation();
            }
            "up" | "k" => {
                let prev = self
                    .selected_line
                    .unwrap_or(self.top_line)
                    .saturating_sub(1);
                self.selected_line = Some(prev);
                if prev < self.top_line {
                    self.top_line = prev;
                }
                cx.notify();
                cx.stop_propagation();
            }
            "pagedown" => {
                let step = self.visible_rows.saturating_sub(2).max(1) as u64;
                self.scroll_to_line(self.top_line.saturating_add(step), cx);
                self.selected_line = Some(self.top_line);
                cx.stop_propagation();
            }
            "pageup" => {
                let step = self.visible_rows.saturating_sub(2).max(1) as u64;
                self.scroll_to_line(self.top_line.saturating_sub(step), cx);
                self.selected_line = Some(self.top_line);
                cx.stop_propagation();
            }
            "home" => {
                self.jump_to_line(0, cx);
                cx.stop_propagation();
            }
            "end" => {
                let last = self.max_top_line(cx);
                self.jump_to_line(last, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta_lines: i64 = match event.delta {
            ScrollDelta::Lines(point) => -(point.y * 3.0).round() as i64,
            ScrollDelta::Pixels(point) => -(f32::from(point.y) / 18.0).round() as i64,
        };
        if delta_lines == 0 {
            return;
        }
        let next_top = if delta_lines > 0 {
            self.top_line
                .saturating_add(delta_lines as u64)
                .min(self.max_top_line(cx))
        } else {
            self.top_line.saturating_sub(delta_lines.unsigned_abs())
        };
        if next_top != self.top_line {
            self.top_line = next_top;
            cx.notify();
        }
    }

    fn render_highlighted_text(
        &self,
        line: &str,
        syntax_kind: FileSyntaxKind,
        font: &gpui::Font,
        cx: &App,
    ) -> StyledText {
        let theme = cx.theme();
        let colors = theme.colors();
        let syntax = theme.syntax();
        let default_color = colors.editor_foreground;
        let syn_color = |name: &str| {
            syntax
                .style_for_name(name)
                .and_then(|style| style.color)
                .unwrap_or(default_color)
        };

        let rainbow_palette = [
            colors.text,
            syn_color("string"),
            syn_color("number"),
            syn_color("function"),
            syn_color("type"),
            syn_color("keyword"),
            syn_color("property"),
            syn_color("constant"),
        ];

        let spans = highlight_line(syntax_kind, line);
        let mut runs = Vec::with_capacity(spans.len());
        let mut cursor = 0usize;

        for (range, style) in spans {
            if range.start > cursor {
                runs.push(TextRun {
                    len: range.start - cursor,
                    font: font.clone(),
                    color: default_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
            let color = match style {
                TokenStyle::Default => default_color,
                TokenStyle::Muted => colors.text_muted,
                TokenStyle::Keyword => syn_color("keyword"),
                TokenStyle::String => syn_color("string"),
                TokenStyle::Number => syn_color("number"),
                TokenStyle::Comment => syn_color("comment"),
                TokenStyle::Punctuation => colors.text_muted,
                TokenStyle::Error => theme.status().error,
                TokenStyle::Warning => theme.status().warning,
                TokenStyle::Info => theme.status().info,
                TokenStyle::Rainbow(col) => rainbow_palette[col % rainbow_palette.len()],
            };
            let len = range.end.saturating_sub(range.start);
            if len > 0 {
                runs.push(TextRun {
                    len,
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
            cursor = range.end;
        }
        if cursor < line.len() {
            runs.push(TextRun {
                len: line.len() - cursor,
                font: font.clone(),
                color: default_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }

        StyledText::new(SharedString::from(line.to_string())).with_runs(runs)
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let doc = self.document.read(cx);
        let tree = doc.piece_tree().read();
        let file_bytes = tree.byte_len();
        let line_count = tree.line_count();
        let is_indexed = tree.is_indexed();
        let is_dirty = tree.is_dirty();
        let cache_stats = tree.original_file().cache_stats();
        let (indexed_bytes, total_bytes) = {
            let idx = tree.line_index().read();
            (idx.indexed_bytes(), idx.total_bytes())
        };
        let syntax_kind = doc.syntax_kind();
        let can_undo = tree.can_undo();
        let can_redo = tree.can_redo();
        drop(tree);

        let index_badge = if is_indexed {
            format!("{} lines", format_count(line_count))
        } else {
            let pct = if total_bytes > 0 {
                (indexed_bytes as f64 / total_bytes as f64 * 100.0).min(99.9)
            } else {
                100.0
            };
            format!(
                "Indexing {:.0}% (~{} lines)",
                pct,
                format_count(line_count)
            )
        };

        let cache_badge = format!(
            "RAM Cache: {} / {}",
            format_bytes(cache_stats.cached_bytes),
            format_bytes(cache_stats.max_bytes)
        );

        let border = cx.theme().colors().border_variant;
        let bg = cx.theme().colors().toolbar_background;

        h_flex()
            .w_full()
            .px_3()
            .py_1p5()
            .gap_2()
            .justify_between()
            .bg(bg)
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(format!("LARGE FILE • {}", format_bytes(file_bytes)))
                            .size(LabelSize::XSmall)
                            .color(Color::Accent),
                    )
                    .child(
                        Label::new(syntax_kind.label())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(index_badge)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(cache_badge)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when(is_dirty, |this| {
                        this.child(
                            Label::new("• Modified")
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .when(syntax_kind.is_tabular(), |this| {
                        this.child(
                            ui::Button::new(
                                "toggle-table-view",
                                if self.table_mode { "Text View" } else { "Table View" },
                            )
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_table_view(&ToggleTableView, window, cx);
                            })),
                        )
                    })
                    .child(
                        ui::Button::new("lf-find", "Find (Ctrl+F)")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_find(&ToggleFind, window, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("lf-goto", "Go to Line (Ctrl+G)")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_goto_line(&ToggleGoToLine, window, cx);
                            })),
                    )
                    .when_some(self.selected_line, |this, line| {
                        this.child(
                            ui::Button::new("lf-edit-line", "Edit Line")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_editing_line(line, window, cx);
                                })),
                        )
                    })
                    .child(
                        ui::Button::new("lf-undo", "Undo")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .disabled(!can_undo)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.undo(&Undo, window, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("lf-redo", "Redo")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .disabled(!can_redo)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.redo(&Redo, window, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("lf-save", "Save (Ctrl+S)")
                            .style(if is_dirty {
                                ButtonStyle::Filled
                            } else {
                                ButtonStyle::Subtle
                            })
                            .label_size(LabelSize::XSmall)
                            .disabled(!is_dirty)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_document(cx).detach_and_log_err(cx);
                            })),
                    ),
            )
    }

    fn render_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let border = cx.theme().colors().border_variant;
        let bg = cx.theme().colors().surface_background;

        match self.overlay {
            ActiveOverlay::None => None,
            ActiveOverlay::Find => {
                let match_info = if self.search_in_progress {
                    let scanned = self.search_scanned_bytes.load(Ordering::Relaxed);
                    format!("Scanning {}...", format_bytes(scanned))
                } else if let Some(ix) = self.active_match_index {
                    format!("{} / {}", ix + 1, self.search_matches.len())
                } else {
                    format!("{} matches", self.search_matches.len())
                };

                Some(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .bg(bg)
                        .border_b_1()
                        .border_color(border)
                        .child(Label::new("Find:").size(LabelSize::Small).color(Color::Muted))
                        .child(div().flex_1().max_w(px(420.0)).child(self.find_editor.clone()))
                        .child(
                            ui::Button::new("lf-run-search", "Search")
                                .style(ButtonStyle::Filled)
                                .label_size(LabelSize::XSmall)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_streaming_search(cx);
                                })),
                        )
                        .child(
                            ui::Button::new("lf-prev-match", "Prev")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .disabled(self.search_matches.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.step_match(false, cx);
                                })),
                        )
                        .child(
                            ui::Button::new("lf-next-match", "Next")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .disabled(self.search_matches.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.step_match(true, cx);
                                })),
                        )
                        .child(Label::new(match_info).size(LabelSize::XSmall).color(Color::Muted))
                        .child(
                            ui::Button::new("lf-close-find", "Close")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.overlay = ActiveOverlay::None;
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                )
            }
            ActiveOverlay::GoToLine => Some(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .bg(bg)
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Label::new("Go to line:")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().w(px(220.0)).child(self.goto_editor.clone()))
                    .child(
                        ui::Button::new("lf-do-goto", "Jump")
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let raw = this.goto_editor.read(cx).text(cx);
                                if let Ok(one_based) =
                                    raw.trim().replace([',', '_'], "").parse::<u64>()
                                {
                                    this.jump_to_line(one_based.saturating_sub(1), cx);
                                    this.overlay = ActiveOverlay::None;
                                    this.focus_handle.focus(window, cx);
                                }
                            })),
                    )
                    .into_any_element(),
            ),
            ActiveOverlay::EditLine(line_number) => Some(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .bg(bg)
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Label::new(format!("Editing line {}:", line_number + 1))
                            .size(LabelSize::Small)
                            .color(Color::Accent),
                    )
                    .child(div().flex_1().child(self.line_editor.clone()))
                    .child(
                        ui::Button::new("lf-commit-edit", "Apply (Enter)")
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_line_edit(window, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("lf-cancel-edit", "Cancel")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.overlay = ActiveOverlay::None;
                                this.editing_byte_range = None;
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            ),
        }
    }

    fn render_table_rows(
        &self,
        lines: &[LineSlice],
        delimiter: u8,
        font: &gpui::Font,
        font_size: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (border, header_bg, selected_bg, text_muted, line_num_color, rainbow) = {
            let theme = cx.theme();
            let colors = theme.colors();
            let syntax = theme.syntax();
            let fallback = colors.editor_foreground;
            let syn_color = |name: &str| {
                syntax
                    .style_for_name(name)
                    .and_then(|style| style.color)
                    .unwrap_or(fallback)
            };
            (
                colors.border_variant,
                colors.surface_background,
                colors.editor_active_line_background,
                colors.text_muted,
                colors.editor_line_number,
                [
                    colors.text,
                    syn_color("string"),
                    syn_color("number"),
                    syn_color("function"),
                    syn_color("type"),
                    syn_color("keyword"),
                    syn_color("property"),
                    syn_color("constant"),
                ],
            )
        };

        let headers = self.csv_headers.clone().unwrap_or_default();
        let col_count = headers
            .len()
            .max(
                lines
                    .first()
                    .map(|l| parse_csv_row(&l.text, delimiter).len())
                    .unwrap_or(1),
            )
            .min(32);

        let mut container = v_flex().w_full().font(font.clone()).text_size(font_size);

        if !headers.is_empty() {
            let mut header_row = h_flex()
                .w_full()
                .bg(header_bg)
                .border_b_1()
                .border_color(border)
                .py_1()
                .child(
                    div()
                        .w(px(88.0))
                        .px_2()
                        .text_color(text_muted)
                        .child("#"),
                );
            for col_ix in 0..col_count {
                let title = headers.get(col_ix).cloned().unwrap_or_else(|| format!("col_{col_ix}"));
                header_row = header_row.child(
                    div()
                        .w(px(180.0))
                        .px_2()
                        .border_l_1()
                        .border_color(border)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(rainbow[col_ix % rainbow.len()])
                        .child(title),
                );
            }
            container = container.child(header_row);
        }

        for slice in lines {
            let line_num = slice.line_number;
            let is_selected = self.selected_line == Some(line_num);
            let cells = parse_csv_row(&slice.text, delimiter);
            let mut row = h_flex()
                .id(("lf-table-row", line_num))
                .w_full()
                .border_b_1()
                .border_color(border)
                .py_0p5()
                .when(is_selected, |this| this.bg(selected_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.selected_line = Some(line_num);
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .w(px(88.0))
                        .px_2()
                        .text_color(line_num_color)
                        .child(format!("{}", line_num + 1)),
                );
            for col_ix in 0..col_count {
                let value = cells.get(col_ix).cloned().unwrap_or_default();
                row = row.child(
                    div()
                        .w(px(180.0))
                        .px_2()
                        .border_l_1()
                        .border_color(border)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(rainbow[col_ix % rainbow.len()])
                        .child(value),
                );
            }
            container = container.child(row);
        }

        container
    }
}

impl Focusable for LargeFileView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for LargeFileView {}

impl Render for LargeFileView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_settings = ThemeSettings::get_global(cx);
        let font = theme_settings.buffer_font.clone();
        let font_size = theme_settings.buffer_font_size(cx);
        let (
            editor_bg,
            active_line_bg,
            line_number_color,
            active_line_number_color,
            scrollbar_track_bg,
            scrollbar_thumb_bg,
            border_variant,
            status_bar_bg,
        ) = {
            let colors = cx.theme().colors();
            (
                colors.editor_background,
                colors.editor_active_line_background,
                colors.editor_line_number,
                colors.editor_active_line_number,
                colors.scrollbar_track_background,
                colors.scrollbar_thumb_background,
                colors.border_variant,
                colors.status_bar_background,
            )
        };

        let syntax_kind = self.document.read(cx).syntax_kind();
        let total_lines = self.total_lines(cx);
        let visible_lines = self
            .document
            .read(cx)
            .piece_tree()
            .read()
            .read_lines(self.top_line, self.visible_rows)
            .unwrap_or_default();

        let gutter_digits = (total_lines.max(1).ilog10() as usize + 1).max(4);
        let gutter_width = px((gutter_digits as f32 * 9.0) + 24.0);

        let body: AnyElement = if self.table_mode
            && let Some(delimiter) = syntax_kind.delimiter()
        {
            self.render_table_rows(&visible_lines, delimiter, &font, font_size, cx)
                .into_any_element()
        } else {
            let mut rows_el = v_flex()
                .w_full()
                .font(font.clone())
                .text_size(font_size);

            for slice in &visible_lines {
                let line_num = slice.line_number;
                let is_selected = self.selected_line == Some(line_num);
                let styled = self.render_highlighted_text(&slice.text, syntax_kind, &font, cx);

                rows_el = rows_el.child(
                    h_flex()
                        .id(("lf-row", line_num))
                        .w_full()
                        .h(px(21.0))
                        .items_center()
                        .when(is_selected, |this| this.bg(active_line_bg))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                                this.selected_line = Some(line_num);
                                if event.click_count >= 2 {
                                    this.start_editing_line(line_num, window, cx);
                                } else {
                                    this.focus_handle.focus(window, cx);
                                    cx.notify();
                                }
                            }),
                        )
                        .child(
                            div()
                                .w(gutter_width)
                                .flex_shrink_0()
                                .pr_3()
                                .text_right()
                                .text_color(if is_selected {
                                    active_line_number_color
                                } else {
                                    line_number_color
                                })
                                .child(format!("{}", line_num + 1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(styled),
                        )
                        .when(slice.truncated, |this| {
                            this.child(
                                Label::new(" [truncated >8 KiB]")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Warning),
                            )
                        }),
                );
            }
            rows_el.into_any_element()
        };

        // Proportional jumpable scrollbar indicator on the right edge
        let scroll_fraction = if total_lines > 1 {
            (self.top_line as f32 / (total_lines - 1) as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let footer_text = self
            .status_message
            .clone()
            .unwrap_or_else(|| {
                SharedString::from(format!(
                    "Line {} / {}  •  Double-click or Enter to edit line  •  Ctrl+F streaming search  •  Ctrl+G jump",
                    self.selected_line.unwrap_or(self.top_line) + 1,
                    format_count(total_lines)
                ))
            });

        v_flex()
            .id("large-file-view")
            .key_context("LargeFileView")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(editor_bg)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_scroll(cx.listener(Self::handle_scroll_wheel))
            .on_action(cx.listener(Self::toggle_find))
            .on_action(cx.listener(Self::toggle_goto_line))
            .on_action(cx.listener(Self::toggle_table_view))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(|this, _: &Save, _, cx| {
                this.save_document(cx).detach_and_log_err(cx);
            }))
            .child(self.render_toolbar(cx))
            .children(self.render_overlay(cx))
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .child(div().flex_1().size_full().overflow_hidden().child(body))
                    .child(
                        v_flex()
                            .w(px(14.0))
                            .h_full()
                            .bg(scrollbar_track_bg)
                            .border_l_1()
                            .border_color(border_variant)
                            .justify_between()
                            .child(
                                div()
                                    .w_full()
                                    .h(px(36.0))
                                    .mt(px(scroll_fraction * 420.0))
                                    .rounded_sm()
                                    .bg(scrollbar_thumb_bg),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1()
                    .bg(status_bar_bg)
                    .border_t_1()
                    .border_color(border_variant)
                    .child(Label::new(footer_text).size(LabelSize::XSmall).color(Color::Muted)),
            )
    }
}

impl Item for LargeFileView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.document
            .read(cx)
            .abs_path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned().into())
            .unwrap_or_else(|| "Large File".into())
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let title = self.tab_content_text(params.detail.unwrap_or_default(), cx);
        Label::new(title)
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        let path = self.document.read(cx).abs_path();
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(path, cx))
            .flatten()
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::File).size(IconSize::Small)))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(self.document.read(cx).abs_path().display().to_string().into())
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event);
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.document.entity_id(), self.document.read(cx));
    }

    fn buffer_kind(&self, _cx: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.document.read(cx).piece_tree().read().is_dirty()
    }

    fn can_save(&self, _cx: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        _project: Entity<Project>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.save_document(cx)
    }

    fn reload(
        &mut self,
        _project: Entity<Project>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let result = self.document.update(cx, |doc, cx| doc.reload_after_save(cx));
        cx.notify();
        Task::ready(result)
    }
}

impl ProjectItem for LargeFileView {
    type Item = LargeFileDocument;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, window, cx)
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}
