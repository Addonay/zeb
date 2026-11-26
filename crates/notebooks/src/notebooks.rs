pub mod ipynb;
pub mod lsp;
pub mod output_view;
pub mod runtime;

use crate::ipynb::{CellOutput, CellType, MultilineString, NotebookCell, NotebookFile};
use crate::lsp::{NotebookCompletionProvider, NotebookLspSession};
use crate::output_view::render_outputs_list;
use crate::runtime::{KernelEvent, NotebookKernel, PythonRuntime, VariableInfo, discover_runtimes};

use anyhow::Result;
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, BoxShadow, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled, Subscription, Task,
    TimedTransformation, Transformation, Window, actions, div, point, px, svg,
};
use icons::file_icons::FileIcons;
use language::language_settings::SoftWrap;
use language::zed_actions::notebook::{
    AddCodeBlock, AddMarkdownBlock, ClearOutputs, DeleteCell, EnterCommandMode, EnterEditMode,
    InterruptKernel, MoveCellDown, MoveCellUp, NotebookMoveDown, NotebookMoveUp, RestartKernel,
    Run, RunAll, RunAndAdvance,
};
use language::{Buffer, Language, LanguageName, Toolchain};
use project::markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use project::{Project, ProjectEntryId, ProjectPath};
use serde_json::{Map, Value};
use settings::{AutosaveSetting, RegisterSetting, Settings as _};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use theme::ActiveTheme as _;
use theme::theme_settings::ThemeSettings;
use ui::{
    ButtonStyle, ContextMenu, Icon, IconButton, IconButtonShape, IconName, IconPosition, IconSize,
    Label, LabelSize, PopoverMenu, PopoverMenuHandle, h_flex, prelude::*, v_flex,
};
use workspace::editor::{Editor, EditorMode, SizingBehavior};
use workspace::item::{Item, ItemEvent, ProjectItem, SaveOptions, TabContentParams};
use workspace::multi_buffer::MultiBuffer;
use workspace::{ItemSettings, OpenOptions, Pane, Workspace, WorkspaceSettings};

#[derive(Clone, Debug, RegisterSetting)]
pub struct NotebookSettings {
    pub left_margin: f32,
    pub max_width: Option<f32>,
    pub show_line_numbers: bool,
    pub wrap_markdown: bool,
}

impl settings::Settings for NotebookSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let nb = content.notebook.as_ref();
        Self {
            left_margin: nb
                .and_then(|s| s.left_margin)
                .unwrap_or(48.0)
                .clamp(0.0, 320.0),
            max_width: nb.and_then(|s| s.max_width).filter(|w| *w >= 480.0),
            show_line_numbers: nb.and_then(|s| s.show_line_numbers).unwrap_or(false),
            wrap_markdown: nb.and_then(|s| s.wrap_markdown).unwrap_or(true),
        }
    }
}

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
        log::error!(
            "notebooks: failed to create {}: {error:#}",
            candidate.display()
        );
        return;
    }
    workspace
        .open_abs_path(candidate, OpenOptions::default(), window, cx)
        .detach_and_log_err(cx);
}

pub struct NotebookDocument {
    abs_path: PathBuf,
    project_path: ProjectPath,
    project: Entity<Project>,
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
        let project_clone = project.clone();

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
                    project: project_clone,
                    entry_id,
                    initial_notebook: notebook,
                    dirty: false,
                })
            }))
        }))
    }

    fn entry_id(&self, cx: &App) -> Option<ProjectEntryId> {
        self.entry_id.or_else(|| {
            self.project
                .read(cx)
                .entry_for_path(&self.project_path, cx)
                .map(|entry| entry.id)
        })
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
    started_at: Option<Instant>,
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

struct CellRenderInfo {
    visible: bool,
    heading_level: Option<usize>,
    is_folded: bool,
    hidden_children: usize,
    hidden_running: bool,
}

pub struct NotebookView {
    document: Entity<NotebookDocument>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    runtime_menu_handle: PopoverMenuHandle<ContextMenu>,
    cells: Vec<NotebookCellState>,
    selected_cell: usize,
    folded_headings: HashSet<String>,
    notebook_metadata: Map<String, Value>,
    notebook_extra: Map<String, Value>,
    nbformat: u32,
    nbformat_minor: u32,

    python_language: Option<Arc<Language>>,
    markdown_language: Option<Arc<Language>>,
    lsp_session: Option<Arc<NotebookLspSession>>,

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

    _kernel_event_task: Option<Task<()>>,
    _elapsed_ticker_task: Option<Task<()>>,
    _autosave_task: Option<Task<()>>,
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
        let runtime_menu_handle = PopoverMenuHandle::default();

        let initial = document.read(cx).initial_notebook.clone();
        let notebook_metadata = initial.metadata;
        let notebook_extra = initial.extra;
        let nbformat = initial.nbformat;
        let nbformat_minor = initial.nbformat_minor;

        let focus_out_sub = cx.on_focus_out(&focus_handle, window, |this, _, _window, cx| {
            let autosave = WorkspaceSettings::get_global(cx).autosave;
            if matches!(
                autosave,
                AutosaveSetting::OnFocusChange | AutosaveSetting::OnWindowChange
            ) && this.document.read(cx).dirty
            {
                this.save_notebook(cx).detach_and_log_err(cx);
            }
        });

        let settings_sub = cx.observe_global::<settings::SettingsStore>(|this, cx| {
            let nb_settings = NotebookSettings::get_global(cx);
            let show_line_numbers = nb_settings.show_line_numbers;
            let wrap_markdown = nb_settings.wrap_markdown;
            for cell in &this.cells {
                let is_code = cell.cell_type == CellType::Code;
                cell.editor.update(cx, |editor, cx| {
                    if is_code {
                        editor.set_show_gutter(show_line_numbers, cx);
                        editor.set_show_line_numbers(show_line_numbers, cx);
                        editor.set_soft_wrap_mode(SoftWrap::None, cx);
                    } else {
                        editor.set_soft_wrap_mode(
                            if wrap_markdown {
                                SoftWrap::EditorWidth
                            } else {
                                SoftWrap::None
                            },
                            cx,
                        );
                    }
                });
            }
            cx.notify();
        });

        let mut view = Self {
            document,
            project,
            focus_handle,
            scroll_handle,
            runtime_menu_handle,
            cells: Vec::new(),
            selected_cell: 0,
            folded_headings: HashSet::new(),
            notebook_metadata,
            notebook_extra,
            nbformat,
            nbformat_minor,
            python_language: None,
            markdown_language: None,
            lsp_session: None,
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
            _kernel_event_task: None,
            _elapsed_ticker_task: None,
            _autosave_task: None,
            _runtime_discovery_task: Task::ready(()),
            _language_load_task: Task::ready(()),
            _subscriptions: vec![focus_out_sub, settings_sub],
        };

        for cell in initial.cells {
            let state = view.build_cell_state(cell, false, window, cx);
            view.cells.push(state);
        }
        if view.cells.is_empty() {
            let state = view.build_cell_state(NotebookCell::new_code(""), false, window, cx);
            view.cells.push(state);
        }

        // Start cross-cell virtual `.py` LSP session (ty + ruff) for autocomplete across all cells.
        view.init_lsp_session(cx);
        view._language_load_task = view.spawn_load_languages(cx);
        view._runtime_discovery_task = view.spawn_auto_runtime_detection(cx);
        view
    }

    fn code_cell_buffers(&self) -> Vec<(String, Entity<Buffer>)> {
        self.cells
            .iter()
            .filter(|c| c.cell_type == CellType::Code)
            .map(|c| (c.id.clone(), c.buffer.clone()))
            .collect()
    }

    fn init_lsp_session(&mut self, cx: &mut Context<Self>) {
        let project_path = self.document.read(cx).project_path().clone();
        let code_cells = self.code_cell_buffers();
        self.lsp_session = NotebookLspSession::new(
            self.project.clone(),
            &project_path,
            self.python_language.clone(),
            code_cells,
            cx,
        );
        self.attach_completion_providers(cx);
    }

    fn attach_completion_providers(&self, cx: &mut Context<Self>) {
        let Some(session) = &self.lsp_session else {
            return;
        };
        for cell in &self.cells {
            if cell.cell_type == CellType::Code {
                let provider = Rc::new(NotebookCompletionProvider::new(
                    cell.id.clone(),
                    Arc::clone(session),
                ));
                cell.editor.update(cx, |editor, _| {
                    editor.set_completion_provider(Some(provider));
                });
            }
        }
    }

    fn sync_lsp_cells(&self, cx: &mut Context<Self>) {
        if let Some(session) = &self.lsp_session {
            session.update_cell_list(self.code_cell_buffers(), cx);
        }
    }

    fn build_cell_state(
        &self,
        cell: NotebookCell,
        edit_markdown_immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> NotebookCellState {
        let source_text = cell.source.0;
        let nb_settings = NotebookSettings::get_global(cx);
        let show_line_numbers = nb_settings.show_line_numbers;
        let wrap_markdown = nb_settings.wrap_markdown;
        let cell_id = cell.id.clone();
        let is_code = cell.cell_type == CellType::Code;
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
        let lsp_session_opt = if is_code {
            self.lsp_session.clone()
        } else {
            None
        };
        let cell_id_for_provider = cell_id.clone();

        // Use full EditorMode with SizeByContent so cells match normal Zed buffer font size,
        // Enter/Tab/Ctrl+/ editing behavior, auto-indent, brackets, and full LSP completions!
        let editor = cx.new(|cx| {
            let mut ed = Editor::new(
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: true,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::SizeByContent,
                },
                multi_buffer,
                project_opt,
                window,
                cx,
            );
            ed.set_vertical_scroll_margin(0, cx);
            ed.set_show_gutter(is_code && show_line_numbers, cx);
            ed.set_show_line_numbers(is_code && show_line_numbers, cx);
            ed.set_show_git_diff_gutter(false, cx);
            ed.set_show_code_actions(false, cx);
            ed.set_show_wrap_guides(false, cx);
            ed.set_show_indent_guides(is_code, cx);
            if is_code {
                // Code cells scroll horizontally rather than wrapping.
                ed.set_soft_wrap_mode(SoftWrap::None, cx);
                ed.set_placeholder_text("Write Python code...", window, cx);
                if let Some(session) = lsp_session_opt {
                    ed.set_completion_provider(Some(Rc::new(NotebookCompletionProvider::new(
                        cell_id_for_provider,
                        session,
                    ))));
                }
            } else {
                ed.set_soft_wrap_mode(
                    if wrap_markdown {
                        SoftWrap::EditorWidth
                    } else {
                        SoftWrap::None
                    },
                    cx,
                );
                ed.set_placeholder_text("Write Markdown text...", window, cx);
            }
            ed
        });

        let markdown_preview = if cell.cell_type == CellType::Markdown {
            let registry = Some(self.project.read(cx).languages().clone());
            let md_text = if source_text.trim().is_empty() {
                SharedString::from("*Double-click to edit text cell*")
            } else {
                SharedString::from(source_text.clone())
            };
            Some(cx.new(|cx| Markdown::new(md_text, registry, None, cx)))
        } else {
            None
        };

        let editing_markdown = cell.cell_type == CellType::Markdown
            && (edit_markdown_immediately || source_text.trim().is_empty());

        let is_markdown = cell.cell_type == CellType::Markdown;
        let editor_sub = cx.observe(&buffer, move |this, _, cx| {
            if is_markdown {
                this.refresh_markdown_preview_by_id(&cell_id, cx);
            } else if let Some(session) = &this.lsp_session {
                session.sync_now(cx);
            }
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
            started_at: None,
            queued: false,
            last_duration_ms: None,
            last_ok: None,
            metadata: cell.metadata,
            extra: cell.extra,
            _editor_sub: editor_sub,
        }
    }

    fn refresh_markdown_preview_by_id(&mut self, cell_id: &str, cx: &mut Context<Self>) {
        let registry = Some(self.project.read(cx).languages().clone());
        let Some(cell) = self.cells.iter_mut().find(|c| c.id == cell_id) else {
            return;
        };
        let text = cell.editor.read(cx).text(cx);
        let md_text = if text.trim().is_empty() {
            SharedString::from("*Double-click to edit text cell*")
        } else {
            SharedString::from(text)
        };
        cell.markdown_preview = Some(cx.new(|cx| Markdown::new(md_text, registry, None, cx)));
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
                    if let Some(lang) = &py_lang {
                        if let Some(session) = &this.lsp_session {
                            session.set_language(lang.clone(), cx);
                        } else {
                            this.init_lsp_session(cx);
                        }
                    }
                    for cell in &this.cells {
                        match cell.cell_type {
                            CellType::Code => {
                                if let Some(lang) = &py_lang {
                                    cell.buffer.update(cx, |buf, cx| {
                                        buf.set_language(Some(lang.clone()), cx)
                                    });
                                }
                            }
                            CellType::Markdown => {
                                if let Some(lang) = &md_lang {
                                    cell.buffer.update(cx, |buf, cx| {
                                        buf.set_language(Some(lang.clone()), cx)
                                    });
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

        let instant_runtimes = discover_runtimes(notebook_dir.as_deref(), &[], None);
        if let Some(best) = instant_runtimes.first().cloned() {
            self.available_runtimes = instant_runtimes;
            self.connect_runtime(best, cx);
        }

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
        self._elapsed_ticker_task = None;
        self.active_exec = None;
        self.run_queue.clear();
        for cell in &mut self.cells {
            cell.running = false;
            cell.started_at = None;
            cell.queued = false;
        }
        self.variables.clear();
        self.kernel_status = KernelStatus::Connecting;
        self.active_runtime = Some(runtime.clone());
        cx.notify();

        let working_dir = self
            .document
            .read(cx)
            .abs_path()
            .parent()
            .map(Path::to_path_buf);

        match NotebookKernel::start(runtime, working_dir.as_deref()) {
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
                log::error!("notebooks: runtime failed to start: {error:#}");
                self.kernel_status = KernelStatus::Disconnected;
                cx.notify();
            }
        }
    }

    fn start_elapsed_ticker(&mut self, cx: &mut Context<Self>) {
        self._elapsed_ticker_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.kernel_status == KernelStatus::Busy {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    return;
                }
            }
        }));
    }

    fn handle_kernel_event(&mut self, event: KernelEvent, cx: &mut Context<Self>) {
        match event {
            KernelEvent::Ready {
                python_version,
                rss_mb,
                ..
            } => {
                self.kernel_python_version = Some(python_version);
                self.kernel_rss_mb = rss_mb;
                self.kernel_status = KernelStatus::Idle;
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
                self._elapsed_ticker_task = None;
                if let Some((active_id, cell_id)) = self.active_exec.take()
                    && active_id == exec_id
                    && let Some(cell) = self.cells.iter_mut().find(|c| c.id == cell_id)
                {
                    cell.running = false;
                    cell.started_at = None;
                    cell.execution_count = Some(execution_count);
                    cell.last_duration_ms = Some(duration_ms);
                    cell.last_ok = Some(ok);
                    self.mark_dirty(cx);
                }
                self.kernel_status = KernelStatus::Idle;
                if ok {
                    self.dispatch_next_queued_cell(cx);
                } else {
                    self.run_queue.clear();
                    for cell in &mut self.cells {
                        cell.queued = false;
                    }
                }
            }
            KernelEvent::Exited { .. } => {
                self.kernel_status = KernelStatus::Disconnected;
                self._elapsed_ticker_task = None;
                self.active_exec = None;
                self.run_queue.clear();
                for cell in &mut self.cells {
                    cell.running = false;
                    cell.started_at = None;
                    cell.queued = false;
                }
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
            return;
        };

        let exec_id = self.next_exec_id;
        self.next_exec_id += 1;

        let cell = &mut self.cells[cell_ix];
        cell.queued = false;
        cell.running = true;
        cell.started_at = Some(Instant::now());
        cell.outputs.clear();
        cell.outputs_collapsed = false;
        cell.last_ok = None;

        self.active_exec = Some((exec_id, next_cell_id));
        self.kernel_status = KernelStatus::Busy;
        self.start_elapsed_ticker(cx);

        if let Err(error) = kernel.execute(exec_id, &code) {
            self.cells[cell_ix].running = false;
            self.cells[cell_ix].started_at = None;
            self.cells[cell_ix].last_ok = Some(false);
            self.cells[cell_ix].outputs.push(CellOutput::Error {
                ename: "KernelError".to_string(),
                evalue: format!("{error:#}"),
                traceback: Vec::new(),
            });
            self.active_exec = None;
            self._elapsed_ticker_task = None;
            self.kernel_status = KernelStatus::Disconnected;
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

    fn run_selected_cell(
        &mut self,
        advance: bool,
        insert_below: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ix = self.focused_or_selected_cell(window, cx);
        if ix >= self.cells.len() {
            return;
        }
        self.selected_cell = ix;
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
        if let Some(kernel) = &self.kernel
            && let Err(error) = kernel.interrupt()
        {
            log::warn!("notebooks: interrupt failed: {error:#}");
        }
        cx.notify();
    }

    fn restart_kernel(&mut self, run_all_after: bool, cx: &mut Context<Self>) {
        let Some(runtime) = self
            .active_runtime
            .clone()
            .or_else(|| self.available_runtimes.first().cloned())
        else {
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
        self.sync_lsp_cells(cx);
        self.mark_dirty(cx);
        cx.notify();
        clamped
    }

    fn delete_cell(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.cells.len() <= 1 || index >= self.cells.len() {
            return;
        }
        let removed = self.cells.remove(index);
        self.folded_headings.remove(&removed.id);
        if self.selected_cell >= self.cells.len() {
            self.selected_cell = self.cells.len() - 1;
        }
        self.sync_lsp_cells(cx);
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
        self.sync_lsp_cells(cx);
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
        self.folded_headings.remove(&cell.id);
        let rebuilt = self.build_cell_state(cell, new_type == CellType::Markdown, window, cx);
        self.cells[index] = rebuilt;
        self.sync_lsp_cells(cx);
        self.mark_dirty(cx);
        cx.notify();
    }

    fn apply_markdown_snippet(
        &mut self,
        index: usize,
        snippet: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cell) = self.cells.get(index) else {
            return;
        };
        cell.editor.update(cx, |editor, cx| {
            editor.insert(snippet, window, cx);
        });
        let id = cell.id.clone();
        self.refresh_markdown_preview_by_id(&id, cx);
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
            SharedString::from("*Double-click to edit text cell*")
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

    fn toggle_fold_section(&mut self, cell_id: &str, cx: &mut Context<Self>) {
        if !self.folded_headings.remove(cell_id) {
            self.folded_headings.insert(cell_id.to_string());
        }
        cx.notify();
    }

    fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        self.document.update(cx, |doc, cx| doc.set_dirty(true, cx));
        cx.emit(ItemEvent::Edit);
        cx.emit(ItemEvent::UpdateTab);

        if let AutosaveSetting::AfterDelay { milliseconds } =
            WorkspaceSettings::get_global(cx).autosave
        {
            let delay = Duration::from_millis(milliseconds.0);
            self._autosave_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                if let Ok(save_task) = this.update(cx, |this, cx| {
                    if this.document.read(cx).dirty {
                        Some(this.save_notebook(cx))
                    } else {
                        None
                    }
                }) && let Some(save_task) = save_task
                {
                    if let Err(error) = save_task.await {
                        log::error!("notebooks: autosave failed: {error:#}");
                    }
                }
            }));
        }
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

        cx.spawn(async move |this, cx| {
            cx.background_spawn(async move { snapshot.save_atomic(&abs_path) })
                .await?;
            doc.update(cx, |doc, cx| doc.set_dirty(false, cx));
            if this
                .update(cx, |_, cx| {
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

    fn cell_heading_level(cell: &NotebookCellState, cx: &App) -> Option<usize> {
        if cell.cell_type != CellType::Markdown {
            return None;
        }
        let text = cell.editor.read(cx).text(cx);
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                return Some(hashes);
            }
            return None;
        }
        None
    }

    fn compute_render_info(&self, cx: &App) -> Vec<CellRenderInfo> {
        let count = self.cells.len();
        let levels: Vec<Option<usize>> = self
            .cells
            .iter()
            .map(|c| Self::cell_heading_level(c, cx))
            .collect();

        let mut infos: Vec<CellRenderInfo> = (0..count)
            .map(|i| CellRenderInfo {
                visible: true,
                heading_level: levels[i],
                is_folded: levels[i].is_some() && self.folded_headings.contains(&self.cells[i].id),
                hidden_children: 0,
                hidden_running: false,
            })
            .collect();

        let mut i = 0;
        while i < count {
            if infos[i].visible
                && infos[i].is_folded
                && let Some(level) = infos[i].heading_level
            {
                let mut hidden = 0usize;
                let mut any_running = false;
                let mut j = i + 1;
                while j < count {
                    if let Some(next_level) = levels[j]
                        && next_level <= level
                    {
                        break;
                    }
                    infos[j].visible = false;
                    hidden += 1;
                    if self.cells[j].running || self.cells[j].queued {
                        any_running = true;
                    }
                    j += 1;
                }
                infos[i].hidden_children = hidden;
                infos[i].hidden_running = any_running;
                i = j;
            } else {
                i += 1;
            }
        }
        infos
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

    fn focused_or_selected_cell(&self, window: &Window, cx: &App) -> usize {
        for (index, cell) in self.cells.iter().enumerate() {
            if cell.editor.read(cx).focus_handle(cx).is_focused(window) {
                return index;
            }
        }
        self.selected_cell
    }

    fn is_cell_focused(&self, index: usize, window: &Window, cx: &App) -> bool {
        self.focused_or_selected_cell(window, cx) == index
    }

    /// Only handles notebook command-mode navigation when the notebook container itself has focus,
    /// leaving all typing, Enter, Tab, autocomplete, and editing shortcuts untouched for cell Editors.
    fn handle_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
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
                if self
                    .cells
                    .get(self.selected_cell)
                    .is_some_and(|c| c.cell_type == CellType::Code)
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

    fn render_runtime_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dot_color = {
            let status = cx.theme().status();
            match self.kernel_status {
                KernelStatus::Idle => status.created,
                KernelStatus::Busy | KernelStatus::Connecting => status.warning,
                KernelStatus::Disconnected => status.error,
            }
        };

        let runtime_pill_label = match (&self.active_runtime, &self.kernel_python_version) {
            (Some(rt), Some(ver)) => {
                if self.kernel_rss_mb > 0.0 {
                    format!("{} • Py {} • {:.0} MB", rt.label, ver, self.kernel_rss_mb)
                } else {
                    format!("{} • Py {}", rt.label, ver)
                }
            }
            (Some(rt), None) => format!("{} (connecting...)", rt.label),
            (None, _) => "No Runtime".to_string(),
        };

        let runtimes = self.available_runtimes.clone();
        let active_exe = self
            .active_runtime
            .as_ref()
            .map(|rt| rt.executable.clone());
        let view_weak = cx.weak_entity();
        let border = cx.theme().colors().border_variant;

        PopoverMenu::new("nb-runtime-popover")
            .anchor(gpui::Anchor::TopRight)
            .with_handle(self.runtime_menu_handle.clone())
            .trigger(
                ui::ButtonLike::new("nb-runtime-pill")
                    .style(ButtonStyle::Subtle)
                    .child(
                        h_flex()
                            .px_2()
                            .py_0p5()
                            .gap_1p5()
                            .items_center()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .child(div().size(px(8.0)).rounded_full().bg(dot_color))
                            .child(Label::new(runtime_pill_label).size(LabelSize::Small)),
                    ),
            )
            .menu(move |window, cx| {
                let runtimes = runtimes.clone();
                let active_exe = active_exe.clone();
                let view_weak = view_weak.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    menu = menu.header("Python Runtimes");
                    if runtimes.is_empty() {
                        menu = menu.entry("No Python runtime found", None, |_, _| {});
                    } else {
                        for rt in runtimes {
                            let is_active = active_exe
                                .as_ref()
                                .is_some_and(|exe| exe == &rt.executable);
                            let label = if rt.is_project_local {
                                format!("{} — Project", rt.display_badge())
                            } else {
                                rt.display_badge()
                            };
                            let rt_clone = rt.clone();
                            let view_for_click = view_weak.clone();
                            menu = menu.toggleable_entry(
                                label,
                                is_active,
                                IconPosition::Start,
                                None,
                                move |_, cx| {
                                    if view_for_click
                                        .update(cx, |this, cx| {
                                            this.connect_runtime(rt_clone.clone(), cx);
                                        })
                                        .is_err()
                                    {
                                        log::debug!("notebooks: view dropped before runtime switch");
                                    }
                                },
                            );
                        }
                    }

                    let view_restart = view_weak.clone();
                    let view_restart_all = view_weak.clone();
                    menu.separator()
                        .entry("Restart Runtime", None, move |_, cx| {
                            if view_restart
                                .update(cx, |this, cx| {
                                    this.restart_kernel(false, cx);
                                })
                                .is_err()
                            {
                                log::debug!("notebooks: view dropped before restart");
                            }
                        })
                        .entry("Restart & Run All", None, move |_, cx| {
                            if view_restart_all
                                .update(cx, |this, cx| {
                                    this.restart_kernel(true, cx);
                                })
                                .is_err()
                            {
                                log::debug!("notebooks: view dropped before restart & run all");
                            }
                        })
                }))
            })
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_busy = self.kernel_status == KernelStatus::Busy;
        let border = cx.theme().colors().border_variant;

        h_flex()
            .w_full()
            .flex_shrink_0()
            .px_4()
            .py_1p5()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        ui::Button::new("nb-add-code", "+ Code")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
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
                            .label_size(LabelSize::Small)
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
                        ui::Button::new("nb-run-all", "Run all")
                            .start_icon(Icon::new(IconName::PlayFilled).size(IconSize::Small))
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_all_cells(cx);
                            })),
                    )
                    .when(is_busy, |this| {
                        this.child(
                            ui::Button::new("nb-interrupt", "Stop")
                                .start_icon(Icon::new(IconName::Stop).size(IconSize::Small))
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.interrupt_kernel(cx);
                                })),
                        )
                    })
                    .child(
                        ui::Button::new("nb-restart", "Restart")
                            .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.restart_kernel(false, cx);
                            })),
                    )
                    .child(
                        ui::Button::new("nb-clear-all", "Clear outputs")
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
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
                        IconButton::new("nb-toc", IconName::ListTree)
                            .icon_size(IconSize::Small)
                            .style(if self.show_toc {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_toc = !this.show_toc;
                                cx.notify();
                            })),
                    )
                    .child(
                        ui::Button::new("nb-vars", format!("Vars ({})", self.variables.len()))
                            .style(if self.show_variables {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_variables = !this.show_variables;
                                cx.notify();
                            })),
                    )
                    .child(self.render_runtime_menu(cx)),
            )
    }

    fn render_toc_sidebar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.show_toc {
            return None;
        }
        let headings = self.collect_toc_headings(cx);
        let (border, selected_bg) = {
            let colors = cx.theme().colors();
            (colors.border_variant, colors.element_selected)
        };

        let mut panel = v_flex()
            .w(px(240.0))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(border)
            .p_3()
            .gap_1p5()
            .child(
                Label::new("Table of contents")
                    .size(LabelSize::Default)
                    .color(Color::Muted),
            );

        if headings.is_empty() {
            panel = panel.child(
                Label::new("Add # headings in text cells.")
                    .size(LabelSize::Small)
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
                                .size(LabelSize::Small)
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
        let (border, card_bg) = {
            let colors = cx.theme().colors();
            (colors.border_variant, colors.surface_background)
        };

        let mut panel = v_flex()
            .w(px(290.0))
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(border)
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new("Variables")
                            .size(LabelSize::Default)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(format!("{:.1} MB", self.kernel_rss_mb))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            );

        if self.variables.is_empty() {
            panel = panel.child(
                Label::new("Run a code cell to inspect variables.")
                    .size(LabelSize::Small)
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
                                        .child(Label::new(var.name.clone()).size(LabelSize::Small)),
                                )
                                .child(
                                    Label::new(meta)
                                        .size(LabelSize::Small)
                                        .color(Color::Accent),
                                ),
                        )
                        .child(
                            Label::new(var.preview.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                );
            }
        }

        Some(panel.into_any_element())
    }

    fn render_hover_insert_gap(&self, insert_index: usize, cx: &mut Context<Self>) -> AnyElement {
        let (border, pill_bg) = {
            let colors = cx.theme().colors();
            (colors.border_variant, colors.elevated_surface_background)
        };
        let group_name = SharedString::from(format!("nb-insert-gap-{insert_index}"));

        h_flex()
            .id(("nb-gap-zone", insert_index))
            .group(group_name.clone())
            .w_full()
            .min_w_0()
            .pl(px(96.0))
            .h(px(26.0))
            .items_center()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .opacity(0.0)
                    .group_hover(group_name, |style| style.opacity(1.0))
                    .child(div().flex_1().h(px(1.0)).bg(border))
                    .child(
                        h_flex()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(pill_bg)
                            .border_1()
                            .border_color(border)
                            .child(
                                ui::Button::new(("nb-ins-code", insert_index), "+ Code")
                                    .style(ButtonStyle::Subtle)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let ix = this.insert_cell_at(
                                            insert_index,
                                            CellType::Code,
                                            window,
                                            cx,
                                        );
                                        this.focus_cell_editor(ix, window, cx);
                                    })),
                            )
                            .child(
                                ui::Button::new(("nb-ins-md", insert_index), "+ Text")
                                    .style(ButtonStyle::Subtle)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let ix = this.insert_cell_at(
                                            insert_index,
                                            CellType::Markdown,
                                            window,
                                            cx,
                                        );
                                        this.focus_cell_editor(ix, window, cx);
                                    })),
                            ),
                    )
                    .child(div().flex_1().h(px(1.0)).bg(border)),
            )
            .into_any_element()
    }

    fn render_focused_cell_actions(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let cell = &self.cells[index];
        let is_code = cell.cell_type == CellType::Code;
        let editing_md = cell.editing_markdown;
        let has_outputs = !cell.outputs.is_empty();
        let outputs_collapsed = cell.outputs_collapsed;
        let cell_count = self.cells.len();

        let (pill_bg, border) = {
            let colors = cx.theme().colors();
            (colors.elevated_surface_background, colors.border_variant)
        };

        h_flex()
            .px_1p5()
            .py_0p5()
            .gap_1()
            .items_center()
            .rounded_md()
            .bg(pill_bg)
            .border_1()
            .border_color(border)
            .child(
                IconButton::new(("nb-act-up", index), IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .shape(IconButtonShape::Square)
                    .disabled(index == 0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.move_cell(index, -1, cx);
                    })),
            )
            .child(
                IconButton::new(("nb-act-down", index), IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .shape(IconButtonShape::Square)
                    .disabled(index + 1 >= cell_count)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.move_cell(index, 1, cx);
                    })),
            )
            .when(!is_code && !editing_md, |this| {
                this.child(
                    IconButton::new(("nb-act-edit", index), IconName::Pencil)
                        .icon_size(IconSize::Small)
                        .shape(IconButtonShape::Square)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focus_cell_editor(index, window, cx);
                        })),
                )
            })
            .when(is_code && has_outputs, |this| {
                this.child(
                    IconButton::new(
                        ("nb-act-toggle-out", index),
                        if outputs_collapsed {
                            IconName::Eye
                        } else {
                            IconName::EyeOff
                        },
                    )
                    .icon_size(IconSize::Small)
                    .shape(IconButtonShape::Square)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(c) = this.cells.get_mut(index) {
                            c.outputs_collapsed = !c.outputs_collapsed;
                            cx.notify();
                        }
                    })),
                )
                .child(
                    IconButton::new(("nb-act-clear-out", index), IconName::Close)
                        .icon_size(IconSize::Small)
                        .shape(IconButtonShape::Square)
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
                IconButton::new(("nb-act-del", index), IconName::Trash)
                    .icon_size(IconSize::Small)
                    .shape(IconButtonShape::Square)
                    .disabled(cell_count <= 1)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.delete_cell(index, cx);
                    })),
            )
            .into_any_element()
    }

    fn build_notebook_markdown_style(window: &Window, cx: &App) -> MarkdownStyle {
        let mut style = MarkdownStyle::themed(MarkdownFont::Preview, window, cx);
        let ui_font_size = ThemeSettings::get_global(cx).ui_font_size(cx);
        style.base_text_style.font_size = ui_font_size.into();
        style.base_text_style.line_height = gpui::relative(1.65);
        style
    }

    fn render_cell(
        &self,
        index: usize,
        info: &CellRenderInfo,
        wrap_markdown: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cell = &self.cells[index];
        let is_focused = self.is_cell_focused(index, window, cx);
        let is_code = cell.cell_type == CellType::Code;

        let theme_settings = ThemeSettings::get_global(cx);
        let font = theme_settings.buffer_font.clone();
        let font_size = theme_settings.buffer_font_size(cx);
        let gutter_font_size = px(f32::from(font_size) * 0.85);

        let (
            code_fill,
            border_idle,
            border_focused,
            ok_color,
            err_color,
            warn_color,
            text_color,
            muted_color,
        ) = {
            let theme = cx.theme();
            let colors = theme.colors();
            let status = theme.status();
            (
                colors.editor_background,
                colors.border_variant,
                colors.border_focused,
                status.created,
                status.error,
                status.warning,
                colors.text,
                colors.text_muted,
            )
        };

        let focus_glow = vec![BoxShadow {
            color: border_focused.alpha(0.32),
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(8.0),
            spread_radius: px(0.5),
            inset: false,
        }];

        if is_code {
            let is_running = cell.running;
            let is_queued = cell.queued;
            let has_outputs = !cell.outputs.is_empty();
            let outputs_collapsed = cell.outputs_collapsed;
            let cell_id = cell.id.clone();

            let exec_brackets = if is_running {
                "[*]".to_string()
            } else if is_queued {
                "[…]".to_string()
            } else if let Some(count) = cell.execution_count {
                format!("[{count}]")
            } else {
                "[ ]".to_string()
            };

            let time_under_brackets: Option<(String, gpui::Hsla)> = if is_running {
                let secs = cell
                    .started_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                Some((format!("{secs}s"), warn_color))
            } else if let Some(ms) = cell.last_duration_ms {
                let dur = if ms >= 1000 {
                    format!("{:.1}s", ms as f64 / 1000.0)
                } else {
                    format!("{}s", ms / 1000)
                };
                if cell.last_ok == Some(false) {
                    Some((format!("✕ {dur}"), err_color))
                } else {
                    Some((format!("✓ {dur}"), ok_color))
                }
            } else {
                None
            };

            // Outside left column: 30px circular Play/Stop button (animated when running) + [n] brackets + time under [n].
            let play_button: AnyElement = if is_running {
                div()
                    .id(("nb-play-btn", index))
                    .relative()
                    .size(px(30.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_cell = index;
                        this.interrupt_kernel(cx);
                    }))
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .path(IconName::ArrowCircle.path())
                                    .size(px(28.0))
                                    .text_color(border_focused)
                                    .with_timed_transformation(TimedTransformation::rotation(
                                        Duration::from_millis(900),
                                        Transformation::default(),
                                    )),
                            ),
                    )
                    .child(div().size(px(9.0)).rounded(px(2.0)).bg(text_color))
                    .into_any_element()
            } else {
                div()
                    .id(("nb-play-btn", index))
                    .size(px(30.0))
                    .rounded_full()
                    .border_1()
                    .border_color(if cell.last_ok == Some(false) {
                        err_color
                    } else if is_focused {
                        border_focused
                    } else {
                        border_idle
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_cell = index;
                        this.enqueue_cell_run(index, cx);
                    }))
                    .child(
                        Icon::new(IconName::PlayFilled)
                            .size(IconSize::Small)
                            .color(if cell.last_ok == Some(false) {
                                Color::Error
                            } else {
                                Color::Default
                            }),
                    )
                    .into_any_element()
            };

            let outside_left_column = h_flex()
                .w(px(96.0))
                .flex_shrink_0()
                .pt_2()
                .pr_3()
                .gap_2()
                .items_start()
                .justify_end()
                .child(play_button)
                .child(
                    v_flex()
                        .w(px(44.0))
                        .items_start()
                        .gap_0p5()
                        .pt(px(2.0))
                        .font(font.clone())
                        .text_size(gutter_font_size)
                        .child(
                            div()
                                .text_color(if cell.last_ok == Some(false) {
                                    err_color
                                } else {
                                    muted_color
                                })
                                .child(exec_brackets),
                        )
                        .when_some(time_under_brackets, |this, (label, color)| {
                            this.child(div().text_color(color).child(label))
                        }),
                );

            // Code block (top, ONLY filled element!) with native horizontal scrolling inside Editor.
            let code_card = div()
                .relative()
                .w_full()
                .min_w_0()
                .rounded_lg()
                .overflow_hidden()
                .bg(code_fill)
                .border_1()
                .border_color(if is_focused {
                    border_focused
                } else if cell.last_ok == Some(false) {
                    err_color.alpha(0.7)
                } else {
                    border_idle
                })
                .when(is_focused, |this| this.shadow(focus_glow.clone()))
                .px_3()
                .py_2p5()
                .child(cell.editor.clone());

            let attached_output: Option<AnyElement> = if has_outputs && !outputs_collapsed {
                Some(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .mt(px(-8.0))
                        .pt(px(16.0))
                        .pb_2p5()
                        .px_3()
                        .gap_2()
                        .items_start()
                        .border_l_1()
                        .border_r_1()
                        .border_b_1()
                        .border_color(if is_focused {
                            border_focused.alpha(0.75)
                        } else {
                            border_idle
                        })
                        .rounded_b_lg()
                        .child(
                            div().pt(px(1.0)).child(
                                IconButton::new(("nb-out-collapse", index), IconName::ChevronDown)
                                    .icon_size(IconSize::Small)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(c) = this.cells.get_mut(index) {
                                            c.outputs_collapsed = true;
                                            cx.notify();
                                        }
                                    })),
                            ),
                        )
                        .child(div().flex_1().min_w_0().overflow_hidden().child(
                            render_outputs_list(&cell_id, &cell.outputs, &font, font_size, cx),
                        ))
                        .into_any_element(),
                )
            } else if has_outputs && outputs_collapsed {
                Some(
                    h_flex()
                        .id(("nb-out-expand", index))
                        .w_full()
                        .min_w_0()
                        .mt(px(-8.0))
                        .pt(px(12.0))
                        .pb_1p5()
                        .px_3()
                        .gap_1p5()
                        .items_center()
                        .border_l_1()
                        .border_r_1()
                        .border_b_1()
                        .border_color(border_idle)
                        .rounded_b_lg()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(c) = this.cells.get_mut(index) {
                                c.outputs_collapsed = false;
                                cx.notify();
                            }
                        }))
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new("Output hidden (click to expand)")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .into_any_element(),
                )
            } else {
                None
            };

            return h_flex()
                .id(("nb-cell-row", index))
                .w_full()
                .min_w_0()
                .items_start()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if this.selected_cell != index {
                            this.selected_cell = index;
                            cx.notify();
                        }
                    }),
                )
                .child(outside_left_column)
                .child(
                    v_flex()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .child(code_card)
                        .children(attached_output)
                        .when(is_focused, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .top(px(-15.0))
                                    .right(px(12.0))
                                    .child(self.render_focused_cell_actions(index, cx)),
                            )
                        }),
                )
                .into_any_element();
        }

        // Markdown / Text cell
        let editing_md = cell.editing_markdown;
        let cell_id_for_fold = cell.id.clone();

        let outside_md_gutter = h_flex()
            .w(px(96.0))
            .flex_shrink_0()
            .pt_2()
            .pr_3()
            .justify_end()
            .when(info.heading_level.is_some(), |this| {
                let fold_id = cell_id_for_fold.clone();
                this.child(
                    IconButton::new(
                        ("nb-fold-btn", index),
                        if info.is_folded {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        },
                    )
                    .icon_size(IconSize::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_fold_section(&fold_id, cx);
                    })),
                )
            });

        let md_style = Self::build_notebook_markdown_style(window, cx);

        let md_body: AnyElement = if editing_md {
            let toolbar = h_flex()
                .w_full()
                .px_3()
                .py_1p5()
                .gap_1p5()
                .justify_between()
                .border_b_1()
                .border_color(border_idle)
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            ui::Button::new(("nb-md-h", index), "H")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_markdown_snippet(index, "## ", window, cx);
                                })),
                        )
                        .child(
                            ui::Button::new(("nb-md-b", index), "B")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_markdown_snippet(index, "**bold**", window, cx);
                                })),
                        )
                        .child(
                            ui::Button::new(("nb-md-i", index), "I")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_markdown_snippet(index, "*italic*", window, cx);
                                })),
                        )
                        .child(
                            ui::Button::new(("nb-md-code", index), "<>")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_markdown_snippet(index, "`code`", window, cx);
                                })),
                        )
                        .child(
                            ui::Button::new(("nb-md-list", index), "• List")
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_markdown_snippet(index, "\n- ", window, cx);
                                })),
                        ),
                )
                .child(
                    ui::Button::new(("nb-md-close", index), "Close")
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.finish_editing_markdown(index, cx);
                            this.focus_handle.focus(window, cx);
                        })),
                );

            v_flex()
                .w_full()
                .min_w_0()
                .rounded_lg()
                .overflow_hidden()
                .border_1()
                .border_color(border_focused)
                .shadow(focus_glow.clone())
                .child(toolbar)
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .px_3()
                                .py_2p5()
                                .child(cell.editor.clone()),
                        )
                        .child(div().w(px(1.0)).self_stretch().bg(border_idle))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .when(wrap_markdown, |this| this.overflow_hidden())
                                .when(!wrap_markdown, |this| this.whitespace_nowrap().overflow_x_hidden())
                                .px_4()
                                .py_2p5()
                                .when_some(cell.markdown_preview.clone(), |this, md_entity| {
                                    this.child(MarkdownElement::new(md_entity, md_style))
                                }),
                        ),
                )
                .into_any_element()
        } else {
            let folded_badge = if info.is_folded && info.hidden_children > 0 {
                let fold_id = cell_id_for_fold;
                let count_text = if info.hidden_children == 1 {
                    "1 cell hidden".to_string()
                } else {
                    format!("{} cells hidden", info.hidden_children)
                };
                Some(
                    h_flex()
                        .id(("nb-folded-pill", index))
                        .mt_2()
                        .gap_1p5()
                        .items_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_fold_section(&fold_id, cx);
                        }))
                        .when(info.hidden_running, |this| {
                            this.child(
                                svg()
                                    .path(IconName::ArrowCircle.path())
                                    .size(px(16.0))
                                    .text_color(border_focused)
                                    .with_timed_transformation(TimedTransformation::rotation(
                                        Duration::from_millis(900),
                                        Transformation::default(),
                                    )),
                            )
                        })
                        .child(
                            Icon::new(IconName::ArrowDownRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(count_text)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            } else {
                None
            };

            let preview_inner: AnyElement = if wrap_markdown {
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .when_some(cell.markdown_preview.clone(), |this, md_entity| {
                        this.child(MarkdownElement::new(md_entity, md_style))
                    })
                    .into_any_element()
            } else {
                div()
                    .id(("nb-md-hscroll", index))
                    .w_full()
                    .min_w_0()
                    .overflow_x_scroll()
                    .whitespace_nowrap()
                    .when_some(cell.markdown_preview.clone(), |this, md_entity| {
                        this.child(MarkdownElement::new(md_entity, md_style))
                    })
                    .into_any_element()
            };

            v_flex()
                .id(("nb-md-preview", index))
                .w_full()
                .min_w_0()
                .rounded_lg()
                .px_3()
                .py_2()
                .border_1()
                .border_color(if is_focused {
                    border_focused
                } else {
                    gpui::transparent_black()
                })
                .when(is_focused, |this| this.shadow(focus_glow.clone()))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.selected_cell = index;
                        if event.click_count >= 2 {
                            this.focus_cell_editor(index, window, cx);
                        } else {
                            this.focus_handle.focus(window, cx);
                            cx.notify();
                        }
                    }),
                )
                .child(preview_inner)
                .children(folded_badge)
                .into_any_element()
        };

        h_flex()
            .id(("nb-cell-row", index))
            .w_full()
            .min_w_0()
            .items_start()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.selected_cell != index {
                        this.selected_cell = index;
                        cx.notify();
                    }
                }),
            )
            .child(outside_md_gutter)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .child(md_body)
                    .when(is_focused, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(-15.0))
                                .right(px(12.0))
                                .child(self.render_focused_cell_actions(index, cx)),
                        )
                    }),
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
        let nb_settings = NotebookSettings::get_global(cx);
        let left_margin = nb_settings.left_margin;
        let max_width = nb_settings.max_width;
        let wrap_markdown = nb_settings.wrap_markdown;
        let render_infos = self.compute_render_info(cx);

        let mut notebook_column = v_flex()
            .w_full()
            .min_w_0()
            .when_some(max_width, |this, width| this.max_w(px(width)))
            .pl(px(left_margin))
            .pr(px(28.0))
            .pt_3()
            .pb(px(140.0))
            .child(self.render_hover_insert_gap(0, cx));

        for (index, info) in render_infos.iter().enumerate() {
            if !info.visible {
                continue;
            }
            notebook_column = notebook_column
                .child(self.render_cell(index, info, wrap_markdown, window, cx))
                .child(self.render_hover_insert_gap(index + 1, cx));
        }

        v_flex()
            .id("notebook-view")
            .key_context("NotebookView")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_w_0()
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
                let ix = this.focused_or_selected_cell(window, cx);
                this.selected_cell = ix;
                if let Some(cell) = this.cells.get(ix)
                    && cell.cell_type == CellType::Markdown
                    && cell.editing_markdown
                {
                    this.finish_editing_markdown(ix, cx);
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
            .on_action(cx.listener(|this, _: &ToggleRuntimePicker, window, cx| {
                this.runtime_menu_handle.toggle(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveNotebook, _, cx| {
                this.save_notebook(cx).detach_and_log_err(cx);
            }))
            .child(self.render_toolbar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_hidden()
                    .children(self.render_toc_sidebar(cx))
                    .child(
                        div()
                            .id("nb-scroll-canvas")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .overflow_x_hidden()
                            .track_scroll(&self.scroll_handle)
                            .child(notebook_column),
                    )
                    .children(self.render_variables_sidebar(cx)),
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
                self.sync_lsp_cells(cx);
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
