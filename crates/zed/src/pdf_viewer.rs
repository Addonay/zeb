use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Font, ListAlignment,
    ListOffset, ListState, ParentElement, Pixels, Render, RenderImage, ScrollHandle, Size, Styled,
    Subscription, Task, WeakEntity, Window, actions, canvas, div, img, list, px, size,
};
use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::InterpreterSettings,
    hayro_syntax::{LoadPdfError, Pdf},
    vello_cpu::color::palette::css::WHITE,
};
use icons::file_icons::FileIcons;
use persistence::PdfViewerDb;
use project::{Project, ProjectEntryId, ProjectPath};
use settings::Settings;
use theme::theme_settings::ThemeSettings;
use ui::{Tooltip, WithScrollbar as _, prelude::*};
use util::{ResultExt as _, paths::PathExt};
use workspace::{
    ItemId, ItemSettings, Pane, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
    WorkspaceId, delete_unloaded_items,
    editor::{EditorSettings, RevealInFileManager, items::entry_git_aware_label_color},
    invalid_item_view::InvalidItemView,
    item::{HighlightedText, Item, ItemHandle, ProjectItem, SerializableItem, TabContentParams},
};

actions!(
    pdf_viewer,
    [
        /// Zooms in on the PDF.
        ZoomIn,
        /// Zooms out of the PDF.
        ZoomOut,
        /// Resets the zoom to 100%.
        ResetZoom,
        /// Fits the page width to the view.
        FitToWidth,
        /// Scrolls to the next page.
        NextPage,
        /// Scrolls to the previous page.
        PreviousPage,
        /// Scrolls to the first page.
        FirstPage,
        /// Scrolls to the last page.
        LastPage,
        /// Scrolls up by a few lines.
        ScrollUp,
        /// Scrolls down by a few lines.
        ScrollDown,
        /// Scrolls up by one screen.
        ScrollPageUp,
        /// Scrolls down by one screen.
        ScrollPageDown,
    ]
);

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.2;
/// PDF lengths are in points, 72 to the inch, while the UI assumes 96 pixels to the inch.
const PIXELS_PER_POINT: f32 = 96.0 / 72.0;
/// Pages that would be larger than this are rendered smaller and stretched, since a deep zoom
/// would otherwise use hundreds of megabytes per page.
const MAX_RENDERED_SIDE: f32 = 6000.0;
const PAGE_GAP: Pixels = px(12.0);
const SCROLL_STEP: Pixels = px(60.0);

pub struct PdfItem {
    project_path: ProjectPath,
    abs_path: PathBuf,
    entry_id: Option<ProjectEntryId>,
    document: PdfDocument,
    reload_task: Option<Task<()>>,
    _project_subscription: Subscription,
}

#[derive(Clone)]
struct PdfDocument {
    pdf: Arc<Pdf>,
    /// The size of each page in points.
    page_sizes: Arc<[Size<f32>]>,
}

pub enum PdfItemEvent {
    Reloaded,
}

impl EventEmitter<PdfItemEvent> for PdfItem {}

impl PdfDocument {
    fn parse(bytes: Vec<u8>) -> Result<Self> {
        let pdf = Pdf::new(bytes).map_err(|error| match error {
            LoadPdfError::Decryption(_) => anyhow!("This PDF is protected by a password"),
            LoadPdfError::Invalid => anyhow!("This file is not a valid PDF"),
        })?;
        let page_sizes = pdf
            .pages()
            .iter()
            .map(|page| {
                let (width, height) = page.render_dimensions();
                size(width.max(1.0), height.max(1.0))
            })
            .collect();
        Ok(Self {
            pdf: Arc::new(pdf),
            page_sizes,
        })
    }

    fn render_page(&self, page_index: usize, scale: f32) -> Option<Arc<RenderImage>> {
        let page = self.pdf.pages().get(page_index)?;
        let pixmap = hayro::render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
        let mut pixels = pixmap.data_as_u8_slice().to_vec();
        // GPUI expects BGRA.
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let buffer = image::RgbaImage::from_raw(width, height, pixels)?;
        Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
    }
}

impl PdfItem {
    fn open(
        project: Entity<Project>,
        project_path: ProjectPath,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let Some(abs_path) = project.read(cx).absolute_path(&project_path, cx) else {
            return Task::ready(Err(anyhow!("The PDF's path could not be resolved")));
        };
        let fs = project.read(cx).fs().clone();
        let entry_id = project
            .read(cx)
            .entry_for_path(&project_path, cx)
            .map(|entry| entry.id);

        cx.spawn(async move |cx| {
            let document = cx
                .background_spawn({
                    let abs_path = abs_path.clone();
                    async move { PdfDocument::parse(fs.load_bytes(&abs_path).await?) }
                })
                .await?;
            Ok(cx.new(|cx| Self {
                _project_subscription: cx.subscribe(&project, Self::handle_project_event),
                project_path,
                abs_path,
                entry_id,
                document,
                reload_task: None,
            }))
        })
    }

    fn handle_project_event(
        &mut self,
        project: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        let project::Event::WorktreeUpdatedEntries(worktree_id, changes) = event else {
            return;
        };
        if *worktree_id != self.project_path.worktree_id
            || !changes.iter().any(|(path, _, change)| {
                *path == self.project_path.path && *change != project::PathChange::Removed
            })
        {
            return;
        }

        let fs = project.read(cx).fs().clone();
        let abs_path = self.abs_path.clone();
        self.reload_task = Some(cx.spawn(async move |this, cx| {
            // Tools that generate PDFs write them in several steps, so an unreadable file is
            // expected here. The next write triggers another reload.
            let document = cx
                .background_spawn(
                    async move { PdfDocument::parse(fs.load_bytes(&abs_path).await?) },
                )
                .await
                .log_err();
            if let Some(document) = document {
                this.update(cx, |this, cx| {
                    this.document = document;
                    cx.emit(PdfItemEvent::Reloaded);
                    cx.notify();
                })
                .ok();
            }
        }));
    }
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let abs_path = project.read(cx).absolute_path(path, cx)?;
        abs_path
            .extension()?
            .eq_ignore_ascii_case("pdf")
            .then(|| Self::open(project.clone(), path.clone(), cx))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Zoom {
    FitToWidth,
    Factor(f32),
}

struct RenderedPage {
    image: Arc<RenderImage>,
    scale: f32,
    generation: usize,
}

pub struct PdfView {
    pdf_item: Entity<PdfItem>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    list_state: ListState,
    horizontal_scroll_handle: ScrollHandle,
    viewport_size: Size<Pixels>,
    zoom: Zoom,
    rendered_pages: HashMap<usize, RenderedPage>,
    /// Incremented when the file changes, which makes the rendered pages stale.
    generation: usize,
    render_task: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl PdfView {
    fn new(
        pdf_item: Entity<PdfItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let page_count = pdf_item.read(cx).document.page_sizes.len();
        let subscriptions = [
            cx.subscribe(&pdf_item, |this, pdf_item, event, cx| match event {
                PdfItemEvent::Reloaded => {
                    let page_count = pdf_item.read(cx).document.page_sizes.len();
                    if page_count != this.list_state.item_count() {
                        let scroll_top = this.list_state.logical_scroll_top();
                        this.list_state.reset(page_count);
                        this.list_state.scroll_to(scroll_top);
                    } else {
                        this.list_state.remeasure();
                    }
                    this.generation += 1;
                    cx.notify();
                }
            }),
            cx.on_release_in(window, |this, window, _| {
                for (_, page) in this.rendered_pages.drain() {
                    window.drop_image(page.image).log_err();
                }
            }),
        ];

        Self {
            pdf_item,
            project,
            focus_handle: cx.focus_handle(),
            // Scrolling by a distance needs the height of the pages that were jumped over.
            list_state: ListState::new(page_count, ListAlignment::Top, px(200.0)).measure_all(),
            horizontal_scroll_handle: ScrollHandle::new(),
            viewport_size: Size::default(),
            zoom: Zoom::FitToWidth,
            rendered_pages: HashMap::default(),
            generation: 0,
            render_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn page_sizes<'a>(&self, cx: &'a App) -> &'a [Size<f32>] {
        &self.pdf_item.read(cx).document.page_sizes
    }

    fn page_count(&self, cx: &App) -> usize {
        self.page_sizes(cx).len()
    }

    fn zoom_factor(&self, cx: &App) -> f32 {
        match self.zoom {
            Zoom::Factor(factor) => factor,
            Zoom::FitToWidth => {
                let widest_page = self
                    .page_sizes(cx)
                    .iter()
                    .fold(1.0_f32, |widest, page| widest.max(page.width));
                let available = f32::from(self.viewport_size.width - PAGE_GAP * 2.0);
                (available / (widest_page * PIXELS_PER_POINT)).clamp(MIN_ZOOM, MAX_ZOOM)
            }
        }
    }

    fn displayed_page_size(&self, page_index: usize, cx: &App) -> Size<Pixels> {
        let scale = self.zoom_factor(cx) * PIXELS_PER_POINT;
        self.page_sizes(cx)
            .get(page_index)
            .map(|page| size(px(page.width * scale), px(page.height * scale)))
            .unwrap_or_default()
    }

    fn current_page(&self, cx: &App) -> usize {
        self.list_state
            .logical_scroll_top()
            .item_ix
            .min(self.page_count(cx).saturating_sub(1))
    }

    fn visible_pages(&self, cx: &App) -> std::ops::Range<usize> {
        let ListOffset {
            item_ix: start,
            offset_in_item,
        } = self.list_state.logical_scroll_top();
        let mut end = start;
        let mut bottom = -offset_in_item;
        while end < self.page_count(cx) && bottom < self.viewport_size.height {
            bottom += self.displayed_page_size(end, cx).height + PAGE_GAP;
            end += 1;
        }
        start..end
    }

    fn set_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        self.zoom = match zoom {
            Zoom::FitToWidth => Zoom::FitToWidth,
            Zoom::Factor(factor) => Zoom::Factor(factor.clamp(MIN_ZOOM, MAX_ZOOM)),
        };
        self.list_state.remeasure();
        cx.notify();
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Factor(self.zoom_factor(cx) * ZOOM_STEP), cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Factor(self.zoom_factor(cx) / ZOOM_STEP), cx);
    }

    fn reset_zoom(&mut self, _: &ResetZoom, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Factor(1.0), cx);
    }

    fn fit_to_width(&mut self, _: &FitToWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::FitToWidth, cx);
    }

    fn scroll_to_page(&mut self, page_index: usize, cx: &mut Context<Self>) {
        self.list_state.scroll_to(ListOffset {
            item_ix: page_index.min(self.page_count(cx).saturating_sub(1)),
            offset_in_item: px(0.0),
        });
        cx.notify();
    }

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to_page(self.current_page(cx) + 1, cx);
    }

    fn previous_page(&mut self, _: &PreviousPage, _: &mut Window, cx: &mut Context<Self>) {
        let scroll_top = self.list_state.logical_scroll_top();
        let page_index = if scroll_top.offset_in_item > px(1.0) {
            scroll_top.item_ix
        } else {
            scroll_top.item_ix.saturating_sub(1)
        };
        self.scroll_to_page(page_index, cx);
    }

    fn first_page(&mut self, _: &FirstPage, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to_page(0, cx);
    }

    fn last_page(&mut self, _: &LastPage, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to_page(usize::MAX, cx);
    }

    fn scroll_by(&mut self, distance: Pixels, cx: &mut Context<Self>) {
        self.list_state.scroll_by(distance);
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(-SCROLL_STEP, cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(SCROLL_STEP, cx);
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(-self.viewport_size.height * 0.9, cx);
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(self.viewport_size.height * 0.9, cx);
    }

    fn reveal_in_file_manager(
        &mut self,
        _: &RevealInFileManager,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let abs_path = self.pdf_item.read(cx).abs_path.clone();
        self.project
            .update(cx, |project, cx| project.reveal_path(&abs_path, cx));
    }

    /// Renders the pages near the viewport one at a time and drops the images of the others.
    fn update_rendered_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewport_size.width <= px(0.0) {
            return;
        }

        let visible = self.visible_pages(cx);
        let nearby = visible.start.saturating_sub(1)..(visible.end + 1).min(self.page_count(cx));
        let far_pages = self
            .rendered_pages
            .keys()
            .copied()
            .filter(|page_index| !nearby.contains(page_index))
            .collect::<Vec<_>>();
        for page_index in far_pages {
            if let Some(page) = self.rendered_pages.remove(&page_index) {
                window.drop_image(page.image).log_err();
            }
        }

        if self.render_task.is_some() {
            return;
        }

        let desired_scale = self.zoom_factor(cx) * PIXELS_PER_POINT * window.scale_factor();
        let next_page = visible.chain(nearby).find_map(|page_index| {
            let page_size = self.page_sizes(cx).get(page_index)?;
            let scale =
                desired_scale.min(MAX_RENDERED_SIDE / page_size.width.max(page_size.height));
            let is_current = self
                .rendered_pages
                .get(&page_index)
                .is_some_and(|page| page.scale == scale && page.generation == self.generation);
            (!is_current).then_some((page_index, scale))
        });
        let Some((page_index, scale)) = next_page else {
            return;
        };

        let document = self.pdf_item.read(cx).document.clone();
        let generation = self.generation;
        self.render_task = Some(cx.spawn_in(window, async move |this, cx| {
            let image = cx
                .background_spawn(async move { document.render_page(page_index, scale) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.render_task = None;
                let Some(image) = image else {
                    log::error!("failed to render page {} of a PDF", page_index + 1);
                    return;
                };
                let previous = this.rendered_pages.insert(
                    page_index,
                    RenderedPage {
                        image,
                        scale,
                        generation,
                    },
                );
                if let Some(previous) = previous {
                    window.drop_image(previous.image).log_err();
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn render_page(
        &mut self,
        page_index: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let page_size = self.displayed_page_size(page_index, cx);
        h_flex()
            .w_full()
            .h(page_size.height + PAGE_GAP)
            .pt(PAGE_GAP)
            .justify_center()
            .child(
                div()
                    .flex_none()
                    .w(page_size.width)
                    .h(page_size.height)
                    .bg(gpui::white())
                    .when_some(self.rendered_pages.get(&page_index), |this, page| {
                        this.child(img(page.image.clone()).size_full())
                    }),
            )
            .into_any_element()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_rendered_pages(window, cx);

        let scale = self.zoom_factor(cx) * PIXELS_PER_POINT;
        let content_width = self.page_sizes(cx).iter().fold(px(0.0), |widest, page| {
            widest.max(px(page.width * scale) + PAGE_GAP * 2.0)
        });
        let this = cx.weak_entity();

        div()
            .id("pdf-viewer")
            .track_focus(&self.focus_handle(cx))
            .key_context("PdfViewer")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::fit_to_width))
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::previous_page))
            .on_action(cx.listener(Self::first_page))
            .on_action(cx.listener(Self::last_page))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .on_action(cx.listener(Self::scroll_page_up))
            .on_action(cx.listener(Self::scroll_page_down))
            .on_action(cx.listener(Self::reveal_in_file_manager))
            .size_full()
            .relative()
            .bg(cx.theme().colors().editor_background)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let this = this.clone();
                        // The view can't be marked for another frame while it is being drawn.
                        window.defer(cx, move |_, cx| {
                            this.update(cx, |this, cx| {
                                if this.viewport_size != bounds.size {
                                    this.viewport_size = bounds.size;
                                    this.list_state.remeasure();
                                    cx.notify();
                                }
                            })
                            .ok();
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .id("pdf-pages")
                    .size_full()
                    .overflow_x_scroll()
                    .track_scroll(&self.horizontal_scroll_handle)
                    .child(
                        div()
                            .h_full()
                            .w(content_width.max(self.viewport_size.width))
                            .child(
                                list(self.list_state.clone(), cx.processor(Self::render_page))
                                    .size_full(),
                            ),
                    ),
            )
            .vertical_scrollbar_for(&self.list_state, window, cx)
    }
}

impl EventEmitter<()> for PdfView {}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for PdfView {
    type Event = ();

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.pdf_item.entity_id(), self.pdf_item.read(cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let abs_path = self.pdf_item.read(cx).abs_path.compact();
        Some(abs_path.to_string_lossy().into_owned().into())
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        let project = self.project.read(cx);
        let project_path = &self.pdf_item.read(cx).project_path;
        let entry = ItemSettings::get_global(cx)
            .git_status
            .then(|| project.entry_for_path(project_path, cx))
            .flatten();
        let label_color = match entry {
            Some(entry) => {
                let git_status = project
                    .git_store()
                    .read(cx)
                    .display_status_for_project_path(project_path, cx)
                    .map(|status| status.summary())
                    .unwrap_or_default();
                entry_git_aware_label_color(git_status, entry.is_ignored, params.selected)
            }
            None => params.text_color(),
        };

        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(label_color)
            .when(params.preview, |this| this.italic())
            .into_any_element()
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf_item
            .read(cx)
            .abs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(&self.pdf_item.read(cx).abs_path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if EditorSettings::get_global(cx).toolbar.breadcrumbs {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        let project = self.project.read(cx);
        let project_path = &self.pdf_item.read(cx).project_path;
        let mut path = project_path.path.to_rel_path_buf();
        if project.visible_worktrees(cx).count() > 1
            && let Some(worktree) = project.worktree_for_id(project_path.worktree_id, cx)
        {
            path = worktree.read(cx).root_name().join(&path);
        }

        Some((
            vec![HighlightedText {
                text: path.display(project.path_style(cx)).to_string().into(),
                highlights: vec![],
            }],
            Some(ThemeSettings::get_global(cx).buffer_font.clone()),
        ))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let zoom = self.zoom;
        let scroll_top = self.list_state.logical_scroll_top();
        let pdf_item = self.pdf_item.clone();
        let project = self.project.clone();
        Task::ready(Some(cx.new(|cx| {
            let mut this = Self::new(pdf_item, project, window, cx);
            this.zoom = zoom;
            this.list_state.scroll_to(scroll_top);
            this
        })))
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView> {
        Some(InvalidItemView::new(abs_path, is_local, error, window, cx))
    }
}

impl SerializableItem for PdfView {
    fn serialized_item_kind() -> &'static str {
        "PdfView"
    }

    fn deserialize(
        project: Entity<Project>,
        _: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = PdfViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let pdf_path = db
                .get_pdf_path(item_id, workspace_id)?
                .context("No PDF path found")?;
            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(pdf_path, false, cx)
                })
                .await
                .context("Path not found")?;
            let project_path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path: relative_path,
            };
            let pdf_item = cx
                .update(|_, cx| PdfItem::open(project.clone(), project_path, cx))?
                .await?;
            cx.update(|window, cx| cx.new(|cx| Self::new(pdf_item, project, window, cx)))
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = PdfViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "pdf_viewers", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let pdf_path = self.pdf_item.read(cx).abs_path.clone();
        let db = PdfViewerDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_pdf_path(item_id, workspace_id, pdf_path).await },
        ))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
    }
}

#[derive(Default)]
pub struct PdfViewToolbarControls {
    pdf_view: Option<Entity<PdfView>>,
    _subscription: Option<Subscription>,
}

impl PdfViewToolbarControls {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Render for PdfViewToolbarControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pdf_view) = self.pdf_view.clone() else {
            return div().into_any_element();
        };
        let (page, page_count, zoom, focus_handle) = {
            let pdf_view = pdf_view.read(cx);
            (
                pdf_view.current_page(cx) + 1,
                pdf_view.page_count(cx),
                pdf_view.zoom_factor(cx),
                pdf_view.focus_handle.clone(),
            )
        };
        let button = |id: &'static str,
                      icon: IconName,
                      label: &'static str,
                      action: Box<dyn gpui::Action>| {
            let focus_handle = focus_handle.clone();
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .aria_label(label)
                .tooltip({
                    let action = action.boxed_clone();
                    let focus_handle = focus_handle.clone();
                    move |_, cx| Tooltip::for_action_in(label, &*action, &focus_handle, cx)
                })
                .on_click(move |_, window, cx| {
                    focus_handle.dispatch_action(&*action, window, cx);
                })
        };

        h_flex()
            .gap_1()
            .child(
                Label::new(format!("{page} / {page_count}"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(button(
                "pdf-zoom-out",
                IconName::Dash,
                "Zoom Out",
                Box::new(ZoomOut),
            ))
            .child(
                Button::new("pdf-zoom-level", format!("{}%", (zoom * 100.0).round()))
                    .label_size(LabelSize::Small)
                    .tooltip({
                        let focus_handle = focus_handle.clone();
                        move |_, cx| {
                            Tooltip::for_action_in("Reset Zoom", &ResetZoom, &focus_handle, cx)
                        }
                    })
                    .on_click({
                        let focus_handle = focus_handle.clone();
                        move |_, window, cx| focus_handle.dispatch_action(&ResetZoom, window, cx)
                    }),
            )
            .child(button(
                "pdf-zoom-in",
                IconName::Plus,
                "Zoom In",
                Box::new(ZoomIn),
            ))
            .child(button(
                "pdf-fit-to-width",
                IconName::Maximize,
                "Fit to Width",
                Box::new(FitToWidth),
            ))
            .into_any_element()
    }
}

impl EventEmitter<ToolbarItemEvent> for PdfViewToolbarControls {}

impl ToolbarItemView for PdfViewToolbarControls {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.pdf_view = active_pane_item.and_then(|item| item.downcast::<PdfView>());
        self._subscription = self
            .pdf_view
            .as_ref()
            .map(|pdf_view| cx.observe(pdf_view, |_, _, cx| cx.notify()));
        cx.notify();

        if self.pdf_view.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

pub fn init(cx: &mut App) {
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        zed_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct PdfViewerDb(ThreadSafeConnection);

    impl Domain for PdfViewerDb {
        const NAME: &str = stringify!(PdfViewerDb);

        const MIGRATIONS: &[&str] = &[sql!(
                CREATE TABLE pdf_viewers (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    pdf_path BLOB,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
        )];
    }

    db::static_connection!(PdfViewerDb, [WorkspaceDb]);

    impl PdfViewerDb {
        query! {
            pub async fn save_pdf_path(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                pdf_path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO pdf_viewers(item_id, workspace_id, pdf_path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_pdf_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT pdf_path
                FROM pdf_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, VisualTestContext};
    use settings::SettingsStore;
    use util::rel_path::rel_path;

    /// Builds a PDF whose pages are 72 by 144 points and filled with the given RGB colors.
    fn test_pdf(page_colors: &[&str]) -> Vec<u8> {
        let kids = (0..page_colors.len())
            .map(|index| format!("{} 0 R", 3 + index * 2))
            .collect::<Vec<_>>()
            .join(" ");
        let mut pdf = format!(
            "%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
             2 0 obj\n<< /Type /Pages /Count {} /Kids [{kids}] >>\nendobj\n",
            page_colors.len()
        );
        for (index, color) in page_colors.iter().enumerate() {
            let content = format!("{color} rg 0 0 72 144 re f");
            pdf += &format!(
                "{page} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 72 144] \
                 /Contents {contents} 0 R >>\nendobj\n\
                 {contents} 0 obj\n<< /Length {length} >>\nstream\n{content}\nendstream\nendobj\n",
                page = 3 + index * 2,
                contents = 4 + index * 2,
                length = content.len(),
            );
        }
        pdf += "trailer\n<< /Root 1 0 R >>\n%%EOF\n";
        pdf.into_bytes()
    }

    fn first_pixel(image: &RenderImage) -> Option<&[u8]> {
        image.as_bytes(0)?.get(..4)
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme::theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    async fn open_pdf(
        contents: Vec<u8>,
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<Project>, Result<Entity<PdfItem>>) {
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(Path::new("/root")).await.unwrap();
        fs.insert_file("/root/document.PDF", contents).await;
        let project = Project::test(fs.clone(), [Path::new("/root")], cx).await;
        let task = cx.update(|cx| {
            let worktree_id = project.read(cx).worktrees(cx).next().unwrap().read(cx).id();
            let project_path = ProjectPath {
                worktree_id,
                path: rel_path("document.PDF").into(),
            };
            <PdfItem as project::ProjectItem>::try_open(&project, &project_path, cx)
                .expect("the PDF viewer should open .pdf files")
        });
        let item = task.await;
        (fs, project, item)
    }

    fn rendered_pages(view: &Entity<PdfView>, cx: &VisualTestContext) -> Vec<usize> {
        cx.read(|cx| {
            let mut pages = view
                .read(cx)
                .rendered_pages
                .keys()
                .copied()
                .collect::<Vec<_>>();
            pages.sort_unstable();
            pages
        })
    }

    #[test]
    fn test_render_page() {
        let document = PdfDocument::parse(test_pdf(&["1 0 0", "0 0 1"])).unwrap();
        assert_eq!(&*document.page_sizes, &[size(72.0, 144.0); 2]);

        let red = document.render_page(0, 2.0).unwrap();
        assert_eq!(red.size(0).width.0, 144);
        assert_eq!(red.size(0).height.0, 288);
        assert_eq!(first_pixel(&red), Some(&[0, 0, 255, 255][..]));
        let blue = document.render_page(1, 1.0).unwrap();
        assert_eq!(first_pixel(&blue), Some(&[255, 0, 0, 255][..]));
        assert!(document.render_page(2, 1.0).is_none());
    }

    #[gpui::test]
    async fn test_invalid_pdf_reports_an_error(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, item) = open_pdf(b"not a pdf".to_vec(), cx).await;
        let error = item.err().expect("an invalid file should not open");
        assert_eq!(error.to_string(), "This file is not a valid PDF");
    }

    #[gpui::test]
    async fn test_only_pages_near_the_viewport_stay_rendered(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, project, item) = open_pdf(test_pdf(&["1 0 0"; 50]), cx).await;
        let (view, cx) =
            cx.add_window_view(|window, cx| PdfView::new(item.unwrap(), project, window, cx));
        cx.run_until_parked();

        let first_pages = rendered_pages(&view, cx);
        assert_eq!(first_pages.first(), Some(&0));
        assert!(first_pages.len() < 10, "{first_pages:?}");

        view.update_in(cx, |view, window, cx| {
            view.set_zoom(Zoom::Factor(1.0), cx);
            view.last_page(&LastPage, window, cx);
        });
        cx.run_until_parked();
        let last_pages = rendered_pages(&view, cx);
        assert_eq!(last_pages.last(), Some(&49));
        assert!(!last_pages.contains(&0), "{last_pages:?}");
    }

    #[gpui::test]
    async fn test_page_navigation(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, project, item) = open_pdf(test_pdf(&["1 0 0"; 20]), cx).await;
        let (view, cx) =
            cx.add_window_view(|window, cx| PdfView::new(item.unwrap(), project, window, cx));
        cx.run_until_parked();

        view.update_in(cx, |view, window, cx| {
            view.next_page(&NextPage, window, cx);
            view.next_page(&NextPage, window, cx);
            assert_eq!(view.current_page(cx), 2);
            view.scroll_down(&ScrollDown, window, cx);
            view.previous_page(&PreviousPage, window, cx);
            assert_eq!(view.current_page(cx), 2);
            view.previous_page(&PreviousPage, window, cx);
            assert_eq!(view.current_page(cx), 1);
        });

        view.update_in(cx, |view, window, cx| view.last_page(&LastPage, window, cx));
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            let page = view.current_page(cx);
            view.scroll_page_up(&ScrollPageUp, window, cx);
            assert!(view.current_page(cx) < page);
            assert!(view.current_page(cx) > 0);
        });
    }

    #[gpui::test]
    async fn test_reloads_when_the_file_changes(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, project, item) = open_pdf(test_pdf(&["1 0 0"]), cx).await;
        let (view, cx) =
            cx.add_window_view(|window, cx| PdfView::new(item.unwrap(), project, window, cx));
        cx.run_until_parked();

        fs.insert_file("/root/document.PDF", b"half-written".to_vec())
            .await;
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(view.read(cx).page_count(cx), 1));

        fs.insert_file("/root/document.PDF", test_pdf(&["0 0 1", "0 1 0"]))
            .await;
        cx.run_until_parked();
        cx.read(|cx| {
            let view = view.read(cx);
            assert_eq!(view.page_count(cx), 2);
            assert_eq!(view.list_state.item_count(), 2);
            assert_eq!(
                first_pixel(&view.rendered_pages[&0].image),
                Some(&[255, 0, 0, 255][..])
            );
        });
    }
}
