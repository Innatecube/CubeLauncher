use std::{
    fs,
    io::{Error, ErrorKind},
    path::Path,
    sync::Arc,
};

use bridge::{
    install::{ContentDownload, ContentInstall, ContentInstallFile, ContentInstallPath, InstallTarget},
    instance::{ContentFolder, ContentType, InstanceContentSummary, InstanceID},
    manual_download::ManualCurseforgeDownload,
    message::{EmbeddedOrRaw, MessageToFrontend},
    modal_action::{ModalAction, ProgressTrackerFinishType},
};
use image::ImageFormat;
use rustc_hash::FxHashMap;
use schema::{
    content::{ContentInstallReason, ContentSource},
    curseforge::{
        CachedCurseforgeFileInfo, CurseforgeFile, CurseforgeFingerprintRequest, CurseforgeGetModFilesRequest,
        CurseforgeProject,
    },
    instance::UpdateChannel,
    loader::Loader,
    modrinth::{ModrinthFile, ModrinthLoader, ModrinthProjectVersionsRequest, ModrinthVersionType},
};
use strum::IntoEnumIterator;
use tokio::sync::Semaphore;
use ustr::Ustr;

use crate::{
    BackendState,
    fs::FolderChanges,
    instance::Instance,
    metadata::{
        items::{
            CurseforgeFingerprintMetadataItem, CurseforgeGetModFilesMetadataItem, CurseforgeProjectItem,
            ModrinthProjectVersionsMetadataItem, ModrinthV3VersionUpdateMetadataItem,
            ModrinthVersionUpdateMetadataItem, VersionUpdateParameters, VersionV3LoaderFields,
            VersionV3UpdateParameters,
        },
        manager::MetaLoadError,
    },
    mod_metadata::{ContentUpdateAction, ContentUpdateKey},
};

struct ResolvedContent {
    folder: ContentFolder,
    summary: Arc<InstanceContentSummary>,
    source: ContentSource,
}

struct BlockedCurseforgeUpdate {
    folder: ContentFolder,
    old_summary: Arc<InstanceContentSummary>,
    file: CurseforgeFile,
    project: Arc<CurseforgeProject>,
    hash: [u8; 20],
    manual_download: ManualCurseforgeDownload,
}

enum ResolvedUpdate {
    AutoInstall {
        old_summary: Arc<InstanceContentSummary>,
        install_file: ContentInstallFile,
        action: ContentUpdateAction,
    },
    BlockedCurseforge {
        blocked: BlockedCurseforgeUpdate,
        action: ContentUpdateAction,
    },
    UpToDate {
        old_summary: Arc<InstanceContentSummary>,
        action: ContentUpdateAction,
    },
    Unavailable {
        folder: ContentFolder,
        old_summary: Arc<InstanceContentSummary>,
        action: ContentUpdateAction,
        reason: String,
        confirmed_incompatible: bool,
    },
}

fn game_version_fallbacks(version: Ustr) -> Vec<Ustr> {
    let mut versions = vec![version];
    let s = version.as_str();
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
        if let Ok(major) = parts[0].parse::<u32>() {
            // In Mojang's year-based versioning (26.x+), a.b.c is a hotfix of a.b (e.g. 26.4.1 -> 26.4).
            if major >= 26 {
                versions.push(Ustr::from(&format!("{}.{}", parts[0], parts[1])));
            }
        }
    }
    versions
}

fn remove_incompatible_mod(summary: &InstanceContentSummary) -> bool {
    let removed = fs::remove_file(&summary.path).is_ok();
    if removed {
        if let Some(aux_path) = crate::fs::pandora_aux_path_for_content(summary) {
            let _ = fs::remove_file(aux_path);
        }
    }
    removed
}

fn convert_icon_to_png(image_bytes: &[u8]) -> Option<Vec<u8>> {
    if let Ok(format) = image::guess_format(image_bytes) {
        if format == ImageFormat::Png {
            return Some(image_bytes.to_vec());
        }
    }
    if let Ok(img) = image::load_from_memory(image_bytes) {
        let mut buf = Vec::new();
        if img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png).is_ok() {
            return Some(buf);
        }
    }
    None
}

fn display_name(summary: &InstanceContentSummary) -> String {
    summary
        .content_summary
        .name
        .as_deref()
        .unwrap_or(summary.filename.as_ref())
        .to_string()
}

fn modrinth_target_loaders(
    folder: ContentFolder,
    summary: &InstanceContentSummary,
    target_loader: Loader,
) -> Arc<[ModrinthLoader]> {
    let instance_loader = target_loader.as_modrinth_loader();
    if folder == ContentFolder::Mods && instance_loader != ModrinthLoader::Unknown {
        [instance_loader].into()
    } else {
        summary.content_summary.extra.modrinth_loaders(instance_loader)
    }
}

fn curseforge_target_loader(
    folder: ContentFolder,
    summary: &InstanceContentSummary,
    target_loader: Loader,
) -> Option<u32> {
    if folder == ContentFolder::Mods && target_loader != Loader::Vanilla {
        Some(target_loader.as_curseforge_loader() as u32)
    } else {
        summary.content_summary.extra.curseforge_loader().map(|l| l as u32)
    }
}

async fn resolve_modrinth_update(
    backend: &BackendState,
    summary: &InstanceContentSummary,
    folder: ContentFolder,
    known_project_id: Option<&Arc<str>>,
    version: Ustr,
    loader: Loader,
    update_channel: UpdateChannel,
) -> Result<(ModrinthFile, Arc<str>), Option<MetaLoadError>> {
    let instance_modrinth_loader = loader.as_modrinth_loader();
    let sha1: Arc<str> = hex::encode(summary.content_summary.hash).into();
    let loaders = modrinth_target_loaders(folder, summary, loader);
    let candidate_versions = game_version_fallbacks(version);

    for &candidate_version in &candidate_versions {
        let mut update_result: Result<_, MetaLoadError> = Err(MetaLoadError::NonOK(404));
        for &version_types in update_channel.modrinth_version_types_with_fallback().iter() {
            let fetch_result = match &summary.content_summary.extra {
                ContentType::ModrinthModpack { .. } => {
                    backend
                        .meta
                        .fetch(ModrinthV3VersionUpdateMetadataItem {
                            sha1: sha1.clone(),
                            params: VersionV3UpdateParameters {
                                loaders: ["mrpack".into()].into(),
                                loader_fields: VersionV3LoaderFields {
                                    mrpack_loaders: [instance_modrinth_loader].into(),
                                    game_versions: [candidate_version].into(),
                                },
                                version_types,
                            },
                        })
                        .await
                },
                _ => {
                    backend
                        .meta
                        .fetch(ModrinthVersionUpdateMetadataItem {
                            sha1: sha1.clone(),
                            params: VersionUpdateParameters {
                                loaders: loaders.clone(),
                                game_versions: [candidate_version].into(),
                                version_types,
                            },
                        })
                        .await
                },
            };

            if !matches!(fetch_result, Err(MetaLoadError::NonOK(404))) {
                update_result = fetch_result;
                break;
            }
        }

        match update_result {
            Ok(res) => {
                if let Some(expected_id) = known_project_id {
                    if &res.0.project_id != expected_id {
                        log::warn!(
                            "Modrinth /update mismatched project id for {:?}: expected {}, got {}",
                            summary.filename,
                            expected_id,
                            res.0.project_id
                        );
                    } else if let Some(file) = res.0.files.iter().find(|f| f.primary).or_else(|| res.0.files.first()) {
                        return Ok((file.clone(), res.0.project_id.clone()));
                    }
                } else if let Some(file) = res.0.files.iter().find(|f| f.primary).or_else(|| res.0.files.first()) {
                    return Ok((file.clone(), res.0.project_id.clone()));
                }
            },
            Err(MetaLoadError::NonOK(404)) => {},
            Err(err) => return Err(Some(err)),
        }

        // Fallback: if we already know the Modrinth project_id, query project versions directly
        if let Some(project_id) = known_project_id {
            let versions_res = backend
                .meta
                .fetch(ModrinthProjectVersionsMetadataItem(ModrinthProjectVersionsRequest {
                    project_id: project_id.clone(),
                    game_versions: Some(Arc::new([candidate_version.as_str().into()])),
                    loaders: Some(loaders.clone()),
                }))
                .await;

            match versions_res {
                Ok(versions) => {
                    for &version_types in update_channel.modrinth_version_types_with_fallback().iter() {
                        if let Some(ver) = versions.0.iter().find(|v| {
                            !v.files.is_empty()
                                && version_types.contains(&v.version_type.unwrap_or(ModrinthVersionType::Release))
                        }) {
                            if let Some(file) = ver.files.iter().find(|f| f.primary).or_else(|| ver.files.first()) {
                                return Ok((file.clone(), project_id.clone()));
                            }
                        }
                    }
                },
                Err(MetaLoadError::NonOK(404)) => {},
                Err(err) => return Err(Some(err)),
            }
        }
    }

    Err(None)
}

async fn resolve_curseforge_update(
    backend: &BackendState,
    summary: &InstanceContentSummary,
    folder: ContentFolder,
    project_id: u32,
    version: Ustr,
    loader: Loader,
    update_channel: UpdateChannel,
) -> Result<CurseforgeFile, Option<MetaLoadError>> {
    let mod_loader_type = curseforge_target_loader(folder, summary, loader);

    for candidate_version in game_version_fallbacks(version) {
        for &release_types in update_channel.curseforge_release_types_with_fallback().iter() {
            let fetch_result = backend
                .meta
                .fetch(CurseforgeGetModFilesMetadataItem(&CurseforgeGetModFilesRequest {
                    mod_id: project_id,
                    game_version: Some(candidate_version),
                    mod_loader_type,
                    release_types: Some(release_types),
                    page_size: Some(1),
                }))
                .await;

            match fetch_result {
                Ok(files) if !files.data.is_empty() => {
                    let file = files.data.first().unwrap().clone();
                    if file.mod_id == project_id {
                        return Ok(file);
                    }
                },
                Ok(_) | Err(MetaLoadError::NonOK(404)) => continue,
                Err(err) => return Err(Some(err)),
            }
        }
    }

    Err(None)
}

async fn resolve_single_item(
    backend: &Arc<BackendState>,
    item: ResolvedContent,
    version: Ustr,
    loader: Loader,
    update_channel: UpdateChannel,
) -> ResolvedUpdate {
    let summary = item.summary;
    let folder = item.folder;

    // Step 1: Try Modrinth when source is Modrinth or Manual (unknown)
    let modrinth_project = match &item.source {
        ContentSource::ModrinthProject { project_id } => Some(Some(project_id.clone())),
        ContentSource::ModrinthUnknown => Some(None),
        ContentSource::Manual => Some(None),
        ContentSource::CurseforgeProject { .. } => None,
    };

    if let Some(known_project_id) = modrinth_project {
        match resolve_modrinth_update(
            backend,
            &summary,
            folder,
            known_project_id.as_ref(),
            version,
            loader,
            update_channel,
        )
        .await
        {
            Ok((install_file, resolved_project_id)) => {
                let mut latest_hash = [0u8; 20];
                if hex::decode_to_slice(&*install_file.hashes.sha1, &mut latest_hash).is_err() {
                    return ResolvedUpdate::Unavailable {
                        folder,
                        old_summary: summary,
                        action: ContentUpdateAction::ErrorInvalidHash,
                        reason: "Modrinth returned an invalid SHA-1 hash".into(),
                        confirmed_incompatible: false,
                    };
                }

                if latest_hash == summary.content_summary.hash {
                    backend.mod_metadata_manager.set_content_source(
                        summary.content_summary.hash,
                        ContentSource::ModrinthProject { project_id: resolved_project_id },
                    );
                    return ResolvedUpdate::UpToDate {
                        old_summary: summary,
                        action: ContentUpdateAction::AlreadyUpToDate,
                    };
                }

                let mut new_path = summary.path.with_file_name(&*install_file.filename);
                if !summary.enabled {
                    new_path.add_extension("disabled");
                }

                let action = ContentUpdateAction::Modrinth {
                    file: install_file.clone(),
                    project_id: resolved_project_id.clone(),
                };
                let install_file = ContentInstallFile {
                    replace_old: Some(summary.path.clone()),
                    path: ContentInstallPath::Raw(new_path.into()),
                    download: ContentDownload::Url {
                        url: install_file.url,
                        sha1: latest_hash,
                        size: install_file.size,
                    },
                    content_source: ContentSource::ModrinthProject { project_id: resolved_project_id },
                    reason: ContentInstallReason::Update,
                };

                return ResolvedUpdate::AutoInstall {
                    old_summary: summary,
                    install_file,
                    action,
                };
            },
            Err(Some(err)) => {
                return ResolvedUpdate::Unavailable {
                    folder,
                    old_summary: summary,
                    action: ContentUpdateAction::ErrorNotFound,
                    reason: format!("Modrinth lookup error: {err}"),
                    confirmed_incompatible: false,
                };
            },
            Err(None) => {
                if !matches!(item.source, ContentSource::Manual) {
                    return ResolvedUpdate::Unavailable {
                        folder,
                        old_summary: summary,
                        action: ContentUpdateAction::ErrorNotFound,
                        reason: format!("No compatible {} build found on Modrinth for {}", loader.pretty_name(), version),
                        confirmed_incompatible: true,
                    };
                }
            },
        }
    }

    // Step 2: Try CurseForge when source is CurseforgeProject
    if let ContentSource::CurseforgeProject { project_id } = item.source {
        match resolve_curseforge_update(
            backend,
            &summary,
            folder,
            project_id,
            version,
            loader,
            update_channel,
        )
        .await
        {
            Ok(file) => {
                let Some(sha1) = file.hashes.iter().find(|h| h.algo == 1).map(|h| &h.value) else {
                    return ResolvedUpdate::Unavailable {
                        folder,
                        old_summary: summary,
                        action: ContentUpdateAction::ErrorInvalidHash,
                        reason: "CurseForge returned a file without a SHA-1 hash".into(),
                        confirmed_incompatible: false,
                    };
                };

                let mut latest_hash = [0u8; 20];
                if hex::decode_to_slice(&**sha1, &mut latest_hash).is_err() {
                    return ResolvedUpdate::Unavailable {
                        folder,
                        old_summary: summary,
                        action: ContentUpdateAction::ErrorInvalidHash,
                        reason: "CurseForge returned an invalid SHA-1 hash".into(),
                        confirmed_incompatible: false,
                    };
                }

                backend.mod_metadata_manager.set_cached_curseforge_info(
                    file.id,
                    CachedCurseforgeFileInfo {
                        hash: latest_hash,
                        filename: file.file_name.clone(),
                        disabled_third_party_downloads: file.download_url.is_none(),
                    },
                );

                if latest_hash == summary.content_summary.hash {
                    return ResolvedUpdate::UpToDate {
                        old_summary: summary,
                        action: ContentUpdateAction::AlreadyUpToDate,
                    };
                }

                let action = ContentUpdateAction::Curseforge {
                    file: file.clone(),
                    project_id,
                };

                if let Some(url) = file.download_url.clone() {
                    let mut new_path = summary.path.with_file_name(&*file.file_name);
                    if !summary.enabled {
                        new_path.add_extension("disabled");
                    }

                    let install_file = ContentInstallFile {
                        replace_old: Some(summary.path.clone()),
                        path: ContentInstallPath::Raw(new_path.into()),
                        download: ContentDownload::Url {
                            url,
                            sha1: latest_hash,
                            size: file.file_length as usize,
                        },
                        content_source: ContentSource::CurseforgeProject { project_id },
                        reason: ContentInstallReason::Update,
                    };

                    return ResolvedUpdate::AutoInstall {
                        old_summary: summary,
                        install_file,
                        action,
                    };
                }

                // CurseForge author blocked third-party launcher downloads -> fetch project link & queue manual download
                match backend.meta.fetch(CurseforgeProjectItem { project_id }).await {
                    Ok(project) => {
                        let manual_download = ManualCurseforgeDownload::new(&file, &project, latest_hash);
                        return ResolvedUpdate::BlockedCurseforge {
                            blocked: BlockedCurseforgeUpdate {
                                folder,
                                old_summary: summary,
                                file,
                                project,
                                hash: latest_hash,
                                manual_download,
                            },
                            action,
                        };
                    },
                    Err(err) => {
                        let fallback_url = format!("https://www.curseforge.com/projects/{project_id}");
                        return ResolvedUpdate::Unavailable {
                            folder,
                            old_summary: summary,
                            action,
                            reason: format!("CurseForge blocked third-party downloads (metadata error: {err}) — {fallback_url}"),
                            confirmed_incompatible: true,
                        };
                    },
                }
            },
            Err(Some(err)) => {
                return ResolvedUpdate::Unavailable {
                    folder,
                    old_summary: summary,
                    action: ContentUpdateAction::ErrorNotFound,
                    reason: format!("CurseForge lookup error: {err}"),
                    confirmed_incompatible: false,
                };
            },
            Err(None) => {
                return ResolvedUpdate::Unavailable {
                    folder,
                    old_summary: summary,
                    action: ContentUpdateAction::ErrorNotFound,
                    reason: format!("No compatible {} build found on CurseForge for {}", loader.pretty_name(), version),
                    confirmed_incompatible: true,
                };
            },
        }
    }

    ResolvedUpdate::Unavailable {
        folder,
        old_summary: summary,
        action: ContentUpdateAction::ManualInstall,
        reason: "Local/unknown source — not found on Modrinth or CurseForge".into(),
        confirmed_incompatible: true,
    }
}

pub async fn create_updated_instance(
    backend: Arc<BackendState>,
    source_id: InstanceID,
    name: Ustr,
    version: Ustr,
    loader: Loader,
    icon: Option<EmbeddedOrRaw>,
    modal_action: ModalAction,
) {
    let name_str = name.as_str();
    if !crate::fs::is_single_component_path_str(name_str) {
        modal_action.set_finished_with_error(format!("Unable to update instance, name must not be a path: {name_str}").into());
        return;
    }
    if !sanitize_filename::is_sanitized_with_options(
        name_str,
        sanitize_filename::OptionsForCheck {
            windows: true,
            ..Default::default()
        },
    ) {
        modal_action.set_finished_with_error(format!("Unable to update instance, name is invalid: {name_str}").into());
        return;
    }
    if backend.instance_state.read().instances.iter().any(|i| i.name == name) {
        modal_action.set_finished_with_error("Unable to update instance, name is already used".to_string().into());
        return;
    }

    let (source_root, mut target_config) = {
        let mut state = backend.instance_state.write();
        let Some(instance) = state.instances.get_mut(source_id) else {
            modal_action.set_finished_with_error("Unable to update instance, unknown source instance".to_string().into());
            return;
        };
        (instance.root_path.clone(), instance.configuration.get().clone())
    };

    let dest = backend.directories.instances_dir.join(name_str);
    if let Err(err) = fs::create_dir(&dest) {
        modal_action.set_finished_with_error(format!("Unable to create instance directory: {err}").into());
        return;
    }

    // Step 1: Copy all instance files (settings, configs, worlds, mods, packs, etc.)
    let copy_tracker = modal_action.push_tracker("Copying instance files & configs...".into());
    let copy_result = {
        let source_root = source_root.clone();
        let dest = dest.clone();
        let content_library_dir = backend.directories.content_library_dir.clone();
        let modal_action_clone = modal_action.clone();
        let copy_tracker_clone = copy_tracker.clone();

        tokio::task::spawn_blocking(move || {
            crate::duplicate::duplicate_with_content_library(
                &source_root,
                &dest,
                &content_library_dir,
                &|current, total| {
                    copy_tracker_clone.set_count(current as usize);
                    copy_tracker_clone.set_total(total as usize);
                },
                &|| {
                    if modal_action_clone.has_requested_cancel() {
                        copy_tracker_clone.set_title("Cancelling...".into());
                        Err(Error::new(ErrorKind::Interrupted, "Operation cancelled"))
                    } else {
                        Ok(())
                    }
                },
            )
        })
        .await
    };

    match copy_result {
        Ok(Ok(())) => {
            copy_tracker.set_finished(ProgressTrackerFinishType::Normal);
        },
        Ok(Err(error)) => {
            let _ = fs::remove_dir_all(&dest);
            if modal_action.has_requested_cancel() {
                copy_tracker.set_finished(ProgressTrackerFinishType::Fast);
            } else {
                copy_tracker.set_finished(ProgressTrackerFinishType::Error);
                modal_action.set_finished_with_error(error.to_string().into());
            }
            modal_action.set_finished();
            return;
        },
        Err(join_err) => {
            let _ = fs::remove_dir_all(&dest);
            copy_tracker.set_finished(ProgressTrackerFinishType::Error);
            modal_action.set_finished_with_error(format!("Copy task failed: {join_err}").into());
            modal_action.set_finished();
            return;
        },
    }

    // Step 2: Update target Minecraft version, loader, and optional icon in the new instance
    let remove_incompatible_mods = target_config.minecraft_version != version || target_config.loader != loader;
    target_config.minecraft_version = version;
    target_config.loader = loader;
    target_config.preferred_loader_version = None;

    match &icon {
        Some(EmbeddedOrRaw::Embedded(e)) => {
            let _ = fs::remove_file(dest.join("icon.png"));
            target_config.instance_fallback_icon = Some(Ustr::from(&**e));
        },
        Some(EmbeddedOrRaw::Raw(bytes)) => {
            if let Some(png) = convert_icon_to_png(bytes) {
                let _ = crate::fs::write_safe(&dest.join("icon.png"), &png);
                target_config.instance_fallback_icon = None;
            }
        },
        None => {},
    }

    let info_path = dest.join("info_v1.json");
    if let Err(err) = crate::fs::write_safe(&info_path, serde_json::to_string(&target_config).unwrap().as_bytes()) {
        modal_action.set_finished_with_error(format!("Unable to save updated instance config: {err}").into());
        modal_action.set_finished();
        return;
    }

    let Some(new_id) = backend.load_instance_from_path(&dest, true, true) else {
        modal_action.set_finished_with_error("Unable to load newly created updated instance".into());
        modal_action.set_finished();
        return;
    };

    if let Some(instance) = backend.instance_state.write().instances.get_mut(new_id) {
        instance.configuration.modify(|cfg| {
            cfg.minecraft_version = version;
            cfg.loader = loader;
            cfg.preferred_loader_version = None;
            cfg.instance_fallback_icon = target_config.instance_fallback_icon;
        });
        for content_folder in ContentFolder::iter() {
            instance.mark_content_dirty(&backend, content_folder, FolderChanges::all_dirty(), false);
        }
    }

    let update_channel = target_config.update_channel;

    // Step 3: Load all content from the copied instance
    let mut all_content: Vec<(ContentFolder, Arc<InstanceContentSummary>)> = Vec::new();
    for folder in ContentFolder::iter() {
        if folder == ContentFolder::Mods && loader == Loader::Vanilla {
            continue;
        }
        if let Some(summaries) = Instance::load_content(backend.clone(), new_id, folder).await {
            for summary in summaries.iter() {
                all_content.push((folder, Arc::new(summary.clone())));
            }
        }
    }

    if all_content.is_empty() {
        modal_action.set_finished();
        backend.send.send_success(format!("Created updated instance '{name}' for Minecraft {version}"));
        backend.send.send(MessageToFrontend::Refresh);
        return;
    }

    // Step 4: Identify sources (including Murmur2 fingerprint resolution for Manual files)
    let resolve_tracker = modal_action.push_tracker(format!("Checking compatibility for {version}...").into());
    resolve_tracker.set_total(all_content.len());

    let mut resolved_items: Vec<ResolvedContent> = Vec::with_capacity(all_content.len());
    let mut fingerprint_candidates: Vec<(usize, u32)> = Vec::new();
    {
        let sources = backend.mod_metadata_manager.read_content_sources();
        for (folder, summary) in all_content {
            let source = sources.get(&summary.content_summary.hash);
            let idx = resolved_items.len();
            if matches!(source, ContentSource::Manual) {
                if let Ok(fp) = crate::export::compute_murmur2(&summary.path) {
                    fingerprint_candidates.push((idx, fp));
                }
            }
            resolved_items.push(ResolvedContent {
                folder,
                summary,
                source,
            });
        }
    }

    if !fingerprint_candidates.is_empty() {
        let fingerprints: Vec<u32> = fingerprint_candidates.iter().map(|(_, fp)| *fp).collect();
        let req = CurseforgeFingerprintRequest { fingerprints };
        if let Ok(resp) = backend.meta.fetch(CurseforgeFingerprintMetadataItem(&req)).await {
            let mut by_fp: FxHashMap<u32, u32> = FxHashMap::default();
            for m in resp.data.exact_matches.iter() {
                by_fp.insert(m.file.file_fingerprint, m.file.mod_id);
            }
            for (idx, fp) in fingerprint_candidates {
                if let Some(&project_id) = by_fp.get(&fp) {
                    let cf_source = ContentSource::CurseforgeProject { project_id };
                    backend
                        .mod_metadata_manager
                        .set_content_source(resolved_items[idx].summary.content_summary.hash, cf_source.clone());
                    resolved_items[idx].source = cf_source;
                }
            }
        }
    }

    let semaphore = Arc::new(Semaphore::new(8));
    let mut resolution_futures = Vec::with_capacity(resolved_items.len());
    for item in resolved_items {
        let backend = backend.clone();
        let semaphore = semaphore.clone();
        let tracker = resolve_tracker.clone();
        resolution_futures.push(async move {
            let _permit = semaphore.acquire().await.unwrap();
            let res = resolve_single_item(&backend, item, version, loader, update_channel).await;
            tracker.add_count(1);
            res
        });
    }

    let resolved_updates = futures::future::join_all(resolution_futures).await;
    resolve_tracker.set_finished(ProgressTrackerFinishType::Normal);

    if modal_action.has_requested_cancel() {
        modal_action.set_finished();
        return;
    }

    let mut auto_install_files: Vec<ContentInstallFile> = Vec::new();
    let mut blocked_cf_updates: Vec<BlockedCurseforgeUpdate> = Vec::new();
    let mut unavailable_messages: Vec<String> = Vec::new();
    let mut up_to_date_count: usize = 0;

    {
        let mut meta_updates = backend.mod_metadata_manager.updates.write();
        for item in resolved_updates {
            match item {
                ResolvedUpdate::AutoInstall {
                    old_summary,
                    install_file,
                    action,
                } => {
                    meta_updates.insert(
                        ContentUpdateKey {
                            hash: old_summary.content_summary.hash,
                            loader,
                            version,
                        },
                        action,
                    );
                    auto_install_files.push(install_file);
                },
                ResolvedUpdate::BlockedCurseforge { blocked, action } => {
                    meta_updates.insert(
                        ContentUpdateKey {
                            hash: blocked.old_summary.content_summary.hash,
                            loader,
                            version,
                        },
                        action,
                    );
                    blocked_cf_updates.push(blocked);
                },
                ResolvedUpdate::UpToDate { old_summary, action } => {
                    meta_updates.insert(
                        ContentUpdateKey {
                            hash: old_summary.content_summary.hash,
                            loader,
                            version,
                        },
                        action,
                    );
                    up_to_date_count += 1;
                },
                ResolvedUpdate::Unavailable {
                    folder,
                    old_summary,
                    action,
                    reason,
                    confirmed_incompatible,
                } => {
                    meta_updates.insert(
                        ContentUpdateKey {
                            hash: old_summary.content_summary.hash,
                            loader,
                            version,
                        },
                        action,
                    );
                    let removed = remove_incompatible_mods
                        && confirmed_incompatible
                        && folder == ContentFolder::Mods
                        && remove_incompatible_mod(&old_summary);
                    if removed {
                        unavailable_messages.push(format!("• {} — {} (removed from new instance)", display_name(&old_summary), reason));
                    } else {
                        unavailable_messages.push(format!("• {} — {}", display_name(&old_summary), reason));
                    }
                },
            }
        }
    }

    let mut updated_count: usize = 0;
    let mut install_error: Option<Arc<str>> = None;

    let manual_downloads: Vec<ManualCurseforgeDownload> = blocked_cf_updates
        .iter()
        .map(|b| b.manual_download.clone())
        .collect();

    if !manual_downloads.is_empty() {
        backend.send.send_warning(format!(
            "{} CurseForge mod(s) block third-party downloads. Use the links dialog to download them manually.",
            manual_downloads.len()
        ));
    }

    let auto_count = auto_install_files.len();
    let child_modal = ModalAction::default();
    let cancel_token = modal_action.request_cancel.clone();
    let child_cancel = child_modal.request_cancel.clone();
    tokio::task::spawn(async move {
        cancel_token.cancelled().await;
        child_cancel.cancel();
    });

    if auto_count > 0 && !manual_downloads.is_empty() {
        let content_install = ContentInstall {
            target: InstallTarget::Instance(new_id),
            loader,
            minecraft_version: version,
            files: auto_install_files.into(),
        };
        let manual_tracker = modal_action.push_tracker(format!("Waiting for {} manual CurseForge download(s)", manual_downloads.len()).into());
        manual_tracker.add_total(1);

        _ = futures::join! {
            backend.install_content(content_install, child_modal.clone()),
            async {
                backend.create_manual_curseforge_download_session(manual_downloads.clone()).await;
                manual_tracker.add_count(1);
                manual_tracker.set_finished(ProgressTrackerFinishType::Normal);
            },
        };
        install_error = child_modal.get_error_message();
        if install_error.is_none() {
            updated_count += auto_count;
        }
    } else if auto_count > 0 {
        let content_install = ContentInstall {
            target: InstallTarget::Instance(new_id),
            loader,
            minecraft_version: version,
            files: auto_install_files.into(),
        };
        let download_tracker = modal_action.push_tracker(format!("Downloading {auto_count} compatible update(s)...").into());
        download_tracker.add_total(1);
        backend.install_content(content_install, child_modal.clone()).await;
        install_error = child_modal.get_error_message();
        download_tracker.add_count(1);
        download_tracker.set_finished(ProgressTrackerFinishType::from_err(install_error.is_some()));
        if install_error.is_none() {
            updated_count += auto_count;
        }
    } else if !manual_downloads.is_empty() {
        let manual_tracker = modal_action.push_tracker(format!("Waiting for {} manual CurseForge download(s)", manual_downloads.len()).into());
        manual_tracker.add_total(1);
        backend.create_manual_curseforge_download_session(manual_downloads.clone()).await;
        manual_tracker.add_count(1);
        manual_tracker.set_finished(ProgressTrackerFinishType::Normal);
    }

    // Step 5: Install any CurseForge mods that the user manually downloaded via the links dialog
    let mut skipped_blocked_cf: Vec<String> = Vec::new();
    for blocked in blocked_cf_updates {
        let extension = Path::new(&*blocked.file.file_name).extension();
        let lib_path = crate::fs::create_content_library_path_osstrext(
            &backend.directories.content_library_dir,
            blocked.hash,
            extension,
        );

        if lib_path.exists() {
            backend.mod_metadata_manager.set_content_source(
                blocked.hash,
                ContentSource::CurseforgeProject {
                    project_id: blocked.file.mod_id,
                },
            );

            let mut target_path = blocked.old_summary.path.with_file_name(&*blocked.file.file_name);
            if !blocked.old_summary.enabled {
                target_path.add_extension("disabled");
            }

            if let Some(parent) = target_path.parent() {
                let _ = fs::create_dir_all(parent);
            }

            if crate::fs::fastcopy(&lib_path, &target_path, true, true).is_ok() {
                let new_summary = backend.mod_metadata_manager.get_path(&lib_path);
                backend.replace_aux_path(&blocked.old_summary.path, &new_summary, &target_path);
                if matches!(new_summary.extra, ContentType::ShaderPack) {
                    BackendState::replace_shaderpack_settings_path(&blocked.old_summary.path, &target_path);
                }
                if blocked.old_summary.path.as_ref() != target_path.as_path() {
                    let _ = fs::remove_file(&blocked.old_summary.path);
                }
                updated_count += 1;
                continue;
            }
        }

        let removed = remove_incompatible_mods
            && blocked.folder == ContentFolder::Mods
            && remove_incompatible_mod(&blocked.old_summary);
        if removed {
            skipped_blocked_cf.push(format!(
                "• {} ({}) — author blocked third-party download (old version removed): {}",
                blocked.project.name, blocked.file.file_name, blocked.manual_download.page_url
            ));
        } else {
            skipped_blocked_cf.push(format!(
                "• {} ({}) — author blocked third-party download: {}",
                blocked.project.name, blocked.file.file_name, blocked.manual_download.page_url
            ));
        }
    }

    // Refresh content folders so the Mods tab immediately reflects updated files and any remaining incompatible statuses
    for content_folder in ContentFolder::iter() {
        if let Some(instance) = backend.instance_state.write().instances.get_mut(new_id) {
            instance.mark_content_dirty(&backend, content_folder, FolderChanges::all_dirty(), false);
        }
        _ = Instance::load_content(backend.clone(), new_id, content_folder).await;
    }
    backend.send.send(MessageToFrontend::Refresh);

    // Build final report if anything had errors, incompatibilities, or skipped CurseForge third-party blocks
    if install_error.is_some() || !skipped_blocked_cf.is_empty() || !unavailable_messages.is_empty() {
        let mut sections = Vec::new();
        sections.push(format!(
            "Created '{name}' ({} {version}). Updated: {updated_count}, Already compatible: {up_to_date_count}.",
            loader.pretty_name()
        ));

        if let Some(err) = install_error {
            sections.push(format!("Download error:\n{err}"));
        }

        if !skipped_blocked_cf.is_empty() {
            sections.push(format!(
                "CurseForge mods blocking third-party downloads (download via browser links):\n{}",
                skipped_blocked_cf.join("\n")
            ));
        }

        if !unavailable_messages.is_empty() {
            sections.push(format!(
                "Items without a compatible update for {} ({}):\n{}",
                version,
                loader.pretty_name(),
                unavailable_messages.join("\n")
            ));
        }

        modal_action.set_finished_with_error(sections.join("\n\n").into());
    } else {
        modal_action.set_finished();
        backend.send.send_success(format!(
            "Created updated instance '{name}' for {} {version} ({updated_count} updated, {up_to_date_count} already compatible)",
            loader.pretty_name()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge::instance::{InstanceContentID, UNKNOWN_CONTENT_SUMMARY};
    use schema::curseforge::CurseforgeModLoaderType;

    fn dummy_summary(extra: ContentType) -> InstanceContentSummary {
        let mut content_summary = UNKNOWN_CONTENT_SUMMARY.as_ref().clone();
        content_summary.extra = extra;
        InstanceContentSummary {
            content_summary: Arc::new(content_summary),
            id: InstanceContentID::dangling(),
            filename: "example.jar".into(),
            lowercase_search_keys: Arc::from([]),
            filename_hash: 1,
            modified_unix_ms: 0,
            path: Path::new("example.jar").into(),
            can_toggle: true,
            enabled: true,
            content_source: ContentSource::Manual,
            update: bridge::instance::ContentUpdateContext::new(
                bridge::instance::ContentUpdateStatus::Unknown,
                Loader::Vanilla,
                "",
            ),
            disabled_children: Arc::default(),
        }
    }

    #[test]
    fn mods_folder_uses_target_loader_for_cross_loader_updates() {
        let forge_mod = dummy_summary(ContentType::Forge);
        assert_eq!(
            modrinth_target_loaders(ContentFolder::Mods, &forge_mod, Loader::NeoForge).as_ref(),
            &[ModrinthLoader::NeoForge]
        );
        assert_eq!(
            curseforge_target_loader(ContentFolder::Mods, &forge_mod, Loader::NeoForge),
            Some(CurseforgeModLoaderType::NeoForge as u32)
        );
    }

    #[test]
    fn resource_and_shader_packs_keep_pack_loaders() {
        let resource_pack = dummy_summary(ContentType::ResourcePack);
        assert_eq!(
            modrinth_target_loaders(ContentFolder::ResourcePacks, &resource_pack, Loader::Fabric).as_ref(),
            &[ModrinthLoader::Minecraft]
        );
        assert_eq!(
            curseforge_target_loader(ContentFolder::ResourcePacks, &resource_pack, Loader::Fabric),
            None
        );

        let shader_pack = dummy_summary(ContentType::ShaderPack);
        assert_eq!(
            modrinth_target_loaders(ContentFolder::Shaders, &shader_pack, Loader::NeoForge).as_ref(),
            &[ModrinthLoader::Iris, ModrinthLoader::Optifine, ModrinthLoader::Canvas]
        );
    }

    #[test]
    fn game_version_fallbacks_only_apply_to_hotfix_drops() {
        assert_eq!(
            game_version_fallbacks(Ustr::from("26.4.1")),
            vec![Ustr::from("26.4.1"), Ustr::from("26.4")]
        );
        assert_eq!(
            game_version_fallbacks(Ustr::from("26.4")),
            vec![Ustr::from("26.4")]
        );
        assert_eq!(
            game_version_fallbacks(Ustr::from("1.21.4")),
            vec![Ustr::from("1.21.4")]
        );
    }

    #[test]
    fn remove_incompatible_mod_deletes_file() {
        let temp_path = std::env::temp_dir().join(format!("cubelauncher_test_mod_{}.jar", std::process::id()));
        fs::write(&temp_path, b"dummy").unwrap();
        let mut summary = dummy_summary(ContentType::Fabric);
        summary.path = Arc::from(temp_path.as_path());
        summary.filename = temp_path.file_name().unwrap().to_string_lossy().into();
        assert!(remove_incompatible_mod(&summary));
        assert!(!temp_path.exists());
    }
}
