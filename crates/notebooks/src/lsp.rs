use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use futures::FutureExt as _;
use futures::future::Shared;
use gpui::{App, AppContext as _, Context, Entity, Task, Window};
use language::lsp::{CompletionContext, LanguageServerId};
use language::{
    Buffer, BufferRow, CharScopeContext, CodeLabel, DiagnosticEntry, DiagnosticSet, DiskState,
    Language, Point, PointUtf16, ToPoint as _, ToPointUtf16 as _,
};
use parking_lot::RwLock;
use project::lsp_store::{
    BufferSemanticToken, BufferSemanticTokens, CacheInlayHints, InvalidationStrategy,
    OpenLspBufferHandle,
};
use project::{
    CodeAction, Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource,
    DocumentHighlight, File, Hover, InlayHint, InlayHintTextEdits, Location, LocationLink, Project,
    ProjectPath, ProjectTransaction,
};
use settings::Settings as _;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use text::{Bias, BufferId, Unclipped};
use util::rel_path::RelPath;
use workspace::editor::{
    CodeActionProvider, CompletionProvider, Editor, EditorSettings, GotoDefinitionKind,
    RenameTarget, SemanticsProvider,
};

struct SyncedCellLayout {
    last_combined_source: String,
    cell_row_spans: HashMap<String, (u32, u32)>,
    cell_buffers: Vec<(String, Entity<Buffer>)>,
    runtime_variables: Vec<(String, String)>,
    diagnostic_servers: HashSet<LanguageServerId>,
}

/// Maintains one virtual in-memory `.py` `Buffer` inside the notebook's `Worktree` containing all
/// code cells concatenated in notebook order, registered with `ty` and `ruff` via `Project`.
/// Projects diagnostics, hover, inlay hints, semantic tokens, definitions, document highlights,
/// code actions, and completions back to each individual code cell editor.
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

        let (combined_source, cell_row_spans) = build_combined_python(&initial_cells, cx);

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
                cell_row_spans,
                cell_buffers: initial_cells,
                runtime_variables: Vec::new(),
                diagnostic_servers: HashSet::default(),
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
        self.sync_diagnostics_to_cells(cx);
    }

    pub fn sync_now(&self, cx: &mut App) {
        let cells_snapshot: Vec<(String, Entity<Buffer>)> = {
            let layout = self.layout.read();
            layout.cell_buffers.clone()
        };

        let (new_source, new_spans) = build_combined_python(&cells_snapshot, cx);
        let needs_edit = {
            let mut layout = self.layout.write();
            layout.cell_row_spans = new_spans;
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

    /// Projects all diagnostics published on `lsp_buffer` by `ty`, `ruff`, or any other active
    /// language server directly onto the corresponding individual cell buffers so red/yellow
    /// squiggles, inline error messages, and diagnostic hover tooltips render inside cells.
    pub fn sync_diagnostics_to_cells(&self, cx: &mut App) {
        let (cell_buffers, cell_spans) = {
            let layout = self.layout.read();
            (layout.cell_buffers.clone(), layout.cell_row_spans.clone())
        };
        if cell_buffers.is_empty() {
            return;
        }

        let lsp_snapshot = self.lsp_buffer.read(cx).snapshot();
        let mut per_cell_by_server: HashMap<
            String,
            HashMap<LanguageServerId, Vec<DiagnosticEntry<PointUtf16>>>,
        > = HashMap::default();
        let mut seen_servers: HashSet<LanguageServerId> = HashSet::default();

        for (server_id, entry) in
            lsp_snapshot.diagnostic_entries_in_range_with_server_id(0..lsp_snapshot.len(), false)
        {
            seen_servers.insert(server_id);
            let start_utf16 = entry.range.start.to_point_utf16(&lsp_snapshot);
            let end_utf16 = entry.range.end.to_point_utf16(&lsp_snapshot);

            for (cell_id, &(start_row, end_row)) in &cell_spans {
                if start_utf16.row >= start_row && start_utf16.row <= end_row {
                    let rel_start_row = start_utf16.row - start_row;
                    let rel_end_row = end_utf16.row.min(end_row).saturating_sub(start_row);
                    let shifted_start = PointUtf16::new(rel_start_row, start_utf16.column);
                    let shifted_end = if end_utf16.row > end_row {
                        PointUtf16::new(rel_end_row, u32::MAX)
                    } else {
                        PointUtf16::new(rel_end_row, end_utf16.column)
                    };
                    per_cell_by_server
                        .entry(cell_id.clone())
                        .or_default()
                        .entry(server_id)
                        .or_default()
                        .push(DiagnosticEntry::new(
                            shifted_start..shifted_end,
                            entry.diagnostic.clone(),
                        ));
                    break;
                }
            }
        }

        let all_servers: Vec<LanguageServerId> = {
            let mut layout = self.layout.write();
            layout.diagnostic_servers.extend(seen_servers);
            layout.diagnostic_servers.iter().copied().collect()
        };

        for (cell_id, cell_buffer) in cell_buffers {
            let cell_by_server = per_cell_by_server.remove(&cell_id).unwrap_or_default();
            for &server_id in &all_servers {
                let raw_entries = cell_by_server.get(&server_id).cloned().unwrap_or_default();
                cell_buffer.update(cx, |buffer, cx| {
                    let snapshot = buffer.snapshot();
                    let clamped_entries = raw_entries.into_iter().map(|mut entry| {
                        entry.range.start =
                            snapshot.clip_point_utf16(Unclipped(entry.range.start), Bias::Left);
                        entry.range.end =
                            snapshot.clip_point_utf16(Unclipped(entry.range.end), Bias::Right);
                        if entry.range.end < entry.range.start {
                            entry.range.end = entry.range.start;
                        }
                        entry
                    });
                    let set = DiagnosticSet::new(clamped_entries, &snapshot);
                    buffer.update_diagnostics(server_id, set, cx);
                });
            }
        }
    }

    /// After an LSP code action or rename edits `lsp_buffer`, splits the combined virtual Python
    /// file back on `# %% cell:<id>` markers and updates any changed cell buffers.
    pub fn sync_from_lsp_buffer_to_cells(&self, cx: &mut App) {
        let combined = self.lsp_buffer.read(cx).text();
        let parsed = parse_combined_python(&combined);
        let cell_buffers = self.layout.read().cell_buffers.clone();

        for (cell_id, cell_buffer) in cell_buffers {
            if let Some(new_cell_text) = parsed.get(&cell_id) {
                let current = cell_buffer.read(cx).text();
                if current != *new_cell_text {
                    let replacement = new_cell_text.clone();
                    cell_buffer.update(cx, |buffer, cx| {
                        let old_len = buffer.len();
                        buffer.edit([(0..old_len, replacement)], None, cx);
                    });
                }
            }
        }

        self.sync_now(cx);
    }

    pub fn cell_row_span(&self, cell_id: &str) -> Option<(u32, u32)> {
        self.layout.read().cell_row_spans.get(cell_id).copied()
    }

    pub fn cell_start_row(&self, cell_id: &str) -> Option<u32> {
        self.cell_row_span(cell_id).map(|(start, _)| start)
    }

    pub fn cell_for_lsp_row(&self, lsp_row: u32) -> Option<(String, Entity<Buffer>, u32, u32)> {
        let layout = self.layout.read();
        for (cell_id, buffer) in &layout.cell_buffers {
            if let Some(&(start_row, end_row)) = layout.cell_row_spans.get(cell_id)
                && lsp_row >= start_row
                && lsp_row <= end_row
            {
                return Some((cell_id.clone(), buffer.clone(), start_row, end_row));
            }
        }
        None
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
) -> (String, HashMap<String, (u32, u32)>) {
    let mut combined = String::new();
    let mut spans = HashMap::default();
    let mut current_row: u32 = 0;

    for (cell_id, buffer) in cells {
        combined.push_str("# %% cell:");
        combined.push_str(cell_id);
        combined.push('\n');
        current_row += 1;

        let start_row = current_row;
        let text = buffer.read(cx).text();
        let line_breaks = text.bytes().filter(|&b| b == b'\n').count() as u32;
        let end_row = start_row + line_breaks;
        spans.insert(cell_id.clone(), (start_row, end_row));

        combined.push_str(&text);
        combined.push_str("\n\n");
        current_row = end_row + 2;
    }

    (combined, spans)
}

fn parse_combined_python(combined: &str) -> HashMap<String, String> {
    let mut result = HashMap::default();
    let mut current_id: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();

    for line in combined.split('\n') {
        if let Some(id) = line.strip_prefix("# %% cell:") {
            if let Some(prev_id) = current_id.take() {
                while current_lines.last().is_some_and(|l| l.is_empty())
                    && current_lines.len() > 1
                {
                    current_lines.pop();
                }
                if current_lines.last() == Some(&"") {
                    current_lines.pop();
                }
                result.insert(prev_id, current_lines.join("\n"));
                current_lines.clear();
            }
            current_id = Some(id.to_string());
        } else if current_id.is_some() {
            current_lines.push(line);
        }
    }

    if let Some(prev_id) = current_id {
        if current_lines.last() == Some(&"") {
            current_lines.pop();
        }
        if current_lines.last() == Some(&"") {
            current_lines.pop();
        }
        result.insert(prev_id, current_lines.join("\n"));
    }

    result
}

/// Extracts Python functions, classes, imports, and top-level variable definitions across all cells
/// so cross-cell autocomplete works immediately even before `ty` finishes indexing or if LSP is offline.
fn extract_cross_cell_python_symbols(
    combined_source: &str,
    runtime_variables: &[(String, String)],
    replace_range: Range<text::Anchor>,
) -> Vec<Completion> {
    let mut seen = HashSet::default();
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
                    if is_valid_py_ident(clean)
                        && !clean.starts_with('_')
                        && seen.insert(clean.to_string())
                    {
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

fn translate_cell_anchor_to_lsp(
    anchor: text::Anchor,
    cell_snapshot: &language::BufferSnapshot,
    lsp_snapshot: &language::BufferSnapshot,
    cell_start_row: u32,
    bias_end: bool,
) -> text::Anchor {
    let cell_point = anchor.to_point(cell_snapshot);
    let lsp_row = (cell_start_row + cell_point.row).min(lsp_snapshot.max_point().row);
    let lsp_col = cell_point.column.min(lsp_snapshot.line_len(lsp_row));
    let lsp_point = Point::new(lsp_row, lsp_col);
    if bias_end {
        lsp_snapshot.anchor_after(lsp_point)
    } else {
        lsp_snapshot.anchor_before(lsp_point)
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

fn translate_lsp_range_if_in_cell(
    range: Range<text::Anchor>,
    lsp_snapshot: &language::BufferSnapshot,
    cell_snapshot: &language::BufferSnapshot,
    cell_start_row: u32,
    cell_end_row: u32,
) -> Option<Range<text::Anchor>> {
    let start_pt = range.start.to_point(lsp_snapshot);
    let end_pt = range.end.to_point(lsp_snapshot);
    if start_pt.row < cell_start_row || start_pt.row > cell_end_row {
        return None;
    }
    let clamped_end_row = end_pt.row.min(cell_end_row);
    let max_cell = cell_snapshot.max_point();
    let s_row = (start_pt.row - cell_start_row).min(max_cell.row);
    let e_row = (clamped_end_row - cell_start_row).min(max_cell.row);
    let s_col = start_pt.column.min(cell_snapshot.line_len(s_row));
    let e_col = if end_pt.row > cell_end_row {
        cell_snapshot.line_len(e_row)
    } else {
        end_pt.column.min(cell_snapshot.line_len(e_row))
    };
    Some(
        cell_snapshot.anchor_before(Point::new(s_row, s_col))
            ..cell_snapshot.anchor_after(Point::new(e_row, e_col)),
    )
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
        let fallback_replace_range = word_replace_range_at(&cell_snapshot, buffer_position);

        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_anchor = translate_cell_anchor_to_lsp(
            buffer_position,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            true,
        );

        let (combined_source, runtime_vars) = self.session.combined_source_and_runtime_vars();
        let lsp_task = self.session.project().update(cx, |project, cx| {
            project.completions(&lsp_buffer, lsp_anchor, trigger, cx)
        });

        cx.background_spawn(async move {
            let mut responses = lsp_task.await.unwrap_or_default();
            let mut lsp_labels = HashSet::default();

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

            let cross_cell_completions: Vec<Completion> = extract_cross_cell_python_symbols(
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

/// Bridges Hover, Inlay Hints, Semantic Tokens, Document Highlights, Go-to-Definition, and Rename
/// between an individual notebook cell `Editor` and the shared virtual `.py` `lsp_buffer`.
pub struct NotebookSemanticsProvider {
    cell_id: String,
    session: Arc<NotebookLspSession>,
}

impl NotebookSemanticsProvider {
    pub fn new(cell_id: String, session: Arc<NotebookLspSession>) -> Self {
        Self { cell_id, session }
    }
}

impl SemanticsProvider for NotebookSemanticsProvider {
    fn hover(
        &self,
        cell_buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<Hover>>>> {
        self.session.sync_now(cx);
        let (cell_start_row, cell_end_row) = self.session.cell_row_span(&self.cell_id)?;
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_anchor = translate_cell_anchor_to_lsp(
            position,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            false,
        );

        let hover_task = self
            .session
            .project()
            .update(cx, |project, cx| project.hover(&lsp_buffer, lsp_anchor, cx));

        Some(cx.background_spawn(async move {
            let mut hovers = hover_task.await?;
            for hover in &mut hovers {
                if let Some(range) = hover.range.take() {
                    hover.range = translate_lsp_range_if_in_cell(
                        range,
                        &lsp_snapshot,
                        &cell_snapshot,
                        cell_start_row,
                        cell_end_row,
                    );
                }
            }
            Some(hovers)
        }))
    }

    fn inline_values(
        &self,
        _buffer_handle: Entity<Buffer>,
        _range: Range<text::Anchor>,
        _cx: &mut App,
    ) -> Option<Task<Result<Vec<InlayHint>>>> {
        None
    }

    fn applicable_inlay_chunks(
        &self,
        cell_buffer: &Entity<Buffer>,
        ranges: &[Range<text::Anchor>],
        cx: &mut App,
    ) -> Vec<Range<BufferRow>> {
        let Some((cell_start_row, _)) = self.session.cell_row_span(&self.cell_id) else {
            return Vec::new();
        };
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_ranges: Vec<Range<text::Anchor>> = ranges
            .iter()
            .map(|r| {
                let s = translate_cell_anchor_to_lsp(
                    r.start,
                    &cell_snapshot,
                    &lsp_snapshot,
                    cell_start_row,
                    false,
                );
                let e = translate_cell_anchor_to_lsp(
                    r.end,
                    &cell_snapshot,
                    &lsp_snapshot,
                    cell_start_row,
                    true,
                );
                s..e
            })
            .collect();

        let lsp_chunks = self.session.project().update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.applicable_inlay_chunks(&lsp_buffer, &lsp_ranges, cx)
            })
        });

        let max_cell_row = cell_snapshot.max_point().row + 1;
        lsp_chunks
            .into_iter()
            .filter_map(|chunk| {
                if chunk.end <= cell_start_row {
                    return None;
                }
                let s = chunk.start.saturating_sub(cell_start_row).min(max_cell_row);
                let e = chunk.end.saturating_sub(cell_start_row).min(max_cell_row);
                (s < e).then_some(s..e)
            })
            .collect()
    }

    fn invalidate_inlay_hints(&self, _for_buffers: &HashSet<BufferId>, cx: &mut App) {
        let lsp_buffer_id = self.session.lsp_buffer().read(cx).remote_id();
        let mut set = HashSet::default();
        set.insert(lsp_buffer_id);
        self.session.project().update(cx, |project, cx| {
            project
                .lsp_store()
                .update(cx, |lsp_store, _| lsp_store.invalidate_inlay_hints(&set));
        });
    }

    fn inlay_hints(
        &self,
        invalidate: InvalidationStrategy,
        cell_buffer: Entity<Buffer>,
        ranges: Vec<Range<text::Anchor>>,
        _known_chunks: Option<(text::clock::Global, HashSet<Range<BufferRow>>)>,
        cx: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>>> {
        self.session.sync_now(cx);
        let (cell_start_row, cell_end_row) = self.session.cell_row_span(&self.cell_id)?;
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();

        let lsp_ranges: Vec<Range<text::Anchor>> = ranges
            .into_iter()
            .map(|r| {
                let s = translate_cell_anchor_to_lsp(
                    r.start,
                    &cell_snapshot,
                    &lsp_snapshot,
                    cell_start_row,
                    false,
                );
                let e = translate_cell_anchor_to_lsp(
                    r.end,
                    &cell_snapshot,
                    &lsp_snapshot,
                    cell_start_row,
                    true,
                );
                s..e
            })
            .collect();

        let lsp_tasks = self.session.project().update(cx, |project, cx| {
            project.lsp_store().update(cx, |lsp_store, cx| {
                lsp_store.inlay_hints(invalidate, lsp_buffer.clone(), lsp_ranges, None, cx)
            })
        });

        let max_cell_row = cell_snapshot.max_point().row + 1;
        let cell_version = cell_snapshot.version().clone();
        let mut translated: HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>> =
            HashMap::default();

        for (lsp_chunk, task) in lsp_tasks {
            if lsp_chunk.end <= cell_start_row || lsp_chunk.start > cell_end_row {
                continue;
            }
            let rel_start = lsp_chunk
                .start
                .saturating_sub(cell_start_row)
                .min(max_cell_row);
            let rel_end = lsp_chunk
                .end
                .saturating_sub(cell_start_row)
                .min(max_cell_row);
            if rel_start >= rel_end {
                continue;
            }
            let lsp_snap = lsp_snapshot.clone();
            let cell_snap = cell_snapshot.clone();
            let version = cell_version.clone();

            translated.insert(
                rel_start..rel_end,
                cx.background_spawn(async move {
                    let raw = task.await?;
                    let mut mapped: CacheInlayHints = HashMap::default();
                    for (server_id, hints) in raw {
                        let mut cell_hints = Vec::new();
                        for (inlay_id, mut hint) in hints {
                            let pt = hint.position.to_point(&lsp_snap);
                            if pt.row < cell_start_row || pt.row > cell_end_row {
                                continue;
                            }
                            hint.position = translate_lsp_anchor_to_cell(
                                hint.position,
                                &lsp_snap,
                                &cell_snap,
                                cell_start_row,
                                false,
                            );
                            if let Some(edits) = hint.text_edits.take() {
                                let mapped_edits: Vec<(Range<text::Anchor>, String)> = edits
                                    .edits
                                    .into_iter()
                                    .filter_map(|(r, text)| {
                                        let cell_r = translate_lsp_range_if_in_cell(
                                            r,
                                            &lsp_snap,
                                            &cell_snap,
                                            cell_start_row,
                                            cell_end_row,
                                        )?;
                                        Some((cell_r, text))
                                    })
                                    .collect();
                                if !mapped_edits.is_empty() {
                                    hint.text_edits = Some(InlayHintTextEdits {
                                        edits: mapped_edits,
                                        buffer_version: version.clone(),
                                    });
                                }
                            }
                            cell_hints.push((inlay_id, hint));
                        }
                        if !cell_hints.is_empty() {
                            mapped.insert(server_id, cell_hints);
                        }
                    }
                    Ok(mapped)
                }),
            );
        }

        Some(translated)
    }

    fn semantic_tokens(
        &self,
        cell_buffer: Entity<Buffer>,
        cx: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        self.session.sync_now(cx);
        let (cell_start_row, cell_end_row) = self.session.cell_row_span(&self.cell_id)?;
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();

        let lsp_task = self.session.project().update(cx, |project, cx| {
            project
                .lsp_store()
                .update(cx, |lsp_store, cx| lsp_store.semantic_tokens(lsp_buffer, cx))
        });

        Some(
            cx.background_spawn(async move {
                let raw = lsp_task.await?;
                let Some(tokens_by_server) = raw.tokens else {
                    return Ok(BufferSemanticTokens::default());
                };
                let mut cell_tokens_by_server: HashMap<
                    LanguageServerId,
                    Arc<[BufferSemanticToken]>,
                > = HashMap::default();
                for (server_id, tokens) in tokens_by_server {
                    let filtered: Vec<BufferSemanticToken> = tokens
                        .iter()
                        .filter_map(|tok| {
                            let cell_range = translate_lsp_range_if_in_cell(
                                tok.range.clone(),
                                &lsp_snapshot,
                                &cell_snapshot,
                                cell_start_row,
                                cell_end_row,
                            )?;
                            Some(BufferSemanticToken {
                                range: cell_range,
                                token_type: tok.token_type,
                                token_modifiers: tok.token_modifiers,
                            })
                        })
                        .collect();
                    cell_tokens_by_server.insert(server_id, filtered.into());
                }
                Ok(BufferSemanticTokens {
                    tokens: Some(cell_tokens_by_server),
                })
            })
            .shared(),
        )
    }

    fn supports_inlay_hints(&self, _cell_buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        let lsp_buffer = self.session.lsp_buffer().clone();
        self.session.project().update(cx, |project, cx| {
            lsp_buffer.update(cx, |buffer, cx| {
                project.any_language_server_supports_inlay_hints(buffer, cx)
            })
        })
    }

    fn supports_semantic_tokens(&self, _cell_buffer: &Entity<Buffer>, cx: &mut App) -> bool {
        let lsp_buffer = self.session.lsp_buffer().clone();
        self.session.project().update(cx, |project, cx| {
            lsp_buffer.update(cx, |buffer, cx| {
                project.any_language_server_supports_semantic_tokens(buffer, cx)
            })
        })
    }

    fn document_highlights(
        &self,
        cell_buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Option<Task<Result<Vec<DocumentHighlight>>>> {
        self.session.sync_now(cx);
        let (cell_start_row, cell_end_row) = self.session.cell_row_span(&self.cell_id)?;
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_anchor = translate_cell_anchor_to_lsp(
            position,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            false,
        );

        let highlights_task = self.session.project().update(cx, |project, cx| {
            project.document_highlights(&lsp_buffer, lsp_anchor, cx)
        });

        Some(cx.background_spawn(async move {
            let highlights = highlights_task.await?;
            Ok(highlights
                .into_iter()
                .filter_map(|mut hl| {
                    hl.range = translate_lsp_range_if_in_cell(
                        hl.range,
                        &lsp_snapshot,
                        &cell_snapshot,
                        cell_start_row,
                        cell_end_row,
                    )?;
                    Some(hl)
                })
                .collect())
        }))
    }

    fn definitions(
        &self,
        cell_buffer: &Entity<Buffer>,
        position: text::Anchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        self.session.sync_now(cx);
        let (cell_start_row, cell_end_row) = self.session.cell_row_span(&self.cell_id)?;
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_buffer_id = lsp_buffer.read(cx).remote_id();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_anchor = translate_cell_anchor_to_lsp(
            position,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            false,
        );

        let def_task = self.session.project().update(cx, |project, cx| match kind {
            GotoDefinitionKind::Symbol => project.definitions(&lsp_buffer, lsp_anchor, cx),
            GotoDefinitionKind::Declaration => project.declarations(&lsp_buffer, lsp_anchor, cx),
            GotoDefinitionKind::Type => project.type_definitions(&lsp_buffer, lsp_anchor, cx),
            GotoDefinitionKind::Implementation => {
                project.implementations(&lsp_buffer, lsp_anchor, cx)
            }
        });

        let session = self.session.clone();
        let origin_cell_buffer = cell_buffer.clone();
        Some(cx.spawn(async move |cx| {
            let Some(links) = def_task.await? else {
                return Ok(None);
            };
            let remapped = cx.update(|cx| {
                links
                    .into_iter()
                    .filter_map(|mut link| {
                        if let Some(origin) = link.origin.as_mut()
                            && origin.buffer.read(cx).remote_id() == lsp_buffer_id
                        {
                            let translated = translate_lsp_range_if_in_cell(
                                origin.range.clone(),
                                &lsp_snapshot,
                                &cell_snapshot,
                                cell_start_row,
                                cell_end_row,
                            );
                            if let Some(r) = translated {
                                *origin = Location {
                                    buffer: origin_cell_buffer.clone(),
                                    range: r,
                                };
                            } else {
                                link.origin = None;
                            }
                        }

                        if link.target.buffer.read(cx).remote_id() == lsp_buffer_id {
                            let target_row = link.target.range.start.to_point(&lsp_snapshot).row;
                            let (_, target_cell_buf, t_start, t_end) =
                                session.cell_for_lsp_row(target_row)?;
                            let target_snap = target_cell_buf.read(cx).snapshot();
                            let target_range = translate_lsp_range_if_in_cell(
                                link.target.range,
                                &lsp_snapshot,
                                &target_snap,
                                t_start,
                                t_end,
                            )?;
                            link.target = Location {
                                buffer: target_cell_buf,
                                range: target_range,
                            };
                        }
                        Some(link)
                    })
                    .collect()
            });
            Ok(Some(remapped))
        }))
    }

    fn range_for_rename(
        &self,
        cell_buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut App,
    ) -> Task<Result<Option<RenameTarget>>> {
        self.session.sync_now(cx);
        let Some((cell_start_row, cell_end_row)) = self.session.cell_row_span(&self.cell_id) else {
            return Task::ready(Ok(None));
        };
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_anchor = translate_cell_anchor_to_lsp(
            position,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            false,
        );

        let task = self.session.project().update(cx, |project, cx| {
            project.prepare_rename(lsp_buffer, lsp_anchor, cx)
        });

        cx.background_spawn(async move {
            match task.await? {
                project::PrepareRenameResponse::Success {
                    range,
                    language_server_id,
                } => Ok(translate_lsp_range_if_in_cell(
                    range,
                    &lsp_snapshot,
                    &cell_snapshot,
                    cell_start_row,
                    cell_end_row,
                )
                .map(|cell_range| RenameTarget {
                    range: cell_range,
                    language_server_id,
                })),
                project::PrepareRenameResponse::InvalidPosition => Ok(None),
                project::PrepareRenameResponse::OnlyUnpreparedRenameSupported => {
                    let (range, kind) = cell_snapshot.surrounding_word(position, None);
                    if kind != Some(language::CharKind::Word) {
                        return Ok(None);
                    }
                    Ok(Some(RenameTarget {
                        range: cell_snapshot.anchor_before(range.start)
                            ..cell_snapshot.anchor_after(range.end),
                        language_server_id: None,
                    }))
                }
            }
        })
    }

    fn perform_rename(
        &self,
        cell_buffer: &Entity<Buffer>,
        position: text::Anchor,
        new_name: String,
        language_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<Result<ProjectTransaction>>> {
        self.session.sync_now(cx);
        let cell_start_row = self.session.cell_start_row(&self.cell_id)?;
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_anchor = translate_cell_anchor_to_lsp(
            position,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            false,
        );

        let task = self.session.project().update(cx, |project, cx| {
            project.perform_rename(lsp_buffer, lsp_anchor, new_name, language_server_id, cx)
        });
        let session = self.session.clone();
        Some(cx.spawn(async move |cx| {
            let tx = task.await?;
            cx.update(|cx| session.sync_from_lsp_buffer_to_cells(cx));
            Ok(tx)
        }))
    }
}

/// Bridges `ruff` / `ty` quick-fix code actions and code lens actions into notebook code cells.
pub struct NotebookCodeActionProvider {
    cell_id: String,
    session: Arc<NotebookLspSession>,
}

impl NotebookCodeActionProvider {
    pub fn new(cell_id: String, session: Arc<NotebookLspSession>) -> Self {
        Self { cell_id, session }
    }
}

impl CodeActionProvider for NotebookCodeActionProvider {
    fn id(&self) -> Arc<str> {
        "notebook-lsp".into()
    }

    fn code_actions(
        &self,
        cell_buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        self.session.sync_now(cx);
        let Some((cell_start_row, cell_end_row)) = self.session.cell_row_span(&self.cell_id) else {
            return Task::ready(Ok(Vec::new()));
        };
        let cell_snapshot = cell_buffer.read(cx).snapshot();
        let lsp_buffer = self.session.lsp_buffer().clone();
        let lsp_snapshot = lsp_buffer.read(cx).snapshot();
        let lsp_range = translate_cell_anchor_to_lsp(
            range.start,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            false,
        )..translate_cell_anchor_to_lsp(
            range.end,
            &cell_snapshot,
            &lsp_snapshot,
            cell_start_row,
            true,
        );

        let show_lens_in_menu = EditorSettings::get_global(cx).code_lens.show_in_menu();
        let (lens_task, actions_task) = self.session.project().update(cx, |project, cx| {
            let lens = show_lens_in_menu
                .then(|| project.code_lens_actions(&lsp_buffer, lsp_range.clone(), cx));
            let actions = project.code_actions(&lsp_buffer, lsp_range, None, cx);
            (lens, actions)
        });

        cx.background_spawn(async move {
            let lens_actions = match lens_task {
                Some(task) => task.await.context("code lens fetch")?.unwrap_or_default(),
                None => Vec::new(),
            };
            let code_actions = actions_task
                .await
                .context("code action fetch")?
                .unwrap_or_default();

            let combined = lens_actions
                .into_iter()
                .chain(code_actions)
                .map(|mut action| {
                    if let Some(cell_range) = translate_lsp_range_if_in_cell(
                        action.range.clone(),
                        &lsp_snapshot,
                        &cell_snapshot,
                        cell_start_row,
                        cell_end_row,
                    ) {
                        action.range = cell_range;
                    }
                    action
                })
                .collect();
            Ok(combined)
        })
    }

    fn apply_code_action(
        &self,
        _cell_buffer: Entity<Buffer>,
        mut action: CodeAction,
        push_to_history: bool,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        self.session.sync_now(cx);
        let lsp_buffer = self.session.lsp_buffer().clone();
        if let Some(cell_start_row) = self.session.cell_start_row(&self.cell_id)
            && let Some((_, cell_buf, _, _)) = self.session.cell_for_lsp_row(cell_start_row)
        {
            let cell_snap = cell_buf.read(cx).snapshot();
            let lsp_snap = lsp_buffer.read(cx).snapshot();
            action.range = translate_cell_anchor_to_lsp(
                action.range.start,
                &cell_snap,
                &lsp_snap,
                cell_start_row,
                false,
            )..translate_cell_anchor_to_lsp(
                action.range.end,
                &cell_snap,
                &lsp_snap,
                cell_start_row,
                true,
            );
        }

        let task = self.session.project().update(cx, |project, cx| {
            project.apply_code_action(lsp_buffer, action, push_to_history, cx)
        });
        let session = self.session.clone();
        cx.spawn(async move |cx| {
            let tx = task.await?;
            cx.update(|cx| session.sync_from_lsp_buffer_to_cells(cx));
            Ok(tx)
        })
    }
}
