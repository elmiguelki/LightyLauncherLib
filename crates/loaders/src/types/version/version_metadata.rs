use std::collections::HashMap;
use lighty_core::system::{Architecture, OperatingSystem, ARCHITECTURE, OS};
use serde::{Deserialize, Serialize};


/// Universal pivot type shared by every loader (Vanilla, Fabric, Forge, ...).
#[derive(Clone, Debug)]
pub enum VersionMetaData {
    JavaVersion(JavaVersion),
    MainClass(MainClass),
    Libraries(Vec<Library>),
    Mods(Vec<Mods>),
    Natives(Vec<Native>),
    AssetsIndex(AssetIndex),
    Assets(AssetsFile),
    Client(Client),
    Arguments(Arguments),
    Version(Version),
}

/// Full set of metadata required to install and launch a Minecraft version.
#[derive(Debug, Clone)]
pub struct Version {
    pub main_class: MainClass,
    pub java_version: JavaVersion,
    pub arguments: Arguments,
    pub libraries: Vec<Library>,
    pub mods: Option<Vec<Mods>>,
    pub natives: Option<Vec<Native>>,
    pub client: Option<Client>,
    pub assets_index: Option<AssetIndex>,
    pub assets: Option<AssetsFile>,
}

impl Version {
    /// Whether the game must run with an x64 Java under Rosetta 2 on Apple silicon: a JVM only loads libraries of its
    /// own architecture, and up to 1.18.2 Mojang ships no arm64 natives for macOS.
    pub fn needs_x64_java(&self) -> bool {
        OS == OperatingSystem::OSX && ARCHITECTURE == Architecture::AARCH64 && !self.has_arm64_natives()
    }

    fn has_arm64_natives(&self) -> bool {
        self.natives.iter().flatten().any(|native| {
            native.name.ends_with("-arm64") || native.path.as_deref().is_some_and(|path| path.ends_with("-arm64.jar"))
        })
    }

    /// Whether the game draws with LWJGL 3 (Minecraft 1.13 onwards). On macOS it needs the main thread
    /// (`-XstartOnFirstThread`), while LWJGL 2 needs AWT to have it.
    pub fn uses_lwjgl3(&self) -> bool {
        self.libraries.iter().any(|library| library.name.starts_with("org.lwjgl:"))
    }
}

/// Game main class name (e.g. `net.minecraft.client.main.Main`).
#[derive(Debug, Clone)]
pub struct MainClass {
    pub main_class: String,
}

/// Required Java major version (e.g. `8`, `17`, `21`).
#[derive(Debug, Clone)]
pub struct JavaVersion {
    pub major_version: u8,
}

/// Game and JVM argument lists, post-placeholder substitution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Arguments {
    pub game: Vec<String>,
    pub jvm: Option<Vec<String>>,
}

/// Runtime classpath library entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    pub name: String,
    pub url: Option<String>,
    pub path: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

/// Mod JAR entry (used by `LightyUpdater` instances).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mods {
    pub name: String,
    pub url: Option<String>,
    pub path: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

/// Native library entry (per-OS shared object inside a Maven JAR).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Native {
    pub name: String,
    pub url: Option<String>,
    pub path: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

/// Game client JAR entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    pub name: String,
    pub url: Option<String>,
    pub path: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

/// Asset-index descriptor (used to fetch the actual asset list).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetIndex {
    pub id: String,
    pub url: String,
    pub sha1: String,
    pub size: u64,
    pub total_size: Option<u64>,
}

/// Materialized asset listing, keyed by virtual path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetsFile {
    pub objects: HashMap<String, Asset>,
}

/// Single asset entry. `path` overrides the content-addressed default location.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    pub hash: String,
    pub size: u64,
    pub url: Option<String>,
    pub path: Option<String>,
}
