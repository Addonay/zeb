use anyhow::Result;
use gpui::{App, AppContext as _, Context, Entity, Task, Window};
use language::lsp::CompletionContext;
use language::{Buffer, CharScopeContext, DiskState, Language, Point, ToPoint as _};
use parking_lot::RwLock;
use project::lsp_store::OpenLspBufferHandle;
use project::{Completion, CompletionResponse, CompletionSource, File, Project, ProjectPath};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use util::rel_path::RelPath;
use workspace::editor::{CompletionProvider, Editor};

struct SyncedCellLayout {
    last_combined_source: String,
    cell_start_rows: HashMap<String, u32>,
    cell_buffers: Vec<(String, Entity<Buffer>)>,
}

/// Maintains one virtual in-memory `.py` `Buffer` inside the notebook's `Worktree` containing all
/// code cells concatenated in notebook order, registered with `ty` and `ruff` via `Project`.
/// No shadow file is written to disk.
pub struct NotebookLspSession {
    project: Entity<Project>,
    lsp_buffer: Entity<Buffer>,
    _lsp_handle: OpenLspBufferHandle,
    layout: RwLock<SyncedCellLayout>,
}

impl NotebookLspSession {
    pub fn new(
        project: Entity<Project>,
        notebook_project_path: &ProjectPath,
        python_language: Option<Arc<Language>>,
        initial_cells: Vec<(String, Entity<Buffer>)>,
        cx: &mut App,
    ) -> Option<Arc<Self>> {
        let worktree = project
            .read(cx)
            .worktree_for_id(notebook_project_path.worktree_id, cx)?;

        let virtual_path_str = format!("{}.py", notebook_project_path.path.as_unix_str());
        let virtual_rel_path: Arc<RelPath> = RelPath::from_unix_str(&virtual_path_str).ok()?.into();
        let virtual_file = Arc::new(File {
            worktree,
            path: virtual_rel_path,
            disk_state: DiskState::New,
            entry_id: None,
            is_local: true,
            is_private: false,
        });

        let (combined_source, cell_start_rows) = build_combined_python(&initial_cells, cx);

        let lsp_buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(combined_source.clone(), cx);
            buffer.file_updated(virtual_file, cx);
            if let Some(lang) = python_language {
                buffer.set_language(Some(lang), cx);
            }
            buffer
        });

        let lsp_handle = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&lsp_buffer, cx)
        });

        Some(Arc::new(Self {
            project,
            lsp_buffer,
            _lsp_handle: lsp_handle,
            layout: RwLock::new(SyncedCellLayout {
                last_combined_source: combined_source,
                cell_start_rows,
                cell_buffers: initial_cells,
            }),
        }))
    }

    pub fn set_language(&self, python_language: Arc<Language>, cx: &mut App) {
        self.lsp_buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(python_language), cx);
        });
    }

    pub fn update_cell_list(&self, cells: Vec<(String, Entity<Buffer>)>, cx: &mut App) {
        {
            let mut layout = self.layout.write();
            layout.cell_buffers = cells;
        }
        self.sync_now(cx);
    }

    pub fn sync_now(&self, cx: &mut App) {
        let cells_snapshot: Vec<(String, Entity<Buffer>)> = {
            let layout = self.layout.read();
            layout.cell_buffers.clone()
        };

        let (new_source, new_offsets) = build_combined_python(&cells_snapshot, cx);
        let needs_edit = {
            let mut layout = self.layout.write();
            layout.cell_start_rows = new_offsets;
            if layout.last_combined_source == new_source {
                false
            } else {
                layout.last_combined_source = new_source.clone();
                true
            }
        };

        if needs_edit {
            self.lsp_buffer.update(cx, |buffer, cx| {
                let old_len = buffer.len();
                buffer.edit([(0..old_len, new_source)], None, cx);
            });
        }
    }

    pub fn cell_start_row(&self, cell_id: &str) -> Option<u32> {
        self.layout.read().cell_start_rows.get(cell_id).copied()
    }

    pub fn lsp_buffer(&self) -> &Entity<Buffer> {
        &self.lsp_buffer
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }
}

fn build_combined_python(
    cells: &[(String, Entity<Buffer>)],
    cx: &App,
) -> (String, HashMap<String, u32>) {
    let mut combined = String::new();
    let mut offsets = HashMap::with_capacity(cells.len());
    let mut current_row: u32 = 0;

    for (cell_id, buffer) in cells {
        combined.push_str("# %% cell:");
        combined.push_str(cell_id);
        combined.push('\n');
        current_row += 1;

        offsets.insert(cell_id.clone(), current_row);

        let text = buffer.read(cx).text();
        let line_breaks = text.bytes().filter(|&b| b == b'\n').count() as u32;
        combined.push_str(&text);
        combined.push_str("\n\n");
        current_row += line_breaks + 2;
    }

    (combined, offsets)
}

pub struct NotebookCompletionProvider {
    cell_id: String,
    session: Arc<NotebookLspSession>,
}

impl NotebookCompletionProvider {
    pub fn new(cell_id: String, session: Arc<NotebookLspSession>) -> Self {
        Self { cell_id, session }
    }
}

fn translate_lsp_anchor_to_cell(
    anchor: text::Anchor,
    lsp_snapshot: &language::BufferSnapshot,
    cell_snapshot: &language::BufferSnapshot,
    cell_start_row: u32,
    bias_end: bool,
) -> text::Anchor {
    let lsp_point = anchor.to_point(lsp_snapshot);
    let max_cell_point = cell_snapshot.max_point();
    let rel_row = lsp_point
        .row
        .saturating_sub(cell_start_row)
        .min(max_cell_point.row);
    let line_len = cell_snapshot.line_len(rel_row);
    let col = lsp_point.column.min(line_len);
    let cell_point = Point::new(rel_row, col);
    if bias_end {
        cell_snapshot.anchor_after(cell_point)
    } else {
        cell_snapshot.anchor_before(cell_point)
    }
}

impl CompletionProvider for NotebookCompletionProvider {
    fn completions(
        &self,
        cell_buffer: &Entity<Buffer>,
        buffer_position: text::Anchor,
        trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        self.session.sync_now(cx);

        let Some(cell_start_row) = self.session.cell_start_row(&self.cell_id) else {
            return Task::ready(Ok(Vec::new()));
        };

        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let cell_point = buffer_position.to_point(&cell_snapshot);

        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_row = (cell_start_row + cell_point.row).min(lsp_snapshot.max_point().row);
        let lsp_col = cell_point.column.min(lsp_snapshot.line_len(lsp_row));
        let lsp_anchor = lsp_snapshot.anchor_after(Point::new(lsp_row, lsp_col));

        let lsp_task = self.session.project().update(cx, |project, cx| {
            project.completions(&lsp_buffer, lsp_anchor, trigger, cx)
        });

        cx.background_spawn(async move {
            let mut responses = lsp_task.await?;
            for response in &mut responses {
                for completion in &mut response.completions {
                    let start = translate_lsp_anchor_to_cell(
                        completion.replace_range.start,
                        &lsp_snapshot,
                        &cell_snapshot,
                        cell_start_row,
                        false,
                    );
                    let end = translate_lsp_anchor_to_cell(
                        completion.replace_range.end,
                        &lsp_snapshot,
                        &cell_snapshot,
                        cell_start_row,
                        true,
                    );
                    completion.replace_range = start..end;

                    if let Some(match_start) = completion.match_start {
                        completion.match_start = Some(translate_lsp_anchor_to_cell(
                            match_start,
                            &lsp_snapshot,
                            &cell_snapshot,
                            cell_start_row,
                            false,
                        ));
                    }

                    if let CompletionSource::Lsp { insert_range, .. } = &mut completion.source
                        && let Some(range) = insert_range.as_mut()
                    {
                        let r_start = translate_lsp_anchor_to_cell(
                            range.start,
                            &lsp_snapshot,
                            &cell_snapshot,
                            cell_start_row,
                            false,
                        );
                        let r_end = translate_lsp_anchor_to_cell(
                            range.end,
                            &lsp_snapshot,
                            &cell_snapshot,
                            cell_start_row,
                            true,
                        );
                        *range = r_start..r_end;
                    }
                }
            }
            Ok(responses)
        })
    }

    fn resolve_completions(
        &self,
        _buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<Result<bool>> {
        let lsp_buffer = self.session.lsp_buffer().clone();
        self.session.project().update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.resolve_completions(lsp_buffer, completion_indices, completions, cx)
            })
        })
    }

    fn apply_additional_edits_for_completion(
        &self,
        _buffer: Entity<Buffer>,
        _completions: Rc<RefCell<Box<[Completion]>>>,
        _completion_index: usize,
        _push_to_history: bool,
        _all_commit_ranges: Vec<Range<language::Anchor>>,
        _cx: &mut Context<Editor>,
    ) -> Task<Result<Option<language::Transaction>>> {
        Task::ready(Ok(None))
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: language::Anchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        let mut chars = text.chars();
        let Some(ch) = chars.next() else {
            return false;
        };
        if chars.next().is_some() {
            return false;
        }

        if ch == '.' {
            return true;
        }

        let buf = buffer.read(cx);
        let snapshot = buf.snapshot();
        let classifier = snapshot
            .char_classifier_at(position)
            .scope_context(Some(CharScopeContext::Completion));
        if trigger_in_words && classifier.is_word(ch) {
            return true;
        }

        self.session
            .lsp_buffer()
            .read(cx)
            .completion_triggers()
            .contains(text)
    }

    fn show_snippets(&self) -> bool {
        true
    }
}
