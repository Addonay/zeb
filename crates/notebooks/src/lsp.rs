use anyhow::Result;
use gpui::{App, AppContext as _, Context, Entity, Task, Window};
use language::lsp::CompletionContext;
use language::{Buffer, CharScopeContext, CodeLabel, DiskState, Language, Point, ToPoint as _};
use parking_lot::RwLock;
use project::lsp_store::OpenLspBufferHandle;
use project::{
    Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource, File, Project,
    ProjectPath,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use util::rel_path::RelPath;
use workspace::editor::{CompletionProvider, Editor};

struct SyncedCellLayout {
    last_combined_source: String,
    cell_start_rows: HashMap<String, u32>,
    cell_buffers: Vec<(String, Entity<Buffer>)>,
    runtime_variables: Vec<(String, String)>,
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
                runtime_variables: Vec::new(),
            }),
        }))
    }

    pub fn set_language(&self, python_language: Arc<Language>, cx: &mut App) {
        self.lsp_buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(python_language), cx);
        });
    }

    pub fn update_runtime_variables(&self, variables: Vec<(String, String)>) {
        self.layout.write().runtime_variables = variables;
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

    pub fn combined_source_and_runtime_vars(&self) -> (String, Vec<(String, String)>) {
        let layout = self.layout.read();
        (
            layout.last_combined_source.clone(),
            layout.runtime_variables.clone(),
        )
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

/// Extracts Python functions, classes, imports, and top-level variable definitions across all cells
/// so cross-cell autocomplete works immediately even before `ty` finishes indexing or if LSP is offline.
fn extract_cross_cell_python_symbols(
    combined_source: &str,
    runtime_variables: &[(String, String)],
    replace_range: Range<text::Anchor>,
) -> Vec<Completion> {
    let mut seen = HashSet::new();
    let mut symbols: Vec<(String, String)> = Vec::new();

    for (name, type_name) in runtime_variables {
        if is_valid_py_ident(name) && seen.insert(name.clone()) {
            symbols.push((name.clone(), type_name.clone()));
        }
    }

    for raw_line in combined_source.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(rest) = line
            .strip_prefix("def ")
            .or_else(|| line.strip_prefix("async def "))
            && let Some(paren_ix) = rest.find('(')
        {
            let name = rest[..paren_ix].trim();
            if is_valid_py_ident(name) && seen.insert(name.to_string()) {
                let sig = rest.trim_end_matches(':').trim();
                symbols.push((name.to_string(), format!("def {sig}")));
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("class ") {
            let name = rest
                .split(|c: char| c == '(' || c == ':' || c.is_whitespace())
                .next()
                .unwrap_or("");
            if is_valid_py_ident(name) && seen.insert(name.to_string()) {
                symbols.push((name.to_string(), format!("class {name}")));
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("import ") {
            for part in rest.split(',') {
                let part = part.trim();
                let alias = if let Some((_, rhs)) = part.split_once(" as ") {
                    rhs.trim()
                } else {
                    part.split('.').next().unwrap_or("")
                };
                if is_valid_py_ident(alias) && seen.insert(alias.to_string()) {
                    symbols.push((alias.to_string(), format!("module {part}")));
                }
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("from ")
            && let Some((module, imported)) = rest.split_once(" import ")
        {
            for part in imported.trim_matches(|c| c == '(' || c == ')').split(',') {
                let part = part.trim();
                let name = if let Some((_, rhs)) = part.split_once(" as ") {
                    rhs.trim()
                } else {
                    part
                };
                if is_valid_py_ident(name) && seen.insert(name.to_string()) {
                    symbols.push((name.to_string(), format!("from {}", module.trim())));
                }
            }
            continue;
        }

        // Top-level or loop assignments (skip indented control-flow lines with ==, !=, <=, >=)
        if !raw_line.starts_with(' ') && !raw_line.starts_with('\t') {
            if let Some(lhs) = line.split_once('=').and_then(|(l, r)| {
                if r.starts_with('=') || l.ends_with(['!', '<', '>', '+', '-', '*', '/']) {
                    None
                } else {
                    Some(l)
                }
            }) {
                for target in lhs.split(',') {
                    let clean = target.split(':').next().unwrap_or("").trim();
                    if is_valid_py_ident(clean) && !clean.starts_with('_') && seen.insert(clean.to_string()) {
                        symbols.push((clean.to_string(), "variable".to_string()));
                    }
                }
            }
        }
    }

    symbols
        .into_iter()
        .map(|(name, detail)| {
            let filter_len = name.len();
            let text = format!("{name}  {detail}");
            Completion {
                replace_range: replace_range.clone(),
                new_text: name,
                label: CodeLabel::new(text, 0..filter_len, Vec::new()),
                documentation: None,
                source: CompletionSource::Custom,
                icon_path: None,
                icon_color: None,
                match_start: None,
                snippet_deduplication_key: None,
                insert_text_mode: None,
                confirm: None,
                group: None,
            }
        })
        .collect()
}

fn is_valid_py_ident(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn word_replace_range_at(
    snapshot: &language::BufferSnapshot,
    position: text::Anchor,
) -> Range<text::Anchor> {
    let point = position.to_point(snapshot);
    let line_start = Point::new(point.row, 0);
    let prefix: String = snapshot.text_for_range(line_start..point).collect();
    let word_bytes = prefix
        .bytes()
        .rev()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count() as u32;
    let start_col = point.column.saturating_sub(word_bytes);
    snapshot.anchor_before(Point::new(point.row, start_col))..snapshot.anchor_after(point)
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
        let fallback_replace_range = word_replace_range_at(&cell_snapshot, buffer_position);

        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_row = (cell_start_row + cell_point.row).min(lsp_snapshot.max_point().row);
        let lsp_col = cell_point.column.min(lsp_snapshot.line_len(lsp_row));
        let lsp_anchor = lsp_snapshot.anchor_after(Point::new(lsp_row, lsp_col));

        let (combined_source, runtime_vars) = self.session.combined_source_and_runtime_vars();
        let lsp_task = self.session.project().update(cx, |project, cx| {
            project.completions(&lsp_buffer, lsp_anchor, trigger, cx)
        });

        cx.background_spawn(async move {
            let mut responses = lsp_task.await.unwrap_or_default();
            let mut lsp_labels = HashSet::new();

            for response in &mut responses {
                for completion in &mut response.completions {
                    lsp_labels.insert(completion.new_text.clone());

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

            // Merge instant cross-cell Python definitions & live kernel variables (deduped against LSP).
            let cross_cell_completions: Vec<Completion> =
                extract_cross_cell_python_symbols(
                    &combined_source,
                    &runtime_vars,
                    fallback_replace_range,
                )
                .into_iter()
                .filter(|comp| !lsp_labels.contains(&comp.new_text))
                .collect();

            if !cross_cell_completions.is_empty() {
                responses.push(CompletionResponse {
                    completions: cross_cell_completions,
                    display_options: CompletionDisplayOptions::default(),
                    is_incomplete: false,
                });
            }

            Ok(responses)
        })
    }

    fn resolve_completions(
        &self,
        cell_buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<Result<bool>> {
        // Only LSP completions should resolve against `lsp_buffer`. Non-LSP entries (like BufferWord)
        // hold anchors belonging to `cell_buffer`, so passing `lsp_buffer` for them would panic!
        let (lsp_indices, cell_indices): (Vec<usize>, Vec<usize>) = {
            let borrowed = completions.borrow();
            let mut lsp_ixs = Vec::new();
            let mut cell_ixs = Vec::new();
            for ix in completion_indices {
                if let Some(comp) = borrowed.get(ix) {
                    if matches!(comp.source, CompletionSource::Lsp { .. }) {
                        lsp_ixs.push(ix);
                    } else if !matches!(comp.source, CompletionSource::Custom) {
                        cell_ixs.push(ix);
                    }
                }
            }
            (lsp_ixs, cell_ixs)
        };

        if lsp_indices.is_empty() && cell_indices.is_empty() {
            return Task::ready(Ok(false));
        }

        let lsp_task = if !lsp_indices.is_empty() {
            let lsp_buffer = self.session.lsp_buffer().clone();
            let completions_clone = completions.clone();
            Some(self.session.project().update(cx, |project, cx| {
                project.lsp_store().update(cx, |lsp_store, cx| {
                    lsp_store.resolve_completions(lsp_buffer, lsp_indices, completions_clone, cx)
                })
            }))
        } else {
            None
        };

        let cell_task = if !cell_indices.is_empty() {
            Some(self.session.project().update(cx, |project, cx| {
                project.lsp_store().update(cx, |lsp_store, cx| {
                    lsp_store.resolve_completions(cell_buffer, cell_indices, completions, cx)
                })
            }))
        } else {
            None
        };

        cx.spawn(async move |_, _| {
            let mut did_resolve = false;
            if let Some(task) = lsp_task {
                did_resolve |= task.await.unwrap_or(false);
            }
            if let Some(task) = cell_task {
                did_resolve |= task.await.unwrap_or(false);
            }
            Ok(did_resolve)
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
