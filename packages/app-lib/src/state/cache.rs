use crate::ErrorKind;
use crate::api::curseforge::{
    normalize::{
        SourceProject, SourceProjectType, SourceVersion, SourceVersionFile,
        parse_cf_date,
    },
    structs::{
        CFCategory, CFFile, CFFingerprintData, CFLatestFileIndex,
        CFSearchResponse,
    },
};
use crate::state::{
    EmbeddedContentMetadata, ModLoader, ProjectType, SharedInstanceRole,
};
use crate::util::fetch::{FetchSemaphore, fetch_json};
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use dashmap::DashSet;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::env;
use std::fmt::Display;
use std::hash::Hash;
use std::path::{Path, PathBuf};

// 1 day
const DEFAULT_ID: &str = "0";

const EXPIRED_CACHE_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;

#[derive(Serialize, Deserialize, Copy, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheValueType {
    Project,
    ProjectV3,
    Version,
    VersionV3,
    User,
    Team,
    Organization,
    File,
    LoaderManifest,
    MinecraftManifest,
    Categories,
    ReportTypes,
    Loaders,
    GameVersions,
    DonationPlatforms,
    FileHash,
    FileUpdate,
    SearchResults,
    SearchResultsV3,
    ModpackFiles,
    EmbeddedContentMetadata,
    /// Cached list of versions for a project (without changelogs for fast loading)
    ProjectVersions,
    CurseforgeSearchResults,
    CurseforgeProject,
    CurseforgeProjectVersions,
    CurseforgeProjectLatest,
    CurseforgeCategories,
    CurseforgeFile,
    CurseforgeFileChangelog,
    CurseforgeDescription,
    CurseforgeFingerprints,
    /// Shared instances the user can access, for showing uninstalled ones in the library
    SharedInstanceLibrary,
}

impl CacheValueType {
    pub fn as_str(&self) -> &'static str {
        match self {
            CacheValueType::Project => "project",
            CacheValueType::ProjectV3 => "project_v3",
            CacheValueType::Version => "version",
            CacheValueType::VersionV3 => "version_v3",
            CacheValueType::User => "user",
            CacheValueType::Team => "team",
            CacheValueType::Organization => "organization",
            CacheValueType::File => "file",
            CacheValueType::LoaderManifest => "loader_manifest",
            CacheValueType::MinecraftManifest => "minecraft_manifest",
            CacheValueType::Categories => "categories",
            CacheValueType::ReportTypes => "report_types",
            CacheValueType::Loaders => "loaders",
            CacheValueType::GameVersions => "game_versions",
            CacheValueType::DonationPlatforms => "donation_platforms",
            CacheValueType::FileHash => "file_hash",
            CacheValueType::FileUpdate => "file_update",
            CacheValueType::SearchResults => "search_results",
            CacheValueType::SearchResultsV3 => "search_results_v3",
            CacheValueType::ModpackFiles => "modpack_files",
            CacheValueType::EmbeddedContentMetadata => {
                "embedded_content_metadata"
            }
            CacheValueType::ProjectVersions => "project_versions",
            CacheValueType::CurseforgeSearchResults => "cf_search_results",
            CacheValueType::CurseforgeProject => "cf_project_v3",
            CacheValueType::CurseforgeProjectVersions => {
                "cf_project_versions_v3"
            }
            CacheValueType::CurseforgeProjectLatest => "cf_project_latest_v1",
            CacheValueType::CurseforgeCategories => "cf_categories",
            CacheValueType::CurseforgeFile => "cf_file_v2",
            CacheValueType::CurseforgeFileChangelog => "cf_file_changelog_v1",
            CacheValueType::CurseforgeDescription => "cf_description_v1",
            CacheValueType::CurseforgeFingerprints => "cf_fingerprints",
            CacheValueType::SharedInstanceLibrary => "shared_instance_library",
        }
    }

    pub fn from_string(val: &str) -> CacheValueType {
        match val {
            "project" => CacheValueType::Project,
            "project_v3" => CacheValueType::ProjectV3,
            "version" => CacheValueType::Version,
            "version_v3" => CacheValueType::VersionV3,
            "user" => CacheValueType::User,
            "team" => CacheValueType::Team,
            "organization" => CacheValueType::Organization,
            "file" => CacheValueType::File,
            "loader_manifest" => CacheValueType::LoaderManifest,
            "minecraft_manifest" => CacheValueType::MinecraftManifest,
            "categories" => CacheValueType::Categories,
            "report_types" => CacheValueType::ReportTypes,
            "loaders" => CacheValueType::Loaders,
            "game_versions" => CacheValueType::GameVersions,
            "donation_platforms" => CacheValueType::DonationPlatforms,
            "file_hash" => CacheValueType::FileHash,
            "file_update" => CacheValueType::FileUpdate,
            "search_results" => CacheValueType::SearchResults,
            "search_results_v3" => CacheValueType::SearchResultsV3,
            "modpack_files" => CacheValueType::ModpackFiles,
            "embedded_content_metadata" => {
                CacheValueType::EmbeddedContentMetadata
            }
            "project_versions" => CacheValueType::ProjectVersions,
            "cf_search_results" => CacheValueType::CurseforgeSearchResults,
            "cf_project_v3" => CacheValueType::CurseforgeProject,
            "cf_project_versions_v3" => {
                CacheValueType::CurseforgeProjectVersions
            }
            "cf_project_latest_v1" => CacheValueType::CurseforgeProjectLatest,
            "cf_categories" => CacheValueType::CurseforgeCategories,
            "cf_file_v2" => CacheValueType::CurseforgeFile,
            "cf_file_changelog_v1" => CacheValueType::CurseforgeFileChangelog,
            "cf_description_v1" => CacheValueType::CurseforgeDescription,
            "cf_fingerprints" => CacheValueType::CurseforgeFingerprints,
            "shared_instance_library" => CacheValueType::SharedInstanceLibrary,
            _ => CacheValueType::Project,
        }
    }

    /// Returns the expiry time for entries of this type of cache item, in seconds.
    pub fn expiry(&self) -> i64 {
        match self {
            CacheValueType::File => 30 * 24 * 60 * 60, // 30 days
            CacheValueType::FileHash => 30 * 24 * 60 * 60, // 30 days
            CacheValueType::CurseforgeFileChangelog => {
                30 * 24 * 60 * 60 // changelogs are immutable per file id
            }
            CacheValueType::CurseforgeFile => 30 * 24 * 60 * 60,
            CacheValueType::CurseforgeDescription => 7 * 24 * 60 * 60,
            CacheValueType::CurseforgeProject => 6 * 60 * 60,
            CacheValueType::CurseforgeProjectVersions
            | CacheValueType::CurseforgeProjectLatest => 30 * 60,
            CacheValueType::CurseforgeSearchResults => 45,
            // ModpackFiles never expire - version_id is immutable so hashes never change
            // TODO: There has to be a way to exclude this from the "Purge cache" stuff?
            CacheValueType::ModpackFiles
            | CacheValueType::EmbeddedContentMetadata
            | CacheValueType::SharedInstanceLibrary => {
                100 * 365 * 24 * 60 * 60 // 100 years (effectively never)
            }
            CacheValueType::SearchResults | CacheValueType::SearchResultsV3 => {
                10 * 60
            } // 10 minutes
            _ => 30 * 60, // 30 minutes
        }
    }

    pub fn get_empty_entry(self, key: String) -> CachedEntry {
        CachedEntry {
            id: key,
            alias: None,
            expires: Utc::now().timestamp() + self.expiry(),
            type_: self,
            data: None,
        }
    }

    pub fn case_sensitive_alias(&self) -> Option<bool> {
        match self {
            CacheValueType::Project
            | CacheValueType::ProjectV3
            | CacheValueType::User
            | CacheValueType::Organization => Some(false),

            CacheValueType::FileHash => Some(true),

            CacheValueType::MinecraftManifest
            | CacheValueType::Categories
            | CacheValueType::ReportTypes
            | CacheValueType::Loaders
            | CacheValueType::GameVersions
            | CacheValueType::DonationPlatforms
            | CacheValueType::Version
            | CacheValueType::VersionV3
            | CacheValueType::Team
            | CacheValueType::File
            | CacheValueType::LoaderManifest
            | CacheValueType::FileUpdate
            | CacheValueType::SearchResults
            | CacheValueType::SearchResultsV3
            | CacheValueType::ModpackFiles
            | CacheValueType::EmbeddedContentMetadata
            | CacheValueType::ProjectVersions
            | CacheValueType::CurseforgeSearchResults
            | CacheValueType::CurseforgeProject
            | CacheValueType::CurseforgeProjectVersions
            | CacheValueType::CurseforgeProjectLatest
            | CacheValueType::CurseforgeCategories
            | CacheValueType::CurseforgeFile
            | CacheValueType::CurseforgeFileChangelog
            | CacheValueType::CurseforgeDescription
            | CacheValueType::CurseforgeFingerprints
            | CacheValueType::SharedInstanceLibrary => None,
        }
    }
}

/// Cached modpack file hashes for filtering content
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedModpackFiles {
    pub version_id: String,
    pub file_hashes: Vec<String>,
    #[serde(default)]
    pub project_ids: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Cached list of versions for a project (without changelogs for fast loading)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedProjectVersions {
    pub project_id: String,
    pub versions: Vec<Version>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedCFSearchResults {
    pub search: String,
    pub result: CFSearchResponse,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedCFProjectVersions {
    pub project_id: String,
    pub versions: Vec<SourceVersion>,
    #[serde(default)]
    pub total_count: u32,
}

/// The latest files of a CurseForge project, as returned by a single
/// `POST /mods` batch. Index entries are the per-(game version, loader,
/// release type) authority, so they are cached alongside the resolved
/// file metadata.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedCFProjectLatest {
    pub project_id: String,
    pub files: Vec<CFFile>,
    pub latest_files_indexes: Vec<CFLatestFileIndex>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedCFChangelog {
    pub mod_id: i64,
    pub file_id: i64,
    pub changelog: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedCFDescription {
    pub mod_id: i64,
    pub description: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedCFFingerprints {
    pub fingerprints_key: String,
    pub data: CFFingerprintData,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedSharedInstanceLibrary {
    pub user_id: String,
    pub instances: Vec<CachedSharedInstanceSummary>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedSharedInstanceSummary {
    pub shared_instance_id: String,
    pub role: SharedInstanceRole,
    pub manager_id: Option<String>,
    pub name: String,
    pub icon_url: Option<String>,
    pub game_version: String,
    pub loader: ModLoader,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedEmbeddedContentMetadata {
    pub cache_key: String,
    pub hash: String,
    pub metadata: Option<EmbeddedContentMetadata>,
}

// De/serialization strategy:
// - on serialize:
//   - in the `cache` table, save the `data_type` (variant of this value) alongside
//     the data
//   - data column contains the serialized form of the INNER value (i.e. for a
//     `CacheValue::Project`, we serialize it as a `Project,` NOT as a `CacheValue`)
//   - this way, we do not tag the data using serde in any way
// - on deserialize:
//   - use the `data_type` to figure out what type of value to deser as
//   - then wrap that in a `CacheValue`
//
// do NOT use `#[serde(untagged)]` here, since then a value of one variant can be
// deser'd as a value of another variant, if it comes before it in the enum
// definition list.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum CacheValue {
    Project(Project),
    Version(Version),
    VersionV3(VersionV3),
    User(User),
    Team(Vec<TeamMember>),
    Organization(Organization),
    File(CachedFile),
    LoaderManifest(CachedLoaderManifest),
    MinecraftManifest(minecraft_meta_manifest::minecraft::Catalog),
    Categories(Vec<Category>),
    ReportTypes(Vec<String>),
    Loaders(Vec<Loader>),
    GameVersions(Vec<GameVersion>),
    DonationPlatforms(Vec<DonationPlatform>),
    FileHash(CachedFileHash),
    FileUpdate(CachedFileUpdate),
    SearchResults(SearchResults),
    SearchResultsV3(SearchResultsV3),
    ModpackFiles(CachedModpackFiles),
    EmbeddedContentMetadata(CachedEmbeddedContentMetadata),
    ProjectVersions(CachedProjectVersions),
    ProjectV3(ProjectV3),
    CurseforgeSearchResults(CachedCFSearchResults),
    CurseforgeProject(SourceProject),
    CurseforgeProjectVersions(CachedCFProjectVersions),
    CurseforgeProjectLatest(CachedCFProjectLatest),
    CurseforgeCategories(Vec<CFCategory>),
    CurseforgeFile(SourceVersionFile),
    CurseforgeFileChangelog(CachedCFChangelog),
    CurseforgeDescription(CachedCFDescription),
    CurseforgeFingerprints(CachedCFFingerprints),
    SharedInstanceLibrary(CachedSharedInstanceLibrary),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchResults {
    pub search: String,
    pub result: SearchResult,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchResult {
    pub hits: Vec<SearchEntry>,
    pub offset: u32,
    pub limit: u32,
    pub total_hits: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchEntry {
    pub project_id: String,
    pub project_type: String,
    pub slug: Option<String>,
    pub author: String,
    pub title: String,
    pub description: String,
    pub categories: Vec<String>,
    pub display_categories: Vec<String>,
    pub versions: Vec<String>,
    pub downloads: i32,
    pub follows: i32,
    pub icon_url: String,
    pub date_created: DateTime<Utc>,
    pub date_modified: DateTime<Utc>,
    pub latest_version: String,
    pub license: String,
    pub client_side: String,
    pub server_side: String,
    pub gallery: Vec<String>,
    pub featured_gallery: Option<String>,
    pub color: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchResultsV3 {
    pub search: String,
    pub result: SearchResultV3,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchResultV3 {
    pub hits: Vec<serde_json::Value>,
    #[serde(default)]
    pub page: u32,
    #[serde(default, alias = "limit")]
    pub hits_per_page: u32,
    #[serde(default)]
    pub total_hits: u32,
}

#[derive(Serialize, Clone, Debug)]
pub struct CachedFileUpdate {
    pub hash: String,
    pub game_version: String,
    pub loaders: Vec<String>,
    pub channel_policy: String,
    pub update_version_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseChannel {
    Release,
    Beta,
    Alpha,
}

impl ReleaseChannel {
    pub fn key(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Beta => "beta",
            Self::Alpha => "alpha",
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key {
            "alpha" => Self::Alpha,
            "all" => Self::Alpha,
            "beta" => Self::Beta,
            _ => Self::Release,
        }
    }

    pub fn from_version_type(version_type: &str) -> Self {
        match version_type {
            "alpha" => Self::Alpha,
            "beta" => Self::Beta,
            _ => Self::Release,
        }
    }

    pub fn least_stable(self, other: Self) -> Self {
        if self.instability_rank() >= other.instability_rank() {
            self
        } else {
            other
        }
    }

    fn instability_rank(self) -> u8 {
        match self {
            Self::Release => 0,
            Self::Beta => 1,
            Self::Alpha => 2,
        }
    }

    pub fn version_type_fallbacks(self) -> Vec<Vec<&'static str>> {
        match self {
            Self::Release => {
                vec![vec!["release"], vec!["beta"], vec!["alpha"]]
            }
            Self::Beta => {
                vec![vec!["release", "beta"], vec!["alpha"]]
            }
            Self::Alpha => vec![vec!["release", "beta", "alpha"]],
        }
    }
}

fn default_file_update_channel_policy() -> String {
    ReleaseChannel::Alpha.key().to_string()
}

/// Migrates old cache entries that stored `"loader": "forge"` (singular string)
/// to the current `"loaders": ["forge"]` (array) format.
/// SEE: https://github.com/modrinth/code/issues/5562
impl<'de> serde::Deserialize<'de> for CachedFileUpdate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Helper {
            hash: String,
            game_version: String,
            #[serde(default)]
            loaders: Option<Vec<String>>,
            #[serde(default)]
            loader: Option<String>,
            #[serde(default = "default_file_update_channel_policy")]
            channel_policy: String,
            update_version_id: String,
        }

        let helper = Helper::deserialize(deserializer)?;
        let loaders = helper.loaders.unwrap_or_else(|| {
            helper.loader.map(|l| vec![l]).unwrap_or_default()
        });

        Ok(CachedFileUpdate {
            hash: helper.hash,
            game_version: helper.game_version,
            loaders,
            channel_policy: helper.channel_policy,
            update_version_id: helper.update_version_id,
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedFileHash {
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub modified_at_ns: u64,
    pub hash: String,
    pub project_type: Option<ProjectType>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub version_id: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct KnownModrinthFile<'a> {
    pub project_id: &'a str,
    pub version_id: &'a str,
}

/// Returns the file's modification time as signed nanoseconds since the Unix
/// epoch, reinterpreted as `u64` so pre-1970 timestamps stay distinct from one
/// another and cast back to the correct negative `i64`.
pub(crate) fn file_modified_at_ns(
    metadata: &std::fs::Metadata,
) -> std::io::Result<u64> {
    let signed_ns = match metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
    {
        Ok(since_epoch) => {
            i64::try_from(since_epoch.as_nanos()).unwrap_or(i64::MAX)
        }
        Err(before_epoch) => i64::try_from(before_epoch.duration().as_nanos())
            .map(|ns| -ns)
            .unwrap_or(i64::MIN),
    };

    Ok(signed_ns as u64)
}

pub(crate) fn cf_version_page_key(project_id: &str, page: u32) -> String {
    format!("{project_id}:{page}")
}

fn fingerprint_cache_key(fingerprints: &[u32]) -> String {
    let mut unique = fingerprints.to_vec();
    unique.sort_unstable();
    unique.dedup();
    unique
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn file_hash_cache_key(
    size: u64,
    modified_at_ns: u64,
    path: &str,
) -> String {
    format!("v2-{size}-{modified_at_ns}-{path}")
}

fn file_hash_path_from_cache_key(key: &str) -> Option<&str> {
    let mut parts = key.splitn(4, '-');
    (parts.next()? == "v2").then_some(())?;
    parts.next()?.parse::<u64>().ok()?;
    parts.next()?.parse::<u64>().ok()?;
    let path = parts.next()?;
    (!path.is_empty()).then_some(path)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedLoaderManifest {
    pub loader: String,
    pub manifest: minecraft_meta_manifest::fabriclike::Manifest,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CachedFile {
    pub hash: String,
    pub project_id: String,
    pub version_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Project {
    pub id: String,
    pub slug: Option<String>,
    pub project_type: String,
    pub team: String,
    pub organization: Option<String>,
    pub title: String,
    pub description: String,
    pub body: String,

    pub published: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub approved: Option<DateTime<Utc>>,

    pub status: String,

    pub license: License,

    pub client_side: SideType,
    pub server_side: SideType,

    pub downloads: u32,
    pub followers: u32,

    pub categories: Vec<String>,
    pub additional_categories: Vec<String>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,

    pub versions: Vec<String>,

    pub icon_url: Option<String>,
    #[serde(default)]
    pub raw_icon_url: Option<String>,

    pub issues_url: Option<String>,
    pub source_url: Option<String>,
    pub wiki_url: Option<String>,
    pub discord_url: Option<String>,
    pub donation_urls: Option<Vec<DonationLink>>,
    pub gallery: Vec<GalleryItem>,
    pub color: Option<u32>,
}

/// Uses serde_json::Value for flexibility since the v3. properly typed in frontend
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProjectV3 {
    pub id: String,
    pub slug: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Value,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct License {
    pub id: String,
    pub name: String,
    pub url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GalleryItem {
    pub url: String,
    pub raw_url: String,
    pub featured: bool,
    pub title: Option<String>,
    pub description: Option<String>,
    pub created: DateTime<Utc>,
    pub ordering: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DonationLink {
    pub id: String,
    pub platform: String,
    pub url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum SideType {
    Required,
    Optional,
    Unsupported,
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Version {
    pub id: String,
    pub project_id: String,
    pub author_id: String,

    pub featured: bool,

    pub name: String,
    pub version_number: String,
    #[serde(default)]
    pub changelog: Option<String>,
    pub changelog_url: Option<String>,

    pub date_published: DateTime<Utc>,
    pub downloads: u32,
    pub version_type: String,

    pub files: Vec<VersionFile>,
    pub dependencies: Vec<Dependency>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VersionV3 {
    pub id: String,
    pub files: Vec<VersionFile>,
    #[serde(default)]
    pub environment: Option<VersionEnvironment>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum VersionEnvironment {
    ClientAndServer,
    ClientOnly,
    ClientOnlyServerOptional,
    SingleplayerOnly,
    ServerOnly,
    ServerOnlyClientOptional,
    DedicatedServerOnly,
    ClientOrServer,
    ClientOrServerPrefersBoth,
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VersionFile {
    pub hashes: HashMap<String, String>,
    pub url: String,
    pub filename: String,
    pub primary: bool,
    pub size: u32,
    pub file_type: Option<FileType>,
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum FileType {
    RequiredResourcePack,
    OptionalResourcePack,
    SourcesJar,
    DevJar,
    JavadocJar,
    Signature,
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Dependency {
    pub version_id: Option<String>,
    pub project_id: Option<String>,
    pub file_name: Option<String>,
    pub dependency_type: DependencyType,
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug)]
#[serde(rename_all = "lowercase")]
pub enum DependencyType {
    Required,
    Optional,
    Incompatible,
    Embedded,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TeamMember {
    pub team_id: String,
    pub user: User,
    pub is_owner: bool,
    pub role: String,
    pub ordering: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct User {
    pub id: String,
    pub username: String,
    pub avatar_url: Option<String>,
    pub bio: Option<String>,
    pub created: DateTime<Utc>,
    pub role: String,
    #[serde(default)]
    pub badges: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Organization {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub team_id: String,
    pub description: String,
    pub icon_url: Option<String>,
    pub color: Option<u32>,
    pub members: Vec<TeamMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    pub project_type: String,
    pub header: String,
    pub icon: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Loader {
    pub name: String,
    pub icon: PathBuf,
    pub supported_project_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DonationPlatform {
    pub short: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameVersion {
    pub version: String,
    pub version_type: String,
    pub date: String,
    pub major: bool,
}

impl CacheValue {
    pub fn get_entry(self) -> CachedEntry {
        CachedEntry {
            id: self.get_key(),
            alias: self.get_alias(),
            type_: self.get_type(),
            expires: Utc::now().timestamp() + self.get_type().expiry(),
            data: Some(self),
        }
    }

    pub fn get_type(&self) -> CacheValueType {
        match self {
            CacheValue::Project(_) => CacheValueType::Project,
            CacheValue::ProjectV3(_) => CacheValueType::ProjectV3,
            CacheValue::Version(_) => CacheValueType::Version,
            CacheValue::VersionV3(_) => CacheValueType::VersionV3,
            CacheValue::User(_) => CacheValueType::User,
            CacheValue::Team { .. } => CacheValueType::Team,
            CacheValue::Organization(_) => CacheValueType::Organization,
            CacheValue::File { .. } => CacheValueType::File,
            CacheValue::LoaderManifest { .. } => CacheValueType::LoaderManifest,
            CacheValue::MinecraftManifest(_) => {
                CacheValueType::MinecraftManifest
            }
            CacheValue::Categories(_) => CacheValueType::Categories,
            CacheValue::ReportTypes(_) => CacheValueType::ReportTypes,
            CacheValue::Loaders(_) => CacheValueType::Loaders,
            CacheValue::GameVersions(_) => CacheValueType::GameVersions,
            CacheValue::DonationPlatforms(_) => {
                CacheValueType::DonationPlatforms
            }
            CacheValue::FileHash(_) => CacheValueType::FileHash,
            CacheValue::FileUpdate(_) => CacheValueType::FileUpdate,
            CacheValue::SearchResults(_) => CacheValueType::SearchResults,
            CacheValue::SearchResultsV3(_) => CacheValueType::SearchResultsV3,
            CacheValue::ModpackFiles(_) => CacheValueType::ModpackFiles,
            CacheValue::EmbeddedContentMetadata(_) => {
                CacheValueType::EmbeddedContentMetadata
            }
            CacheValue::ProjectVersions(_) => CacheValueType::ProjectVersions,
            CacheValue::CurseforgeSearchResults(_) => {
                CacheValueType::CurseforgeSearchResults
            }
            CacheValue::CurseforgeProject(_) => {
                CacheValueType::CurseforgeProject
            }
            CacheValue::CurseforgeProjectVersions(_) => {
                CacheValueType::CurseforgeProjectVersions
            }
            CacheValue::CurseforgeProjectLatest(_) => {
                CacheValueType::CurseforgeProjectLatest
            }
            CacheValue::CurseforgeCategories(_) => {
                CacheValueType::CurseforgeCategories
            }
            CacheValue::CurseforgeFile(_) => CacheValueType::CurseforgeFile,
            CacheValue::CurseforgeFileChangelog(_) => {
                CacheValueType::CurseforgeFileChangelog
            }
            CacheValue::CurseforgeDescription(_) => {
                CacheValueType::CurseforgeDescription
            }
            CacheValue::CurseforgeFingerprints(_) => {
                CacheValueType::CurseforgeFingerprints
            }
            CacheValue::SharedInstanceLibrary(_) => {
                CacheValueType::SharedInstanceLibrary
            }
        }
    }

    fn get_key(&self) -> String {
        match self {
            CacheValue::Project(project) => project.id.clone(),
            CacheValue::ProjectV3(project) => project.id.clone(),
            CacheValue::Version(version) => version.id.clone(),
            CacheValue::VersionV3(version) => version.id.clone(),
            CacheValue::User(user) => user.id.clone(),
            CacheValue::Team(members) => members
                .iter()
                .next()
                .map_or(DEFAULT_ID, |x| x.team_id.as_str())
                .to_string(),
            CacheValue::Organization(org) => org.id.clone(),
            CacheValue::File(file) => file.hash.clone(),
            CacheValue::LoaderManifest(loader) => loader.loader.clone(),
            // These values can only have one key/val pair, so we specify the same key
            CacheValue::MinecraftManifest(_)
            | CacheValue::Categories(_)
            | CacheValue::ReportTypes(_)
            | CacheValue::Loaders(_)
            | CacheValue::GameVersions(_)
            | CacheValue::DonationPlatforms(_) => DEFAULT_ID.to_string(),

            CacheValue::FileHash(hash) => file_hash_cache_key(
                hash.size,
                hash.modified_at_ns,
                hash.path.trim_end_matches(".disabled"),
            ),
            CacheValue::FileUpdate(hash) => {
                format!(
                    "{}-{}-{}-{}",
                    hash.hash,
                    hash.loaders.join("+"),
                    hash.channel_policy,
                    hash.game_version
                )
            }
            CacheValue::SearchResults(search) => search.search.clone(),
            CacheValue::SearchResultsV3(search) => search.search.clone(),
            CacheValue::ModpackFiles(files) => files.version_id.clone(),
            CacheValue::EmbeddedContentMetadata(metadata) => {
                metadata.cache_key.clone()
            }
            CacheValue::ProjectVersions(pv) => pv.project_id.clone(),
            CacheValue::CurseforgeSearchResults(search) => {
                search.search.clone()
            }
            CacheValue::CurseforgeProject(project) => project.id.clone(),
            CacheValue::CurseforgeProjectVersions(pv) => pv.project_id.clone(),
            CacheValue::CurseforgeProjectLatest(latest) => {
                latest.project_id.clone()
            }
            CacheValue::CurseforgeCategories(_) => DEFAULT_ID.to_string(),
            CacheValue::CurseforgeFile(file) => file.id.clone(),
            CacheValue::CurseforgeFileChangelog(changelog) => {
                format!("{}-{}", changelog.mod_id, changelog.file_id)
            }
            CacheValue::CurseforgeDescription(description) => {
                description.mod_id.to_string()
            }
            CacheValue::CurseforgeFingerprints(fingerprints) => {
                fingerprints.fingerprints_key.clone()
            }
            CacheValue::SharedInstanceLibrary(library) => {
                library.user_id.clone()
            }
        }
    }

    fn get_alias(&self) -> Option<String> {
        match self {
            CacheValue::Project(project) => project.slug.clone(),
            CacheValue::ProjectV3(project) => project.slug.clone(),
            CacheValue::User(user) => Some(user.username.clone()),
            CacheValue::Organization(org) => Some(org.slug.clone()),

            CacheValue::FileHash(_) => {
                Some(format!("{}.disabled", self.get_key()))
            }

            CacheValue::MinecraftManifest(_)
            | CacheValue::Categories(_)
            | CacheValue::ReportTypes(_)
            | CacheValue::Loaders(_)
            | CacheValue::GameVersions(_)
            | CacheValue::DonationPlatforms(_)
            | CacheValue::Version(_)
            | CacheValue::VersionV3(_)
            | CacheValue::Team { .. }
            | CacheValue::File { .. }
            | CacheValue::LoaderManifest { .. }
            | CacheValue::FileUpdate(_)
            | CacheValue::SearchResults(_)
            | CacheValue::SearchResultsV3(_)
            | CacheValue::ModpackFiles(_)
            | CacheValue::EmbeddedContentMetadata(_)
            | CacheValue::ProjectVersions(_)
            | CacheValue::CurseforgeSearchResults(_)
            | CacheValue::CurseforgeProject(_)
            | CacheValue::CurseforgeProjectVersions(_)
            | CacheValue::CurseforgeProjectLatest(_)
            | CacheValue::CurseforgeCategories(_)
            | CacheValue::CurseforgeFile(_)
            | CacheValue::CurseforgeFileChangelog(_)
            | CacheValue::CurseforgeDescription(_)
            | CacheValue::CurseforgeFingerprints(_)
            | CacheValue::SharedInstanceLibrary(_) => None,
        }
    }

    fn to_json_value(&self) -> crate::Result<serde_json::Value> {
        let value = match self {
            CacheValue::Project(project) => serde_json::to_value(project),
            CacheValue::ProjectV3(project) => serde_json::to_value(project),
            CacheValue::Version(version) => serde_json::to_value(version),
            CacheValue::VersionV3(version) => serde_json::to_value(version),
            CacheValue::User(user) => serde_json::to_value(user),
            CacheValue::Team(members) => serde_json::to_value(members),
            CacheValue::Organization(org) => serde_json::to_value(org),
            CacheValue::File(file) => serde_json::to_value(file),
            CacheValue::LoaderManifest(loader) => serde_json::to_value(loader),
            CacheValue::MinecraftManifest(manifest) => {
                serde_json::to_value(manifest)
            }
            CacheValue::Categories(categories) => {
                serde_json::to_value(categories)
            }
            CacheValue::ReportTypes(report_types) => {
                serde_json::to_value(report_types)
            }
            CacheValue::Loaders(loaders) => serde_json::to_value(loaders),
            CacheValue::GameVersions(versions) => {
                serde_json::to_value(versions)
            }
            CacheValue::DonationPlatforms(platforms) => {
                serde_json::to_value(platforms)
            }
            CacheValue::FileHash(hash) => serde_json::to_value(hash),
            CacheValue::FileUpdate(update) => serde_json::to_value(update),
            CacheValue::SearchResults(search) => serde_json::to_value(search),
            CacheValue::SearchResultsV3(search) => serde_json::to_value(search),
            CacheValue::ModpackFiles(files) => serde_json::to_value(files),
            CacheValue::EmbeddedContentMetadata(metadata) => {
                serde_json::to_value(metadata)
            }
            CacheValue::ProjectVersions(pv) => serde_json::to_value(pv),
            CacheValue::CurseforgeSearchResults(search) => {
                serde_json::to_value(search)
            }
            CacheValue::CurseforgeProject(project) => {
                serde_json::to_value(project)
            }
            CacheValue::CurseforgeProjectVersions(pv) => {
                serde_json::to_value(pv)
            }
            CacheValue::CurseforgeProjectLatest(latest) => {
                serde_json::to_value(latest)
            }
            CacheValue::CurseforgeCategories(categories) => {
                serde_json::to_value(categories)
            }
            CacheValue::CurseforgeFile(file) => serde_json::to_value(file),
            CacheValue::CurseforgeFileChangelog(changelog) => {
                serde_json::to_value(changelog)
            }
            CacheValue::CurseforgeDescription(description) => {
                serde_json::to_value(description)
            }
            CacheValue::CurseforgeFingerprints(fingerprints) => {
                serde_json::to_value(fingerprints)
            }
            CacheValue::SharedInstanceLibrary(library) => {
                serde_json::to_value(library)
            }
        }
        .context("failed to serialize cache value")?;

        Ok(value)
    }
}

#[derive(
    Deserialize, Serialize, PartialEq, Eq, Debug, Copy, Clone, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum CacheBehaviour {
    /// Serve expired data. If fetch fails / launcher is offline, errors are ignored
    /// and expired data is served
    #[default]
    StaleWhileRevalidateSkipOffline,
    // Serve expired data, revalidate in background
    StaleWhileRevalidate,
    // Must revalidate if data is expired
    MustRevalidate,
    // Ignore cache- always fetch updated data from origin
    Bypass,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedEntry {
    id: String,
    alias: Option<String>,
    #[serde(rename = "data_type")]
    pub type_: CacheValueType,
    data: Option<CacheValue>,
    pub expires: i64,
}

/// Resolves CurseForge project class ids, preferring already-cached
/// `cf_project_v3` rows and only asking the API for ids that are missing.
/// Kept as a free function (and DB-first) so it never re-enters `get_many`,
/// which would make `fetch_many` a non-`Send` recursive future.
async fn curseforge_project_types_for(
    ids: &[String],
    pool: &SqlitePool,
    fetch_semaphore: &FetchSemaphore,
) -> std::collections::HashMap<
    i64,
    crate::api::curseforge::normalize::SourceProjectType,
> {
    let mut project_types = std::collections::HashMap::new();
    let mut missing = Vec::new();
    for key in ids {
        let Ok(id) = key.parse::<i64>() else {
            continue;
        };
        let cached = sqlx::query_scalar::<_, String>(
            "SELECT data FROM cache WHERE data_type = 'cf_project_v3' AND id = ?",
        )
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .and_then(|data| {
            serde_json::from_str::<crate::api::curseforge::normalize::SourceProject>(
                &data,
            )
            .ok()
        });
        match cached {
            Some(project) => {
                project_types.insert(id, project.project_type);
            }
            None => missing.push(id),
        }
    }
    if !missing.is_empty() {
        match crate::api::curseforge::api::get_mods(
            &missing,
            fetch_semaphore,
            pool,
        )
        .await
        {
            Ok(projects) => {
                for project in projects {
                    project_types.insert(
                        project.id,
                        crate::api::curseforge::normalize::SourceProjectType::from_cf_class(
                            project.class_id,
                        ),
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    "Unable to fetch CurseForge project classes: {err}; \
                     assuming mods"
                );
            }
        }
    }
    project_types
}

macro_rules! impl_cache_methods {
    ($(($variant:ident, $type:ty)),*) => {
        impl CachedEntry {
            $(
                paste::paste! {
                    #[tracing::instrument(skip(pool, fetch_semaphore))]
                    pub async fn [<get_ $variant:snake>](
                        id: &str,
                        cache_behaviour: Option<CacheBehaviour>,
                        pool: &SqlitePool,
                        fetch_semaphore: &FetchSemaphore,
                    ) -> crate::Result<Option<$type>>
                    {
                        Ok(Self::[<get_ $variant:snake _many>](&[id], cache_behaviour, pool, fetch_semaphore).await?.into_iter().next())
                    }

                    #[tracing::instrument(skip(pool, fetch_semaphore))]
                    pub async fn [<get_ $variant:snake _many>](
                        ids: &[&str],
                        cache_behaviour: Option<CacheBehaviour>,
                        pool: &SqlitePool,
                        fetch_semaphore: &FetchSemaphore,
                    ) -> crate::Result<Vec<$type>>
                    {
                        let entry =
                            CachedEntry::get_many(CacheValueType::$variant, ids, cache_behaviour, pool, fetch_semaphore).await?;

                        Ok(entry.into_iter().filter_map(|x| if let Some(CacheValue::$variant(value)) = x.data {
                            Some(value)
                        } else {
                            None
                        }).collect())
                    }

                    #[tracing::instrument(skip(pool))]
                    pub async fn [<get_cached_ $variant:snake _many>](
                        ids: &[&str],
                        pool: &SqlitePool,
                    ) -> crate::Result<Vec<$type>>
                    {
                        let entry =
                            CachedEntry::get_cached_many(CacheValueType::$variant, ids, pool).await?;

                        Ok(entry.into_iter().filter_map(|x| if let Some(CacheValue::$variant(value)) = x.data {
                            Some(value)
                        } else {
                            None
                        }).collect())
                    }
                }
            )*
        }
    }
}

macro_rules! impl_cache_method_singular {
    ($(($variant:ident, $type:ty)),*) => {
        impl CachedEntry {
            $(
                paste::paste! {
                    #[tracing::instrument(skip(pool, fetch_semaphore))]
                    pub async fn [<get_ $variant:snake>] (
                        cache_behaviour: Option<CacheBehaviour>,
                        pool: &SqlitePool,
                        fetch_semaphore: &FetchSemaphore,
                    ) -> crate::Result<Option<$type>>
                    {
                        let entry =
                            CachedEntry::get(CacheValueType::$variant, DEFAULT_ID, cache_behaviour, pool, fetch_semaphore).await?;

                        if let Some(CacheValue::$variant(value)) = entry.map(|x| x.data).flatten() {
                            Ok(Some(value))
                        } else {
                            Ok(None)
                        }
                    }
                }
            )*
        }
    }
}

impl_cache_methods!(
    (Project, Project),
    (ProjectV3, ProjectV3),
    (Version, Version),
    (VersionV3, VersionV3),
    (User, User),
    (Team, Vec<TeamMember>),
    (Organization, Organization),
    (File, CachedFile),
    (LoaderManifest, CachedLoaderManifest),
    (FileHash, CachedFileHash),
    (FileUpdate, CachedFileUpdate),
    (EmbeddedContentMetadata, CachedEmbeddedContentMetadata),
    (SearchResults, SearchResults),
    (SearchResultsV3, SearchResultsV3),
    (CurseforgeSearchResults, CachedCFSearchResults),
    (CurseforgeProject, SourceProject),
    (CurseforgeProjectVersions, CachedCFProjectVersions),
    (CurseforgeProjectLatest, CachedCFProjectLatest),
    (CurseforgeFile, SourceVersionFile),
    (CurseforgeFileChangelog, CachedCFChangelog),
    (CurseforgeDescription, CachedCFDescription)
);

impl CachedEntry {
    pub async fn get_curseforge_fingerprints(
        fingerprints: &[u32],
        cache_behaviour: Option<CacheBehaviour>,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Option<CachedCFFingerprints>> {
        let key = fingerprint_cache_key(fingerprints);
        Ok(Self::get_curseforge_fingerprints_many(
            &[&key],
            cache_behaviour,
            pool,
            fetch_semaphore,
        )
        .await?
        .into_iter()
        .next())
    }

    pub async fn get_curseforge_fingerprints_many(
        keys: &[&str],
        cache_behaviour: Option<CacheBehaviour>,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Vec<CachedCFFingerprints>> {
        let entries = Self::get_many(
            CacheValueType::CurseforgeFingerprints,
            keys,
            cache_behaviour,
            pool,
            fetch_semaphore,
        )
        .await?;

        Ok(entries
            .into_iter()
            .filter_map(|entry| match entry.data {
                Some(CacheValue::CurseforgeFingerprints(value)) => Some(value),
                _ => None,
            })
            .collect())
    }
}

impl_cache_method_singular!(
    (
        MinecraftManifest,
        minecraft_meta_manifest::minecraft::Catalog
    ),
    (Categories, Vec<Category>),
    (ReportTypes, Vec<String>),
    (Loaders, Vec<Loader>),
    (GameVersions, Vec<GameVersion>),
    (DonationPlatforms, Vec<DonationPlatform>),
    (CurseforgeCategories, Vec<CFCategory>)
);

impl CachedEntry {
    #[tracing::instrument(skip(pool, fetch_semaphore))]
    pub async fn get(
        type_: CacheValueType,
        key: &str,
        cache_behaviour: Option<CacheBehaviour>,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Option<Self>> {
        Ok(Self::get_many(
            type_,
            &[key],
            cache_behaviour,
            pool,
            fetch_semaphore,
        )
        .await?
        .into_iter()
        .next())
    }

    #[tracing::instrument(skip(pool, fetch_semaphore))]
    pub async fn get_many(
        type_: CacheValueType,
        keys: &[&str],
        cache_behaviour: Option<CacheBehaviour>,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Vec<Self>> {
        Self::get_many_inner(
            type_,
            keys,
            cache_behaviour,
            pool,
            Some(fetch_semaphore),
        )
        .await
    }

    #[tracing::instrument(skip(pool))]
    pub async fn get_cached_many(
        type_: CacheValueType,
        keys: &[&str],
        pool: &SqlitePool,
    ) -> crate::Result<Vec<Self>> {
        Self::get_many_inner(type_, keys, None, pool, None).await
    }

    async fn get_many_inner(
        type_: CacheValueType,
        keys: &[&str],
        cache_behaviour: Option<CacheBehaviour>,
        pool: &SqlitePool,
        fetch_semaphore: Option<&FetchSemaphore>,
    ) -> crate::Result<Vec<Self>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let cache_behaviour = cache_behaviour.unwrap_or_default();

        let remaining_keys = DashSet::new();
        for key in keys {
            remaining_keys.insert(*key);
        }

        let mut return_vals = Vec::new();
        let expired_keys = DashSet::new();

        if cache_behaviour != CacheBehaviour::Bypass {
            let type_str = type_.as_str();
            let serialized_keys = serde_json::to_string(&keys)?;
            let alias_keys = if type_.case_sensitive_alias().unwrap_or(true) {
                serialized_keys.clone()
            } else {
                serde_json::to_string(
                    &keys.iter().map(|x| x.to_lowercase()).collect::<Vec<_>>(),
                )?
            };

            // unsupported type NULL of column #3 ("data"), so cannot be compile time type checked
            // https://github.com/launchbadge/sqlx/issues/1979
            let query = sqlx::query!(
                r#"
                SELECT id, data_type, json(data) as "data?: serde_json::Value", alias, expires
                FROM cache
                WHERE rowid IN (
                    SELECT rowid FROM cache
                    WHERE data_type = $1 AND id IN (SELECT value FROM json_each($2))
                    UNION
                    SELECT rowid FROM cache
                    WHERE data_type = $1 AND alias IN (SELECT value FROM json_each($3))
                )
                "#,
                type_str,
                serialized_keys,
                alias_keys
            )
            .fetch_all(pool)
            .await?;

            let now = Utc::now().timestamp();
            for row in query {
                let parsed_data = if let Some(data) = row.data.clone() {
                    match Self::deserialize_cache_value(type_, data, &row.id) {
                        Ok(data) => Some(data),
                        Err(err) => {
                            tracing::warn!(
                                "Failed to deserialize cache {type_:?} entry {}: {err}; treating as cache miss",
                                row.id
                            );
                            continue;
                        }
                    }
                } else {
                    None
                };

                if row.expires <= now {
                    if cache_behaviour == CacheBehaviour::MustRevalidate {
                        continue;
                    } else {
                        expired_keys.insert(row.id.clone());
                    }
                }

                let row_id = row.id.clone();
                let row_alias = row.alias.clone();
                let remove_matching_key = |x: &&str| {
                    x != &&*row_id
                        && !row_alias.as_ref().is_some_and(|y| {
                            if type_.case_sensitive_alias().unwrap_or(true) {
                                x == y
                            } else {
                                y.to_lowercase() == x.to_lowercase()
                            }
                        })
                };

                if let Some(data) = parsed_data {
                    if data.get_type() != type_ {
                        bail!(
                            "cache type mismatch for id {} (expected {:?}, got {:?})",
                            row.id,
                            type_,
                            data.get_type()
                        );
                    }

                    remaining_keys.retain(remove_matching_key);

                    return_vals.push(Self {
                        id: row.id,
                        alias: row.alias,
                        type_: CacheValueType::from_string(&row.data_type),
                        data: Some(data),
                        expires: row.expires,
                    });
                } else {
                    remaining_keys.retain(remove_matching_key);
                }
            }
        }

        if let Some(fetch_semaphore) = fetch_semaphore
            && !remaining_keys.is_empty()
        {
            let res = Self::fetch_many(
                type_,
                remaining_keys.clone(),
                fetch_semaphore,
                pool,
            )
            .await;

            if res.is_err()
                && cache_behaviour
                    == CacheBehaviour::StaleWhileRevalidateSkipOffline
            {
                if let Err(error) = &res {
                    tracing::warn!(
                        "Cache fetch failed for {:?} keys {:?}: {error}",
                        type_,
                        remaining_keys
                    );
                }
                for key in remaining_keys {
                    expired_keys.insert(key.to_string());
                }
            } else {
                let values = res?;

                Self::upsert_many(values.iter().map(|x| &x.0), pool).await?;

                if !values.is_empty() {
                    return_vals.append(
                        &mut values
                            .into_iter()
                            .filter(|(_, include)| *include)
                            .map(|x| x.0)
                            .collect::<Vec<_>>(),
                    );
                }
            }
        }

        if fetch_semaphore.is_some()
            && !expired_keys.is_empty()
            && (cache_behaviour == CacheBehaviour::StaleWhileRevalidate
                || cache_behaviour
                    == CacheBehaviour::StaleWhileRevalidateSkipOffline)
        {
            tokio::task::spawn(async move {
                // TODO: if possible- find a way to do this without invoking state get
                let result = async {
                    let state = crate::state::State::get().await?;

                    let values = Self::fetch_many(
                        type_,
                        expired_keys,
                        &state.api_semaphore,
                        &state.pool,
                    )
                    .await?
                    .into_iter()
                    .map(|x| x.0)
                    .collect::<Vec<_>>();

                    if !values.is_empty() {
                        Self::upsert_many(&values, &state.pool).await?;
                    }

                    Ok::<(), crate::Error>(())
                }
                .await;

                if let Err(error) = result {
                    tracing::warn!(
                        "Cache revalidation failed for {:?} keys: {error}",
                        type_
                    );
                }
            });
        }

        Ok(return_vals)
    }

    async fn fetch_many(
        type_: CacheValueType,
        keys: DashSet<impl Display + Eq + Hash + Serialize>,
        fetch_semaphore: &FetchSemaphore,
        pool: &SqlitePool,
    ) -> crate::Result<Vec<(Self, bool)>> {
        async fn fetch_many_batched<T: DeserializeOwned>(
            method: Method,
            api_url: &str,
            url: &str,
            uri_path: Option<&'static str>,
            keys: &DashSet<impl Display + Eq + Hash + Serialize>,
            fetch_semaphore: &FetchSemaphore,
            pool: &SqlitePool,
        ) -> crate::Result<Vec<T>> {
            const MAX_REQUEST_SIZE: usize = 800;

            let urls = keys
                .iter()
                .collect::<Vec<_>>()
                .chunks(MAX_REQUEST_SIZE)
                .map(|chunk| {
                    serde_json::to_string(&chunk).map(|keys| {
                        format!(
                            "{api_url}{url}{}",
                            url::form_urlencoded::byte_serialize(
                                keys.as_bytes()
                            )
                            .collect::<String>()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            let res = futures::future::try_join_all(urls.iter().map(|url| {
                fetch_json::<Vec<_>>(
                    method.clone(),
                    url,
                    None,
                    None,
                    uri_path,
                    fetch_semaphore,
                    pool,
                )
            }))
            .await?;

            Ok(res.into_iter().flatten().collect())
        }

        macro_rules! fetch_original_values {
            ($type:ident, $api_url:expr, $url_suffix:expr, $uri_path:expr, $cache_variant:path) => {{
                let mut results = fetch_many_batched(
                    Method::GET,
                    $api_url,
                    &format!("{}?ids=", $url_suffix),
                    $uri_path,
                    &keys,
                    &fetch_semaphore,
                    &pool,
                )
                .await?
                .into_iter()
                .map($cache_variant)
                .collect::<Vec<_>>();

                let mut values = vec![];
                let visited_keys = DashSet::new();

                for key in keys {
                    let key = key.to_string();
                    let lower_case_key = key.to_lowercase();
                    let case_sensitive = CacheValueType::$type
                        .case_sensitive_alias()
                        .unwrap_or(true);

                    if let Some(position) = results.iter().position(|x| {
                        x.get_key() == key
                            || x.get_alias()
                                .map(|x| {
                                    if case_sensitive {
                                        x == key
                                    } else {
                                        x == lower_case_key
                                    }
                                })
                                .unwrap_or(false)
                    }) {
                        visited_keys.insert(key);
                        if !case_sensitive {
                            visited_keys.insert(lower_case_key);
                        }

                        let result = results.remove(position);

                        values.push((result.get_entry(), true));
                    } else if !visited_keys.contains(&key)
                        && (case_sensitive
                            || !visited_keys.contains(&lower_case_key))
                    {
                        values.push((
                            CacheValueType::$type.get_empty_entry(key),
                            true,
                        ));
                    }
                }

                values
            }};
        }

        macro_rules! fetch_original_value {
            ($type:ident, $api_url:expr, $url_suffix:expr, $uri_path:expr, $cache_variant:path) => {{
                vec![(
                    $cache_variant(
                        fetch_json(
                            Method::GET,
                            &*format!("{}{}", $api_url, $url_suffix),
                            None,
                            None,
                            $uri_path,
                            &fetch_semaphore,
                            pool,
                        )
                        .await?,
                    )
                    .get_entry(),
                    true,
                )]
            }};
        }

        Ok(match type_ {
            CacheValueType::Project => {
                fetch_original_values!(
                    Project,
                    env!("MODRINTH_API_URL"),
                    "projects",
                    Some("/v2/projects"),
                    CacheValue::Project
                )
            }
            CacheValueType::ProjectV3 => {
                fetch_original_values!(
                    ProjectV3,
                    env!("MODRINTH_API_URL_V3"),
                    "projects",
                    Some("/v3/projects"),
                    CacheValue::ProjectV3
                )
            }
            CacheValueType::Version => {
                fetch_original_values!(
                    Version,
                    env!("MODRINTH_API_URL"),
                    "versions",
                    Some("/v2/versions"),
                    CacheValue::Version
                )
            }
            CacheValueType::VersionV3 => {
                fetch_original_values!(
                    VersionV3,
                    env!("MODRINTH_API_URL_V3"),
                    "versions",
                    Some("/v3/versions"),
                    CacheValue::VersionV3
                )
            }
            CacheValueType::User => {
                fetch_original_values!(
                    User,
                    env!("MODRINTH_API_URL"),
                    "users",
                    Some("/v2/users"),
                    CacheValue::User
                )
            }
            CacheValueType::Team => {
                let mut teams = fetch_many_batched::<Vec<TeamMember>>(
                    Method::GET,
                    env!("MODRINTH_API_URL_V3"),
                    "teams?ids=",
                    Some("/v3/teams"),
                    &keys,
                    fetch_semaphore,
                    pool,
                )
                .await?;

                let mut values = vec![];
                for key in keys {
                    let key = key.to_string();

                    if let Some(position) = teams.iter().position(|x| {
                        x.first().is_some_and(|x| x.team_id == key)
                    }) {
                        let team = teams.remove(position);

                        for member in &team {
                            values.push((
                                CacheValue::User(member.user.clone())
                                    .get_entry(),
                                false,
                            ));
                        }

                        values.push((CacheValue::Team(team).get_entry(), true))
                    } else {
                        values.push((
                            CacheValueType::Team.get_empty_entry(key),
                            true,
                        ))
                    }
                }

                values
            }
            CacheValueType::Organization => {
                let mut orgs = fetch_many_batched::<Organization>(
                    Method::GET,
                    env!("MODRINTH_API_URL_V3"),
                    "organizations?ids=",
                    Some("/v3/organizations"),
                    &keys,
                    fetch_semaphore,
                    pool,
                )
                .await?;

                let mut values = vec![];
                let visited_keys = DashSet::new();

                for key in keys {
                    let id = key.to_string();
                    let slug = id.to_lowercase();

                    if let Some(position) = orgs.iter().position(|x| {
                        x.id == id || x.slug.to_lowercase() == slug
                    }) {
                        visited_keys.insert(id);
                        visited_keys.insert(slug);

                        let org = orgs.remove(position);

                        for member in &org.members {
                            values.push((
                                CacheValue::User(member.user.clone())
                                    .get_entry(),
                                false,
                            ));
                        }

                        values.push((
                            CacheValue::Team(org.members.clone()).get_entry(),
                            false,
                        ));

                        values.push((
                            CacheValue::Organization(org).get_entry(),
                            true,
                        ));
                    } else if !visited_keys.contains(&id)
                        && !visited_keys.contains(&slug)
                    {
                        values.push((
                            CacheValueType::Organization.get_empty_entry(id),
                            true,
                        ));
                    }
                }

                values
            }
            CacheValueType::File => {
                let mut versions = fetch_json::<HashMap<String, Version>>(
                    Method::POST,
                    concat!(env!("MODRINTH_API_URL"), "version_files"),
                    None,
                    Some(serde_json::json!({
                        "algorithm": "sha1",
                        "hashes": &keys,
                    })),
                    Some("/v2/version_files"),
                    fetch_semaphore,
                    pool,
                )
                .await?;

                let mut vals = Vec::new();

                for key in keys {
                    let hash = key.to_string();

                    if let Some(version) = versions.remove(&hash) {
                        let version_id = version.id.clone();
                        let project_id = version.project_id.clone();
                        vals.push((
                            CacheValue::Version(version).get_entry(),
                            false,
                        ));

                        vals.push((
                            CacheValue::File(CachedFile {
                                hash,
                                version_id,
                                project_id,
                            })
                            .get_entry(),
                            true,
                        ))
                    } else {
                        vals.push((
                            Self {
                                id: hash,
                                alias: None,
                                type_: CacheValueType::File,
                                data: None,
                                expires: Utc::now().timestamp()
                                    + CacheValueType::File.expiry(),
                            },
                            true,
                        ))
                    };
                }

                vals
            }
            CacheValueType::LoaderManifest => {
                let fetch_urls = keys
                    .iter()
                    .map(|x| {
                        let metadata =
                            crate::launcher::profile::loader_manifest_metadata_from_cache_key(
                                &x.key().to_string(),
                            );

                        (
                            metadata.cache_key,
                            metadata.loader,
                            format!(
                                "{}{}",
                                env!("MODRINTH_LAUNCHER_META_URL"),
                                metadata.path,
                            ),
                        )
                    })
                    .collect::<Vec<_>>();

                futures::future::try_join_all(fetch_urls.iter().map(
                    |(_, _, url)| {
                        fetch_json(
                            Method::GET,
                            url,
                            None,
                            None,
                            None,
                            fetch_semaphore,
                            pool,
                        )
                    },
                ))
                .await?
                .into_iter()
                .enumerate()
                .map(|(index, metadata)| {
                    let mut entry =
                        CacheValue::LoaderManifest(CachedLoaderManifest {
                            loader: fetch_urls[index].1.to_string(),
                            manifest: metadata,
                        })
                        .get_entry();
                    entry.id.clone_from(&fetch_urls[index].0);

                    (entry, true)
                })
                .collect()
            }
            CacheValueType::MinecraftManifest => {
                fetch_original_value!(
                    MinecraftManifest,
                    env!("MODRINTH_LAUNCHER_META_URL"),
                    format!(
                        "minecraft/v{}/manifest.json",
                        minecraft_meta_manifest::minecraft::CURRENT_FORMAT_VERSION
                    ),
                    None,
                    CacheValue::MinecraftManifest
                )
            }
            CacheValueType::Categories => {
                fetch_original_value!(
                    Categories,
                    env!("MODRINTH_API_URL"),
                    "tag/category",
                    Some("/v2/tag/category"),
                    CacheValue::Categories
                )
            }
            CacheValueType::ReportTypes => {
                fetch_original_value!(
                    ReportTypes,
                    env!("MODRINTH_API_URL"),
                    "tag/report_type",
                    Some("/v2/tag/report_type"),
                    CacheValue::ReportTypes
                )
            }
            CacheValueType::Loaders => {
                fetch_original_value!(
                    Loaders,
                    env!("MODRINTH_API_URL"),
                    "tag/loader",
                    Some("/v2/tag/loader"),
                    CacheValue::Loaders
                )
            }
            CacheValueType::GameVersions => {
                fetch_original_value!(
                    GameVersions,
                    env!("MODRINTH_API_URL"),
                    "tag/game_version",
                    Some("/v2/tag/game_version"),
                    CacheValue::GameVersions
                )
            }
            CacheValueType::DonationPlatforms => {
                fetch_original_value!(
                    DonationPlatforms,
                    env!("MODRINTH_API_URL"),
                    "tag/donation_platform",
                    Some("/v2/tag/donation_platform"),
                    CacheValue::DonationPlatforms
                )
            }
            CacheValueType::FileHash => {
                // TODO: Replace state call here
                let state = crate::State::get().await?;
                let instances_dir = state.directories.instances_dir();

                async fn hash_file(
                    instances_dir: &Path,
                    key: String,
                ) -> crate::Result<(CachedEntry, bool)> {
                    let path = file_hash_path_from_cache_key(&key).ok_or(
                        ErrorKind::InputError(format!(
                            "invalid file hash cache key {key}"
                        )),
                    )?;

                    let full_path = instances_dir.join(path);

                    let mut file = tokio::fs::File::open(&full_path).await?;
                    let metadata = file.metadata().await?;
                    let size = metadata.len();
                    let modified_at_ns = file_modified_at_ns(&metadata)?;

                    let mut hasher = sha1_smol::Sha1::new();

                    let mut buffer = vec![0u8; 262144]; // 256KiB
                    loop {
                        use tokio::io::AsyncReadExt;
                        let bytes_read = file.read(&mut buffer).await?;
                        if bytes_read == 0 {
                            break;
                        }
                        hasher.update(&buffer[..bytes_read]);
                    }

                    let hash = hasher.digest().to_string();

                    Ok((
                        CacheValue::FileHash(CachedFileHash {
                            path: path.to_string(),
                            size,
                            modified_at_ns,
                            hash,
                            project_type: ProjectType::get_from_parent_folder(
                                &full_path,
                            ),
                            project_id: None,
                            version_id: None,
                        })
                        .get_entry(),
                        true,
                    ))
                }

                use futures::stream::StreamExt;
                let results: Vec<_> = futures::stream::iter(keys)
                    .map(|x| hash_file(&instances_dir, x.to_string()))
                    .buffer_unordered(64) // hash 64 files at once
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .filter_map(|x| x.ok())
                    .collect();

                results
            }
            CacheValueType::FileUpdate => {
                let mut vals = Vec::new();

                // TODO: switch to update individual once back-end route exists
                let mut filtered_keys: Vec<(
                    (String, String, String),
                    Vec<String>,
                )> = Vec::new();
                keys.iter().for_each(|x| {
                    let string = x.key().to_string();
                    let key = string.splitn(4, '-').collect::<Vec<_>>();

                    let parsed_key = if key.len() == 4
                        && matches!(
                            key[2],
                            "release" | "beta" | "alpha" | "all"
                        ) {
                        Some((key[0], key[1], key[2], key[3]))
                    } else {
                        let key = string.splitn(3, '-').collect::<Vec<_>>();
                        if key.len() == 3 {
                            Some((
                                key[0],
                                key[1],
                                ReleaseChannel::Alpha.key(),
                                key[2],
                            ))
                        } else {
                            None
                        }
                    };

                    if let Some((
                        hash,
                        loaders_key,
                        channel_policy_key,
                        game_version,
                    )) = parsed_key
                    {
                        if let Some(values) =
                            filtered_keys.iter_mut().find(|x| {
                                x.0.0 == loaders_key
                                    && x.0.1 == channel_policy_key
                                    && x.0.2 == game_version
                            })
                        {
                            values.1.push(hash.to_string());
                        } else {
                            filtered_keys.push((
                                (
                                    loaders_key.to_string(),
                                    channel_policy_key.to_string(),
                                    game_version.to_string(),
                                ),
                                vec![hash.to_string()],
                            ))
                        }
                    } else {
                        vals.push((
                            CacheValueType::FileUpdate.get_empty_entry(string),
                            true,
                        ))
                    }
                });

                let variations =
                    futures::future::try_join_all(filtered_keys.iter().map(
                        |((loaders_key, channel_policy_key, game_version), hashes)| async move {
                            let channel_policy =
                                ReleaseChannel::from_key(channel_policy_key);
                            let mut remaining_hashes = hashes.clone();
                            let mut found_versions = HashMap::new();

                            for version_types in
                                channel_policy.version_type_fallbacks()
                            {
                                if remaining_hashes.is_empty() {
                                    break;
                                }

                                let variation = fetch_json::<
                                    HashMap<String, Vec<Version>>,
                                >(
                                    Method::POST,
                                    concat!(
                                        env!("MODRINTH_API_URL"),
                                        "version_files/update_many"
                                    ),
                                    None,
                                    Some(serde_json::json!({
                                        "algorithm": "sha1",
                                        "hashes": remaining_hashes.clone(),
                                        "loaders": loaders_key.split('+').filter(|loader| !loader.is_empty()).collect::<Vec<_>>(),
                                        "game_versions": if game_version.is_empty() {
                                            Vec::new()
                                        } else {
                                            vec![game_version.as_str()]
                                        },
                                        "version_types": version_types
                                    })),
                                    Some("/v2/version_files/update_many"),
                                    fetch_semaphore,
                                    pool,
                                )
                                .await?;

                                for (hash, versions) in variation {
                                    found_versions.insert(hash, versions);
                                }

                                remaining_hashes = hashes
                                    .iter()
                                    .filter(|hash| {
                                        !found_versions
                                            .contains_key(hash.as_str())
                                    })
                                    .cloned()
                                    .collect();
                            }

                            Ok::<HashMap<String, Vec<Version>>, crate::Error>(
                                found_versions,
                            )
                        },
                    ))
                    .await?;

                for (index, mut variation) in variations.into_iter().enumerate()
                {
                    let (
                        (loaders_key, channel_policy_key, game_version),
                        hashes,
                    ) = &filtered_keys[index];
                    for hash in hashes {
                        let versions = variation.remove(hash);

                        if let Some(versions) = versions {
                            let mut emitted_update = false;

                            for version in versions {
                                let version_id = version.id.clone();
                                let target_hash = version
                                    .files
                                    .iter()
                                    .find(|file| file.primary)
                                    .or_else(|| version.files.first())
                                    .and_then(|file| file.hashes.get("sha1"))
                                    .map(String::as_str);

                                // Some update responses point at a different version ID for the exact installed file.
                                let same_file =
                                    target_hash == Some(hash.as_str());

                                vals.push((
                                    CacheValue::Version(version).get_entry(),
                                    false,
                                ));

                                if same_file {
                                    continue;
                                }

                                emitted_update = true;
                                vals.push((
                                    CacheValue::FileUpdate(CachedFileUpdate {
                                        hash: hash.clone(),
                                        game_version: game_version.clone(),
                                        loaders: loaders_key
                                            .split('+')
                                            .filter(|loader| !loader.is_empty())
                                            .map(|x| x.to_string())
                                            .collect(),
                                        channel_policy: channel_policy_key
                                            .to_string(),
                                        update_version_id: version_id,
                                    })
                                    .get_entry(),
                                    true,
                                ));
                            }

                            if !emitted_update {
                                vals.push((
                                    CacheValueType::FileUpdate
                                        .get_empty_entry(format!(
                                            "{hash}-{loaders_key}-{channel_policy_key}-{game_version}"
                                        )),
                                    true,
                                ));
                            }
                        } else {
                            vals.push((
                                CacheValueType::FileUpdate.get_empty_entry(
                                    format!(
                                        "{hash}-{loaders_key}-{channel_policy_key}-{game_version}"
                                    ),
                                ),
                                true,
                            ))
                        };
                    }
                }

                vals
            }
            CacheValueType::SearchResults => {
                let fetch_urls = keys
                    .iter()
                    .map(|x| {
                        (
                            x.key().to_string(),
                            format!(
                                "{}search{}",
                                env!("MODRINTH_API_URL"),
                                x.key()
                            ),
                        )
                    })
                    .collect::<Vec<_>>();

                futures::future::try_join_all(fetch_urls.iter().map(
                    |(_, url)| {
                        fetch_json(
                            Method::GET,
                            url,
                            None,
                            None,
                            Some("/v2/search"),
                            fetch_semaphore,
                            pool,
                        )
                    },
                ))
                .await?
                .into_iter()
                .enumerate()
                .map(|(index, result)| {
                    (
                        CacheValue::SearchResults(SearchResults {
                            search: fetch_urls[index].0.to_string(),
                            result,
                        })
                        .get_entry(),
                        true,
                    )
                })
                .collect()
            }
            CacheValueType::ModpackFiles => {
                // ModpackFiles are only stored locally during modpack installation,
                // not fetched from an external API
                vec![]
            }
            CacheValueType::EmbeddedContentMetadata => {
                // Embedded content metadata is populated from local archives.
                vec![]
            }
            CacheValueType::SharedInstanceLibrary => vec![],
            CacheValueType::ProjectVersions => {
                let mut values = vec![];

                for key in keys {
                    let project_id = key.to_string();
                    let url = format!(
                        "{}project/{}/version?include_changelog=false",
                        env!("MODRINTH_API_URL"),
                        project_id
                    );

                    match fetch_json::<Vec<Version>>(
                        Method::GET,
                        &url,
                        None,
                        None,
                        Some("/v2/project/:id/version"),
                        fetch_semaphore,
                        pool,
                    )
                    .await
                    {
                        Ok(versions) => {
                            values.push((
                                CacheValue::ProjectVersions(
                                    CachedProjectVersions {
                                        project_id,
                                        versions,
                                    },
                                )
                                .get_entry(),
                                true,
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }

                values
            }
            CacheValueType::SearchResultsV3 => {
                let fetch_urls = keys
                    .iter()
                    .map(|x| {
                        (
                            x.key().to_string(),
                            format!(
                                "{}search{}",
                                env!("MODRINTH_API_URL_V3"),
                                x.key()
                            ),
                        )
                    })
                    .collect::<Vec<_>>();

                futures::future::try_join_all(fetch_urls.iter().map(
                    |(_, url)| {
                        fetch_json(
                            Method::GET,
                            url,
                            None,
                            None,
                            Some("/v3/search"),
                            fetch_semaphore,
                            pool,
                        )
                    },
                ))
                .await?
                .into_iter()
                .enumerate()
                .map(|(index, result)| {
                    (
                        CacheValue::SearchResultsV3(SearchResultsV3 {
                            search: fetch_urls[index].0.to_string(),
                            result,
                        })
                        .get_entry(),
                        true,
                    )
                })
                .collect()
            }
            CacheValueType::CurseforgeSearchResults => {
                let fetch_urls = keys
                    .iter()
                    .map(|x| {
                        (
                            x.key().to_string(),
                            format!(
                                "{}/mods/search{}",
                                crate::api::curseforge::api::CURSEFORGE_API_URL,
                                x.key()
                            ),
                        )
                    })
                    .collect::<Vec<_>>();

                futures::future::try_join_all(fetch_urls.iter().map(
                    |(_, url)| {
                        crate::api::curseforge::api::cf_fetch_json(
                            Method::GET,
                            url,
                            None,
                            Some("curseforge/mods/search"),
                            fetch_semaphore,
                            pool,
                        )
                    },
                ))
                .await?
                .into_iter()
                .enumerate()
                .map(|(index, result)| {
                    (
                        CacheValue::CurseforgeSearchResults(
                            CachedCFSearchResults {
                                search: fetch_urls[index].0.to_string(),
                                result,
                            },
                        )
                        .get_entry(),
                        true,
                    )
                })
                .collect()
            }
            CacheValueType::CurseforgeProject => {
                let keys = keys
                    .iter()
                    .map(|key| key.key().to_string())
                    .collect::<Vec<_>>();
                let ids = keys
                    .iter()
                    .filter_map(|key| key.parse::<i64>().ok())
                    .collect::<Vec<i64>>();
                let projects = crate::api::curseforge::api::get_mods(
                    &ids,
                    fetch_semaphore,
                    pool,
                )
                .await?;

                keys.into_iter()
                    .map(|key| {
                        match projects
                            .iter()
                            .find(|project| project.id.to_string() == key)
                        {
                            Some(project) => (
                                CacheValue::CurseforgeProject(
                                    SourceProject::from_cf(project.clone()),
                                )
                                .get_entry(),
                                true,
                            ),
                            None => (
                                CacheValueType::CurseforgeProject
                                    .get_empty_entry(key),
                                true,
                            ),
                        }
                    })
                    .collect()
            }
            CacheValueType::CurseforgeProjectVersions => {
                let keys = keys
                    .iter()
                    .map(|key| key.key().to_string())
                    .collect::<Vec<_>>();
                let parsed = keys
                    .iter()
                    .map(|key| match key.split_once(':') {
                        Some((id, page)) => {
                            (id.to_string(), page.parse::<u32>().ok())
                        }
                        None => (key.clone(), None),
                    })
                    .collect::<Vec<_>>();
                let base_keys =
                    parsed.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
                // The loader synthesis below needs each project's class id.
                // Reuse the project cache (usually warm from the same page's
                // project fetch) instead of paying an extra batched request.
                let project_types = if base_keys.is_empty() {
                    std::collections::HashMap::new()
                } else {
                    curseforge_project_types_for(
                        &base_keys,
                        pool,
                        fetch_semaphore,
                    )
                    .await
                };

                let requests = parsed
                    .into_iter()
                    .map(|(id, page)| {
                        let project_type = id
                            .parse::<i64>()
                            .ok()
                            .and_then(|id| project_types.get(&id).copied())
                            .unwrap_or(SourceProjectType::Mod);
                        (id, page, project_type)
                    })
                    .collect::<Vec<_>>();

                // A single throttled project must not discard every other
                // project's freshly fetched versions, so failures drop just
                // their own key (readers treat it as a cache miss).
                futures::future::join_all(requests.into_iter().map(
                    |(id, page, project_type)| async move {
                        let Ok(id_num) = id.parse::<i64>() else {
                            return None;
                        };
                        let result =
                            if let Some(page) = page {
                                crate::api::curseforge::api::get_mod_files_page(
                                    id_num,
                                    None,
                                    None,
                                    page * crate::api::curseforge::api::CF_MAX_PAGE_SIZE,
                                    fetch_semaphore,
                                    pool,
                                )
                                .await
                                .map(|page| (page.files, page.total_count))
                            } else {
                                crate::api::curseforge::api::get_mod_files(
                                    id_num,
                                    None,
                                    None,
                                    fetch_semaphore,
                                    pool,
                                )
                                .await
                                .map(|files| {
                                    let count = files.len() as u32;
                                    (files, count)
                                })
                            };
                        match result {
                            Ok((files, total_count)) => {
                                let mut versions: Vec<SourceVersion> = files
                                    .into_iter()
                                    .map(|file| {
                                        SourceVersion::from_cf(
                                            file,
                                            None,
                                            project_type,
                                        )
                                    })
                                    .collect();
                                versions.sort_by(|a, b| {
                                    parse_cf_date(&b.date_published)
                                        .cmp(&parse_cf_date(&a.date_published))
                                });
                                Some((
                                    CacheValue::CurseforgeProjectVersions(
                                        CachedCFProjectVersions {
                                            project_id: id,
                                            versions,
                                            total_count,
                                        },
                                    )
                                    .get_entry(),
                                    true,
                                ))
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "Unable to fetch CurseForge versions for \
                                     project {id_num}: {err}"
                                );
                                None
                            }
                        }
                    },
                ))
                .await
                .into_iter()
                .flatten()
                .collect()
            }
            CacheValueType::CurseforgeProjectLatest => {
                let keys = keys
                    .iter()
                    .map(|key| key.key().to_string())
                    .collect::<Vec<_>>();
                let ids = keys
                    .iter()
                    .filter_map(|key| key.parse::<i64>().ok())
                    .collect::<Vec<i64>>();

                let projects = crate::api::curseforge::api::get_mods(
                    &ids,
                    fetch_semaphore,
                    pool,
                )
                .await?;

                // Index entries may reference files that are no longer
                // among `latest_files` (per-release-type entries go
                // stale), so resolve the missing ids in one batched call
                // to compare real file dates during update checks.
                let mut unresolved: Vec<i64> = Vec::new();
                for project in &projects {
                    for index in &project.latest_files_indexes {
                        if !project
                            .latest_files
                            .iter()
                            .any(|file| file.id == index.file_id)
                        {
                            unresolved.push(index.file_id);
                        }
                    }
                }
                unresolved.sort_unstable();
                unresolved.dedup();

                let mut resolved = std::collections::HashMap::new();
                for chunk in unresolved.chunks(100) {
                    match crate::api::curseforge::api::get_files(
                        chunk,
                        fetch_semaphore,
                        pool,
                    )
                    .await
                    {
                        Ok(files) => {
                            for file in files {
                                resolved.insert(file.id, file);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                "Unable to resolve CurseForge latest files for one batch: {error}"
                            );
                        }
                    }
                }

                keys.into_iter()
                    .map(|key| {
                        match projects
                            .iter()
                            .find(|project| project.id.to_string() == key)
                        {
                            Some(project) => {
                                let mut files: Vec<CFFile> =
                                    project.latest_files.clone();
                                for (id, file) in &resolved {
                                    if !files.iter().any(|f| f.id == *id) {
                                        files.push(file.clone());
                                    }
                                }
                                (
                                    CacheValue::CurseforgeProjectLatest(
                                        CachedCFProjectLatest {
                                            project_id: key,
                                            files,
                                            latest_files_indexes: project
                                                .latest_files_indexes
                                                .clone(),
                                        },
                                    )
                                    .get_entry(),
                                    true,
                                )
                            }
                            None => (
                                CacheValueType::CurseforgeProjectLatest
                                    .get_empty_entry(key),
                                true,
                            ),
                        }
                    })
                    .collect()
            }
            CacheValueType::CurseforgeCategories => {
                let categories = crate::api::curseforge::api::get_categories(
                    None,
                    fetch_semaphore,
                    pool,
                )
                .await?;

                vec![(
                    CacheValue::CurseforgeCategories(categories).get_entry(),
                    true,
                )]
            }
            CacheValueType::CurseforgeFile => {
                let file_ids = keys
                    .iter()
                    .map(|key| {
                        key.key()
                            .to_string()
                            .parse::<i64>()
                            .map_err(|err| {
                                crate::ErrorKind::InputError(format!(
                                    "Invalid CurseForge file id {}: {err}",
                                    key.key()
                                ))
                            })
                            .map_err(crate::Error::from)
                    })
                    .collect::<crate::Result<Vec<_>>>()?;

                let mut files = Vec::new();
                for chunk in file_ids.chunks(100) {
                    files.extend(
                        crate::api::curseforge::api::get_files(
                            chunk,
                            fetch_semaphore,
                            pool,
                        )
                        .await?,
                    );
                }

                files
                    .into_iter()
                    .map(|file| {
                        Ok((
                            CacheValue::CurseforgeFile(
                                SourceVersionFile::from_cf(&file),
                            )
                            .get_entry(),
                            true,
                        ))
                    })
                    .collect::<crate::Result<Vec<_>>>()?
            }
            CacheValueType::CurseforgeFileChangelog => {
                let keys = keys
                    .iter()
                    .map(|key| key.key().to_string())
                    .collect::<Vec<_>>();

                futures::future::try_join_all(keys.into_iter().map(
                    |key| async move {
                        let mut parts = key.split('-');
                        let mod_id =
                            parts.next().and_then(|id| id.parse::<i64>().ok());
                        let file_id =
                            parts.next().and_then(|id| id.parse::<i64>().ok());
                        let (Some(mod_id), Some(file_id)) = (mod_id, file_id)
                        else {
                            return Ok(None);
                        };
                        let changelog = match crate::api::curseforge::api::get_file_changelog(
                            mod_id,
                            file_id,
                            fetch_semaphore,
                            pool,
                        )
                        .await
                        {
                            Ok(changelog) => changelog,
                            Err(err) => {
                                tracing::warn!(
                                    "Unable to fetch CurseForge changelog for \
                                     {mod_id}/{file_id}: {err}"
                                );
                                return Ok(None);
                            }
                        };
                        Ok::<_, crate::Error>(Some((
                            CacheValue::CurseforgeFileChangelog(
                                CachedCFChangelog {
                                    mod_id,
                                    file_id,
                                    changelog,
                                },
                            )
                            .get_entry(),
                            true,
                        )))
                    },
                ))
                .await?
                .into_iter()
                .flatten()
                .collect()
            }
            CacheValueType::CurseforgeDescription => {
                let keys = keys
                    .iter()
                    .map(|key| key.key().to_string())
                    .collect::<Vec<_>>();

                futures::future::try_join_all(keys.into_iter().map(
                    |key| async move {
                        let Some(mod_id) = key.parse::<i64>().ok() else {
                            return Ok(None);
                        };
                        let description = match crate::api::curseforge::api::get_mod_description(
                            mod_id,
                            fetch_semaphore,
                            pool,
                        )
                        .await
                        {
                            Ok(description) => description,
                            Err(err) => {
                                tracing::warn!(
                                    "Unable to fetch CurseForge description \
                                     for {mod_id}: {err}"
                                );
                                return Ok(None);
                            }
                        };
                        Ok::<_, crate::Error>(Some((
                            CacheValue::CurseforgeDescription(
                                CachedCFDescription {
                                    mod_id,
                                    description,
                                },
                            )
                            .get_entry(),
                            true,
                        )))
                    },
                ))
                .await?
                .into_iter()
                .flatten()
                .collect()
            }
            CacheValueType::CurseforgeFingerprints => {
                let keys = keys
                    .iter()
                    .map(|key| key.key().to_string())
                    .collect::<Vec<_>>();

                let values = futures::future::try_join_all(keys.iter().map(
                    |key| async move {
                        let fingerprints = key
                            .split(',')
                            .filter_map(|fingerprint| {
                                fingerprint.parse::<i64>().ok()
                            })
                            .collect::<Vec<i64>>();
                        let data =
                            crate::api::curseforge::api::get_fingerprints(
                                &fingerprints,
                                fetch_semaphore,
                                pool,
                            )
                            .await?
                            .data;

                        Ok::<_, crate::Error>(
                            CacheValue::CurseforgeFingerprints(
                                CachedCFFingerprints {
                                    fingerprints_key: key.clone(),
                                    data,
                                },
                            )
                            .get_entry(),
                        )
                    },
                ))
                .await?;

                values.into_iter().map(|value| (value, true)).collect()
            }
        })
    }

    fn deserialize_cache_value(
        type_: CacheValueType,
        data: serde_json::Value,
        id: &str,
    ) -> crate::Result<CacheValue> {
        fn parse<T: DeserializeOwned>(
            data: serde_json::Value,
            id: &str,
            label: &str,
        ) -> crate::Result<T> {
            T::deserialize(&data).with_context(|| {
                format!(
                    "failed to deserialize cache {label} for id {id}\n\ndata:\n{}",
                    serde_json::to_string_pretty(&data).unwrap(),
                )
            })
        }

        let value = match type_ {
            CacheValueType::Project => {
                CacheValue::Project(parse(data, id, "project")?)
            }
            CacheValueType::ProjectV3 => {
                CacheValue::ProjectV3(parse(data, id, "project_v3")?)
            }
            CacheValueType::Version => {
                CacheValue::Version(parse(data, id, "version")?)
            }
            CacheValueType::VersionV3 => {
                CacheValue::VersionV3(parse(data, id, "version_v3")?)
            }
            CacheValueType::User => CacheValue::User(parse(data, id, "user")?),
            CacheValueType::Team => CacheValue::Team(parse(data, id, "team")?),
            CacheValueType::Organization => {
                CacheValue::Organization(parse(data, id, "organization")?)
            }
            CacheValueType::File => CacheValue::File(parse(data, id, "file")?),
            CacheValueType::LoaderManifest => {
                CacheValue::LoaderManifest(parse(data, id, "loader_manifest")?)
            }
            CacheValueType::MinecraftManifest => CacheValue::MinecraftManifest(
                parse(data, id, "minecraft_manifest")?,
            ),
            CacheValueType::Categories => {
                CacheValue::Categories(parse(data, id, "categories")?)
            }
            CacheValueType::ReportTypes => {
                CacheValue::ReportTypes(parse(data, id, "report_types")?)
            }
            CacheValueType::Loaders => {
                CacheValue::Loaders(parse(data, id, "loaders")?)
            }
            CacheValueType::GameVersions => {
                CacheValue::GameVersions(parse(data, id, "game_versions")?)
            }
            CacheValueType::DonationPlatforms => CacheValue::DonationPlatforms(
                parse(data, id, "donation_platforms")?,
            ),
            CacheValueType::FileHash => {
                CacheValue::FileHash(parse(data, id, "file_hash")?)
            }
            CacheValueType::FileUpdate => {
                CacheValue::FileUpdate(parse(data, id, "file_update")?)
            }
            CacheValueType::SearchResults => {
                CacheValue::SearchResults(parse(data, id, "search_results")?)
            }
            CacheValueType::SearchResultsV3 => CacheValue::SearchResultsV3(
                parse(data, id, "search_results_v3")?,
            ),
            CacheValueType::ModpackFiles => {
                CacheValue::ModpackFiles(parse(data, id, "modpack_files")?)
            }
            CacheValueType::EmbeddedContentMetadata => {
                CacheValue::EmbeddedContentMetadata(parse(
                    data,
                    id,
                    "embedded_content_metadata",
                )?)
            }
            CacheValueType::ProjectVersions => CacheValue::ProjectVersions(
                parse(data, id, "project_versions")?,
            ),
            CacheValueType::CurseforgeSearchResults => {
                CacheValue::CurseforgeSearchResults(parse(
                    data,
                    id,
                    "cf_search_results",
                )?)
            }
            CacheValueType::CurseforgeProject => {
                CacheValue::CurseforgeProject(parse(data, id, "cf_project_v3")?)
            }
            CacheValueType::CurseforgeProjectVersions => {
                CacheValue::CurseforgeProjectVersions(parse(
                    data,
                    id,
                    "cf_project_versions_v3",
                )?)
            }
            CacheValueType::CurseforgeProjectLatest => {
                CacheValue::CurseforgeProjectLatest(parse(
                    data,
                    id,
                    "cf_project_latest_v1",
                )?)
            }
            CacheValueType::CurseforgeCategories => {
                CacheValue::CurseforgeCategories(parse(
                    data,
                    id,
                    "cf_categories",
                )?)
            }
            CacheValueType::CurseforgeFile => {
                CacheValue::CurseforgeFile(parse(data, id, "cf_file_v2")?)
            }
            CacheValueType::CurseforgeFileChangelog => {
                CacheValue::CurseforgeFileChangelog(parse(
                    data,
                    id,
                    "cf_file_changelog_v1",
                )?)
            }
            CacheValueType::CurseforgeDescription => {
                CacheValue::CurseforgeDescription(parse(
                    data,
                    id,
                    "cf_description_v1",
                )?)
            }
            CacheValueType::CurseforgeFingerprints => {
                CacheValue::CurseforgeFingerprints(parse(
                    data,
                    id,
                    "cf_fingerprints",
                )?)
            }
            CacheValueType::SharedInstanceLibrary => {
                CacheValue::SharedInstanceLibrary(parse(
                    data,
                    id,
                    "shared_instance_library",
                )?)
            }
        };

        Ok(value)
    }

    pub(crate) async fn upsert_many<'a>(
        items: impl IntoIterator<Item = &'a Self>,
        exec: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    ) -> crate::Result<()> {
        let items = items
            .into_iter()
            .map(|item| {
                let data = item
                    .data
                    .as_ref()
                    .map(|value| value.to_json_value())
                    .transpose()?;

                Ok(serde_json::json!({
                    "id": item.id,
                    "data_type": item.type_.as_str(),
                    "alias": item.alias,
                    "data": data,
                    "expires": item.expires,
                }))
            })
            .collect::<crate::Result<Vec<_>>>()?;
        let items = serde_json::to_string(&items)?;

        sqlx::query!(
            "
            INSERT OR REPLACE INTO cache (id, data_type, alias, data, expires)
                SELECT
                    json_extract(value, '$.id') AS id,
                    json_extract(value, '$.data_type') AS data_type,
                    json_extract(value, '$.alias') AS alias,
                    json_extract(value, '$.data') AS data,
                    json_extract(value, '$.expires') AS expires
                FROM
                    json_each($1)
            ",
            items,
        )
        .execute(exec)
        .await?;

        Ok(())
    }

    pub async fn purge_cache_types(
        cache_types: &[CacheValueType],
        exec: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    ) -> crate::Result<()> {
        let cache_types = serde_json::to_string(&cache_types)?;

        sqlx::query!(
            "
            DELETE FROM cache
            WHERE data_type IN (SELECT value FROM json_each($1))
            ",
            cache_types,
        )
        .execute(exec)
        .await?;

        Ok(())
    }

    /// Deletes per-item API entries that expired more than [`EXPIRED_CACHE_RETENTION_SECS`] ago.
    ///
    /// Recently expired entries stay so they can still be served offline or while revalidating.
    ///
    /// Only types keyed per item are purged, since they grow without bound as projects are
    /// browsed. Singleton types (manifests, categories, loaders, game versions, report types,
    /// donation platforms) hold a fixed handful of rows, so purging them frees nothing and
    /// drops their offline fallback. `ModpackFiles` and `EmbeddedContentMetadata` are
    /// effectively permanent by design and are left alone.
    pub(crate) async fn purge_long_expired(
        exec: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    ) -> crate::Result<u64> {
        let cache_types = serde_json::to_string(
            &[
                CacheValueType::Project,
                CacheValueType::ProjectV3,
                CacheValueType::Version,
                CacheValueType::VersionV3,
                CacheValueType::User,
                CacheValueType::Team,
                CacheValueType::Organization,
                CacheValueType::File,
                CacheValueType::FileHash,
                CacheValueType::FileUpdate,
                CacheValueType::SearchResults,
                CacheValueType::SearchResultsV3,
                CacheValueType::ProjectVersions,
                CacheValueType::CurseforgeSearchResults,
                CacheValueType::CurseforgeProject,
                CacheValueType::CurseforgeProjectVersions,
                CacheValueType::CurseforgeProjectLatest,
                CacheValueType::CurseforgeFile,
                CacheValueType::CurseforgeFileChangelog,
                CacheValueType::CurseforgeDescription,
                CacheValueType::CurseforgeFingerprints,
            ]
            .map(|cache_type| cache_type.as_str()),
        )?;
        let cutoff = Utc::now().timestamp() - EXPIRED_CACHE_RETENTION_SECS;

        let result = sqlx::query!(
            "
            DELETE FROM cache
            WHERE expires < $1
                AND (
                    data_type IN (SELECT value FROM json_each($2))
                    OR data_type = 'local_fingerprint'
                )
            ",
            cutoff,
            cache_types,
        )
        .execute(exec)
        .await?;

        Ok(result.rows_affected())
    }

    /// Store modpack file hashes in cache
    pub async fn cache_modpack_files(
        version_id: &str,
        file_hashes: Vec<String>,
        project_ids: Vec<String>,
        paths: Vec<String>,
        pool: &SqlitePool,
    ) -> crate::Result<()> {
        let data = CachedModpackFiles {
            version_id: version_id.to_string(),
            file_hashes,
            project_ids,
            paths,
        };

        let entry = CachedEntry {
            id: version_id.to_string(),
            alias: None,
            expires: Utc::now().timestamp()
                + CacheValueType::ModpackFiles.expiry(),
            type_: CacheValueType::ModpackFiles,
            data: Some(CacheValue::ModpackFiles(data)),
        };

        Self::upsert_many(&[entry], pool).await
    }

    /// Get modpack file hashes from cache
    pub async fn get_modpack_files(
        version_id: &str,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Option<CachedModpackFiles>> {
        let entry = Self::get(
            CacheValueType::ModpackFiles,
            version_id,
            None,
            pool,
            fetch_semaphore,
        )
        .await?;

        if let Some(CachedEntry {
            data: Some(CacheValue::ModpackFiles(files)),
            ..
        }) = entry
        {
            return Ok(Some(files));
        }

        Ok(None)
    }

    pub async fn cache_shared_instance_library(
        user_id: &str,
        instances: Vec<CachedSharedInstanceSummary>,
        pool: &SqlitePool,
    ) -> crate::Result<()> {
        let entry = CachedEntry {
            id: user_id.to_string(),
            alias: None,
            expires: Utc::now().timestamp()
                + CacheValueType::SharedInstanceLibrary.expiry(),
            type_: CacheValueType::SharedInstanceLibrary,
            data: Some(CacheValue::SharedInstanceLibrary(
                CachedSharedInstanceLibrary {
                    user_id: user_id.to_string(),
                    instances,
                },
            )),
        };

        Self::upsert_many(&[entry], pool).await
    }

    pub async fn get_shared_instance_library(
        user_id: &str,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Vec<CachedSharedInstanceSummary>> {
        let entry = Self::get(
            CacheValueType::SharedInstanceLibrary,
            user_id,
            None,
            pool,
            fetch_semaphore,
        )
        .await?;

        if let Some(CachedEntry {
            data: Some(CacheValue::SharedInstanceLibrary(library)),
            ..
        }) = entry
        {
            return Ok(library.instances);
        }

        Ok(Vec::new())
    }

    /// Get versions for a project (without changelogs for fast loading)
    #[tracing::instrument(skip(pool, fetch_semaphore))]
    pub async fn get_project_versions(
        project_id: &str,
        cache_behaviour: Option<CacheBehaviour>,
        pool: &SqlitePool,
        fetch_semaphore: &FetchSemaphore,
    ) -> crate::Result<Option<Vec<Version>>> {
        let entry = Self::get(
            CacheValueType::ProjectVersions,
            project_id,
            cache_behaviour,
            pool,
            fetch_semaphore,
        )
        .await?;

        if let Some(CachedEntry {
            data: Some(CacheValue::ProjectVersions(pv)),
            ..
        }) = entry
        {
            return Ok(Some(pv.versions));
        }

        Ok(None)
    }
}

pub async fn cache_file_hash_metadata(
    instance_id: &str,
    path: &str,
    size: u64,
    modified_at_ns: u64,
    hash: String,
    project_type: Option<ProjectType>,
    known_modrinth_file: Option<KnownModrinthFile<'_>>,
    exec: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
) -> crate::Result<()> {
    let (project_id, version_id) =
        known_modrinth_file.map_or((None, None), |metadata| {
            (
                Some(metadata.project_id.to_string()),
                Some(metadata.version_id.to_string()),
            )
        });

    // Streamed extraction already computed these values, so avoid buffering the file just to cache them.
    CachedEntry::upsert_many(
        &[CacheValue::FileHash(CachedFileHash {
            path: format!("{instance_id}/{path}"),
            size,
            modified_at_ns,
            hash,
            project_type,
            project_id,
            version_id,
        })
        .get_entry()],
        exec,
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod fingerprint_cache_tests {
    use super::fingerprint_cache_key;

    #[test]
    fn fingerprint_cache_key_is_stable_and_distinct() {
        assert_eq!(
            fingerprint_cache_key(&[3, 1, 2]),
            fingerprint_cache_key(&[1, 2, 3])
        );
        assert_ne!(
            fingerprint_cache_key(&[1, 2]),
            fingerprint_cache_key(&[1, 3])
        );
    }
}

#[cfg(test)]
mod curseforge_version_page_tests {
    use super::cf_version_page_key;

    #[test]
    fn version_page_key_is_page_specific() {
        assert_ne!(
            cf_version_page_key("238222", 0),
            cf_version_page_key("238222", 1)
        );
    }
}
