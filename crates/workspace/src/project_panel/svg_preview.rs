use gpui::{App, actions};
use crate::Workspace;

pub mod svg_preview_view;

pub use language::zed_actions::preview::svg::{OpenPreview, OpenPreviewToTheSide};

actions!(
    svg,
    [
        /// Opens a following SVG preview that syncs with the editor.
        OpenFollowingPreview
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        crate::project_panel::svg_preview::svg_preview_view::SvgPreviewView::register(workspace, window, cx);
    })
    .detach();
}
