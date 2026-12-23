use async_trait::async_trait;
use std::collections::HashMap;
use once_cell::sync::Lazy;
use lighty_core::{mkdir, verify_file_sha1};
use lighty_core::system::{ARCHITECTURE, OperatingSystem, OS};
use lighty_core::QueryError;
use crate::utils::manifest::ManifestRepository;
use crate::utils::query::Query;
use super::vanilla_metadata::{Library as RawLibrary, PistonMetaManifest, VanillaAssetFile,VanillaMetaData,Rule};
use crate::types::version_metadata::
{VersionMetaData,JavaVersion, Library, MainClass,Native,Client,AssetIndex,Asset, Arguments,
 Version, AssetsFile
};
use crate::types::VersionInfo;
use lighty_core::hosts::{HTTP_CLIENT as CLIENT, build_fallback_urls};
use lighty_core::hosts::prism_meta_url;
use serde::de::DeserializeOwned;

pub type Result<T> = std::result::Result<T, QueryError>;

const CLIENT_NAME: &str = "client";

/// Mojang's top-level version manifest (lists every released MC version).
const PISTON_META_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
/// Base URL for the asset CDN — assets live at `{prefix2}/{hash}`.
const MINECRAFT_RESOURCES: &str = "https://resources.download.minecraft.net";

/// Shared cached repository for Mojang's vanilla manifests.
pub static VANILLA: Lazy<ManifestRepository<VanillaQuery>> = Lazy::new(|| ManifestRepository::new());

/// Sub-queries supported by the Vanilla loader.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VanillaQuery {
    JavaVersion,
    MainClass,
    Libraries,
    Natives,
    AssetsIndex,
    Assets,
    Client,
    Arguments,
    VanillaBuilder,
}

#[async_trait]
impl Query for VanillaQuery {
    type Query = VanillaQuery;
    type Data = VersionMetaData;
    type Raw = VanillaMetaData;

    fn name() -> &'static str {
        "vanilla"
    }

    async fn fetch_full_data<V: VersionInfo>(version: &V) -> Result<VanillaMetaData> {
        let prism_url = prism_meta_url("net.minecraft", version.minecraft_version());
        lighty_core::trace_info!(url = %prism_url, loader = "vanilla", "Trying PrismLauncher metadata first");

        if let Ok(vanilla_metadata) = fetch_json_with_fallback(&prism_url).await {
            lighty_core::trace_info!(loader = "vanilla", "Loaded vanilla metadata from PrismLauncher");
            return Ok(vanilla_metadata);
        }

        lighty_core::trace_info!("Fetching manifest from {}", PISTON_META_MANIFEST_URL);

        let manifest: PistonMetaManifest = fetch_json_with_fallback(PISTON_META_MANIFEST_URL).await?;

        let version_info = manifest
            .versions
            .iter()
            .find(|v| v.id == version.minecraft_version())
            .ok_or_else(|| QueryError::VersionNotFound {
                version: version.minecraft_version().to_string()
            })?;

        let vanilla_metadata: VanillaMetaData = fetch_json_with_fallback(&version_info.url).await?;

        Ok(vanilla_metadata)
    }

    async fn extract<V: VersionInfo>(version: &V, query: &Self::Query, full_data: &Self::Raw) -> Result<Self::Data> {
        let result = match query {
            VanillaQuery::JavaVersion => VersionMetaData::JavaVersion(extract_java_version(full_data)),
            VanillaQuery::MainClass => VersionMetaData::MainClass(extract_main_class(full_data)),
            VanillaQuery::Libraries => VersionMetaData::Libraries(extract_libraries(full_data)),
            VanillaQuery::Natives => VersionMetaData::Natives(extract_natives(full_data)?),
            VanillaQuery::AssetsIndex => VersionMetaData::AssetsIndex(extract_assets_index(full_data)),
            VanillaQuery::Assets => VersionMetaData::Assets(extract_assets(version,full_data).await?),
            VanillaQuery::Client => VersionMetaData::Client(extract_client(version, full_data)?),
            VanillaQuery::Arguments => VersionMetaData::Arguments(extract_arguments(full_data)),
            VanillaQuery::VanillaBuilder => VersionMetaData::Version(Self::version_builder(version, full_data).await?),
        };

        Ok(result)
    }

    async fn version_builder<V: VersionInfo>(version: &V, full_data: &VanillaMetaData) -> Result<Version> {
        Ok(Version {
            main_class: extract_main_class(full_data),
            java_version: extract_java_version(full_data),
            arguments: extract_arguments(full_data),
            libraries: extract_libraries(full_data),
            mods: None,
            natives: Some(extract_natives(full_data)?),
            client: extract_client(version, full_data).ok(),
            assets_index: Some(extract_assets_index(full_data)),
            assets: Some(extract_assets(version, full_data).await?),
        })
    }
}

fn extract_libraries(full_data: &VanillaMetaData) -> Vec<Library> {
    // Until 1.18.2 Mojang lists two LWJGL versions, one of them only for macOS. Both jars on the classpath
    // would run the classes of one with the natives of the other.
    let macos_rules = (OS == OperatingSystem::OSX).then_some("osx");
    libraries_for(full_data, macos_rules)
}

/// The classpath libraries, without the ones whose `rules` exclude `rules_os`, when given.
fn libraries_for(full_data: &VanillaMetaData, rules_os: Option<&str>) -> Vec<Library> {
    let allowed = |lib: &RawLibrary| match (rules_os, &lib.rules) {
        (Some(os), Some(rules)) => should_apply_rules(rules, os),
        _ => true,
    };

    full_data.libraries
        .iter()
        .filter(|lib| !lib.name.contains(":natives-") && lib.downloads.classifiers.is_none())
        .filter(|lib| allowed(lib))
        .filter_map(|lib| {
            lib.downloads.artifact.as_ref().map(|a| Library {
                name: lib.name.clone(),
                url: Some(a.url.clone()),
                path: Some(a.path.clone()),
                sha1: Some(a.sha1.clone()),
                size: Some(a.size),
            })
        })
        .collect()
}

fn extract_natives(full_data: &VanillaMetaData) -> Result<Vec<Native>> {
    let os_name = OS.get_vanilla_os()
        .map_err(|_| QueryError::Conversion {
            message: format!("Unsupported operating system. Only Windows, Linux, and macOS are supported for native extraction. Detected OS: {:?}", std::env::consts::OS)
        })?;

    let arch_suffix = ARCHITECTURE.get_vanilla_arch()
        .map_err(|_| QueryError::Conversion {
            message: format!("Unsupported architecture. Only x86, x64, ARM, and ARM64 are supported. Detected architecture: {:?}", std::env::consts::ARCH)
        })?;

    let arch_bits = ARCHITECTURE.get_arch_bits()
        .map_err(|_| QueryError::Conversion {
            message: format!("Unable to determine architecture bits (32 or 64). Detected architecture: {:?}", std::env::consts::ARCH)
        })?;

    Ok(natives_for(full_data, os_name, arch_suffix, arch_bits))
}

/// Native classifiers (`natives-{os}{arch}`) usable on `os_name`/`arch_suffix`, best first.
///
/// - In MC 1.19+ Mojang renamed the macOS classifier from "osx" to "macos" (LWJGL 3.3+), so both spellings
///   are tried on macOS. `natives-macos-patch` is the x64 build of lwjgl-freetype 3.3.3 (1.20.5 to 1.21.x).
/// - Pre-1.19 Minecraft only ships x64 macOS natives; on Apple Silicon they are the fallback, and the game
///   then runs with an x64 Java under Rosetta 2 (see `Version::needs_x64_java`).
fn native_classifiers(os_name: &str, arch_suffix: &str) -> Vec<String> {
    if os_name != "osx" {
        return vec![format!(":natives-{os_name}{arch_suffix}")];
    }
    let mut classifiers = Vec::new();
    if arch_suffix == "-arm64" {
        classifiers.extend([":natives-osx-arm64".to_string(), ":natives-macos-arm64".to_string()]);
    }
    classifiers.extend([
        ":natives-osx".to_string(),
        ":natives-macos".to_string(),
        ":natives-macos-patch".to_string(),
    ]);
    classifiers
}

fn natives_for(full_data: &VanillaMetaData, os_name: &str, arch_suffix: &str, arch_bits: &str) -> Vec<Native> {
    let classifiers = native_classifiers(os_name, arch_suffix);
    // `(module, rank of its classifier)` of a `group:artifact:version:natives-...` library this OS can use
    let ranked = |lib: &RawLibrary| -> Option<(String, usize)> {
        let rank = classifiers.iter().position(|c| lib.name.ends_with(c.as_str()))?;
        if lib.rules.as_ref().is_some_and(|rules| !should_apply_rules(rules, os_name)) {
            return None;
        }
        Some((lib.name.splitn(3, ':').take(2).collect::<Vec<_>>().join(":"), rank))
    };
    // Every variant of a module is unpacked into the same folder under the same file names, so only its best one stays
    let mut best: HashMap<String, usize> = HashMap::new();
    for (module, rank) in full_data.libraries.iter().filter_map(&ranked) {
        best.entry(module).and_modify(|b| *b = rank.min(*b)).or_insert(rank);
    }

    let legacy_os_names: &[&str] = if os_name == "osx" { &["osx", "macos"] } else { &[os_name] };

    full_data.libraries
        .iter()
        .filter_map(|lib| {
            // New format: `:natives-{os}{arch}` classifier.
            if let Some((module, rank)) = ranked(lib) {
                if best.get(&module) != Some(&rank) {
                    return None;
                }
                return lib.downloads.artifact.as_ref().map(|a| Native {
                    name: lib.name.clone(),
                    url: Some(a.url.clone()),
                    path: Some(a.path.clone()),
                    sha1: Some(a.sha1.clone()),
                    size: Some(a.size),
                });
            }

            // Legacy format: classifiers map.
            if let Some(natives_map) = &lib.natives {
                if let Some(classifiers) = &lib.downloads.classifiers {
                    if let Some(rules) = &lib.rules {
                        if !should_apply_rules(rules, os_name) {
                            return None;
                        }
                    }

                    for os in legacy_os_names {
                        if let Some(classifier_pattern) = natives_map.get(*os) {
                            let classifier_name = classifier_pattern.replace("${arch}", arch_bits);

                            if let Some(artifact) = classifiers.get(&classifier_name) {
                                return Some(Native {
                                    name: lib.name.clone(),
                                    url: Some(artifact.url.clone()),
                                    path: Some(artifact.path.clone()),
                                    sha1: Some(artifact.sha1.clone()),
                                    size: Some(artifact.size),
                                });
                            }
                        }
                    }
                }
            }

            None
        })
        .collect()
}

/// Returns whether the library's `rules` allow using it on the current OS.
pub(crate) fn should_apply_rules(rules: &[Rule], os_name: &str) -> bool {
    let mut allowed = false;

    for rule in rules {
        let matches_os = rule.os
            .as_ref()
            .map_or(true, |os| os.name.as_deref() == Some(os_name));

        if matches_os {
            allowed = rule.action == "allow";
        }
    }

    allowed
}

fn extract_java_version(full_data: &VanillaMetaData) -> JavaVersion {
    full_data.java_version
        .as_ref()
        .map(|v| JavaVersion { major_version: v.major_version as u8 })
        .unwrap_or_else(|| {
            // MC < 1.17 doesn't carry java_version; default to 8.
            JavaVersion { major_version: 8 }
        })
}

pub(crate) fn extract_main_class(full_data: &VanillaMetaData) -> MainClass {
    MainClass {
        main_class: full_data.main_class.clone(),
    }
}

fn extract_assets_index(full_data: &VanillaMetaData) -> AssetIndex {
    AssetIndex {
        id: full_data.asset_index.id.clone(),
        url: full_data.asset_index.url.clone(),
        sha1: full_data.asset_index.sha1.clone(),
        size: full_data.asset_index.size,
        total_size: full_data.asset_index.total_size,
    }
}

async fn extract_assets<V: VersionInfo>(version: &V, full_data: &VanillaMetaData) -> Result<AssetsFile> {
    let asset_index = &full_data.asset_index;

    let indexes_dir = version.assets_dir().join("indexes");
    mkdir!(indexes_dir);

    let index_file_path = indexes_dir.join(format!("{}.json", asset_index.id));

    let needs_download = if index_file_path.exists() {
        match verify_file_sha1(&index_file_path, &asset_index.sha1).await {
            Ok(true) => {
                lighty_core::trace_info!("[Assets] Index {} already cached and valid", asset_index.id);
                false
            }
            _ => {
                lighty_core::trace_warn!("[Assets] Index {} SHA1 mismatch, re-downloading", asset_index.id);
                let _ = tokio::fs::remove_file(&index_file_path).await;
                true
            }
        }
    } else {
        true
    };

    if needs_download {
        lighty_core::trace_info!("[Assets] Downloading index {} from {}", asset_index.id, asset_index.url);

        let response = CLIENT.get(&asset_index.url).send().await?;

        if !response.status().is_success() {
            return Err(QueryError::Conversion {
                message: format!("Failed to download asset index: HTTP {}", response.status())
            });
        }

        let content = response.bytes().await?;


        tokio::fs::write(&index_file_path, &content).await?;


        match verify_file_sha1(&index_file_path, &asset_index.sha1).await {
            Ok(true) => {
                lighty_core::trace_info!("[Assets] Index {} downloaded and verified", asset_index.id);
            }
            _ => {
                let _ = tokio::fs::remove_file(&index_file_path).await;
                return Err(QueryError::Conversion {
                    message: format!("Downloaded asset index failed SHA1 verification")
                });
            }
        }
    }


    let index_content = tokio::fs::read_to_string(&index_file_path).await?;
    let vanilla_assets: VanillaAssetFile = serde_json::from_str(&index_content)?;

    let objects = vanilla_assets.objects
        .into_iter()
        .map(|(k, v)| {
            let url = Some(format!(
                "{}/{}/{}",
                MINECRAFT_RESOURCES,
                &v.hash[0..2],
                v.hash
            ));
            (k, Asset {
                hash: v.hash,
                size: v.size,
                url,
                path: None,
            })
        })
        .collect();

    Ok(AssetsFile { objects })
}

fn extract_client<V: VersionInfo>(version: &V, full_data: &VanillaMetaData) -> Result<Client> {
    full_data.downloads.client
        .as_ref()
        .map(|client| Client {
            name: CLIENT_NAME.into(),
            url: Some(client.url.clone()),
            path: Some(format!("{}.jar", version.name())),
            sha1: Some(client.sha1.clone()),
            size: Some(client.size),
        })
        .ok_or_else(|| QueryError::MissingField {
            field: CLIENT_NAME.into(),
        })
}

pub(crate) fn extract_arguments(full_data: &VanillaMetaData) -> Arguments {
    if let Some(args) = &full_data.arguments {
        Arguments {
            game: args.game
                .iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect(),
            jvm: Some(
                args.jvm
                    .iter()
                    .filter_map(|a| a.as_str().map(String::from))
                    .collect(),
            ),
        }
    } else if let Some(legacy) = &full_data.minecraft_arguments {
        Arguments {
            game: legacy.split_whitespace().map(String::from).collect(),
            jvm: None,
        }
    } else {
        Arguments {
            game: vec![],
            jvm: None,
        }
    }
}

async fn fetch_json_with_fallback<T: DeserializeOwned>(url: &str) -> Result<T> {
    let mut last_error = None;

    for candidate in build_fallback_urls(url) {
        match CLIENT.get(&candidate).send().await {
            Ok(response) => match response.error_for_status() {
                Ok(response) => match response.json::<T>().await {
                    Ok(value) => return Ok(value),
                    Err(e) => {
                        last_error = Some(format!(
                            "JSON parse error for {}: {}",
                            candidate, e
                        ));
                    }
                },
                Err(e) => {
                    last_error = Some(format!("HTTP error for {}: {}", candidate, e));
                }
            },
            Err(e) => {
                last_error = Some(format!("Request error for {}: {}", candidate, e));
            }
        }
    }

    Err(QueryError::Conversion {
        message: last_error.unwrap_or_else(|| format!("Failed to fetch JSON from {}", url)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `libraries` of Mojang's manifests, cut down to what these tests look at.
    fn manifest(libraries: serde_json::Value) -> VanillaMetaData {
        serde_json::from_value(serde_json::json!({
            "id": "test", "mainClass": "Main", "type": "release", "releaseTime": "", "time": "",
            "assetIndex": { "id": "1", "sha1": "", "size": 0, "url": "" }, "assets": "1",
            "downloads": {}, "libraries": libraries
        }))
        .unwrap()
    }

    fn artifact(path: &str) -> serde_json::Value {
        serde_json::json!({ "path": path, "sha1": "", "size": 1, "url": format!("https://example.test/{path}") })
    }

    fn modern(name: &str, os: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "downloads": { "artifact": artifact(&format!("{}.jar", name.replace(':', "/"))) },
            "rules": [{ "action": "allow", "os": { "name": os } }]
        })
    }

    /// 1.21.1
    fn modern_manifest() -> VanillaMetaData {
        manifest(serde_json::json!([
            modern("org.lwjgl:lwjgl-freetype:3.3.3:natives-macos-arm64", "osx"),
            modern("org.lwjgl:lwjgl-freetype:3.3.3:natives-macos-patch", "osx"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-macos", "osx"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-macos-arm64", "osx"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-windows", "windows"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-windows-arm64", "windows"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-windows-x86", "windows"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-linux", "linux"),
        ]))
    }

    /// 1.18.2: LWJGL 3.2.1 for macOS, 3.2.2 for the rest
    fn legacy_manifest() -> VanillaMetaData {
        let natives = |version: &str, rules: serde_json::Value| {
            serde_json::json!({
                "name": format!("org.lwjgl:lwjgl:{version}"),
                "downloads": {
                    "artifact": artifact("lwjgl.jar"),
                    "classifiers": {
                        "natives-macos": artifact(&format!("lwjgl-{version}-natives-macos.jar")),
                        "natives-windows": artifact(&format!("lwjgl-{version}-natives-windows.jar"))
                    }
                },
                "natives": { "osx": "natives-macos", "windows": "natives-windows" },
                "rules": rules
            })
        };
        let plain = |version: &str, rules: serde_json::Value| {
            serde_json::json!({
                "name": format!("org.lwjgl:lwjgl:{version}"),
                "downloads": { "artifact": artifact(&format!("lwjgl-{version}.jar")) },
                "rules": rules
            })
        };
        let only_mac = serde_json::json!([{ "action": "allow", "os": { "name": "osx" } }]);
        let not_mac = serde_json::json!([{ "action": "allow" }, { "action": "disallow", "os": { "name": "osx" } }]);
        manifest(serde_json::json!([
            plain("3.2.1", only_mac.clone()),
            plain("3.2.2", not_mac.clone()),
            natives("3.2.1", only_mac),
            natives("3.2.2", not_mac),
        ]))
    }

    fn names(natives: Vec<Native>) -> Vec<String> {
        natives.into_iter().map(|n| n.path.unwrap().rsplit('/').next().unwrap().to_string()).collect()
    }

    #[test]
    fn apple_silicon_gets_one_architecture_per_module() {
        assert_eq!(names(natives_for(&modern_manifest(), "osx", "-arm64", "64")), ["natives-macos-arm64.jar", "natives-macos-arm64.jar"]);
    }

    #[test]
    fn intel_macs_get_the_patched_freetype_too() {
        assert_eq!(names(natives_for(&modern_manifest(), "osx", "", "64")), ["natives-macos-patch.jar", "natives-macos.jar"]);
    }

    #[test]
    fn a_module_without_arm64_natives_keeps_its_x64_ones() {
        let data = manifest(serde_json::json!([
            modern("org.lwjgl:lwjgl:3.3.3:natives-macos-arm64", "osx"),
            modern("org.lwjgl:lwjgl:3.3.3:natives-macos", "osx"),
            modern("com.example:tool:1:natives-macos", "osx"),
        ]));
        assert_eq!(names(natives_for(&data, "osx", "-arm64", "64")), ["natives-macos-arm64.jar", "natives-macos.jar"]);
    }

    #[test]
    fn windows_and_linux_natives_are_only_their_own() {
        assert_eq!(names(natives_for(&modern_manifest(), "windows", "", "64")), ["natives-windows.jar"]);
        assert_eq!(names(natives_for(&modern_manifest(), "windows", "-arm64", "64")), ["natives-windows-arm64.jar"]);
        assert_eq!(names(natives_for(&modern_manifest(), "linux", "", "64")), ["natives-linux.jar"]);
        assert_eq!(names(natives_for(&legacy_manifest(), "windows", "", "64")), ["lwjgl-3.2.2-natives-windows.jar"]);
    }

    #[test]
    fn versions_before_1_19_fall_back_to_x64_natives_on_apple_silicon() {
        assert_eq!(names(natives_for(&legacy_manifest(), "osx", "-arm64", "64")), ["lwjgl-3.2.1-natives-macos.jar"]);
    }

    #[test]
    fn library_rules_keep_one_lwjgl_on_macos_and_are_not_read_elsewhere() {
        let versions = |rules_os| -> Vec<String> { libraries_for(&legacy_manifest(), rules_os).into_iter().map(|l| l.name).collect() };
        assert_eq!(versions(Some("osx")), ["org.lwjgl:lwjgl:3.2.1"]);
        assert_eq!(versions(None), ["org.lwjgl:lwjgl:3.2.1", "org.lwjgl:lwjgl:3.2.2"]);
    }
}
