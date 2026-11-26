pub mod ipynb;
pub mod output_view;
pub mod runtime;

use crate::ipynb::{CellOutput, CellType, MultilineString, NotebookCell, NotebookFile};
use crate::output_view::render_outputs_list;
use crate::runtime::{KernelEvent, NotebookKernel, PythonRuntime, VariableInfo, discover_runtimes};

use anyhow::Result;
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, Task, Window, actions, div,
    px,
};
use icons::file_icons::FileIcons;
use language::zed_actions::notebook::{
    AddCodeBlock, AddMarkdownBlock, ClearOutputs, DeleteCell, EnterCommandMode, EnterEditMode,
    InterruptKernel, MoveCellDown, MoveCellUp, NotebookMoveDown, NotebookMoveUp, RestartKernel,
    Run, RunAll, RunAndAdvance,
};
use language::{Buffer, Language, LanguageName, Toolchain};
use project::markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use project::{Project, ProjectEntryId, ProjectPath};
use serde_json::{Map, Value};
use settings::Settings as _;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use theme::ActiveTheme as _;
use theme::theme_settings::ThemeSettings;
use ui::{ButtonStyle, Icon, IconName, IconSize, Label, LabelSize, h_flex, prelude::*, v_flex};
use workspace::editor::{Editor, EditorMode};
use workspace::item::{Item, ItemEvent, ProjectItem, SaveOptions, TabContentParams};
use workspace::multi_buffer::MultiBuffer;
use workspace::{ItemSettings, OpenOptions, Pane, Workspace};

actions!(
    notebook,
    [
        RunCellAndInsertBelow,
        RestartAndRunAll,
        ToggleTableOfContents,
        ToggleVariableInspector,
        ToggleRuntimePicker,
        SaveNotebook,
        NewNotebook
    ]
);

pub fn init(cx: &mut App) {
    workspace::register_project_item::<NotebookView>(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &NewNotebook, window, cx| {
            create_new_notebook_in_workspace(workspace, window, cx);
        });
    })
    .detach();
}

fn create_new_notebook_in_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let Some(worktree) = project.read(cx).visible_worktrees(cx).next() else {
        return;
    };
    let root_path = worktree.read(cx).abs_path().to_path_buf();
    let mut candidate = root_path.join("Untitled.ipynb");
    let mut index = 2usize;
    while candidate.exists() {
        candidate = root_path.join(format!("Untitled-{index}.ipynb"));
        index += 1;
    }

    let notebook = NotebookFile::empty_python();
    if let Err(error) = notebook.save_atomic(&candidate) {
        log::error!("notebooks: failed to create {}: {error:#}", candidate.display());
        return;
    }
    workspace
        .open_abs_path(candidate, OpenOptions::default(), window, cx)
        .detach_and_log_err(cx);
}

pub struct NotebookDocument {
    abs_path: PathBuf,
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    initial_notebook: NotebookFile,
    dirty: bool,
}

impl NotebookDocument {
    pub fn abs_path(&self) -> &Path {
        &self.abs_path
    }

    pub fn project_path(&self) -> &ProjectPath {
        &self.project_path
    }

    pub fn set_dirty(&mut self, dirty: bool, cx: &mut Context<Self>) {
        if self.dirty != dirty {
            self.dirty = dirty;
            cx.notify();
        }
    }
}

impl project::ProjectItem for NotebookDocument {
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
        let is_ipynb = abs_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ipynb"));
        if !is_ipynb {
            return None;
        }

        let entry_id = project_read.entry_for_path(path, cx).map(|entry| entry.id);
        let project_path = path.clone();

        Some(cx.spawn(async move |cx| {
            let notebook = cx
                .background_spawn({
                    let abs_path = abs_path.clone();
                    async move { NotebookFile::load_from_path(&abs_path) }
                })
                .await?;
            Ok(cx.update(|cx| {
                cx.new(|_| NotebookDocument {
                    abs_path,
                    project_path,
                    entry_id,
                    initial_notebook: notebook,
                    dirty: false,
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
        self.dirty
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KernelStatus {
    Connecting,
    Idle,
    Busy,
    Disconnected,
}

struct NotebookCellState {
    id: String,
    cell_type: CellType,
    editor: Entity<Editor>,
    buffer: Entity<Buffer>,
    markdown_preview: Option<Entity<Markdown>>,
    editing_markdown: bool,
    execution_count: Option<u64>,
    outputs: Vec<CellOutput>,
    outputs_collapsed: bool,
    running: bool,
    queued: bool,
    last_duration_ms: Option<u64>,
    last_ok: Option<bool>,
    metadata: Map<String, Value>,
    extra: Map<String, Value>,
    _editor_sub: Subscription,
}

struct TocHeading {
    cell_index: usize,
    level: usize,
    title: String,
}

pub struct NotebookView {
    document: Entity<NotebookDocument>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    cells: Vec<NotebookCellState>,
    selected_cell: usize,
    notebook_metadata: Map<String, Value>,
    notebook_extra: Map<String, Value>,
    nbformat: u32,
    nbformat_minor: u32,

    python_language: Option<Arc<Language>>,
    markdown_language: Option<Arc<Language>>,

    available_runtimes: Vec<PythonRuntime>,
    active_runtime: Option<PythonRuntime>,
    kernel: Option<Arc<NotebookKernel>>,
    kernel_status: KernelStatus,
    kernel_python_version: Option<String>,
    kernel_rss_mb: f64,
    variables: Vec<VariableInfo>,
    next_exec_id: u64,
    active_exec: Option<(u64, String)>,
    run_queue: VecDeque<String>,

    show_toc: bool,
    show_variables: bool,
    show_runtime_picker: bool,
    status_message: Option<SharedString>,

    _kernel_event_task: Option<Task<()>>,
    _runtime_discovery_task: Task<()>,
    _language_load_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl NotebookView {
    pub fn new(
        document: Entity<NotebookDocument>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let scroll_handle = ScrollHandle::new();

        let initial = document.read(cx).initial_notebook.clone();
        let notebook_metadata = initial.metadata;
        let notebook_extra = initial.extra;
        let nbformat = initial.nbformat;
        let nbformat_minor = initial.nbformat_minor;

        let mut view = Self {
            document,
            project,
            focus_handle,
            scroll_handle,
            cells: Vec::new(),
            selected_cell: 0,
            notebook_metadata,
            notebook_extra,
            nbformat,
            nbformat_minor,
            python_language: None,
            markdown_language: None,
            available_runtimes: Vec::new(),
            active_runtime: None,
            kernel: None,
            kernel_status: KernelStatus::Connecting,
            kernel_python_version: None,
            kernel_rss_mb: 0.0,
            variables: Vec::new(),
            next_exec_id: 1,
            active_exec: None,
            run_queue: VecDeque::new(),
            show_toc: false,
            show_variables: false,
            show_runtime_picker: false,
            status_message: Some("Detecting Python runtime...".into()),
            _kernel_event_task: None,
            _runtime_discovery_task: Task::ready(()),
            _language_load_task: Task::ready(()),
            _subscriptions: Vec::new(),
        };

        for cell in initial.cells {
            let state = view.build_cell_state(cell, false, window, cx);
            view.cells.push(state);
        }
        if view.cells.is_empty() {
            let state = view.build_cell_state(NotebookCell::new_code(""), false, window, cx);
            view.cells.push(state);
        }

        view._language_load_task = view.spawn_load_languages(cx);
        view._runtime_discovery_task = view.spawn_auto_runtime_detection(cx);
        view
    }

    fn build_cell_state(
        &self,
        cell: NotebookCell,
        edit_markdown_immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> NotebookCellState {
        let source_text = cell.source.0;
        let language = match cell.cell_type {
            CellType::Code => self.python_language.clone(),
            CellType::Markdown => self.markdown_language.clone(),
            CellType::Raw => None,
        };

        let buffer = cx.new(|cx| {
            let mut buf = Buffer::local(source_text.clone(), cx);
            if let Some(lang) = language {
                buf.set_language(Some(lang), cx);
            }
            buf
        });
        let multi_buffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));
        let project_opt = Some(self.project.clone());
        let editor = cx.new(|cx| {
            let mut ed = Editor::new(
                EditorMode::AutoHeight {
                    min_lines: 2,
                    max_lines: None,
                },
                multi_buffer,
                project_opt,
                window,
                cx,
            );
            ed.set_show_gutter(cell.cell_type == CellType::Code, cx);
            ed.set_show_line_numbers(cell.cell_type == CellType::Code, cx);
            ed.set_show_git_diff_gutter(false, cx);
            ed.set_show_code_actions(false, cx);
            ed.set_show_wrap_guides(false, cx);
            ed.set_show_indent_guides(cell.cell_type == CellType::Code, cx);
            ed.set_soft_wrap_mode(language::language_settings::SoftWrap::EditorWidth, cx);
            if cell.cell_type == CellType::Code {
                ed.set_placeholder_text("Write Python code... (Shift+Enter to run)", window, cx);
            } else {
                ed.set_placeholder_text(
                    "Write Markdown text... (Shift+Enter or Esc to render)",
                    window,
                    cx,
                );
            }
            ed
        });

        let markdown_preview = if cell.cell_type == CellType::Markdown {
            let registry = Some(self.project.read(cx).languages().clone());
            let md_text = if source_text.trim().is_empty() {
                SharedString::from("*Empty text cell — double-click to edit*")
            } else {
                SharedString::from(source_text.clone())
            };
            Some(cx.new(|cx| Markdown::new(md_text, registry, None, cx)))
        } else {
            None
        };

        let editing_markdown = cell.cell_type == CellType::Markdown
            && (edit_markdown_immediately || source_text.trim().is_empty());

        let editor_sub = cx.observe(&buffer, |this, _, cx| {
            this.mark_dirty(cx);
        });

        NotebookCellState {
            id: cell.id,
            cell_type: cell.cell_type,
            editor,
            buffer,
            markdown_preview,
            editing_markdown,
            execution_count: cell.execution_count,
            outputs: cell.outputs.unwrap_or_default(),
            outputs_collapsed: false,
            running: false,
            queued: false,
            last_duration_ms: None,
            last_ok: None,
            metadata: cell.metadata,
            extra: cell.extra,
            _editor_sub: editor_sub,
        }
    }

    fn spawn_load_languages(&self, cx: &mut Context<Self>) -> Task<()> {
        let languages = self.project.read(cx).languages().clone();
        cx.spawn(async move |this, cx| {
            let py_lang = languages.language_for_name("Python").await.ok();
            let md_lang = languages.language_for_name("Markdown").await.ok();
            if this
                .update(cx, |this, cx| {
                    this.python_language = py_lang.clone();
                    this.markdown_language = md_lang.clone();
                    for cell in &this.cells {
                        match cell.cell_type {
                            CellType::Code => {
                                if let Some(lang) = &py_lang {
                                    cell.buffer
                                        .update(cx, |buf, cx| buf.set_language(Some(lang.clone()), cx));
                                }
                            }
                            CellType::Markdown => {
                                if let Some(lang) = &md_lang {
                                    cell.buffer
                                        .update(cx, |buf, cx| buf.set_language(Some(lang.clone()), cx));
                                }
                            }
                            CellType::Raw => {}
                        }
                    }
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        })
    }

    fn spawn_auto_runtime_detection(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let notebook_dir = self
            .document
            .read(cx)
            .abs_path()
            .parent()
            .map(Path::to_path_buf);
        let project_path = self.document.read(cx).project_path().clone();
        let project = self.project.clone();

        // Phase 1: Instant local scan (< 2ms) so we auto-connect immediately without waiting on pet.
        let instant_runtimes = discover_runtimes(notebook_dir.as_deref(), &[], None);
        if let Some(best) = instant_runtimes.first().cloned() {
            self.available_runtimes = instant_runtimes;
            self.connect_runtime(best, cx);
        }

        // Phase 2: Query Zed's `pet`-powered Python toolchain store asynchronously to populate all
        // conda/uv/poetry/pyenv/venv environments and auto-upgrade if a better project env exists.
        cx.spawn(async move |this, cx| {
            let py_lang_name = LanguageName::new("Python");
            let active_tc_task = project.read_with(cx, |project, cx| {
                project.active_toolchain(project_path.clone(), py_lang_name.clone(), cx)
            });
            let available_tc_task = project.read_with(cx, |project, cx| {
                project.available_toolchains(project_path.clone(), py_lang_name, cx)
            });

            let active_toolchain: Option<Toolchain> = active_tc_task.await;
            let discovered_toolchains: Vec<Toolchain> = available_tc_task
                .await
                .map(|list| list.toolchains.toolchains.into_iter().collect())
                .unwrap_or_default();

            let merged = cx
                .background_spawn({
                    let notebook_dir = notebook_dir.clone();
                    let discovered_toolchains = discovered_toolchains.clone();
                    let active_toolchain = active_toolchain.clone();
                    async move {
                        discover_runtimes(
                            notebook_dir.as_deref(),
                            &discovered_toolchains,
                            active_toolchain.as_ref(),
                        )
                    }
                })
                .await;

            // Sync active project toolchain so `ty` + `ruff` use the same Python environment!
            if active_toolchain.is_none()
                && let Some(first_tc) = discovered_toolchains.first().cloned()
            {
                let activate_task = project.update(cx, |project, cx| {
                    project.activate_toolchain(project_path.clone(), first_tc, cx)
                });
                if activate_task.await.is_none() {
                    log::debug!("notebooks: project toolchain activation returned none");
                }
            }

            if this
                .update(cx, |this, cx| {
                    this.available_runtimes = merged.clone();
                    if let Some(best) = merged.first().cloned() {
                        let should_switch = match &this.active_runtime {
                            None => true,
                            Some(current) => {
                                !current.is_project_local
                                    && best.is_project_local
                                    && this.kernel_status != KernelStatus::Busy
                                    && this.variables.is_empty()
                            }
                        };
                        if should_switch {
                            this.connect_runtime(best, cx);
                        }
                    } else if this.active_runtime.is_none() {
                        this.kernel_status = KernelStatus::Disconnected;
                        this.status_message =
                            Some("No Python runtime found on PATH or in project".into());
                    }
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
        })
    }

    fn connect_runtime(&mut self, runtime: PythonRuntime, cx: &mut Context<Self>) {
        if let Some(old_kernel) = self.kernel.take() {
            old_kernel.shutdown();
        }
        self._kernel_event_task = None;
        self.active_exec = None;
        self.run_queue.clear();
        for cell in &mut self.cells {
            cell.running = false;
            cell.queued = false;
        }
        self.variables.clear();
        self.kernel_status = KernelStatus::Connecting;
        self.active_runtime = Some(runtime.clone());
        self.status_message = Some(format!("Connecting to {}...", runtime.display_badge()).into());
        cx.notify();

        let working_dir = self
            .document
            .read(cx)
            .abs_path()
            .parent()
            .map(Path::to_path_buf);

        match NotebookKernel::start(runtime.clone(), working_dir.as_deref()) {
            Ok((kernel, mut receiver)) => {
                let kernel = Arc::new(kernel);
                self.kernel = Some(kernel);
                self._kernel_event_task = Some(cx.spawn(async move |this, cx| {
                    while let Some(event) = receiver.next().await {
                        if this
                            .update(cx, |this, cx| {
                                this.handle_kernel_event(event, cx);
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }));
            }
            Err(error) => {
                self.kernel_status = KernelStatus::Disconnected;
                self.status_message = Some(format!("Runtime failed: {error:#}").into());
                cx.notify();
            }
        }
    }

    fn handle_kernel_event(&mut self, event: KernelEvent, cx: &mut Context<Self>) {
        match event {
            KernelEvent::Ready {
                python_version,
                rss_mb,
                ..
            } => {
                self.kernel_python_version = Some(python_version.clone());
                self.kernel_rss_mb = rss_mb;
                self.kernel_status = KernelStatus::Idle;
                let badge = self
                    .active_runtime
                    .as_ref()
                    .map(PythonRuntime::display_badge)
                    .unwrap_or_else(|| "Python".to_string());
                self.status_message =
                    Some(format!("Connected • {badge} • Python {python_version}").into());
                self.dispatch_next_queued_cell(cx);
            }
            KernelEvent::Output { exec_id, output } => {
                if let Some((active_id, cell_id)) = &self.active_exec
                    && *active_id == exec_id
                    && let Some(cell) = self.cells.iter_mut().find(|c| c.id == *cell_id)
                {
                    cell.outputs.push(output);
                    self.mark_dirty(cx);
                }
            }
            KernelEvent::ExecutionDone {
                exec_id,
                execution_count,
                ok,
                duration_ms,
                rss_mb,
                variables,
            } => {
                self.kernel_rss_mb = rss_mb;
                self.variables = variables;
                if let Some((active_id, cell_id)) = self.active_exec.take()
                    && active_id == exec_id
                    && let Some(cell) = self.cells.iter_mut().find(|c| c.id == cell_id)
                {
                    cell.running = false;
                    cell.execution_count = Some(execution_count);
                    cell.last_duration_ms = Some(duration_ms);
                    cell.last_ok = Some(ok);
                    self.mark_dirty(cx);
                }
                self.kernel_status = KernelStatus::Idle;
                if ok {
                    self.dispatch_next_queued_cell(cx);
                } else {
                    // Stop queued Run All chain on error, just like Google Colab.
                    self.run_queue.clear();
                    for cell in &mut self.cells {
                        cell.queued = false;
                    }
                    self.status_message = Some("Execution stopped on error".into());
                }
            }
            KernelEvent::Exited { message } => {
                self.kernel_status = KernelStatus::Disconnected;
                self.active_exec = None;
                self.run_queue.clear();
                for cell in &mut self.cells {
                    cell.running = false;
                    cell.queued = false;
                }
                self.status_message = Some(message.into());
            }
        }
        cx.notify();
    }

    fn dispatch_next_queued_cell(&mut self, cx: &mut Context<Self>) {
        if self.active_exec.is_some() || self.kernel_status != KernelStatus::Idle {
            return;
        }
        let Some(next_cell_id) = self.run_queue.pop_front() else {
            return;
        };
        let Some(cell_ix) = self.cells.iter().position(|c| c.id == next_cell_id) else {
            self.dispatch_next_queued_cell(cx);
            return;
        };
        if self.cells[cell_ix].cell_type != CellType::Code {
            self.dispatch_next_queued_cell(cx);
            return;
        }

        let code = self.cells[cell_ix].editor.read(cx).text(cx);
        let Some(kernel) = self.kernel.clone() else {
            self.status_message = Some("No active Python runtime — click Runtime pill to connect".into());
            return;
        };

        let exec_id = self.next_exec_id;
        self.next_exec_id += 1;

        let cell = &mut self.cells[cell_ix];
        cell.queued = false;
        cell.running = true;
        cell.outputs.clear();
        cell.outputs_collapsed = false;
        cell.last_ok = None;

        self.active_exec = Some((exec_id, next_cell_id));
        self.kernel_status = KernelStatus::Busy;

        if let Err(error) = kernel.execute(exec_id, &code) {
            self.cells[cell_ix].running = false;
            self.cells[cell_ix].last_ok = Some(false);
            self.cells[cell_ix].outputs.push(CellOutput::Error {
                ename: "KernelError".to_string(),
                evalue: format!("{error:#}"),
                traceback: Vec::new(),
            });
            self.active_exec = None;
            self.kernel_status = KernelStatus::Disconnected;
            self.status_message = Some(format!("Kernel write failed: {error:#}").into());
        }
        cx.notify();
    }

    fn enqueue_cell_run(&mut self, cell_ix: usize, cx: &mut Context<Self>) {
        let Some(cell) = self.cells.get_mut(cell_ix) else {
            return;
        };
        if cell.cell_type == CellType::Markdown {
            self.finish_editing_markdown(cell_ix, cx);
            return;
        }
        if cell.cell_type != CellType::Code {
            return;
        }

        if self.kernel.is_none()
            && let Some(runtime) = self
                .active_runtime
                .clone()
                .or_else(|| self.available_runtimes.first().cloned())
        {
            self.connect_runtime(runtime, cx);
        }

        let cell_id = self.cells[cell_ix].id.clone();
        if !self.run_queue.contains(&cell_id) {
            self.cells[cell_ix].queued = true;
            self.run_queue.push_back(cell_id);
        }
        self.dispatch_next_queued_cell(cx);
        cx.notify();
    }

    fn run_selected_cell(&mut self, advance: bool, insert_below: bool, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.selected_cell;
        if ix >= self.cells.len() {
            return;
        }
        self.enqueue_cell_run(ix, cx);
        if insert_below {
            let new_ix = self.insert_cell_at(ix + 1, CellType::Code, window, cx);
            self.focus_cell_editor(new_ix, window, cx);
        } else if advance {
            if ix + 1 < self.cells.len() {
                self.selected_cell = ix + 1;
                self.focus_cell_editor(ix + 1, window, cx);
            } else {
                let new_ix = self.insert_cell_at(ix + 1, CellType::Code, window, cx);
                self.focus_cell_editor(new_ix, window, cx);
            }
        }
        cx.notify();
    }

    fn run_all_cells(&mut self, cx: &mut Context<Self>) {
        self.run_queue.clear();
        for ix in 0..self.cells.len() {
            if self.cells[ix].cell_type == CellType::Markdown && self.cells[ix].editing_markdown {
                self.finish_editing_markdown(ix, cx);
            } else if self.cells[ix].cell_type == CellType::Code {
                let id = self.cells[ix].id.clone();
                self.cells[ix].queued = true;
                self.run_queue.push_back(id);
            }
        }
        if self.kernel.is_none()
            && let Some(runtime) = self
                .active_runtime
                .clone()
                .or_else(|| self.available_runtimes.first().cloned())
        {
            self.connect_runtime(runtime, cx);
        } else {
            self.dispatch_next_queued_cell(cx);
        }
        cx.notify();
    }

    fn interrupt_kernel(&mut self, cx: &mut Context<Self>) {
        self.run_queue.clear();
        for cell in &mut self.cells {
            cell.queued = false;
        }
        if let Some(kernel) = &self.kernel {
            if let Err(error) = kernel.interrupt() {
                self.status_message = Some(format!("Interrupt failed: {error:#}").into());
            } else {
                self.status_message = Some("Interrupting execution...".into());
            }
        }
        cx.notify();
    }

    fn restart_kernel(&mut self, run_all_after: bool, cx: &mut Context<Self>) {
        let Some(runtime) = self
            .active_runtime
            .clone()
            .or_else(|| self.available_runtimes.first().cloned())
        else {
            self.status_message = Some("No Python runtime available".into());
            cx.notify();
            return;
        };
        for cell in &mut self.cells {
            cell.execution_count = None;
            cell.last_duration_ms = None;
            cell.last_ok = None;
        }
        self.connect_runtime(runtime, cx);
        if run_all_after {
            for cell in &mut self.cells {
                if cell.cell_type == CellType::Code {
                    cell.queued = true;
                    self.run_queue.push_back(cell.id.clone());
                }
            }
        }
        cx.notify();
    }

    fn clear_all_outputs(&mut self, cx: &mut Context<Self>) {
        for cell in &mut self.cells {
            cell.outputs.clear();
            cell.execution_count = None;
            cell.last_duration_ms = None;
            cell.last_ok = None;
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    fn insert_cell_at(
        &mut self,
        index: usize,
        cell_type: CellType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let clamped = index.min(self.cells.len());
        let raw_cell = match cell_type {
            CellType::Code => NotebookCell::new_code(""),
            CellType::Markdown => NotebookCell::new_markdown(""),
            CellType::Raw => NotebookCell::new_code(""),
        };
        let state = self.build_cell_state(raw_cell, cell_type == CellType::Markdown, window, cx);
        self.cells.insert(clamped, state);
        self.selected_cell = clamped;
        self.mark_dirty(cx);
        cx.notify();
        clamped
    }

    fn delete_cell(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.cells.len() <= 1 || index >= self.cells.len() {
            return;
        }
        self.cells.remove(index);
        if self.selected_cell >= self.cells.len() {
            self.selected_cell = self.cells.len() - 1;
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    fn move_cell(&mut self, index: usize, delta: isize, cx: &mut Context<Self>) {
        let target = index as isize + delta;
        if target < 0 || (target as usize) >= self.cells.len() {
            return;
        }
        let target = target as usize;
        self.cells.swap(index, target);
        if self.selected_cell == index {
            self.selected_cell = target;
        } else if self.selected_cell == target {
            self.selected_cell = index;
        }
        self.mark_dirty(cx);
        cx.notify();
    }

    fn toggle_cell_type(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(existing) = self.cells.get(index) else {
            return;
        };
        let text = existing.editor.read(cx).text(cx);
        let new_type = match existing.cell_type {
            CellType::Code => CellType::Markdown,
            CellType::Markdown | CellType::Raw => CellType::Code,
        };
        let mut cell = match new_type {
            CellType::Code => NotebookCell::new_code(text),
            CellType::Markdown => NotebookCell::new_markdown(text),
            CellType::Raw => NotebookCell::new_code(text),
        };
        cell.id = existing.id.clone();
        let rebuilt = self.build_cell_state(cell, new_type == CellType::Markdown, window, cx);
        self.cells[index] = rebuilt;
        self.mark_dirty(cx);
        cx.notify();
    }

    fn finish_editing_markdown(&mut self, index: usize, cx: &mut Context<Self>) {
        let registry = Some(self.project.read(cx).languages().clone());
        let Some(cell) = self.cells.get_mut(index) else {
            return;
        };
        if cell.cell_type != CellType::Markdown {
            return;
        }
        let text = cell.editor.read(cx).text(cx);
        let md_text = if text.trim().is_empty() {
            SharedString::from("*Empty text cell — double-click to edit*")
        } else {
            SharedString::from(text)
        };
        cell.markdown_preview = Some(cx.new(|cx| Markdown::new(md_text, registry, None, cx)));
        cell.editing_markdown = false;
        cx.notify();
    }

    fn focus_cell_editor(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cell) = self.cells.get_mut(index) {
            self.selected_cell = index;
            if cell.cell_type == CellType::Markdown {
                cell.editing_markdown = true;
            }
            cell.editor.read(cx).focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        self.document.update(cx, |doc, cx| doc.set_dirty(true, cx));
        cx.emit(ItemEvent::Edit);
        cx.emit(ItemEvent::UpdateTab);
    }

    fn snapshot_notebook_file(&self, cx: &App) -> NotebookFile {
        let cells = self
            .cells
            .iter()
            .map(|cell| {
                let text = cell.editor.read(cx).text(cx);
                NotebookCell {
                    id: cell.id.clone(),
                    cell_type: cell.cell_type,
                    source: MultilineString::new(text),
                    metadata: cell.metadata.clone(),
                    execution_count: if cell.cell_type == CellType::Code {
                        cell.execution_count
                    } else {
                        None
                    },
                    outputs: if cell.cell_type == CellType::Code {
                        Some(cell.outputs.clone())
                    } else {
                        None
                    },
                    extra: cell.extra.clone(),
                }
            })
            .collect();

        NotebookFile {
            cells,
            metadata: self.notebook_metadata.clone(),
            nbformat: self.nbformat,
            nbformat_minor: self.nbformat_minor,
            extra: self.notebook_extra.clone(),
        }
    }

    fn save_notebook(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let snapshot = self.snapshot_notebook_file(cx);
        let abs_path = self.document.read(cx).abs_path().to_path_buf();
        let doc = self.document.clone();
        self.status_message = Some("Saving notebook...".into());
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move { snapshot.save_atomic(&abs_path) })
                .await?;
            doc.update(cx, |doc, cx| doc.set_dirty(false, cx));
            if this
                .update(cx, |this, cx| {
                    this.status_message = Some("Saved .ipynb".into());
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

    fn collect_toc_headings(&self, cx: &App) -> Vec<TocHeading> {
        let mut headings = Vec::new();
        for (cell_index, cell) in self.cells.iter().enumerate() {
            if cell.cell_type != CellType::Markdown {
                continue;
            }
            let text = cell.editor.read(cx).text(cx);
            for line in text.lines() {
                let trimmed = line.trim_start();
                let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
                if (1..=4).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                    let title = trimmed[hashes + 1..].trim().to_string();
                    if !title.is_empty() {
                        headings.push(TocHeading {
                            cell_index,
                            level: hashes,
                            title,
                        });
                    }
                }
            }
        }
        headings
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
        let shift = event.keystroke.modifiers.shift;
        let alt = event.keystroke.modifiers.alt;

        if key == "enter" && shift && ctrl {
            self.run_all_cells(cx);
            cx.stop_propagation();
            return;
        }
        if key == "enter" && shift {
            self.run_selected_cell(true, false, window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "enter" && ctrl {
            self.run_selected_cell(false, false, window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "enter" && alt {
            self.run_selected_cell(false, true, window, cx);
            cx.stop_propagation();
            return;
        }
        if key == "s" && ctrl {
            self.save_notebook(cx).detach_and_log_err(cx);
            cx.stop_propagation();
            return;
        }
        if key == "escape" {
            if self.show_runtime_picker {
                self.show_runtime_picker = false;
            }
            if let Some(cell) = self.cells.get(self.selected_cell)
                && cell.cell_type == CellType::Markdown
                && cell.editing_markdown
            {
                self.finish_editing_markdown(self.selected_cell, cx);
            }
            self.focus_handle.focus(window, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }

        // Command-mode shortcuts only when the notebook container itself has focus (not inside a cell Editor).
        if !self.focus_handle.is_focused(window) {
            return;
        }
        match key {
            "down" | "j" => {
                if self.selected_cell + 1 < self.cells.len() {
                    self.selected_cell += 1;
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "up" | "k" => {
                if self.selected_cell > 0 {
                    self.selected_cell -= 1;
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "enter" => {
                self.focus_cell_editor(self.selected_cell, window, cx);
                cx.stop_propagation();
            }
            "a" => {
                let ix = self.insert_cell_at(self.selected_cell, CellType::Code, window, cx);
                self.focus_cell_editor(ix, window, cx);
                cx.stop_propagation();
            }
            "b" => {
                let ix = self.insert_cell_at(self.selected_cell + 1, CellType::Code, window, cx);
                self.focus_cell_editor(ix, window, cx);
                cx.stop_propagation();
            }
            "m" => {
                if self.cells.get(self.selected_cell).is_some_and(|c| c.cell_type == CellType::Code)
                {
                    self.toggle_cell_type(self.selected_cell, window, cx);
                }
                cx.stop_propagation();
            }
            "y" => {
                if self
                    .cells
                    .get(self.selected_cell)
                    .is_some_and(|c| c.cell_type == CellType::Markdown)
                {
                    self.toggle_cell_type(self.selected_cell, window, cx);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dirty = self.document.read(cx).dirty;
        let is_busy = self.kernel_status == KernelStatus::Busy;
        let (bg, border, dot_color) = {
            let theme = cx.theme();
            let status = theme.status();
            let dot = match self.kernel_status {
                KernelStatus::Idle => status.created,
                KernelStatus::Busy | KernelStatus::Connecting => status.warning,
                KernelStatus::Disconnected => status.error,
            };
            (
                theme.colors().toolbar_background,
                theme.colors().border_variant,
                dot,
            )
        };

        let runtime_pill_label = match (&self.active_runtime, &self.kernel_python_version) {
            (Some(rt), Some(ver)) => {
                if self.kernel_rss_mb > 0.0 {
                    format!("{} • Py {} • {:.0} MB", rt.label, ver, self.kernel_rss_mb)
                } else {
                    format!("{} • Py {}", rt.label, ver)
                }
            }
            (Some(rt), None) => format!("{} (starting...)", rt.label),
            (None, _) => "No Python Runtime".to_string(),
        };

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
                    .gap_1()
                    .child(
                        ui::Button::new("nb-add-code", "+ Code")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let ix = this.insert_cell_at(
                                    this.selected_cell + 1,
                                    CellType::Code,
                                    window,
                                    cx,
                                );
                                this.focus_cell_editor(ix, window, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("nb-add-md", "+ Text")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let ix = this.insert_cell_at(
                                    this.selected_cell + 1,
                                    CellType::Markdown,
                                    window,
                                    cx,
                                );
                                this.focus_cell_editor(ix, window, cx);
                            })),
                    )
                    .child(div().w(px(1.0)).h(px(16.0)).mx_1().bg(border))
                    .child(
                        ui::Button::new("nb-run-all", "▶ Run All")
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_all_cells(cx);
                            })),
                    )
                    .when(is_busy, |this| {
                        this.child(
                            ui::Button::new("nb-interrupt", "■ Stop")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.interrupt_kernel(cx);
                                })),
                        )
                    })
                    .child(
                        ui::Button::new("nb-restart", "↻ Restart")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.restart_kernel(false, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("nb-clear-all", "Clear Outputs")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_all_outputs(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        ui::Button::new("nb-toc", "TOC")
                            .style(if self.show_toc {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_toc = !this.show_toc;
                                cx.notify();
                            })),
                    )
                    .child(
                        ui::Button::new(
                            "nb-vars",
                            format!("Vars ({})", self.variables.len()),
                        )
                        .style(if self.show_variables {
                            ButtonStyle::Tinted(ui::TintColor::Accent)
                        } else {
                            ButtonStyle::Subtle
                        })
                        .label_size(LabelSize::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_variables = !this.show_variables;
                            cx.notify();
                        })),
                    )
                    .child(
                        h_flex()
                            .id("nb-runtime-pill")
                            .px_2p5()
                            .py_1()
                            .gap_1p5()
                            .items_center()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_runtime_picker = !this.show_runtime_picker;
                                cx.notify();
                            }))
                            .child(div().size(px(8.0)).rounded_full().bg(dot_color))
                            .child(
                                Label::new(runtime_pill_label)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Default),
                            ),
                    )
                    .child(
                        ui::Button::new("nb-save", if is_dirty { "Save •" } else { "Saved" })
                            .style(if is_dirty {
                                ButtonStyle::Filled
                            } else {
                                ButtonStyle::Subtle
                            })
                            .label_size(LabelSize::XSmall)
                            .disabled(!is_dirty)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_notebook(cx).detach_and_log_err(cx);
                            })),
                    ),
            )
    }

    fn render_runtime_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.show_runtime_picker {
            return None;
        }
        let (bg, border, active_bg) = {
            let colors = cx.theme().colors();
            (
                colors.surface_background,
                colors.border_variant,
                colors.element_selected,
            )
        };

        let mut list = v_flex()
            .w_full()
            .px_4()
            .py_2()
            .gap_1p5()
            .bg(bg)
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new("Auto-Detected Python Runtimes (click to switch)")
                            .size(LabelSize::XSmall)
                            .color(Color::Accent),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                ui::Button::new("nb-rt-restart-run-all", "Restart & Run All")
                                    .style(ButtonStyle::Subtle)
                                    .label_size(LabelSize::XSmall)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_runtime_picker = false;
                                        this.restart_kernel(true, cx);
                                    })),
                            )
                            .child(
                                ui::Button::new("nb-rt-close", "Close")
                                    .style(ButtonStyle::Subtle)
                                    .label_size(LabelSize::XSmall)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_runtime_picker = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );

        for (ix, rt) in self.available_runtimes.iter().enumerate() {
            let is_active = self
                .active_runtime
                .as_ref()
                .is_some_and(|cur| cur.executable == rt.executable);
            let runtime_clone = rt.clone();
            list = list.child(
                h_flex()
                    .id(("nb-rt-choice", ix))
                    .w_full()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .justify_between()
                    .cursor_pointer()
                    .when(is_active, |this| this.bg(active_bg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.show_runtime_picker = false;
                        this.connect_runtime(runtime_clone.clone(), cx);
                    }))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Label::new(if is_active { "●" } else { "○" })
                                    .size(LabelSize::XSmall)
                                    .color(if is_active { Color::Accent } else { Color::Muted }),
                            )
                            .child(
                                Label::new(rt.display_badge())
                                    .size(LabelSize::Small)
                                    .color(Color::Default),
                            )
                            .when(rt.is_project_local, |this| {
                                this.child(
                                    Label::new("Project")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                )
                            }),
                    )
                    .child(
                        Label::new(rt.executable.display().to_string())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            );
        }

        Some(list.into_any_element())
    }

    fn render_toc_sidebar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.show_toc {
            return None;
        }
        let headings = self.collect_toc_headings(cx);
        let (bg, border, selected_bg) = {
            let colors = cx.theme().colors();
            (
                colors.panel_background,
                colors.border_variant,
                colors.element_selected,
            )
        };

        let mut panel = v_flex()
            .w(px(230.0))
            .h_full()
            .flex_shrink_0()
            .bg(bg)
            .border_r_1()
            .border_color(border)
            .p_3()
            .gap_1p5()
            .child(
                Label::new("Table of Contents")
                    .size(LabelSize::Small)
                    .color(Color::Accent),
            );

        if headings.is_empty() {
            panel = panel.child(
                Label::new("Add # Markdown headings to build an outline.")
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            );
        } else {
            for (ix, heading) in headings.into_iter().enumerate() {
                let indent = px(((heading.level.saturating_sub(1)) * 12) as f32);
                let target_cell = heading.cell_index;
                let is_active = self.selected_cell == target_cell;
                panel = panel.child(
                    div()
                        .id(("nb-toc-item", ix))
                        .w_full()
                        .pl(indent)
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(is_active, |this| this.bg(selected_bg))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_cell = target_cell;
                            cx.notify();
                        }))
                        .child(
                            Label::new(heading.title)
                                .size(LabelSize::XSmall)
                                .color(if is_active {
                                    Color::Accent
                                } else {
                                    Color::Default
                                }),
                        ),
                );
            }
        }

        Some(panel.into_any_element())
    }

    fn render_variables_sidebar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.show_variables {
            return None;
        }
        let (bg, border, card_bg) = {
            let colors = cx.theme().colors();
            (
                colors.panel_background,
                colors.border_variant,
                colors.surface_background,
            )
        };

        let mut panel = v_flex()
            .w(px(280.0))
            .h_full()
            .flex_shrink_0()
            .bg(bg)
            .border_l_1()
            .border_color(border)
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new("Variables")
                            .size(LabelSize::Small)
                            .color(Color::Accent),
                    )
                    .child(
                        Label::new(format!("{:.1} MB RSS", self.kernel_rss_mb))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            );

        if self.variables.is_empty() {
            panel = panel.child(
                Label::new("Run a code cell to inspect live Python variables.")
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            );
        } else {
            for var in &self.variables {
                let meta = if var.shape.is_empty() {
                    var.type_name.clone()
                } else {
                    format!("{} • {}", var.type_name, var.shape)
                };
                panel = panel.child(
                    v_flex()
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .bg(card_bg)
                        .border_1()
                        .border_color(border)
                        .gap_0p5()
                        .child(
                            h_flex()
                                .justify_between()
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(Label::new(var.name.clone()).size(LabelSize::XSmall)),
                                )
                                .child(
                                    Label::new(meta)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                ),
                        )
                        .child(
                            Label::new(var.preview.clone())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                );
            }
        }

        Some(panel.into_any_element())
    }

    fn render_insert_divider(&self, insert_index: usize, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().colors().border_variant;
        h_flex()
            .w_full()
            .py_0p5()
            .gap_2()
            .items_center()
            .child(div().flex_1().h(px(1.0)).bg(border))
            .child(
                ui::Button::new(("nb-ins-code", insert_index), "+ Code")
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::XSmall)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let ix = this.insert_cell_at(insert_index, CellType::Code, window, cx);
                        this.focus_cell_editor(ix, window, cx);
                    })),
            )
            .child(
                ui::Button::new(("nb-ins-md", insert_index), "+ Text")
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::XSmall)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let ix = this.insert_cell_at(insert_index, CellType::Markdown, window, cx);
                        this.focus_cell_editor(ix, window, cx);
                    })),
            )
            .child(div().flex_1().h(px(1.0)).bg(border))
            .into_any_element()
    }

    fn render_cell_card(
        &self,
        index: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cell = &self.cells[index];
        let is_selected = self.selected_cell == index;
        let is_code = cell.cell_type == CellType::Code;
        let is_running = cell.running;
        let is_queued = cell.queued;
        let has_outputs = !cell.outputs.is_empty();
        let outputs_collapsed = cell.outputs_collapsed;
        let editing_md = cell.editing_markdown;
        let cell_count = self.cells.len();

        let (card_bg, editor_bg, border_color, accent_color, ok_color, err_color, warn_color) = {
            let theme = cx.theme();
            let colors = theme.colors();
            let status = theme.status();
            (
                colors.surface_background,
                colors.editor_background,
                if is_selected {
                    colors.border_focused
                } else {
                    colors.border_variant
                },
                colors.border_focused,
                status.created,
                status.error,
                status.warning,
            )
        };

        let left_stripe_color = if is_running {
            warn_color
        } else if cell.last_ok == Some(false) {
            err_color
        } else if is_selected {
            accent_color
        } else {
            border_color
        };

        let exec_badge = if is_running {
            "[*]".to_string()
        } else if is_queued {
            "[…]".to_string()
        } else if let Some(count) = cell.execution_count {
            format!("[{count}]")
        } else {
            "[ ]".to_string()
        };

        let duration_label = cell.last_duration_ms.map(|ms| {
            let prefix = if cell.last_ok == Some(false) { "✕" } else { "✓" };
            if ms >= 1000 {
                format!("{prefix} {:.1}s", ms as f64 / 1000.0)
            } else {
                format!("{prefix} {ms}ms")
            }
        });

        let theme_settings = ThemeSettings::get_global(cx);
        let font = theme_settings.buffer_font.clone();
        let font_size = theme_settings.buffer_font_size(cx);

        let cell_toolbar = h_flex()
            .gap_0p5()
            .items_center()
            .when(!is_code && !editing_md, |this| {
                this.child(
                    ui::Button::new(("nb-md-edit", index), "Edit")
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::XSmall)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focus_cell_editor(index, window, cx);
                        })),
                )
            })
            .when(!is_code && editing_md, |this| {
                this.child(
                    ui::Button::new(("nb-md-done", index), "Render")
                        .style(ButtonStyle::Filled)
                        .label_size(LabelSize::XSmall)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.finish_editing_markdown(index, cx);
                            this.focus_handle.focus(window, cx);
                        })),
                )
            })
            .child(
                ui::Button::new(("nb-cell-up", index), "↑")
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::XSmall)
                    .disabled(index == 0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.move_cell(index, -1, cx);
                    })),
            )
            .child(
                ui::Button::new(("nb-cell-down", index), "↓")
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::XSmall)
                    .disabled(index + 1 >= cell_count)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.move_cell(index, 1, cx);
                    })),
            )
            .child(
                ui::Button::new(
                    ("nb-cell-type", index),
                    if is_code { "To Text" } else { "To Code" },
                )
                .style(ButtonStyle::Subtle)
                .label_size(LabelSize::XSmall)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_cell_type(index, window, cx);
                })),
            )
            .when(has_outputs, |this| {
                this.child(
                    ui::Button::new(
                        ("nb-cell-collapse", index),
                        if outputs_collapsed { "Show Output" } else { "Hide" },
                    )
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::XSmall)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(c) = this.cells.get_mut(index) {
                            c.outputs_collapsed = !c.outputs_collapsed;
                            cx.notify();
                        }
                    })),
                )
                .child(
                    ui::Button::new(("nb-cell-clear", index), "Clear")
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(c) = this.cells.get_mut(index) {
                                c.outputs.clear();
                                this.mark_dirty(cx);
                                cx.notify();
                            }
                        })),
                )
            })
            .child(
                ui::Button::new(("nb-cell-del", index), "✕")
                    .style(ButtonStyle::Subtle)
                    .label_size(LabelSize::XSmall)
                    .disabled(cell_count <= 1)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.delete_cell(index, cx);
                    })),
            );

        let main_content: AnyElement = if is_code {
            div()
                .w_full()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(editor_bg)
                .border_1()
                .border_color(border_color)
                .child(cell.editor.clone())
                .into_any_element()
        } else if editing_md {
            div()
                .w_full()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(editor_bg)
                .border_1()
                .border_color(accent_color)
                .child(cell.editor.clone())
                .into_any_element()
        } else if let Some(md_entity) = &cell.markdown_preview {
            let md_style = MarkdownStyle::themed(MarkdownFont::Preview, window, cx);
            div()
                .id(("nb-md-preview", index))
                .w_full()
                .px_2()
                .py_1()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.selected_cell = index;
                        if event.click_count >= 2 {
                            this.focus_cell_editor(index, window, cx);
                        } else {
                            cx.notify();
                        }
                    }),
                )
                .child(MarkdownElement::new(md_entity.clone(), md_style))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let output_block = if is_code && has_outputs && !outputs_collapsed {
            Some(
                div()
                    .w_full()
                    .pt_2()
                    .child(render_outputs_list(
                        &cell.id,
                        &cell.outputs,
                        &font,
                        font_size,
                        cx,
                    )),
            )
        } else {
            None
        };

        let gutter = if is_code {
            v_flex()
                .w(px(62.0))
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .pt_1()
                .child(
                    div()
                        .id(("nb-play-btn", index))
                        .size(px(30.0))
                        .rounded_full()
                        .bg(if is_running { warn_color } else { editor_bg })
                        .border_1()
                        .border_color(if is_running { warn_color } else { border_color })
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_cell = index;
                            if this.cells.get(index).is_some_and(|c| c.running) {
                                this.interrupt_kernel(cx);
                            } else {
                                this.enqueue_cell_run(index, cx);
                            }
                        }))
                        .child(
                            Label::new(if is_running { "■" } else { "▶" })
                                .size(LabelSize::XSmall)
                                .color(if is_running {
                                    Color::Default
                                } else {
                                    Color::Accent
                                }),
                        ),
                )
                .child(
                    Label::new(exec_badge)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .when_some(duration_label, |this, dur| {
                    this.child(
                        div()
                            .text_color(if cell.last_ok == Some(false) {
                                err_color
                            } else {
                                ok_color
                            })
                            .child(Label::new(dur).size(LabelSize::XSmall)),
                    )
                })
                .into_any_element()
        } else {
            div()
                .w(px(62.0))
                .flex_shrink_0()
                .pt_1()
                .flex()
                .justify_center()
                .child(Label::new("MD").size(LabelSize::XSmall).color(Color::Muted))
                .into_any_element()
        };

        v_flex()
            .id(("nb-cell-card", index))
            .w_full()
            .rounded_lg()
            .bg(if is_code { card_bg } else { editor_bg })
            .border_1()
            .border_l_4()
            .border_color(if is_selected {
                left_stripe_color
            } else {
                border_color
            })
            .px_2p5()
            .py_2()
            .gap_1p5()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.selected_cell != index {
                        this.selected_cell = index;
                        cx.notify();
                    }
                }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Label::new(if is_code {
                            format!("Code • Cell {}", index + 1)
                        } else {
                            format!("Text • Cell {}", index + 1)
                        })
                        .size(LabelSize::XSmall)
                        .color(if is_selected {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                    .child(cell_toolbar),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .child(gutter)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(main_content)
                            .children(output_block),
                    ),
            )
            .into_any_element()
    }
}

impl Focusable for NotebookView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for NotebookView {}

impl Render for NotebookView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (canvas_bg, status_bg, border) = {
            let colors = cx.theme().colors();
            (
                colors.editor_background,
                colors.status_bar_background,
                colors.border_variant,
            )
        };

        let mut notebook_column = v_flex()
            .w_full()
            .max_w(px(1040.0))
            .mx_auto()
            .px_5()
            .py_4()
            .gap_2()
            .child(self.render_insert_divider(0, cx));

        for index in 0..self.cells.len() {
            notebook_column = notebook_column
                .child(self.render_cell_card(index, window, cx))
                .child(self.render_insert_divider(index + 1, cx));
        }

        let footer_text = self.status_message.clone().unwrap_or_else(|| {
            SharedString::from(format!(
                "{} cells  •  Shift+Enter run & advance  •  Ctrl+Enter run  •  Ctrl+S save",
                self.cells.len()
            ))
        });

        v_flex()
            .id("notebook-view")
            .key_context("NotebookView")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(canvas_bg)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_action(cx.listener(|this, _: &Run, window, cx| {
                this.run_selected_cell(false, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RunAndAdvance, window, cx| {
                this.run_selected_cell(true, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RunCellAndInsertBelow, window, cx| {
                this.run_selected_cell(false, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &RunAll, _, cx| {
                this.run_all_cells(cx);
            }))
            .on_action(cx.listener(|this, _: &InterruptKernel, _, cx| {
                this.interrupt_kernel(cx);
            }))
            .on_action(cx.listener(|this, _: &RestartKernel, _, cx| {
                this.restart_kernel(false, cx);
            }))
            .on_action(cx.listener(|this, _: &RestartAndRunAll, _, cx| {
                this.restart_kernel(true, cx);
            }))
            .on_action(cx.listener(|this, _: &ClearOutputs, _, cx| {
                this.clear_all_outputs(cx);
            }))
            .on_action(cx.listener(|this, _: &AddCodeBlock, window, cx| {
                let ix = this.insert_cell_at(this.selected_cell + 1, CellType::Code, window, cx);
                this.focus_cell_editor(ix, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AddMarkdownBlock, window, cx| {
                let ix =
                    this.insert_cell_at(this.selected_cell + 1, CellType::Markdown, window, cx);
                this.focus_cell_editor(ix, window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteCell, _, cx| {
                this.delete_cell(this.selected_cell, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveCellUp, _, cx| {
                this.move_cell(this.selected_cell, -1, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveCellDown, _, cx| {
                this.move_cell(this.selected_cell, 1, cx);
            }))
            .on_action(cx.listener(|this, _: &NotebookMoveUp, _, cx| {
                if this.selected_cell > 0 {
                    this.selected_cell -= 1;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &NotebookMoveDown, _, cx| {
                if this.selected_cell + 1 < this.cells.len() {
                    this.selected_cell += 1;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &EnterEditMode, window, cx| {
                this.focus_cell_editor(this.selected_cell, window, cx);
            }))
            .on_action(cx.listener(|this, _: &EnterCommandMode, window, cx| {
                if let Some(cell) = this.cells.get(this.selected_cell)
                    && cell.cell_type == CellType::Markdown
                    && cell.editing_markdown
                {
                    this.finish_editing_markdown(this.selected_cell, cx);
                }
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleTableOfContents, _, cx| {
                this.show_toc = !this.show_toc;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleVariableInspector, _, cx| {
                this.show_variables = !this.show_variables;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleRuntimePicker, _, cx| {
                this.show_runtime_picker = !this.show_runtime_picker;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SaveNotebook, _, cx| {
                this.save_notebook(cx).detach_and_log_err(cx);
            }))
            .child(self.render_toolbar(cx))
            .children(self.render_runtime_picker(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .children(self.render_toc_sidebar(cx))
                    .child(
                        div()
                            .id("nb-scroll-canvas")
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(notebook_column),
                    )
                    .children(self.render_variables_sidebar(cx)),
            )
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1()
                    .justify_between()
                    .bg(status_bg)
                    .border_t_1()
                    .border_color(border)
                    .child(Label::new(footer_text).size(LabelSize::XSmall).color(Color::Muted))
                    .child(
                        Label::new("Shift+Enter Run & Next  •  Ctrl+Enter Run  •  Esc Command Mode")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
    }
}

impl Item for NotebookView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.document
            .read(cx)
            .abs_path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned().into())
            .unwrap_or_else(|| "Notebook.ipynb".into())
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

    fn is_dirty(&self, cx: &App) -> bool {
        self.document.read(cx).dirty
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
        self.save_notebook(cx)
    }

    fn reload(
        &mut self,
        _project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let abs_path = self.document.read(cx).abs_path().to_path_buf();
        match NotebookFile::load_from_path(&abs_path) {
            Ok(reloaded) => {
                self.cells.clear();
                for cell in reloaded.cells {
                    let state = self.build_cell_state(cell, false, window, cx);
                    self.cells.push(state);
                }
                self.selected_cell = self.selected_cell.min(self.cells.len().saturating_sub(1));
                self.document.update(cx, |doc, cx| doc.set_dirty(false, cx));
                cx.emit(ItemEvent::UpdateTab);
                cx.notify();
                Task::ready(Ok(()))
            }
            Err(error) => Task::ready(Err(error)),
        }
    }
}

impl ProjectItem for NotebookView {
    type Item = NotebookDocument;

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
