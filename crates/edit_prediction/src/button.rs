use std::sync::Arc;

use fs::Fs;
use gpui::{
    Action as _, Anchor, App, Entity, FocusHandle, Focusable, Subscription, WeakEntity, actions,
    prelude::*,
};
use icons::IconName;
use language::{
    File, Language,
    language_settings::{
        EditPredictionProvider, EditPredictionsMode, LanguageSettings, all_language_settings,
    },
};
use project::{
    DisableAiSettings,
    client::{SignIn, SignOut, UsageLimit, UserStore},
};
use settings::{SettingsStore, update_settings_file};
use ui::{
    ContextMenu, ContextMenuEntry, IconButton, IconPosition, Indicator, PopoverMenu,
    PopoverMenuHandle, Tooltip, prelude::*,
};
use workspace::{
    HideStatusItem, StatusItemView,
    editor::{
        Editor,
        actions::{ShowEditPrediction, ToggleEditPrediction},
        edit_prediction_types::EditPredictionDelegateHandle,
    },
    item::ItemHandle,
};

actions!(
    edit_prediction,
    [
        /// Toggles the edit prediction menu.
        ToggleMenu
    ]
);

const PRIVACY_DOCS: &str = "https://zed.dev/docs/ai/privacy-and-security";
const ACCOUNT_URL: &str = "https://zed.dev/account";

pub struct EditPredictionButton {
    active_editor: Option<ActiveEditor>,
    fs: Arc<dyn Fs>,
    user_store: Entity<UserStore>,
    popover_menu_handle: PopoverMenuHandle<ContextMenu>,
}

struct ActiveEditor {
    editor: WeakEntity<Editor>,
    focus_handle: FocusHandle,
    language: Option<Arc<Language>>,
    file: Option<Arc<dyn File>>,
    predictions_enabled: bool,
    provider: Option<Arc<dyn EditPredictionDelegateHandle>>,
    _subscription: Subscription,
}

impl EditPredictionButton {
    pub fn new(
        fs: Arc<dyn Fs>,
        user_store: Entity<UserStore>,
        popover_menu_handle: PopoverMenuHandle<ContextMenu>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_global::<SettingsStore>(|_, cx| cx.notify())
            .detach();
        cx.observe(&user_store, |_, _, cx| cx.notify()).detach();

        Self {
            active_editor: None,
            fs,
            user_store,
            popover_menu_handle,
        }
    }

    fn update_active_editor(
        &mut self,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subscription = cx.observe_in(&editor, window, |this, editor, window, cx| {
            this.update_active_editor(editor, window, cx)
        });
        let (language, file) = match editor.read(cx).active_buffer(cx) {
            Some(buffer) => {
                let buffer = buffer.read(cx);
                (buffer.language().cloned(), buffer.file().cloned())
            }
            None => (None, None),
        };
        self.active_editor = Some(ActiveEditor {
            language,
            file,
            predictions_enabled: editor.read(cx).edit_predictions_enabled_at_cursor(cx),
            provider: editor.read(cx).edit_prediction_provider(),
            focus_handle: editor.focus_handle(cx),
            editor: editor.downgrade(),
            _subscription: subscription,
        });
        cx.notify();
    }

    fn is_signed_in(&self, cx: &App) -> bool {
        self.user_store.read(cx).current_user().is_some()
    }

    /// Why predictions can't appear at the moment, for the button's tooltip.
    fn problem(&self, cx: &App) -> Option<&'static str> {
        if !self.is_signed_in(cx) {
            return Some("Sign in to Zed to use edit predictions");
        }
        self.user_store
            .read(cx)
            .account()?
            .edit_predictions_unavailable_reason()
            .map(|reason| reason.message())
    }

    fn build_menu(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<ContextMenu> {
        let settings = all_language_settings(None, cx);
        let show_predictions = settings.defaults.show_edit_predictions;
        let mode = settings.edit_predictions.mode;
        let is_signed_in = self.is_signed_in(cx);
        let problem = self.problem(cx);
        let usage = self
            .user_store
            .read(cx)
            .account()
            .map(|account| account.edit_prediction_usage());
        let fs = self.fs.clone();
        let active_editor = self.active_editor.as_ref().map(|active_editor| {
            let language = active_editor.language.as_ref().map(|language| {
                let name = language.name();
                let enabled =
                    LanguageSettings::resolve(None, Some(&name), cx).show_edit_predictions;
                (name, enabled)
            });
            let editor_enabled = active_editor
                .editor
                .read_with(cx, |editor, _| editor.edit_predictions_enabled())
                .unwrap_or(false);
            (active_editor.focus_handle.clone(), language, editor_enabled)
        });

        ContextMenu::build(window, cx, move |mut menu, _, _| {
            if is_signed_in {
                if let Some(problem) = problem {
                    menu = menu
                        .header(problem)
                        .action("Open Zed Account", zed_browser_action(ACCOUNT_URL));
                } else if let Some(usage) = usage {
                    menu = menu.header(match usage.limit {
                        UsageLimit::Unlimited => "Unlimited predictions".to_string(),
                        UsageLimit::Limited(limit) => {
                            format!("{} of {limit} predictions used", usage.amount)
                        }
                    });
                }
            } else {
                menu = menu
                    .header("Edit predictions use your Zed account")
                    .action("Sign In to Zed", SignIn.boxed_clone());
            }

            menu = menu.separator().header("Show Edit Predictions For");
            if let Some((focus_handle, language, editor_enabled)) = active_editor {
                menu = menu.toggleable_entry(
                    "This Buffer",
                    editor_enabled,
                    IconPosition::Start,
                    Some(ToggleEditPrediction.boxed_clone()),
                    move |window, cx| {
                        focus_handle.dispatch_action(&ToggleEditPrediction, window, cx);
                    },
                );
                if let Some((language, enabled)) = language {
                    let fs = fs.clone();
                    menu = menu.toggleable_entry(
                        language.clone(),
                        enabled,
                        IconPosition::Start,
                        None,
                        move |_, cx| {
                            let language = language.clone();
                            update_settings_file(fs.clone(), cx, move |settings, _| {
                                settings
                                    .project
                                    .all_languages
                                    .languages
                                    .0
                                    .entry(language.0.to_string())
                                    .or_default()
                                    .show_edit_predictions = Some(!enabled);
                            });
                        },
                    );
                }
            }
            menu =
                menu.toggleable_entry("All Files", show_predictions, IconPosition::Start, None, {
                    let fs = fs.clone();
                    move |_, cx| {
                        update_settings_file(fs.clone(), cx, move |settings, _| {
                            settings
                                .project
                                .all_languages
                                .defaults
                                .show_edit_predictions = Some(!show_predictions);
                        });
                    }
                });

            menu = menu.separator().header("Display Modes");
            for (label, entry_mode) in [
                ("Eager", EditPredictionsMode::Eager),
                ("Subtle", EditPredictionsMode::Subtle),
            ] {
                let fs = fs.clone();
                menu = menu.toggleable_entry(
                    label,
                    mode == entry_mode,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        update_settings_file(fs.clone(), cx, move |settings, _| {
                            settings
                                .project
                                .all_languages
                                .edit_predictions
                                .get_or_insert_default()
                                .mode = Some(entry_mode);
                        });
                    },
                );
            }

            menu = menu
                .separator()
                .action("Predict Edit at Cursor", ShowEditPrediction.boxed_clone())
                .action("Privacy Policy", zed_browser_action(PRIVACY_DOCS))
                .item(ContextMenuEntry::new("Turn Off Edit Predictions").handler({
                    let fs = fs.clone();
                    move |_, cx| {
                        update_settings_file(fs.clone(), cx, |settings, _| {
                            settings
                                .project
                                .all_languages
                                .edit_predictions
                                .get_or_insert_default()
                                .provider = Some(EditPredictionProvider::None);
                        });
                    }
                }));
            if is_signed_in {
                menu = menu.action("Sign Out of Zed", SignOut.boxed_clone());
            }
            menu
        })
    }
}

fn zed_browser_action(url: &str) -> Box<dyn gpui::Action> {
    language::zed_actions::OpenBrowser { url: url.into() }.boxed_clone()
}

impl Render for EditPredictionButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = &all_language_settings(None, cx).edit_predictions;
        if !settings.button
            || settings.provider == EditPredictionProvider::None
            || DisableAiSettings::is_ai_disabled_for_file(
                self.active_editor
                    .as_ref()
                    .and_then(|active_editor| active_editor.file.as_ref()),
                cx,
            )
        {
            return div().hidden();
        }

        let problem = self.problem(cx);
        let enabled = problem.is_none()
            && self
                .active_editor
                .as_ref()
                .is_none_or(|active_editor| active_editor.predictions_enabled);
        let is_refreshing = self
            .active_editor
            .as_ref()
            .and_then(|active_editor| active_editor.provider.as_ref())
            .is_some_and(|provider| provider.is_refreshing(cx));
        let icon = if enabled {
            IconName::ZedPredict
        } else {
            IconName::ZedPredictDisabled
        };

        let this = cx.weak_entity();
        div().child(
            PopoverMenu::new("edit-prediction-menu")
                .menu(move |window, cx| {
                    this.update(cx, |this, cx| this.build_menu(window, cx)).ok()
                })
                .anchor(Anchor::BottomRight)
                .with_handle(self.popover_menu_handle.clone())
                .trigger_with_tooltip(
                    IconButton::new("edit-prediction-button", icon)
                        .icon_size(IconSize::Small)
                        .tab_index(0isize)
                        .aria_label("Edit Predictions")
                        .when(is_refreshing, |button| button.icon_color(Color::Accent))
                        .when(problem.is_some(), |button| {
                            button
                                .indicator(Indicator::dot().color(Color::Muted))
                                .indicator_border_color(Some(
                                    cx.theme().colors().status_bar_background,
                                ))
                        }),
                    move |_, cx| {
                        Tooltip::with_meta(
                            "Edit Predictions",
                            Some(&ToggleMenu),
                            problem.unwrap_or(""),
                            cx,
                        )
                    },
                ),
        )
    }
}

impl StatusItemView for EditPredictionButton {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = active_pane_item.and_then(|item| item.act_as::<Editor>(cx)) {
            self.update_active_editor(editor, window, cx);
        } else {
            self.active_editor = None;
            cx.notify();
        }
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .project
                .all_languages
                .edit_predictions
                .get_or_insert_default()
                .button = Some(false);
        }))
    }
}
