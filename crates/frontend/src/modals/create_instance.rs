use std::sync::Arc;

use bridge::{handle::BackendHandle, instance::InstanceID, message::{EmbeddedOrRaw, MessageToBackend}, modal_action::ModalAction};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Selectable, WindowExt, alert::Alert, button::{Button, ButtonGroup, ButtonVariants}, checkbox::Checkbox, dialog::Dialog, h_flex, input::{Input, InputEvent, InputState}, select::{Select, SelectState}, skeleton::Skeleton, v_flex
};
use rustc_hash::FxHashMap;
use schema::{loader::Loader, version_manifest::{MinecraftVersionManifest, MinecraftVersionType}};

use crate::{
    component::named_dropdown::{DropdownName, NamedDropdownItem, SearchableNamedDropdown},
    entity::{
        instance::InstanceEntries,
        metadata::{AsMetadataResult, FrontendMetadata, FrontendMetadataResult, FrontendMetadataState},
        task_manager::TaskManager,
    },
    get_unique_instance_name,
    icon::PandoraIcon,
    interface_config::InterfaceConfig,
    pages::instances_page::VersionList,
    png_render_cache,
};

#[derive(Clone)]
struct SourceInstanceMeta {
    name: SharedString,
    loader: Loader,
    icon: Option<EmbeddedOrRaw>,
}

struct CreateInstanceModalState {
    metadata: Entity<FrontendMetadata>,
    versions: Entity<FrontendMetadataState>,
    backend_handle: BackendHandle,
    tasks: Entity<TaskManager>,
    minecraft_version_dropdown: Entity<SelectState<VersionList>>,
    source_instance_dropdown: Option<Entity<SelectState<SearchableNamedDropdown<InstanceID>>>>,
    source_instances: FxHashMap<InstanceID, SourceInstanceMeta>,
    update_existing: bool,
    name_input_state: Entity<InputState>,
    selected_loader: Loader,
    loaded_versions: bool,
    error_loading_versions: Option<SharedString>,
    name_invalid: bool,
    instance_names: Arc<[SharedString]>,
    original_fallback_name: SharedString,
    unique_fallback_name: SharedString,
    icon: Option<EmbeddedOrRaw>,
    _versions_updated_subscription: Subscription,
    _name_input_subscription: Subscription,
    _version_selected_subscription: Subscription,
    _source_selected_subscription: Option<Subscription>,
}

impl CreateInstanceModalState {
    pub fn new(metadata: Entity<FrontendMetadata>, instances: Entity<InstanceEntries>, tasks: Entity<TaskManager>, backend_handle: BackendHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let entries_guard = instances.read(cx);
        let instance_names: Arc<[SharedString]> =
            entries_guard.entries.iter().map(|(_, v)| v.read(cx).name.clone()).collect();

        let mut source_instances = FxHashMap::default();
        let mut source_dropdown_items = Vec::with_capacity(entries_guard.entries.len());
        let mut first_source_id = None;

        for (&id, entry_entity) in &entries_guard.entries {
            let entry = entry_entity.read(cx);
            if first_source_id.is_none() {
                first_source_id = Some(id);
            }
            let icon = if let Some(raw) = entry.icon.clone() {
                Some(EmbeddedOrRaw::Raw(raw))
            } else if let Some(fallback) = entry.configuration.instance_fallback_icon {
                Some(EmbeddedOrRaw::Embedded(fallback.as_str().into()))
            } else {
                None
            };
            source_instances.insert(id, SourceInstanceMeta {
                name: entry.name.clone(),
                loader: entry.configuration.loader,
                icon,
            });
            source_dropdown_items.push(NamedDropdownItem {
                name: DropdownName::new(entry.title()),
                item: id,
            });
        }
        let _ = entries_guard;

        let source_instance_dropdown = first_source_id.map(|first_id| {
            SearchableNamedDropdown::create_and_select(source_dropdown_items, first_id, window, cx)
        });

        let minecraft_version_dropdown =
            cx.new(|cx| SelectState::new(VersionList::default(), None, window, cx).searchable(true));

        let _version_selected_subscription = cx.observe_in(&minecraft_version_dropdown, window, |this, _, window, cx| {
            this.update_fallback_name(window, cx);
        });

        let _source_selected_subscription = source_instance_dropdown.as_ref().map(|dropdown| {
            cx.observe_in(dropdown, window, |this, _, window, cx| {
                this.on_source_instance_changed(window, cx);
            })
        });

        let name_input_state = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t::instance::unnamed())
        });

        let _name_input_subscription = {
            let instance_names = Arc::clone(&instance_names);
            cx.subscribe_in(&name_input_state, window, move |this, input_state, _: &InputEvent, _, cx| {
                let text = input_state.read(cx).value();

                if !text.as_str().is_empty() {
                    if !crate::is_valid_instance_name(text.as_str()) {
                        this.name_invalid = true;
                        return;
                    }
                }

                this.name_invalid = instance_names.contains(&text);
            })
        };

        let versions = FrontendMetadata::request(&metadata, bridge::meta::MetadataRequest::MinecraftVersionManifest, cx);

        let _versions_updated_subscription = cx.observe_in(&versions, window, move |this, _, window, cx| {
            this.reload_version_dropdown(window, cx);
        });

        let mut this = Self {
            metadata,
            versions,
            backend_handle,
            tasks,
            minecraft_version_dropdown,
            source_instance_dropdown,
            source_instances,
            update_existing: false,
            name_input_state,
            selected_loader: Loader::Vanilla,
            loaded_versions: false,
            error_loading_versions: None,
            name_invalid: false,
            instance_names,
            original_fallback_name: Default::default(),
            unique_fallback_name: Default::default(),
            icon: None,
            _versions_updated_subscription,
            _name_input_subscription,
            _version_selected_subscription,
            _source_selected_subscription,
        };

        this.reload_version_dropdown(window, cx);

        this
    }

    fn selected_source_id(&self, cx: &App) -> Option<InstanceID> {
        self.source_instance_dropdown
            .as_ref()
            .and_then(|d| d.read(cx).selected_value().copied())
    }

    fn on_source_instance_changed(&mut self, window: &mut Window, cx: &mut App) {
        if self.update_existing {
            if let Some(source_id) = self.selected_source_id(cx) {
                if let Some(meta) = self.source_instances.get(&source_id) {
                    self.selected_loader = meta.loader;
                }
            }
            self.original_fallback_name = Default::default();
            self.update_fallback_name(window, cx);
        }
    }

    pub fn update_fallback_name(&mut self, window: &mut Window, cx: &mut App) {
        let selected_version = self.minecraft_version_dropdown
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or(t::instance::unnamed().into());

        let base_name: SharedString = if self.update_existing {
            if let Some(source_id) = self.selected_source_id(cx) {
                if let Some(meta) = self.source_instances.get(&source_id) {
                    format!("{} ({})", meta.name, selected_version).into()
                } else {
                    selected_version.clone()
                }
            } else {
                selected_version.clone()
            }
        } else {
            selected_version
        };

        if self.original_fallback_name != base_name {
            self.original_fallback_name = base_name.clone();

            let existing_strs: Vec<&str> = self.instance_names.iter().map(|s| s.as_str()).collect();
            let unique_name = SharedString::from(get_unique_instance_name(base_name.as_str(), &existing_strs));
            self.unique_fallback_name = unique_name.clone();
            cx.update_entity(&self.name_input_state, |input_state, cx| {
                input_state.set_placeholder(unique_name, window, cx);
            });
        }
    }

    pub fn reload_version_dropdown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.update_entity(&self.minecraft_version_dropdown, |dropdown, cx| {
            let result: FrontendMetadataResult<MinecraftVersionManifest> = self.versions.read(cx).result();
            let (versions, latest) = match result {
                FrontendMetadataResult::Loading => {
                    self.loaded_versions = false;
                    self.error_loading_versions = None;
                    (Vec::new(), None)
                },
                FrontendMetadataResult::Error(error, _) => {
                    self.loaded_versions = false;
                    self.error_loading_versions = Some(error);
                    (Vec::new(), None)
                },
                FrontendMetadataResult::Loaded(manifest) => {
                    self.loaded_versions = true;
                    self.error_loading_versions = None;

                    let show_snapshots = InterfaceConfig::get(cx).show_snapshots_in_create_instance;
                    let versions: Vec<SharedString> = if show_snapshots {
                        manifest.versions.iter().map(|v| SharedString::from(v.id.as_str())).collect()
                    } else {
                        manifest
                            .versions
                            .iter()
                            .filter(|v| !matches!(v.r#type, MinecraftVersionType::Snapshot))
                            .map(|v| SharedString::from(v.id.as_str()))
                            .collect()
                    };

                    (versions, Some(SharedString::from(manifest.latest.release.as_str())))
                },
            };

            let mut to_select = None;

            if let Some(last_selected) = dropdown.selected_value().cloned()
                && versions.contains(&last_selected)
            {
                to_select = Some(last_selected);
            }

            if to_select.is_none()
                && let Some(latest) = latest
                && versions.contains(&latest)
            {
                to_select = Some(latest);
            }

            if to_select.is_none() {
                to_select = versions.first().cloned();
            }

            dropdown.set_items(
                VersionList {
                    versions: versions.clone(),
                    matched_versions: versions,
                },
                window,
                cx,
            );

            if let Some(to_select) = to_select {
                dropdown.set_selected_value(&to_select, window, cx);
            }

            cx.notify();
        });

        if self.loaded_versions {
            self.update_fallback_name(window, cx);
        }
    }

    pub fn render(&mut self, modal: Dialog, _window: &mut Window, cx: &mut Context<Self>) -> Dialog {
        if let Some(error) = self.error_loading_versions.clone() {
            let error_widget = Alert::new("error", format!("{}", error))
                .icon(PandoraIcon::CircleX)
                .title(t::instance::versions_loading::error());

            let metadata = self.metadata.clone();
            let reload_button =
                Button::new("reload-versions")
                    .primary()
                    .label(t::instance::versions_loading::reload())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.error_loading_versions = None;
                        FrontendMetadata::force_reload(&metadata, bridge::meta::MetadataRequest::MinecraftVersionManifest, cx);
                    }));

            return modal
                .w(px(540.0))
                .close_button(true)
                .overlay_closable(true)
                .title(t::instance::create())
                .child(v_flex().gap_3().child(error_widget).child(reload_button))
                .footer(Button::new("ok").label(t::common::ok()).on_click(|_, window, cx| window.close_dialog(cx)));
        }

        let version_dropdown;
        let show_snapshots_button;
        let loader_button_group;

        if !self.loaded_versions {
            version_dropdown = Select::new(&self.minecraft_version_dropdown)
                .w_full()
                .disabled(true)
                .placeholder(t::instance::versions_loading::game_versions())
                .search_placeholder(t::common::search());
            show_snapshots_button = Skeleton::new().w_full().min_h_4().max_h_4().rounded_none().into_any_element();
            loader_button_group = Skeleton::new().w_full().min_h_8().max_h_8().rounded_none().into_any_element();
        } else {
            version_dropdown = Select::new(&self.minecraft_version_dropdown)
                .title_prefix(format!("{}: ", t::instance::mc_version()))
                .search_placeholder(t::common::search());
            show_snapshots_button = Checkbox::new("show_snapshots")
                .checked(InterfaceConfig::get(cx).show_snapshots_in_create_instance)
                .label(t::instance::show_snapshots())
                .on_click(cx.listener(move |this, show, window, cx| {
                    InterfaceConfig::get_mut(cx).show_snapshots_in_create_instance = *show;
                    this.reload_version_dropdown(window, cx);
                }))
                .into_any_element();
            loader_button_group = ButtonGroup::new("loader")
                .outline()
                .h_full()
                .child(
                    Button::new("loader-vanilla")
                        .label(t::instance::vanilla())
                        .selected(self.selected_loader == Loader::Vanilla),
                )
                .child(
                    Button::new("loader-fabric")
                        .label(t::modrinth::category::fabric())
                        .selected(self.selected_loader == Loader::Fabric),
                )
                .child(
                    Button::new("loader-forge")
                        .label(t::modrinth::category::forge())
                        .selected(self.selected_loader == Loader::Forge),
                )
                .child(
                    Button::new("loader-neoforge")
                        .label(t::modrinth::category::neoforge())
                        .selected(self.selected_loader == Loader::NeoForge),
                )
                .on_click(cx.listener(move |this, selected: &Vec<usize>, _, _| {
                    match selected.first() {
                        Some(0) => this.selected_loader = Loader::Vanilla,
                        Some(1) => this.selected_loader = Loader::Fabric,
                        Some(2) => this.selected_loader = Loader::Forge,
                        Some(3) => this.selected_loader = Loader::NeoForge,
                        _ => {},
                    };
                }))
                .into_any_element();
        };

        let has_existing_instances = self.source_instance_dropdown.is_some();
        let mode_toggle = ButtonGroup::new("creation-mode")
            .outline()
            .w_full()
            .child(
                Button::new("mode-new")
                    .flex_1()
                    .label("New Instance")
                    .selected(!self.update_existing),
            )
            .child(
                Button::new("mode-update")
                    .flex_1()
                    .disabled(!has_existing_instances)
                    .label("Update Existing Instance")
                    .selected(self.update_existing),
            )
            .on_click(cx.listener(move |this, selected: &Vec<usize>, window, cx| {
                let want_update = selected.first() == Some(&1);
                if want_update && this.source_instance_dropdown.is_none() {
                    return;
                }
                if this.update_existing != want_update {
                    this.update_existing = want_update;
                    if want_update {
                        this.on_source_instance_changed(window, cx);
                    } else {
                        this.original_fallback_name = Default::default();
                        this.update_fallback_name(window, cx);
                    }
                    cx.notify();
                }
            }));

        let effective_preview_icon = if self.icon.is_some() {
            self.icon.clone()
        } else if self.update_existing {
            self.selected_source_id(cx)
                .and_then(|id| self.source_instances.get(&id))
                .and_then(|meta| meta.icon.clone())
        } else {
            None
        };

        let mut content = v_flex()
            .gap_3()
            .child(mode_toggle);

        if self.update_existing {
            if let Some(source_dropdown) = &self.source_instance_dropdown {
                content = content
                    .child(crate::labelled(
                        "Source Instance",
                        Select::new(source_dropdown)
                            .w_full()
                            .placeholder("Select instance to update")
                            .search_placeholder(t::common::search()),
                    ))
                    .child(
                        div()
                            .p_2()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().secondary.opacity(0.35))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Copies all settings, configs, worlds, and packs into a new instance, downloads compatible Modrinth & CurseForge updates for the chosen version, and provides browser links for any CurseForge mods that block third-party downloads.")
                    );
            }
        }

        content = content
            .child(crate::labelled(
                t::instance::name(),
                Input::new(&self.name_input_state).when(self.name_invalid, |this| this.border_color(cx.theme().danger)),
            ))
            .child(crate::labelled(t::instance::version(), v_flex().gap_2().child(version_dropdown).child(show_snapshots_button)))
            .child(crate::labelled(t::instance::modloader(), loader_button_group))
            .child(h_flex().gap_2().child(Button::new("icon").icon(PandoraIcon::Plus).label(t::instance::select_icon()).on_click({
                let entity = cx.entity();
                move |_, window, cx| {
                    let entity = entity.clone();
                    crate::modals::select_icon::open_select_icon(Box::new(move |icon, cx| {
                        cx.update_entity(&entity, |this, _| {
                            this.icon = Some(icon);
                        });
                    }), window, cx);
                }
            })).when_some(effective_preview_icon, |this, icon| {
                let icon = match icon {
                    EmbeddedOrRaw::Embedded(path) => {
                        Icon::default().path(path).size_8().min_w_8().min_h_8().into_any_element()
                    },
                    EmbeddedOrRaw::Raw(data) => {
                        let transform = png_render_cache::ImageTransformation::Resize { width: 32, height: 32 };
                        png_render_cache::render_with_transform(data, transform, cx)
                            .rounded_none().size_8().min_w_8().min_h_8().into_any_element()
                    },
                };

                this.child(icon)
            }))
            .when(!self.update_existing, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .pt_2()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("Or import an instance:")
                        )
                        .child(
                            Button::new("import_instance")
                                .secondary()
                                .icon(PandoraIcon::Download)
                                .label(t::import::label())
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                    crate::root::switch_page(
                                        crate::ui::PageType::Import,
                                        &[crate::ui::PageType::Instances],
                                        window,
                                        cx,
                                    );
                                })
                        )
                )
            });

        let name_is_invalid = self.name_invalid;
        let ok_label: SharedString = if self.update_existing {
            "Create Updated Instance".into()
        } else {
            t::common::ok().into()
        };
        let modal_title: SharedString = if self.update_existing {
            "Update Instance".into()
        } else {
            t::instance::create().into()
        };

        modal
            .w(px(540.0))
            .close_button(true)
            .overlay_closable(true)
            .title(modal_title)
            .child(content)
            .when(name_is_invalid, |modal| {
                modal.footer(h_flex().gap_2().w_full()
                    .child(Button::new("cancel").flex_1().label(t::common::cancel())
                        .on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("ok").flex_1().opacity(0.5).label(ok_label.clone())))
            })
            .when(!name_is_invalid, |modal| {
                modal.footer(h_flex().gap_2().w_full()
                    .child(Button::new("cancel").flex_1().label(t::common::cancel())
                        .on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("ok").flex_1().label(ok_label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if name_is_invalid {
                                return;
                            }
                            let Some(selected_version) = this.minecraft_version_dropdown.read(cx).selected_value().cloned() else {
                                return;
                            };

                            let mut name = this.name_input_state.read(cx).value().clone();
                            if name.is_empty() {
                                name = this.unique_fallback_name.clone();
                            }

                            if this.update_existing {
                                let Some(source_id) = this.selected_source_id(cx) else {
                                    return;
                                };

                                let modal_action = ModalAction::default();
                                let preview_icon = if this.icon.is_some() {
                                    this.icon.as_ref()
                                } else {
                                    this.source_instances.get(&source_id).and_then(|m| m.icon.as_ref())
                                };
                                let raw_icon = match preview_icon {
                                    Some(EmbeddedOrRaw::Raw(bytes)) => Some(bytes.clone()),
                                    _ => None,
                                };

                                this.tasks.update(cx, |tasks, cx| {
                                    tasks.register_pending_creation(name.to_string(), raw_icon, modal_action.clone(), true, cx);
                                });

                                crate::modals::generic::watch_action_errors(
                                    window,
                                    cx,
                                    "Instance Update Summary".into(),
                                    modal_action.clone(),
                                );

                                this.backend_handle.send(MessageToBackend::CreateUpdatedInstance {
                                    source_id,
                                    name: name.as_str().into(),
                                    version: selected_version.as_str().into(),
                                    loader: this.selected_loader,
                                    icon: this.icon.clone(),
                                    modal_action,
                                });
                                window.close_dialog(cx);
                            } else {
                                let icon = if this.icon.is_some() {
                                    this.icon.clone()
                                } else {
                                    crate::modals::select_icon::get_random_modrinth_icon()
                                };

                                let modal_action = ModalAction::default();
                                let raw_icon = match &icon {
                                    Some(EmbeddedOrRaw::Raw(bytes)) => Some(bytes.clone()),
                                    _ => None,
                                };
                                this.tasks.update(cx, |tasks, cx| {
                                    tasks.register_pending_creation(name.to_string(), raw_icon, modal_action, false, cx);
                                });

                                this.backend_handle.send(MessageToBackend::CreateInstance {
                                    name: name.as_str().into(),
                                    version: selected_version.as_str().into(),
                                    loader: this.selected_loader,
                                    icon,
                                });
                                window.close_dialog(cx);
                            }
                        }))))
            })
    }
}

pub fn open_create_instance(
    metadata: Entity<FrontendMetadata>,
    instances: Entity<InstanceEntries>,
    tasks: Entity<TaskManager>,
    backend_handle: BackendHandle,
    window: &mut Window,
    cx: &mut App,
) {
    crate::root::capture_backdrop_blur(window, cx);
    let state = cx.new(|cx| {
        CreateInstanceModalState::new(metadata, instances, tasks, backend_handle, window, cx)
    });

    window.open_dialog(cx, move |modal, window, cx| {
        cx.update_entity(&state, |state, cx| {
            state.render(modal, window, cx)
        })
    });
}
