use super::sync_content_files::{
    project_type_for_file, sync_instance_content_files,
};
use crate::api::curseforge::normalize::{
    Source, SourceProject, SourceVersionFile,
};
use crate::pack::install_from::{PackFileHash, PackFormat};
use crate::state::content_store::content_file_path;
use crate::state::instances::adapters::sqlite;
use crate::state::instances::{
    ContentEntry, ContentSet, ContentSourceKind, Instance, InstanceFile,
    InstanceInstallCandidate, InstanceInstallTarget, InstanceLink,
};
use crate::state::{
    CacheBehaviour, CachedEntry, CachedFile, CachedFileUpdate, ContentFile,
    ContentItem, ContentItemOwner, ContentItemProject, ContentItemVersion,
    Dependency, License, LinkedModpackInfo, ModLoader, Organization, OwnerType,
    Project, ProjectType, ReleaseChannel, TeamMember, Version,
    VersionEnvironment, VersionV3,
};
use crate::util::fetch::{DownloadMeta, DownloadReason, FetchSemaphore};
use crate::{ErrorKind, State};
use anyhow::{Context, bail};
use dashmap::DashMap;
use futures::StreamExt;
use path_util::SafeRelativeUtf8UnixPathBuf;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
struct ResolvedContentScope {
    instance: Instance,
    content_set: ContentSet,
}

#[derive(Clone, Copy)]
enum ContentReadMode {
    Indexed,
    Reconcile,
}

#[derive(Clone, Copy, Debug)]
enum ContentFilter<'a> {
    All,
    ExcludeModpack(&'a ModpackIdentifiers),
    ExcludeSourceKind {
        source_kind: ContentSourceKind,
        exclude_untracked: bool,
    },
    OnlyModpack(&'a ModpackIdentifiers),
    OnlySourceKind {
        source_kind: ContentSourceKind,
        include_untracked: bool,
    },
}

pub(crate) async fn list_content_sets(
    instance_id: &str,
    pool: &SqlitePool,
) -> crate::Result<Vec<ContentSet>> {
    let instance = sqlite::instance_rows::get_instance_by_id(instance_id, pool)
        .await?
        .ok_or(ErrorKind::InputError("unknown instance".to_string()))?;

    sqlite::content_rows::get_content_sets_for_instance(&instance.id, pool)
        .await
}

pub(crate) async fn get_content_projects(
    instance_id: &str,
    content_set_id: Option<&str>,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<DashMap<String, ContentFile>> {
    let resolved = resolve_content_scope_with_instance(
        instance_id,
        content_set_id,
        &state.pool,
    )
    .await?;

    content_projects_for_scope(
        &resolved,
        cache_behaviour,
        state,
        ContentFilter::All,
    )
    .await
}

pub(crate) async fn get_installed_project_ids_for_instance(
    instance_id: &str,
    content_set_id: Option<&str>,
    state: &State,
) -> crate::Result<Vec<String>> {
    let projects =
        get_content_projects(instance_id, content_set_id, None, state).await?;

    Ok(projects
        .into_iter()
        .flat_map(|(_, file)| {
            let metadata = file.metadata;
            let mr_id = metadata
                .as_ref()
                .map(|metadata| metadata.project_id.clone())
                .unwrap_or_default();
            let cf_id = metadata
                .as_ref()
                .and_then(|metadata| metadata.cf_project_id)
                .map(|id| format!("cf-{id}"));
            [(!mr_id.is_empty()).then_some(mr_id), cf_id]
                .into_iter()
                .flatten()
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect())
}

/// Metadata enrichment must never fail the content listing. Both APIs hand out
/// error-budget/rate-limit refusals ("Too many API errors, try again in N
/// minutes"), and propagating one of those turned the whole projects page into
/// an error instead of simply showing the rows without that extra metadata.
async fn cached_or_empty<T>(
    fetch: impl std::future::Future<Output = crate::Result<Vec<T>>>,
    what: &str,
) -> Vec<T> {
    match fetch.await {
        Ok(values) => values,
        Err(err) => {
            tracing::warn!(
                "Unable to fetch {what}: {err}; continuing without it"
            );
            Vec::new()
        }
    }
}

/// Like `cached_or_empty`, but a failed live fetch retries from cache first:
/// a throttled lookup must not blank out badges that the cache can still
/// answer. The bool reports whether live data was used.
async fn cached_or_stale<T>(
    live: impl std::future::Future<Output = crate::Result<Vec<T>>>,
    stale: impl std::future::Future<Output = crate::Result<Vec<T>>>,
    what: &str,
) -> (Vec<T>, bool) {
    match live.await {
        Ok(values) => (values, true),
        Err(err) => {
            tracing::warn!(
                "Unable to fetch {what}: {err}; falling back to cached data"
            );
            match stale.await {
                Ok(values) => (values, false),
                Err(err) => {
                    tracing::warn!(
                        "Unable to fetch cached {what}: {err}; continuing \
                         without it"
                    );
                    (Vec::new(), false)
                }
            }
        }
    }
}

#[derive(sqlx::FromRow)]
struct InstanceInstallCandidateRow {
    id: String,
    name: String,
    icon_path: Option<String>,
    game_version: String,
    loader: String,
    update_channel: String,
    installed: i64,
    content_set_id: String,
}

pub(crate) async fn get_instance_install_candidates(
    project_id: &str,
    cf_project_id: Option<i64>,
    slug: Option<&str>,
    title: &str,
    project_type: ProjectType,
    targets: &[InstanceInstallTarget],
    state: &State,
) -> crate::Result<Vec<InstanceInstallCandidate>> {
    let rows = sqlx::query_as!(
        InstanceInstallCandidateRow,
        r#"
		SELECT
			i.id,
			i.name,
			i.icon_path,
			cs.game_version,
			cs.loader,
			i.update_channel,
			CASE
				WHEN EXISTS (
					SELECT 1
					FROM instance_content_entries entry
					INNER JOIN instance_files file
						ON file.id = entry.file_id
					WHERE entry.content_set_id = cs.id
						AND (entry.project_id = ?
							OR entry.cf_project_id = ?)
						AND file.missing = 0
				)
					THEN 1
				ELSE 0
			END AS "installed!: i64",
			cs.id AS "content_set_id!"
		FROM instances i
		INNER JOIN instance_content_sets cs
			ON cs.id = i.applied_content_set_id
		LEFT JOIN instance_links link
			ON link.instance_id = i.id
		WHERE COALESCE(link.link_kind, 'unmanaged') NOT IN (
			'server_project',
			'server_project_modpack'
		)
		ORDER BY i.name ASC
		"#,
        project_id,
        cf_project_id,
    )
    .fetch_all(&state.pool)
    .await?;

    let mut candidates = Vec::with_capacity(rows.len());
    let viewing_is_curseforge = cf_project_id.is_some();
    for row in rows {
        let loader = ModLoader::from_string(&row.loader);
        let compatible = instance_matches_targets(
            project_type,
            &row.game_version,
            loader.as_str(),
            targets,
        );

        let installed = if row.installed != 0 {
            true
        } else {
            let cross = super::source_link::installed_cross_source(
                &row.id,
                &row.content_set_id,
                state,
            )
            .await;
            super::source_link::project_already_installed(
                project_type,
                (!project_id.is_empty()).then_some(project_id),
                cf_project_id,
                slug,
                title,
                &cross,
            )
        };

        // An instance that already has this project from the other source can
        // be switched instead of installed into, but only when the exact
        // installed file also exists on the source being viewed.
        let mut switchable_path = None;
        if installed {
            // Probe the installed file itself instead of scanning every
            // opposite-source file: that scan read hundreds of jars and
            // queued minutes of fingerprint requests just to build the
            // instance picker.
            if let Some(path) = installed_project_path(
                &row.content_set_id,
                project_id,
                cf_project_id,
                state,
            )
            .await
            {
                let counterpart = super::source_link::get_source_counterpart(
                    &row.id, &path, state,
                )
                .await;
                let is_viewed_project = if viewing_is_curseforge {
                    counterpart.curseforge_project_id == cf_project_id
                } else {
                    !project_id.is_empty()
                        && counterpart.modrinth_project_id.as_deref()
                            == Some(project_id)
                };
                if is_viewed_project && counterpart.can_switch() {
                    switchable_path = Some(path);
                }
            }
        }

        candidates.push(InstanceInstallCandidate {
            id: row.id,
            name: row.name,
            icon_path: row.icon_path,
            game_version: row.game_version,
            loader,
            update_channel: ReleaseChannel::from_key(&row.update_channel),
            installed,
            compatible,
            switchable: switchable_path.is_some(),
            switchable_path,
        });
    }

    Ok(candidates)
}

/// Relative path of the installed file for a project in an instance. Runtime
/// query so the prepared-query cache does not need regenerating.
async fn installed_project_path(
    content_set_id: &str,
    project_id: &str,
    cf_project_id: Option<i64>,
    state: &State,
) -> Option<String> {
    sqlx::query_as::<_, (String,)>(
        r#"
		SELECT f.relative_path
		FROM instance_content_entries entry
		INNER JOIN instance_files f ON f.id = entry.file_id
		WHERE entry.content_set_id = ?
			AND (entry.project_id = ? OR entry.cf_project_id = ?)
			AND f.missing = 0
		LIMIT 1
		"#,
    )
    .bind(content_set_id)
    .bind(project_id)
    .bind(cf_project_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or_default()
    .map(|(relative_path,)| relative_path)
}

fn instance_matches_targets(
    project_type: ProjectType,
    game_version: &str,
    loader: &str,
    targets: &[InstanceInstallTarget],
) -> bool {
    targets.iter().any(|target| {
        target.game_version == game_version
            && (project_type != ProjectType::Mod
                || target.loader == loader
                || target.loader == "datapack")
    })
}

pub(crate) async fn list_content(
    instance_id: &str,
    content_set_id: Option<&str>,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<Vec<ContentItem>> {
    list_content_inner(
        instance_id,
        content_set_id,
        cache_behaviour,
        false,
        ContentReadMode::Reconcile,
        state,
    )
    .await
}

pub(crate) async fn list_indexed_content(
    instance_id: &str,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<Vec<ContentItem>> {
    list_content_inner(
        instance_id,
        None,
        cache_behaviour,
        false,
        ContentReadMode::Indexed,
        state,
    )
    .await
}

pub(crate) async fn list_pack_content(
    instance_id: &str,
    state: &State,
) -> crate::Result<Vec<ContentItem>> {
    list_content_inner(
        instance_id,
        None,
        None,
        true,
        ContentReadMode::Reconcile,
        state,
    )
    .await
}

async fn list_content_inner(
    instance_id: &str,
    content_set_id: Option<&str>,
    cache_behaviour: Option<CacheBehaviour>,
    packs_only: bool,
    read_mode: ContentReadMode,
    state: &State,
) -> crate::Result<Vec<ContentItem>> {
    let resolved = resolve_content_scope_with_instance(
        instance_id,
        content_set_id,
        &state.pool,
    )
    .await?;
    let link = sqlite::instance_rows::get_instance_link(
        &resolved.instance.id,
        &state.pool,
    )
    .await?;
    let imported_modpack_scope = is_imported_modpack_scope(&link);
    let linked_modpack_source_kind = linked_modpack_source_kind(&link);
    let modpack_ids = if imported_modpack_scope {
        None
    } else {
        match linked_modpack_ids(&link) {
            Some((_, version_id)) => {
                get_cached_modpack_identifiers(
                    &version_id,
                    &state.pool,
                    &state.api_semaphore,
                )
                .await?
            }
            None => None,
        }
    };
    let filter = if imported_modpack_scope {
        ContentFilter::ExcludeSourceKind {
            source_kind: imported_scope_source_kind(&link),
            exclude_untracked: resolved.instance.install_stage
                != crate::state::InstanceInstallStage::Installed,
        }
    } else if let Some(ids) = modpack_ids.as_ref() {
        ContentFilter::ExcludeModpack(ids)
    } else if let Some(source_kind) = linked_modpack_source_kind {
        ContentFilter::ExcludeSourceKind {
            source_kind,
            exclude_untracked: true,
        }
    } else {
        ContentFilter::All
    };
    let files = content_projects_for_scope_inner(
        &resolved,
        cache_behaviour,
        state,
        filter,
        packs_only,
        read_mode,
    )
    .await?;
    let files = files.into_iter().collect::<Vec<_>>();

    content_files_to_content_items(
        &resolved.instance,
        resolved.content_set.loader,
        &files,
        cache_behaviour,
        state,
    )
    .await
}

pub(crate) async fn list_linked_modpack_content(
    instance_id: &str,
    content_set_id: Option<&str>,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<Vec<ContentItem>> {
    let resolved = resolve_content_scope_with_instance(
        instance_id,
        content_set_id,
        &state.pool,
    )
    .await?;
    let Some(selection) = linked_modpack_selection(&resolved, state).await?
    else {
        return Ok(Vec::new());
    };
    let files = content_projects_for_scope_inner(
        &resolved,
        cache_behaviour,
        state,
        selection.filter(),
        false,
        ContentReadMode::Indexed,
    )
    .await?;
    let files = files.into_iter().collect::<Vec<_>>();

    content_files_to_content_items(
        &resolved.instance,
        resolved.content_set.loader,
        &files,
        cache_behaviour,
        state,
    )
    .await
}

pub(crate) async fn count_linked_modpack_content(
    instance_id: &str,
    state: &State,
) -> crate::Result<HashMap<ProjectType, u32>> {
    let resolved =
        resolve_content_scope_with_instance(instance_id, None, &state.pool)
            .await?;
    let Some(selection) = linked_modpack_selection(&resolved, state).await?
    else {
        return Ok(HashMap::new());
    };
    let filter = selection.filter();
    let files = sqlite::content_rows::get_instance_files(
        &resolved.instance.id,
        &state.pool,
    )
    .await?;
    let entries = sqlite::content_rows::get_content_entries(
        &resolved.content_set.id,
        &state.pool,
    )
    .await?;
    let entries_by_file_id = entries
        .iter()
        .filter_map(|entry| {
            entry.file_id.as_deref().map(|file_id| (file_id, entry))
        })
        .collect::<HashMap<_, _>>();
    let files = files
        .into_iter()
        .filter(|file| {
            !file.missing
                && project_type_for_file(file).is_some()
                && !excluded_before_lookup(
                    filter,
                    &file.sha1,
                    entries_by_file_id.get(file.id.as_str()).copied(),
                )
        })
        .collect::<Vec<_>>();
    let file_info_by_hash = match filter {
        ContentFilter::OnlyModpack(ids) => {
            let hashes = files
                .iter()
                .filter(|file| !ids.hashes.contains(&file.sha1))
                .map(|file| file.sha1.as_str())
                .collect::<Vec<_>>();
            CachedEntry::get_cached_file_many(&hashes, &state.pool)
                .await?
                .into_iter()
                .map(|file| (file.hash.clone(), file))
                .collect::<HashMap<_, _>>()
        }
        _ => HashMap::new(),
    };

    let mut counts = HashMap::new();
    for file in &files {
        if let ContentFilter::OnlyModpack(ids) = filter
            && !ids.is_modpack_file(
                &file.sha1,
                file_info_by_hash.get(&file.sha1),
                entries_by_file_id
                    .get(file.id.as_str())
                    .and_then(|entry| entry.project_id.as_deref()),
            )
        {
            continue;
        }
        if let Some(project_type) = project_type_for_file(file) {
            *counts.entry(project_type).or_insert(0) += 1;
        }
    }

    Ok(counts)
}

enum LinkedModpackSelection {
    SourceKind {
        source_kind: ContentSourceKind,
        include_untracked: bool,
    },
    Identifiers(ModpackIdentifiers),
}

impl LinkedModpackSelection {
    fn filter(&self) -> ContentFilter<'_> {
        match self {
            Self::SourceKind {
                source_kind,
                include_untracked,
            } => ContentFilter::OnlySourceKind {
                source_kind: *source_kind,
                include_untracked: *include_untracked,
            },
            Self::Identifiers(ids) => ContentFilter::OnlyModpack(ids),
        }
    }
}

async fn linked_modpack_selection(
    resolved: &ResolvedContentScope,
    state: &State,
) -> crate::Result<Option<LinkedModpackSelection>> {
    let link = sqlite::instance_rows::get_instance_link(
        &resolved.instance.id,
        &state.pool,
    )
    .await?;
    if is_imported_modpack_scope(&link) {
        return Ok(Some(LinkedModpackSelection::SourceKind {
            source_kind: imported_scope_source_kind(&link),
            include_untracked: resolved.instance.install_stage
                != crate::state::InstanceInstallStage::Installed,
        }));
    }

    let Some((_, version_id)) = linked_modpack_ids(&link) else {
        return Ok(None);
    };
    match get_modpack_identifiers(
        &version_id,
        &resolved.content_set,
        state,
        &state.pool,
        &state.api_semaphore,
    )
    .await
    {
        Ok(ids) => return Ok(Some(LinkedModpackSelection::Identifiers(ids))),
        Err(err) => {
            tracing::warn!("Failed to fetch modpack identifiers: {}", err);
        }
    }

    Ok(linked_modpack_source_kind(&link).map(|source_kind| {
        LinkedModpackSelection::SourceKind {
            source_kind,
            include_untracked: true,
        }
    }))
}

pub(crate) async fn get_linked_modpack_info(
    instance_id: &str,
    content_set_id: Option<&str>,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<Option<LinkedModpackInfo>> {
    let resolved = resolve_content_scope_with_instance(
        instance_id,
        content_set_id,
        &state.pool,
    )
    .await?;
    let link = sqlite::instance_rows::get_instance_link(
        &resolved.instance.id,
        &state.pool,
    )
    .await?;
    if let InstanceLink::CurseforgeModpack {
        project_id,
        file_id,
    } = &link
    {
        return get_curseforge_modpack_info(
            *project_id,
            *file_id,
            &resolved.content_set.game_version,
            resolved.content_set.loader.as_str(),
            resolved.instance.update_channel,
            cache_behaviour,
            state,
        )
        .await
        .map(Some);
    }
    let Some((project_id, version_id)) =
        linked_modpack_ids_for_instance(&resolved.instance.id, &state.pool)
            .await?
    else {
        return Ok(None);
    };
    let (project, version) = tokio::try_join!(
        CachedEntry::get_project(
            &project_id,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        ),
        CachedEntry::get_version(
            &version_id,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        ),
    )?;
    let version_project_id = version
        .as_ref()
        .filter(|version| version.project_id != project_id)
        .map(|version| version.project_id.clone());
    let project = if let Some(version_project_id) = version_project_id {
        CachedEntry::get_project(
            &version_project_id,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await?
        .or(project)
    } else {
        project
    };
    let project = project.ok_or(ErrorKind::InputError(format!(
        "linked modpack project {project_id} not found"
    )))?;
    let owner = if let Some(org_id) = &project.organization {
        let org = CachedEntry::get_organization(
            org_id,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await?;
        org.map(|org| ContentItemOwner {
            id: org.id,
            name: org.name,
            avatar_url: org.icon_url,
            owner_type: OwnerType::Organization,
        })
    } else {
        let team = CachedEntry::get_team(
            &project.team,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await?;
        team.and_then(|team| {
            team.into_iter()
                .find(|member| member.is_owner)
                .map(|member| ContentItemOwner {
                    id: member.user.id,
                    name: member.user.username,
                    avatar_url: member.user.avatar_url,
                    owner_type: OwnerType::User,
                })
        })
    };
    let update = match &version {
        Some(version) => linked_modpack_update(
            version,
            resolved.instance.update_channel,
            cache_behaviour,
            state,
        )
        .await?
        .map(|update| (version, update)),
        None => None,
    };
    let update_version = match update {
        Some((installed_version, update)) => CachedEntry::get_version(
            &update.update_version_id,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await?
        .filter(|update_version| {
            update_version.project_id == installed_version.project_id
        }),
        None => None,
    };
    let update_version_id = update_version
        .as_ref()
        .map(|update_version| update_version.id.clone());
    let has_update = update_version.is_some();

    Ok(Some(LinkedModpackInfo {
        project,
        version,
        owner,
        has_update,
        update_version_id,
        update_version,
    }))
}

pub(crate) async fn dependencies_to_content_items(
    dependencies: &[Dependency],
    cache_behaviour: Option<CacheBehaviour>,
    pool: &SqlitePool,
    fetch_semaphore: &FetchSemaphore,
) -> crate::Result<Vec<ContentItem>> {
    let project_ids = dependencies
        .iter()
        .filter_map(|dependency| dependency.project_id.clone())
        .collect::<HashSet<_>>();
    if project_ids.is_empty() {
        return Ok(Vec::new());
    }
    let version_ids = dependencies
        .iter()
        .filter_map(|dependency| dependency.version_id.clone())
        .collect::<HashSet<_>>();
    let meta = resolve_metadata(
        &project_ids,
        &version_ids,
        cache_behaviour,
        pool,
        fetch_semaphore,
    )
    .await?;
    let mut items = dependencies
        .iter()
        .filter_map(|dependency| {
            let project_id = dependency.project_id.as_ref()?;
            let project = meta
                .projects
                .iter()
                .find(|project| &project.id == project_id)?;
            let version =
                dependency.version_id.as_ref().and_then(|version_id| {
                    meta.versions
                        .iter()
                        .find(|version| &version.id == version_id)
                });
            let owner =
                resolve_owner(project, &meta.teams, &meta.organizations);
            let project_type =
                project_type_from_api_name(&project.project_type);

            Some(ContentItem {
                synced_pack: None,
                file_name: version
                    .and_then(|version| version.files.first())
                    .map(|file| file.filename.clone())
                    .unwrap_or_else(|| {
                        format!(
                            "{}.jar",
                            project.slug.as_deref().unwrap_or(&project.id)
                        )
                    }),
                file_path: String::new(),
                id: String::new(),
                size: version
                    .and_then(|version| version.files.first())
                    .map(|file| file.size as u64)
                    .unwrap_or(0),
                enabled: true,
                locked: false,
                project_type,
                project: Some(content_item_project(project)),
                version: version.map(|version| ContentItemVersion {
                    id: version.id.clone(),
                    version_number: version.version_number.clone(),
                    file_name: version
                        .files
                        .first()
                        .map(|file| file.filename.clone())
                        .unwrap_or_default(),
                    date_published: Some(version.date_published.to_rfc3339()),
                }),
                environment: resolve_environment(
                    dependency.version_id.as_deref(),
                    &meta.versions_v3,
                ),
                owner,
                has_update: false,
                update_version_id: None,
                updates_ignored: false,
                update_skipped: false,
                date_added: None,
                source_kind: None,
                package_source: Some(Source::Modrinth),
                cf_project_id: None,
                cf_version_id: None,
                external_url: None,
                embedded_metadata: None,
            })
        })
        .collect::<Vec<_>>();
    sort_content_items(&mut items);

    Ok(items)
}

async fn resolve_content_scope_with_instance(
    instance_id: &str,
    content_set_id: Option<&str>,
    pool: &SqlitePool,
) -> crate::Result<ResolvedContentScope> {
    let instance = sqlite::instance_rows::get_instance_by_id(instance_id, pool)
        .await?
        .ok_or(ErrorKind::InputError("unknown instance".to_string()))?;
    let content_set = match content_set_id {
        Some(content_set_id) => {
            let content_set =
                sqlite::content_rows::get_content_set(content_set_id, pool)
                    .await?
                    .ok_or(ErrorKind::InputError(format!(
                        "unknown content set {content_set_id}"
                    )))?;

            if content_set.instance_id != instance.id {
                bail!(ErrorKind::InputError(format!(
                    "content set {content_set_id} does not belong to instance {}",
                    instance.id
                )));
            }

            content_set
        }
        None => {
            sqlite::content_rows::get_applied_content_set(&instance.id, pool)
                .await?
                .ok_or(ErrorKind::InputError(format!(
                    "instance {} has no applied content set",
                    instance.id
                )))?
        }
    };

    Ok(ResolvedContentScope {
        instance,
        content_set,
    })
}

async fn content_projects_for_scope(
    resolved: &ResolvedContentScope,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
    filter: ContentFilter<'_>,
) -> crate::Result<DashMap<String, ContentFile>> {
    content_projects_for_scope_inner(
        resolved,
        cache_behaviour,
        state,
        filter,
        false,
        ContentReadMode::Reconcile,
    )
    .await
}

async fn content_projects_for_scope_inner(
    resolved: &ResolvedContentScope,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
    filter: ContentFilter<'_>,
    packs_only: bool,
    read_mode: ContentReadMode,
) -> crate::Result<DashMap<String, ContentFile>> {
    let mut files = match read_mode {
        ContentReadMode::Indexed => {
            sqlite::content_rows::get_instance_files(
                &resolved.instance.id,
                &state.pool,
            )
            .await?
        }
        ContentReadMode::Reconcile => {
            sync_instance_content_files(&resolved.instance, state).await?
        }
    };
    if packs_only {
        files.retain(|file| {
            matches!(
                project_type_for_file(file),
                Some(ProjectType::ResourcePack | ProjectType::DataPack),
            )
        });
    }
    let entries = sqlite::content_rows::get_content_entries(
        &resolved.content_set.id,
        &state.pool,
    )
    .await?;
    let cf_update_checks =
        sqlite::content_rows::get_content_update_checks_for_content_set(
            &resolved.content_set.id,
            &state.pool,
        )
        .await?;
    let update_skips =
        sqlite::content_rows::get_content_update_skips_for_content_set(
            &resolved.content_set.id,
            &state.pool,
        )
        .await?;
    let entries_by_file_id = entries
        .iter()
        .filter_map(|entry| {
            entry.file_id.as_deref().map(|file_id| (file_id, entry))
        })
        .collect::<HashMap<_, _>>();
    let locked_file_ids = sqlite::content_rows::get_locked_instance_file_ids(
        &resolved.instance.id,
        &state.pool,
    )
    .await?;
    // Filtering only controls the listing output. Metadata detection and
    // matching still need every file so user-added files become tracked
    // entries even when the current view excludes untracked files.
    let files_for_tracking = files.clone();
    files.retain(|file| {
        !file.missing
            && project_type_for_file(file).is_some()
            && !excluded_before_lookup(
                filter,
                &file.sha1,
                entries_by_file_id.get(file.id.as_str()).copied(),
            )
    });
    let hashes = files_for_tracking
        .iter()
        .map(|file| file.sha1.as_str())
        .collect::<Vec<_>>();
    let (file_info, file_info_live) = cached_or_stale(
        CachedEntry::get_file_many(
            &hashes,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        ),
        CachedEntry::get_file_many(
            &hashes,
            Some(CacheBehaviour::StaleWhileRevalidateSkipOffline),
            &state.pool,
            &state.api_semaphore,
        ),
        "Modrinth file metadata",
    )
    .await;
    let file_info_by_hash = file_info
        .into_iter()
        .map(|file| (file.hash.clone(), file))
        .collect::<HashMap<_, _>>();
    let cf_metadata_by_hash = detect_curseforge_metadata(
        state,
        &resolved.instance,
        &files_for_tracking,
        &entries_by_file_id,
        &file_info_by_hash,
        file_info_live,
        cache_behaviour,
    )
    .await?;
    // Files that match a known project become tracked entries here, so a
    // later check can report their updates. Modrinth wins by default; the
    // CurseForge fingerprint is only used when the Modrinth lookup succeeded.
    if resolved.instance.install_stage
        == crate::state::InstanceInstallStage::Installed
    {
        if let Err(err) = super::apply_content_install::track_matched_files(
            &resolved.instance.id,
            &files_for_tracking,
            &entries_by_file_id,
            &file_info_by_hash,
            &cf_metadata_by_hash,
            file_info_live,
            state,
        )
        .await
        {
            tracing::warn!("Unable to track matched content files: {err}");
        }
    }
    let installed_channels = if packs_only {
        HashMap::new()
    } else {
        match get_installed_update_channels(
            &file_info_by_hash,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await
        {
            Ok(channels) => channels,
            Err(err) => {
                tracing::warn!(
                    "Unable to fetch installed update channels: {err}; using \
                     instance defaults"
                );
                HashMap::new()
            }
        }
    };
    let update_keys = files
        .iter()
        .filter(|_| !packs_only)
        .filter(|file| file_info_by_hash.contains_key(&file.sha1))
        .filter_map(|file| {
            let project_type = project_type_for_file(file)?;
            let channel = resolved.instance.update_channel.least_stable(
                installed_channels
                    .get(&file.sha1)
                    .copied()
                    .unwrap_or(resolved.instance.update_channel),
            );
            Some(file_update_cache_key(
                &file.sha1,
                project_type,
                &resolved.content_set,
                channel,
            ))
        })
        .collect::<Vec<_>>();
    let update_key_refs =
        update_keys.iter().map(String::as_str).collect::<Vec<_>>();
    let (file_updates, file_updates_live) = if matches!(
        cache_behaviour,
        Some(CacheBehaviour::MustRevalidate | CacheBehaviour::Bypass)
    ) {
        cached_or_stale(
            CachedEntry::get_file_update_many(
                &update_key_refs,
                cache_behaviour,
                &state.pool,
                &state.api_semaphore,
            ),
            CachedEntry::get_file_update_many(
                &update_key_refs,
                Some(CacheBehaviour::StaleWhileRevalidateSkipOffline),
                &state.pool,
                &state.api_semaphore,
            ),
            "Modrinth version updates",
        )
        .await
    } else {
        (
            CachedEntry::get_cached_file_update_many(
                &update_key_refs,
                &state.pool,
            )
            .await?,
            false,
        )
    };
    let mut updates_by_hash =
        super::check_content_updates::resolve_update_versions(
            file_updates,
            cache_behaviour,
            state,
        )
        .await?;
    let output = DashMap::new();

    for file in files {
        let Some(project_type) = project_type_for_file(&file) else {
            continue;
        };
        let metadata = file_info_by_hash.get(&file.sha1).cloned();
        let entry = entries_by_file_id.get(file.id.as_str()).copied();
        let cf_metadata = cf_metadata_by_hash.get(&file.sha1);
        let entry_project_id =
            entry.and_then(|entry| entry.project_id.as_deref());

        match filter {
            ContentFilter::ExcludeModpack(ids)
                if ids.is_modpack_file(
                    &file.sha1,
                    metadata.as_ref(),
                    entry_project_id,
                ) =>
            {
                continue;
            }
            ContentFilter::OnlyModpack(ids)
                if !ids.is_modpack_file(
                    &file.sha1,
                    metadata.as_ref(),
                    entry_project_id,
                ) =>
            {
                continue;
            }
            _ => {}
        }

        // The entry's own source is the only authority for its update state:
        // reading Modrinth's hash-based updates first would hide a
        // CurseForge-sourced update whenever the same file is mirrored on
        // Modrinth.
        let mut update_version_id = match entry.as_ref() {
            Some(entry) if entry.source == Source::CurseForge => {
                cf_update_checks.get(entry.id.as_str()).cloned()
            }
            _ => {
                let live = metadata.as_ref().and_then(|metadata| {
                    let project_id = entry
                        .and_then(|entry| entry.project_id.as_deref())
                        .unwrap_or(&metadata.project_id);
                    if metadata.project_id != project_id {
                        return None;
                    }
                    let versions =
                        updates_by_hash.remove(&file.sha1).unwrap_or_default();
                    if versions
                        .iter()
                        .any(|version| version.id == metadata.version_id)
                    {
                        return None;
                    }
                    versions
                        .into_iter()
                        .find(|version| version.project_id == project_id)
                        .map(|version| version.id)
                });
                // A degraded (cache-only) listing must not hide a stored
                // update: fall back to the last successful check's row.
                if live.is_none() && !(file_info_live && file_updates_live) {
                    entry.as_ref().and_then(|entry| {
                        cf_update_checks.get(entry.id.as_str()).cloned()
                    })
                } else {
                    live
                }
            }
        };
        let mut update_skipped = false;
        if let Some(entry) = entry {
            let skipped = update_skips
                .get(entry.id.as_str())
                .and_then(|skipped| skipped.as_deref());
            if entry.updates_ignored
                || skipped.is_some() && skipped == update_version_id.as_deref()
            {
                update_skipped = skipped.is_some_and(|skipped| {
                    update_version_id.as_deref() == Some(skipped)
                });
                update_version_id = None;
            }
        }

        output.insert(
            file.relative_path.clone(),
            ContentFile {
                on_disk_path: content_file_path(&file),
                update_version_id,
                updates_ignored: entry
                    .is_some_and(|entry| entry.updates_ignored),
                update_skipped,
                hash: file.sha1,
                file_name: file.file_name,
                enabled: entry.map_or(file.enabled, |entry| {
                    entry.enabled && file.enabled
                }),
                locked: locked_file_ids.contains(&file.id),
                size: file.size,
                metadata: file_metadata_from_entry_or_cache(
                    entry,
                    metadata,
                    cf_metadata,
                ),
                project_type,
                source_kind: entry.map(|entry| entry.source_kind),
            },
        );
    }

    Ok(output)
}

fn excluded_before_lookup(
    filter: ContentFilter<'_>,
    hash: &str,
    entry: Option<&ContentEntry>,
) -> bool {
    match filter {
        ContentFilter::All | ContentFilter::OnlyModpack(_) => false,
        ContentFilter::ExcludeModpack(ids) => ids.is_modpack_file(
            hash,
            None,
            entry.and_then(|entry| entry.project_id.as_deref()),
        ),
        ContentFilter::ExcludeSourceKind {
            source_kind,
            exclude_untracked,
        } => {
            entry.is_some_and(|entry| entry.source_kind == source_kind)
                || (exclude_untracked && entry.is_none())
        }
        ContentFilter::OnlySourceKind {
            source_kind,
            include_untracked,
        } => {
            !(entry.is_some_and(|entry| entry.source_kind == source_kind)
                || include_untracked && entry.is_none())
        }
    }
}

async fn get_installed_update_channels(
    file_info_by_hash: &HashMap<String, CachedFile>,
    cache_behaviour: Option<CacheBehaviour>,
    pool: &SqlitePool,
    fetch_semaphore: &FetchSemaphore,
) -> crate::Result<HashMap<String, ReleaseChannel>> {
    let version_ids = file_info_by_hash
        .values()
        .map(|file| file.version_id.as_str())
        .collect::<HashSet<_>>();
    if version_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let version_id_refs = version_ids.iter().copied().collect::<Vec<_>>();
    let versions = cached_or_empty(
        CachedEntry::get_version_many(
            &version_id_refs,
            cache_behaviour,
            pool,
            fetch_semaphore,
        ),
        "Modrinth version metadata",
    )
    .await;
    let channels_by_version_id = versions
        .into_iter()
        .map(|version| {
            (
                version.id,
                ReleaseChannel::from_version_type(&version.version_type),
            )
        })
        .collect::<HashMap<_, _>>();

    Ok(file_info_by_hash
        .iter()
        .filter_map(|(hash, file)| {
            channels_by_version_id
                .get(&file.version_id)
                .copied()
                .map(|channel| (hash.clone(), channel))
        })
        .collect())
}

fn file_update_cache_key(
    hash: &str,
    project_type: ProjectType,
    content_set: &ContentSet,
    channel: ReleaseChannel,
) -> String {
    let loader_key = if project_type == ProjectType::Mod {
        content_set.loader.as_str().to_string()
    } else {
        project_type.get_loaders().join("+")
    };

    format!(
        "{}-{}-{}-{}",
        hash,
        loader_key,
        channel.key(),
        content_set.game_version
    )
}

async fn content_files_to_content_items(
    instance: &Instance,
    loader: ModLoader,
    files: &[(String, ContentFile)],
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<Vec<ContentItem>> {
    let mut files = files.to_vec();
    let project_ids = files
        .iter()
        .filter_map(|(_, file)| {
            file.metadata
                .as_ref()
                .filter(|metadata| !metadata.project_id.is_empty())
                .map(|metadata| metadata.project_id.clone())
        })
        .collect::<HashSet<_>>();
    let version_ids = files
        .iter()
        .filter_map(|(_, file)| {
            file.metadata
                .as_ref()
                .filter(|metadata| !metadata.version_id.is_empty())
                .map(|metadata| metadata.version_id.clone())
        })
        .collect::<HashSet<_>>();
    let mut cf_project_ids = HashSet::new();
    let mut cf_file_ids = HashSet::new();
    for (_, file) in &files {
        if let Some(metadata) = &file.metadata {
            if metadata.source == Source::CurseForge {
                if let Some(id) = metadata.cf_project_id {
                    cf_project_ids.insert(id);
                }
                if let Some(id) = metadata.cf_version_id {
                    cf_file_ids.insert(id);
                }
            }
        }
    }
    let project_key_strings = cf_project_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>();
    let file_key_strings = cf_file_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>();
    let project_keys = project_key_strings
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let file_keys = file_key_strings
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let (cf_projects_by_id, cf_files_by_id) = if !project_keys.is_empty()
        || !file_keys.is_empty()
    {
        let joined = tokio::try_join!(
            async {
                if project_keys.is_empty() {
                    Ok(Vec::new())
                } else {
                    CachedEntry::get_curseforge_project_many(
                        &project_keys,
                        cache_behaviour,
                        &state.pool,
                        &state.api_semaphore,
                    )
                    .await
                }
            },
            async {
                if file_keys.is_empty() {
                    Ok(Vec::new())
                } else {
                    CachedEntry::get_curseforge_file_many(
                        &file_keys,
                        cache_behaviour,
                        &state.pool,
                        &state.api_semaphore,
                    )
                    .await
                }
            }
        );
        let (cf_projects, cf_files) = match joined {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(
                    "Unable to fetch CurseForge project/file metadata: {err}; continuing without it"
                );
                (Vec::new(), Vec::new())
            }
        };
        (
            cf_projects
                .into_iter()
                .filter_map(|project| {
                    project.id.parse::<i64>().ok().map(|id| (id, project))
                })
                .collect::<HashMap<i64, SourceProject>>(),
            cf_files
                .into_iter()
                .filter_map(|file| {
                    file.id.parse::<i64>().ok().map(|id| (id, file))
                })
                .collect::<HashMap<i64, SourceVersionFile>>(),
        )
    } else {
        (HashMap::new(), HashMap::new())
    };
    // Self-heal entries that inherited another file's CurseForge fingerprint
    // before the ordered fingerprint cache was used.
    let mut cleared_paths = Vec::new();
    for (path, file) in &mut files {
        let Some(metadata) = &file.metadata else {
            continue;
        };
        if metadata.source != Source::CurseForge {
            continue;
        }
        let Some(cf_version_id) = metadata.cf_version_id else {
            continue;
        };
        let Some(cf_file) = cf_files_by_id.get(&cf_version_id) else {
            continue;
        };
        let Some(cf_sha1) = cf_file.sha1.as_deref() else {
            continue;
        };
        if !cf_sha1.eq_ignore_ascii_case(&file.hash) {
            file.metadata = None;
            cleared_paths.push(path.clone());
        }
    }
    for path in cleared_paths {
        if let Err(error) = sqlite::content_rows::clear_curseforge_metadata(
            &instance.id,
            &path,
            &state.pool,
        )
        .await
        {
            tracing::warn!(
                "Unable to clear stale CurseForge metadata for {path}: {error}"
            );
        }
    }
    let meta = resolve_metadata(
        &project_ids,
        &version_ids,
        cache_behaviour,
        &state.pool,
        &state.api_semaphore,
    )
    .await?;
    let embedded_metadata =
        super::embedded_content_metadata::resolve_embedded_content_metadata(
            instance, loader, &files, state,
        )
        .await?;
    let instance_path = state.directories.instances_dir().join(&instance.path);
    let paths = files
        .iter()
        .map(|(_, file)| instance_path.join(&file.on_disk_path))
        .collect::<Vec<_>>();
    let modification_times: Vec<Option<String>> =
        tokio::task::spawn_blocking(move || {
            paths
                .iter()
                .map(|path| {
                    std::fs::metadata(path)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .map(|time| {
                            chrono::DateTime::<chrono::Utc>::from(time)
                                .to_rfc3339()
                        })
                })
                .collect()
        })
        .await?;
    let mut items = files
        .iter()
        .enumerate()
        .map(|(index, (path, file))| {
            let metadata = file.metadata.as_ref();
            let modrinth_metadata =
                metadata.filter(|metadata| metadata.source == Source::Modrinth);
            let cf_metadata = metadata
                .filter(|metadata| metadata.source == Source::CurseForge);
            let cf_project = cf_metadata
                .and_then(|metadata| metadata.cf_project_id)
                .and_then(|id| cf_projects_by_id.get(&id));
            let cf_file = cf_metadata
                .and_then(|metadata| metadata.cf_version_id)
                .and_then(|id| cf_files_by_id.get(&id));
            let project = modrinth_metadata.and_then(|metadata| {
                meta.projects
                    .iter()
                    .find(|project| project.id == metadata.project_id)
            });
            let version = modrinth_metadata.and_then(|metadata| {
                meta.versions
                    .iter()
                    .find(|version| version.id == metadata.version_id)
            });
            let owner = project
                .and_then(|project| {
                    resolve_owner(project, &meta.teams, &meta.organizations)
                })
                .or_else(|| {
                    cf_project.and_then(|project| {
                        project.authors.first().map(|author| ContentItemOwner {
                            id: format!("cf-author-{}", author.id),
                            name: author.name.clone().unwrap_or_default(),
                            avatar_url: author.avatar_url.clone(),
                            owner_type: OwnerType::User,
                        })
                    })
                });
            let external_url = cf_project.map(|project| {
                project
                    .website_url
                    .clone()
                    .filter(|url| !url.is_empty())
                    .unwrap_or_else(|| {
                        format!(
                            "https://www.curseforge.com/projects/{}",
                            project.slug.as_deref().unwrap_or(&project.id)
                        )
                    })
            });

            ContentItem {
                synced_pack: None,
                file_name: file.file_name.clone(),
                file_path: path.clone(),
                id: file.hash.clone(),
                size: file.size,
                enabled: file.enabled,
                locked: file.locked,
                project_type: file.project_type,
                project: project.map(content_item_project).or_else(|| {
                    cf_project.map(|project| ContentItemProject {
                        id: format!("cf-{}", project.id),
                        slug: project.slug.clone(),
                        title: project.title.clone(),
                        icon_url: project.icon_url.clone(),
                        license: License {
                            id: String::new(),
                            name: String::new(),
                            url: None,
                        },
                        categories: project.categories.clone(),
                        additional_categories: Vec::new(),
                        downloads: project.downloads,
                        updated: project.updated.clone(),
                    })
                }),
                version: version
                    .map(|version| ContentItemVersion {
                        id: version.id.clone(),
                        version_number: version.version_number.clone(),
                        file_name: file.file_name.clone(),
                        date_published: Some(
                            version.date_published.to_rfc3339(),
                        ),
                    })
                    .or_else(|| {
                        cf_file.map(|file| ContentItemVersion {
                            id: format!("cf-{}", file.id),
                            version_number: file
                                .display_name
                                .clone()
                                .filter(|name| !name.is_empty())
                                .unwrap_or_else(|| file.filename.clone()),
                            file_name: file.filename.clone(),
                            date_published: None,
                        })
                    }),
                environment: resolve_environment(
                    modrinth_metadata
                        .map(|metadata| metadata.version_id.as_str()),
                    &meta.versions_v3,
                ),
                owner,
                has_update: file.update_version_id.is_some(),
                update_version_id: file.update_version_id.clone(),
                updates_ignored: file.updates_ignored,
                update_skipped: file.update_skipped,
                date_added: modification_times[index].clone(),
                source_kind: file.source_kind,
                package_source: metadata.map(|metadata| metadata.source),
                cf_project_id: cf_metadata
                    .and_then(|metadata| metadata.cf_project_id),
                cf_version_id: cf_metadata
                    .and_then(|metadata| metadata.cf_version_id),
                external_url,
                embedded_metadata: embedded_metadata.get(&file.hash).cloned(),
            }
        })
        .collect::<Vec<_>>();
    merge_cross_source_authors(&mut items);
    sort_content_items(&mut items);

    Ok(items)
}

fn merge_cross_source_authors(items: &mut [ContentItem]) {
    let modrinth_owners: HashMap<String, (String, String, Option<String>)> =
        items
            .iter()
            .filter_map(|item| {
                let owner = item.owner.as_ref()?;
                if owner.owner_type != OwnerType::User
                    || owner.id.starts_with("cf-author-")
                {
                    return None;
                }
                Some((
                    owner.name.trim().to_lowercase(),
                    (
                        owner.id.clone(),
                        owner.name.clone(),
                        owner.avatar_url.clone(),
                    ),
                ))
            })
            .collect();

    for item in items.iter_mut() {
        let Some(owner) = item.owner.as_mut() else {
            continue;
        };
        if owner.owner_type != OwnerType::User
            || !owner.id.starts_with("cf-author-")
        {
            continue;
        }
        let Some((id, name, avatar_url)) =
            modrinth_owners.get(&owner.name.trim().to_lowercase())
        else {
            continue;
        };
        *owner = ContentItemOwner {
            id: id.clone(),
            name: name.clone(),
            avatar_url: avatar_url.clone().or_else(|| owner.avatar_url.clone()),
            owner_type: OwnerType::User,
        };
    }
}

struct ResolvedMetadata {
    projects: Vec<Project>,
    versions: Vec<Version>,
    versions_v3: Vec<VersionV3>,
    teams: Vec<Vec<TeamMember>>,
    organizations: Vec<Organization>,
}

async fn resolve_metadata(
    project_ids: &HashSet<String>,
    version_ids: &HashSet<String>,
    cache_behaviour: Option<CacheBehaviour>,
    pool: &SqlitePool,
    fetch_semaphore: &FetchSemaphore,
) -> crate::Result<ResolvedMetadata> {
    let project_id_refs =
        project_ids.iter().map(String::as_str).collect::<Vec<_>>();
    let version_id_refs =
        version_ids.iter().map(String::as_str).collect::<Vec<_>>();
    let (projects, versions, versions_v3) =
        if !project_ids.is_empty() || !version_ids.is_empty() {
            tokio::try_join!(
                async {
                    if project_ids.is_empty() {
                        Ok(Vec::new())
                    } else {
                        CachedEntry::get_project_many(
                            &project_id_refs,
                            cache_behaviour,
                            pool,
                            fetch_semaphore,
                        )
                        .await
                    }
                },
                async {
                    if version_ids.is_empty() {
                        Ok(Vec::new())
                    } else {
                        CachedEntry::get_version_many(
                            &version_id_refs,
                            cache_behaviour,
                            pool,
                            fetch_semaphore,
                        )
                        .await
                    }
                },
                async {
                    if version_ids.is_empty() {
                        Ok(Vec::new())
                    } else {
                        CachedEntry::get_version_v3_many(
                            &version_id_refs,
                            cache_behaviour,
                            pool,
                            fetch_semaphore,
                        )
                        .await
                    }
                }
            )?
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
    let team_ids = projects
        .iter()
        .map(|project| project.team.clone())
        .collect::<HashSet<_>>();
    let org_ids = projects
        .iter()
        .filter_map(|project| project.organization.clone())
        .collect::<HashSet<_>>();
    let team_id_refs = team_ids.iter().map(String::as_str).collect::<Vec<_>>();
    let org_id_refs = org_ids.iter().map(String::as_str).collect::<Vec<_>>();
    let (teams, organizations) = if !team_ids.is_empty() || !org_ids.is_empty()
    {
        tokio::try_join!(
            async {
                if team_ids.is_empty() {
                    Ok(Vec::new())
                } else {
                    CachedEntry::get_team_many(
                        &team_id_refs,
                        cache_behaviour,
                        pool,
                        fetch_semaphore,
                    )
                    .await
                }
            },
            async {
                if org_ids.is_empty() {
                    Ok(Vec::new())
                } else {
                    CachedEntry::get_organization_many(
                        &org_id_refs,
                        cache_behaviour,
                        pool,
                        fetch_semaphore,
                    )
                    .await
                }
            }
        )?
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(ResolvedMetadata {
        projects,
        versions,
        versions_v3,
        teams,
        organizations,
    })
}

fn resolve_environment(
    version_id: Option<&str>,
    versions: &[VersionV3],
) -> Option<VersionEnvironment> {
    let version_id = version_id?;
    versions
        .iter()
        .find(|version| version.id == version_id)
        .and_then(|version| version.environment)
}

fn resolve_owner(
    project: &Project,
    teams: &[Vec<TeamMember>],
    organizations: &[Organization],
) -> Option<ContentItemOwner> {
    if let Some(org_id) = &project.organization {
        organizations
            .iter()
            .find(|organization| &organization.id == org_id)
            .map(|organization| ContentItemOwner {
                id: organization.id.clone(),
                name: organization.name.clone(),
                avatar_url: organization.icon_url.clone(),
                owner_type: OwnerType::Organization,
            })
    } else {
        teams
            .iter()
            .find(|team| {
                team.first()
                    .is_some_and(|member| member.team_id == project.team)
            })
            .and_then(|team| team.iter().find(|member| member.is_owner))
            .map(|member| ContentItemOwner {
                id: member.user.id.clone(),
                name: member.user.username.clone(),
                avatar_url: member.user.avatar_url.clone(),
                owner_type: OwnerType::User,
            })
    }
}

fn content_item_project(project: &Project) -> ContentItemProject {
    ContentItemProject {
        id: project.id.clone(),
        slug: project.slug.clone(),
        title: project.title.clone(),
        icon_url: project.icon_url.clone(),
        license: project.license.clone(),
        categories: project.categories.clone(),
        additional_categories: project.additional_categories.clone(),
        downloads: u64::from(project.downloads),
        updated: Some(project.updated.to_rfc3339()),
    }
}

fn file_metadata_from_entry_or_cache(
    entry: Option<&ContentEntry>,
    cached: Option<CachedFile>,
    cf: Option<&crate::state::FileMetadata>,
) -> Option<crate::state::FileMetadata> {
    if let Some(entry) = entry {
        if entry.source == Source::CurseForge {
            return Some(crate::state::FileMetadata {
                project_id: String::new(),
                version_id: String::new(),
                source: entry.source,
                cf_project_id: entry.cf_project_id,
                cf_version_id: entry.cf_version_id,
            });
        }
    }

    // A file tracked or known on Modrinth stays Modrinth: the fingerprint
    // based CurseForge metadata is only a fallback for untracked files,
    // otherwise a throttled Modrinth metadata fetch would relabel the whole
    // list as CurseForge.
    let modrinth = (|| {
        let project_id = entry
            .and_then(|entry| entry.project_id.clone())
            .or_else(|| cached.as_ref().map(|file| file.project_id.clone()))?;
        let version_id = entry
            .and_then(|entry| entry.version_id.clone())
            .or_else(|| cached.as_ref().map(|file| file.version_id.clone()))?;

        Some(crate::state::FileMetadata {
            project_id,
            version_id,
            source: Source::Modrinth,
            cf_project_id: None,
            cf_version_id: None,
        })
    })();

    modrinth.or_else(|| cf.cloned())
}

fn local_fingerprint_cache_key(
    instance_id: &str,
    path: &str,
    size: u64,
    modified_at_ns: u64,
) -> String {
    format!("local-fingerprint-v2-{instance_id}-{size}-{modified_at_ns}-{path}")
}

async fn cached_local_fingerprint(
    pool: &SqlitePool,
    instance_id: &str,
    path: &std::path::Path,
    relative_path: &str,
    size: u64,
    modified_at_ns: u64,
) -> Option<u32> {
    let key = local_fingerprint_cache_key(
        instance_id,
        relative_path,
        size,
        modified_at_ns,
    );
    if let Ok(Some(data)) = sqlx::query_scalar::<_, String>(
        "SELECT data FROM cache WHERE id = ? AND data_type = 'local_fingerprint'",
    )
    .bind(&key)
    .fetch_optional(pool)
    .await
    {
        if let Ok(Some(fingerprint)) =
            serde_json::from_str::<Option<u32>>(&data)
        {
            return Some(fingerprint);
        }
    }

    let bytes = tokio::fs::read(path).await.ok()?;
    let fingerprint = crate::util::murmur2::murmur2(&bytes);
    if let Ok(data) = serde_json::to_string(&Some(fingerprint)) {
        let expires = chrono::Utc::now().timestamp() + 30 * 24 * 60 * 60;
        let _ = sqlx::query(
            "INSERT INTO cache (id, data_type, data, expires) VALUES (?, 'local_fingerprint', ?, ?) \
             ON CONFLICT(id, data_type) DO UPDATE SET data = excluded.data, expires = excluded.expires",
        )
        .bind(&key)
        .bind(data)
        .bind(expires)
        .execute(pool)
        .await;
    }
    Some(fingerprint)
}

pub(crate) async fn detect_curseforge_metadata(
    state: &State,
    instance: &Instance,
    files: &[InstanceFile],
    entries_by_file_id: &HashMap<&str, &ContentEntry>,
    file_info_by_hash: &HashMap<String, CachedFile>,
    modrinth_lookup_ok: bool,
    cache_behaviour: Option<CacheBehaviour>,
) -> crate::Result<HashMap<String, crate::state::FileMetadata>> {
    if !modrinth_lookup_ok {
        return Ok(HashMap::new());
    }
    let untracked: Vec<&InstanceFile> = files
        .iter()
        .filter(|file| !file.missing)
        .filter(|file| project_type_for_file(file).is_some())
        .filter(|file| !file_info_by_hash.contains_key(&file.sha1))
        .filter(|file| {
            entries_by_file_id
                .get(file.id.as_str())
                .is_none_or(|entry| entry.cf_project_id.is_none())
        })
        .collect();
    if untracked.is_empty() {
        return Ok(HashMap::new());
    }

    let instance_dir = state.directories.instances_dir().join(&instance.path);
    let pool = state.pool.clone();
    let instance_id = instance.id.clone();
    let mut pending = Vec::with_capacity(untracked.len());
    for file in untracked.iter().cloned() {
        let path = instance_dir.join(&file.relative_path);
        let relative_path = file.relative_path.clone();
        let instance_id = instance_id.clone();
        let size = file.size;
        let modified_at_ns =
            file.modified_at.timestamp_nanos_opt().unwrap_or_default() as u64;
        let pool = pool.clone();
        pending.push(async move {
            cached_local_fingerprint(
                &pool,
                &instance_id,
                &path,
                &relative_path,
                size,
                modified_at_ns,
            )
            .await
        });
    }
    // `buffered` preserves the untracked-file order; `buffer_unordered`
    // would pair fingerprints with the wrong jar.
    let fingerprints = futures::stream::iter(pending)
        .buffered(4)
        .collect::<Vec<Option<u32>>>()
        .await;
    let mut unique: Vec<u32> = fingerprints.iter().flatten().copied().collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    // Fingerprint resolution is best-effort: a throttled CurseForge must not
    // fail the whole content listing. Batch the undocumented request body.
    let mut merged =
        crate::api::curseforge::structs::CFFingerprintData::default();
    let mut found = false;
    for chunk in unique.chunks(100) {
        match CachedEntry::get_curseforge_fingerprints(
            chunk,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await
        {
            Ok(Some(cached)) => {
                found = true;
                merged.is_cache_built |= cached.data.is_cache_built;
                merged
                    .exact_fingerprints
                    .extend(cached.data.exact_fingerprints);
                merged.exact_matches.extend(cached.data.exact_matches);
                merged
                    .unmatched_fingerprints
                    .extend(cached.data.unmatched_fingerprints);
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(
                "Unable to resolve CurseForge fingerprints: {err}; \
                 continuing without them"
            ),
        }
    }
    if !found {
        return Ok(HashMap::new());
    }
    let cached = crate::state::CachedCFFingerprints {
        fingerprints_key: String::new(),
        data: merged,
    };

    let matched = cached
        .data
        .exact_fingerprints
        .iter()
        .zip(cached.data.exact_matches.iter())
        .map(|(fingerprint, fmatch)| {
            (*fingerprint as u32, (fmatch.id, fmatch.file.id))
        })
        .collect::<HashMap<u32, (i64, i64)>>();

    let mut by_hash = HashMap::new();
    for (file, fingerprint) in untracked.into_iter().zip(&fingerprints) {
        let Some(fingerprint) = fingerprint else {
            continue;
        };
        let Some((cf_project_id, cf_version_id)) =
            matched.get(fingerprint).copied()
        else {
            continue;
        };
        by_hash.insert(
            file.sha1.clone(),
            crate::state::FileMetadata {
                project_id: String::new(),
                version_id: String::new(),
                source: Source::CurseForge,
                cf_project_id: Some(cf_project_id),
                cf_version_id: Some(cf_version_id),
            },
        );
    }
    Ok(by_hash)
}

fn is_imported_modpack_scope(link: &InstanceLink) -> bool {
    matches!(
        link,
        InstanceLink::ImportedModpack { .. }
            | InstanceLink::CurseforgeModpack { .. }
    )
}

fn imported_scope_source_kind(link: &InstanceLink) -> ContentSourceKind {
    match link {
        InstanceLink::CurseforgeModpack { .. } => {
            ContentSourceKind::CurseforgeModpack
        }
        _ => ContentSourceKind::ImportedModpack,
    }
}

async fn linked_modpack_ids_for_instance(
    instance_id: &str,
    pool: &SqlitePool,
) -> crate::Result<Option<(String, String)>> {
    let link =
        sqlite::instance_rows::get_instance_link(instance_id, pool).await?;
    Ok(linked_modpack_ids(&link))
}

fn linked_modpack_ids(link: &InstanceLink) -> Option<(String, String)> {
    match link {
        InstanceLink::ModrinthModpack {
            project_id,
            version_id,
        } => Some((project_id.clone(), version_id.clone())),
        InstanceLink::ServerProjectModpack {
            content_project_id,
            content_version_id,
            ..
        } => Some((content_project_id.clone(), content_version_id.clone())),
        InstanceLink::ImportedModpack {
            project_id: Some(project_id),
            version_id: Some(version_id),
            ..
        } => Some((project_id.clone(), version_id.clone())),
        InstanceLink::SharedInstance {
            modpack_project_id: Some(project_id),
            modpack_version_id: Some(version_id),
        } => Some((project_id.clone(), version_id.clone())),
        _ => None,
    }
}

fn linked_modpack_source_kind(
    link: &InstanceLink,
) -> Option<ContentSourceKind> {
    match link {
        InstanceLink::ModrinthModpack { .. } => {
            Some(ContentSourceKind::ModrinthModpack)
        }
        InstanceLink::ServerProjectModpack { .. } => {
            Some(ContentSourceKind::ServerProject)
        }
        InstanceLink::SharedInstance {
            modpack_project_id: Some(_),
            modpack_version_id: Some(_),
        } => Some(ContentSourceKind::ModrinthModpack),
        _ => None,
    }
}

async fn linked_modpack_update(
    installed_version: &Version,
    preferred_update_channel: ReleaseChannel,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<Option<CachedFileUpdate>> {
    let Some(hash) = installed_version
        .files
        .iter()
        .find(|file| file.primary)
        .or_else(|| installed_version.files.first())
        .and_then(|file| file.hashes.get("sha1"))
    else {
        return Ok(None);
    };
    let channel = preferred_update_channel.least_stable(
        ReleaseChannel::from_version_type(&installed_version.version_type),
    );
    let key = format!("{hash}--{}-", channel.key());

    if matches!(
        cache_behaviour,
        Some(CacheBehaviour::MustRevalidate | CacheBehaviour::Bypass)
    ) {
        CachedEntry::get_file_update(
            &key,
            cache_behaviour,
            &state.pool,
            &state.api_semaphore,
        )
        .await
    } else {
        Ok(
            CachedEntry::get_cached_file_update_many(&[&key], &state.pool)
                .await?
                .into_iter()
                .next(),
        )
    }
}

pub(crate) async fn refresh_linked_modpack_update(
    instance_id: &str,
    state: &State,
) -> crate::Result<()> {
    let Some(instance) =
        sqlite::instance_rows::get_instance_by_id(instance_id, &state.pool)
            .await?
    else {
        return Ok(());
    };
    let Some((_, version_id)) =
        linked_modpack_ids_for_instance(instance_id, &state.pool).await?
    else {
        return Ok(());
    };
    let Some(version) = CachedEntry::get_version(
        &version_id,
        None,
        &state.pool,
        &state.api_semaphore,
    )
    .await?
    else {
        return Ok(());
    };
    linked_modpack_update(
        &version,
        instance.update_channel,
        Some(CacheBehaviour::Bypass),
        state,
    )
    .await?;
    Ok(())
}

#[derive(Clone, Debug)]
struct ModpackIdentifiers {
    hashes: HashSet<String>,
    project_ids: HashSet<String>,
}

impl ModpackIdentifiers {
    fn is_modpack_file(
        &self,
        hash: &str,
        file: Option<&CachedFile>,
        entry_project_id: Option<&str>,
    ) -> bool {
        self.hashes.contains(hash)
            || entry_project_id
                .is_some_and(|project_id| self.project_ids.contains(project_id))
            || file
                .is_some_and(|file| self.project_ids.contains(&file.project_id))
    }
}

async fn get_cached_modpack_identifiers(
    version_id: &str,
    pool: &SqlitePool,
    fetch_semaphore: &FetchSemaphore,
) -> crate::Result<Option<ModpackIdentifiers>> {
    let Some(cached) =
        CachedEntry::get_modpack_files(version_id, pool, fetch_semaphore)
            .await?
    else {
        return Ok(None);
    };

    if cached.project_ids.is_empty() {
        return Ok(None);
    }

    Ok(Some(ModpackIdentifiers {
        hashes: cached.file_hashes.into_iter().collect(),
        project_ids: cached.project_ids.into_iter().collect(),
    }))
}

async fn get_modpack_identifiers(
    version_id: &str,
    content_set: &ContentSet,
    state: &State,
    pool: &SqlitePool,
    fetch_semaphore: &FetchSemaphore,
) -> crate::Result<ModpackIdentifiers> {
    if let Some(cached) =
        CachedEntry::get_modpack_files(version_id, pool, fetch_semaphore)
            .await?
    {
        if !cached.project_ids.is_empty() {
            return Ok(ModpackIdentifiers {
                hashes: cached.file_hashes.into_iter().collect(),
                project_ids: cached.project_ids.into_iter().collect(),
            });
        }

        let hash_refs = cached
            .file_hashes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let files = cached_or_empty(
            CachedEntry::get_file_many(&hash_refs, None, pool, fetch_semaphore),
            "Modrinth modpack file metadata",
        )
        .await;
        let project_ids = files
            .iter()
            .map(|file| file.project_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        CachedEntry::cache_modpack_files(
            version_id,
            cached.file_hashes.clone(),
            project_ids.clone(),
            cached.paths,
            pool,
        )
        .await?;

        return Ok(ModpackIdentifiers {
            hashes: cached.file_hashes.into_iter().collect(),
            project_ids: project_ids.into_iter().collect(),
        });
    }

    let version =
        CachedEntry::get_version(version_id, None, pool, fetch_semaphore)
            .await?
            .ok_or(ErrorKind::InputError(format!(
                "modpack version {version_id} not found"
            )))?;
    let primary_file = version
        .files
        .iter()
        .find(|file| file.primary)
        .or_else(|| version.files.first())
        .ok_or(ErrorKind::InputError(format!(
            "no files found for modpack version {version_id}"
        )))?;
    let download_meta = DownloadMeta {
        reason: DownloadReason::Modpack,
        game_version: content_set.game_version.clone(),
        loader: content_set.loader.as_str().to_string(),
        dependent_on: Some(version_id.to_string()),
    };
    let mrpack_file = crate::util::fetch::fetch_content_file(
        state,
        &[&primary_file.url],
        primary_file.hashes.get("sha512").map(String::as_str),
        Some(u64::from(primary_file.size)),
        Some(&download_meta),
        None,
    )
    .await?;
    let mrpack_path = mrpack_file.path().to_path_buf();
    let cancel = tokio_util::sync::CancellationToken::new();
    let _cancel_guard = cancel.clone().drop_guard();
    let (hashes, project_ids, paths) =
        tokio::task::spawn_blocking(move || -> crate::Result<_> {
            use std::io::{BufReader, Read};

            let mut archive = zip::ZipArchive::new(BufReader::new(
                std::fs::File::open(mrpack_path)?,
            ))
            .context(ErrorKind::InputError(
                "failed to read modpack zip".to_string(),
            ))?;
            let mut manifest_idx = None;
            for index in 0..archive.len() {
                if cancel.is_cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "modpack hashing cancelled",
                    )
                    .into());
                }
                if archive
                    .by_index_raw(index)?
                    .name()
                    .is_ok_and(|name| name == "modrinth.index.json")
                {
                    manifest_idx = Some(index);
                    break;
                }
            }
            let manifest_idx = manifest_idx.ok_or(ErrorKind::InputError(
                "no modrinth.index.json found in mrpack".to_string(),
            ))?;
            let mut manifest = String::new();
            archive
                .by_index(manifest_idx)?
                .read_to_string(&mut manifest)?;
            let pack: PackFormat = serde_json::from_str(&manifest)?;
            let mut hashes = pack
                .files
                .iter()
                .filter_map(|file| {
                    file.hashes.get(&PackFileHash::Sha1).cloned()
                })
                .collect::<Vec<_>>();
            let project_ids = pack
                .files
                .iter()
                .filter_map(|file| {
                    file.downloads.iter().find_map(|url| {
                        let parts = url.split('/').collect::<Vec<_>>();
                        let data_idx =
                            parts.iter().position(|part| *part == "data")?;
                        parts.get(data_idx + 1).map(|part| part.to_string())
                    })
                })
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let mut paths = vec!["icon.png".to_string()];
            paths.extend(pack.files.iter().map(|file| file.path.to_string()));
            let mut buffer = vec![0_u8; 256 * 1024];
            for index in 0..archive.len() {
                if cancel.is_cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "modpack hashing cancelled",
                    )
                    .into());
                }
                let is_override = {
                    let entry = archive.by_index_raw(index)?;
                    entry.name().is_ok_and(|filename| {
                        (filename.starts_with("overrides/")
                            || filename.starts_with("client-overrides/")
                            || filename.starts_with("server-overrides/"))
                            && !filename.ends_with('/')
                    })
                };
                if !is_override {
                    continue;
                }
                let relative_override = {
                    let entry = archive.by_index_raw(index)?;
                    entry.name().ok().and_then(|filename| {
                        if filename.ends_with('/') {
                            return None;
                        }
                        filename
                            .strip_prefix("overrides/")
                            .or_else(|| {
                                filename.strip_prefix("client-overrides/")
                            })
                            .map(str::to_string)
                    })
                };
                if let Some(relative_override) = relative_override
                    && let Ok(relative) =
                        SafeRelativeUtf8UnixPathBuf::try_from(relative_override)
                {
                    paths.push(relative.to_string());
                }
                let mut reader = archive.by_index(index)?;
                let mut hasher = sha1_smol::Sha1::new();
                loop {
                    if cancel.is_cancelled() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "modpack hashing cancelled",
                        )
                        .into());
                    }
                    let read = reader.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                }
                hashes.push(hasher.hexdigest());
            }
            Ok((hashes, project_ids, paths))
        })
        .await??;

    CachedEntry::cache_modpack_files(
        version_id,
        hashes.clone(),
        project_ids.clone(),
        paths,
        pool,
    )
    .await?;

    Ok(ModpackIdentifiers {
        hashes: hashes.into_iter().collect(),
        project_ids: project_ids.into_iter().collect(),
    })
}

fn project_type_from_api_name(project_type: &str) -> ProjectType {
    ProjectType::from_name(project_type).unwrap_or(ProjectType::Mod)
}

fn sort_content_items(items: &mut [ContentItem]) {
    items.sort_by(|left, right| {
        let left_name = left
            .project
            .as_ref()
            .map(|project| project.title.as_str())
            .unwrap_or(&left.file_name);
        let right_name = right
            .project
            .as_ref()
            .map(|project| project.title.as_str())
            .unwrap_or(&right.file_name);

        left_name
            .to_lowercase()
            .cmp(&right_name.to_lowercase())
            .then_with(|| left.file_name.cmp(&right.file_name))
    });
}

async fn get_curseforge_modpack_info(
    cf_project_id: i64,
    cf_file_id: i64,
    game_version: &str,
    loader: &str,
    update_channel: ReleaseChannel,
    cache_behaviour: Option<CacheBehaviour>,
    state: &State,
) -> crate::Result<LinkedModpackInfo> {
    let source_project = CachedEntry::get_curseforge_project(
        &cf_project_id.to_string(),
        cache_behaviour,
        &state.pool,
        &state.api_semaphore,
    )
    .await?
    .ok_or_else(|| {
        crate::ErrorKind::InputError(format!(
            "Linked CurseForge modpack {cf_project_id} not found"
        ))
    })?;

    let cached_latest =
        match super::check_content_updates::curseforge_loader_code(loader) {
            Some(_) => CachedEntry::get_curseforge_project_latest(
                &cf_project_id.to_string(),
                cache_behaviour,
                &state.pool,
                &state.api_semaphore,
            )
            .await
            .ok()
            .flatten(),
            None => None,
        };
    let latest = super::check_content_updates::curseforge_loader_code(loader)
        .and_then(|loader_code| {
            cached_latest.as_ref().and_then(|latest| {
                super::check_content_updates::
                    curseforge_latest_compatible_latest(
                        latest,
                        game_version,
                        loader_code,
                        update_channel,
                    )
            })
        });
    let has_update = latest.map(|file| file.id != cf_file_id).unwrap_or(false);
    let update_version = latest.map(|file| {
        crate::api::curseforge::labrinth_map::cf_file_to_version(file, None)
    });

    Ok(LinkedModpackInfo {
        project: crate::api::curseforge::labrinth_map::project_to_labrinth(
            &source_project,
        ),
        version: None,
        owner: None,
        has_update,
        update_version_id: latest.map(|file| format!("cf-{}", file.id)),
        update_version,
    })
}

#[cfg(test)]
mod local_fingerprint_tests {
    use super::local_fingerprint_cache_key;

    #[test]
    fn fingerprint_stamp_changes_with_mtime() {
        assert_ne!(
            local_fingerprint_cache_key("instance-a", "mods/a.jar", 10, 1),
            local_fingerprint_cache_key("instance-a", "mods/a.jar", 10, 2)
        );
        assert_ne!(
            local_fingerprint_cache_key("instance-a", "mods/a.jar", 10, 1),
            local_fingerprint_cache_key("instance-b", "mods/a.jar", 10, 1)
        );
    }
}
