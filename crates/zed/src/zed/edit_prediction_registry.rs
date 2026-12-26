use std::{cell::RefCell, rc::Rc, sync::Arc};

use collections::HashMap;
use edit_prediction::{ClearHistory, EditPredictionStore, ZedEditPredictionDelegate};
use gpui::{AnyWindowHandle, App, AppContext as _, Context, Entity, WeakEntity, Window};
use language::language_settings::{EditPredictionProvider, all_language_settings};
use project::client::{Client, UserStore};
use settings::SettingsStore;
use workspace::editor::{EditPredictionRequestTrigger, Editor};

type Editors = Rc<RefCell<HashMap<WeakEntity<Editor>, AnyWindowHandle>>>;

pub fn init(client: Arc<Client>, user_store: Entity<UserStore>, cx: &mut App) {
    EditPredictionStore::global(&client, &user_store, cx);

    let editors = Editors::default();
    cx.observe_new({
        let editors = editors.clone();
        let client = client.clone();
        let user_store = user_store.clone();
        move |editor: &mut Editor, window, cx: &mut Context<Editor>| {
            if !editor.mode().is_full() {
                return;
            }
            let Some(window) = window else {
                return;
            };

            let editor_handle = cx.weak_entity();
            cx.on_release({
                let editor_handle = editor_handle.clone();
                let editors = editors.clone();
                move |_, _| {
                    editors.borrow_mut().remove(&editor_handle);
                }
            })
            .detach();
            editors
                .borrow_mut()
                .insert(editor_handle, window.window_handle());

            assign_provider(
                editor,
                provider_for_settings(cx),
                EditPredictionRequestTrigger::EditorCreated,
                &client,
                &user_store,
                window,
                cx,
            );
        }
    })
    .detach();

    cx.on_action(|_: &ClearHistory, cx| {
        if let Some(store) = EditPredictionStore::try_global(cx) {
            store.update(cx, |store, _| store.clear_history());
        }
    });

    cx.subscribe(&user_store, {
        let editors = editors.clone();
        let client = client.clone();
        move |user_store, event, cx| {
            if let project::client::Event::AccountUpdated = event {
                assign_providers(
                    &editors,
                    provider_for_settings(cx),
                    EditPredictionRequestTrigger::UserInfoChanged,
                    &client,
                    &user_store,
                    cx,
                );
            }
        }
    })
    .detach();

    cx.observe_global::<SettingsStore>({
        let mut previous_provider = provider_for_settings(cx);
        move |cx| {
            let provider = provider_for_settings(cx);
            if provider != previous_provider {
                previous_provider = provider;
                assign_providers(
                    &editors,
                    provider,
                    EditPredictionRequestTrigger::ProviderChanged,
                    &client,
                    &user_store,
                    cx,
                );
            }
        }
    })
    .detach();
}

fn provider_for_settings(cx: &App) -> EditPredictionProvider {
    all_language_settings(None, cx).edit_predictions.provider
}

fn assign_providers(
    editors: &Editors,
    provider: EditPredictionProvider,
    trigger: EditPredictionRequestTrigger,
    client: &Arc<Client>,
    user_store: &Entity<UserStore>,
    cx: &mut App,
) {
    for (editor, window) in editors.borrow().iter() {
        window
            .update(cx, |_, window, cx| {
                editor
                    .update(cx, |editor, cx| {
                        assign_provider(editor, provider, trigger, client, user_store, window, cx)
                    })
                    .ok();
            })
            .ok();
    }
}

fn assign_provider(
    editor: &mut Editor,
    provider: EditPredictionProvider,
    trigger: EditPredictionRequestTrigger,
    client: &Arc<Client>,
    user_store: &Entity<UserStore>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let delegate = match provider {
        EditPredictionProvider::None => None,
        EditPredictionProvider::Zed => {
            let Some(project) = editor.project().cloned() else {
                return;
            };
            if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                EditPredictionStore::global(client, user_store, cx).update(cx, |store, cx| {
                    store.register_buffer(&buffer, &project, cx);
                });
            }
            Some(cx.new(|cx| ZedEditPredictionDelegate::new(project, client, user_store, cx)))
        }
    };
    editor.set_edit_prediction_provider(delegate, trigger, window, cx);
}
