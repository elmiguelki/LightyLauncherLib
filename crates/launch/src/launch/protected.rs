// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Launching through an anti-cheat bootstrapper (Easy Anti-Cheat).
//!
//! The bootstrapper takes the same arguments `java` would and starts the Java runtime it protects itself. That
//! runtime only loads native libraries listed in its signed catalog, so the natives the game normally unpacks from
//! the `*-natives-*` jars on the classpath must come from the runtime instead: those jars leave the classpath and
//! LWJGL / JNA are pointed at the runtime's copies (`natives/lwjgl/<module>/<version>`, `natives/jna/<version>`).

use std::path::{Path, PathBuf};

/// A protected launch: which Java to use for everything, what starts the game process, and where the runtime keeps
/// the natives.
#[derive(Debug, Clone)]
pub struct ProtectedLaunch {
    /// Java used for the install processors, the validation and the game itself (`<runtime>/jre/bin/java`).
    pub java_binary: PathBuf,
    /// What starts the game process with the game's arguments (`<runtime>/start_protected_game[.exe]`).
    pub launcher: PathBuf,
    /// The runtime's `natives` folder.
    pub natives_dir: PathBuf,
}

const LIBRARY_PATH: &str = "-Dorg.lwjgl.librarypath=";

/// Rewrites the argv of a protected launch: drops the natives jars from the classpath and adds the library paths of
/// the runtime's copies. Errors when the runtime lacks the natives of a jar the game uses (an outdated runtime).
pub(crate) fn rewrite_arguments(arguments: Vec<String>, launch: &ProtectedLaunch) -> Result<Vec<String>, String> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let os_suffix = if cfg!(windows) { "-natives-windows.jar" } else { "-natives-linux.jar" };

    let cp_index = arguments
        .iter()
        .position(|a| a == "-cp" || a == "-classpath")
        .ok_or_else(|| "no classpath in the launch arguments".to_string())?;
    let classpath = arguments
        .get(cp_index + 1)
        .ok_or_else(|| "classpath flag without a value".to_string())?;

    let mut kept = Vec::new();
    let mut lwjgl_dirs: Vec<PathBuf> = Vec::new();
    let mut jna_dir: Option<PathBuf> = None;
    for entry in classpath.split(separator).filter(|e| !e.is_empty()) {
        let path = Path::new(entry);
        let file = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
        let (artifact, version) = maven_coordinates(path);

        if file.contains("-natives-") {
            // Only this OS's 64-bit natives have a copy; other arches are not loaded anyway
            if file.ends_with(os_suffix) {
                let (artifact, version) = match (artifact, version) {
                    (Some(a), Some(v)) => (a, v),
                    _ => return Err(format!("cannot tell the module of the natives jar {file}")),
                };
                let dir = launch.natives_dir.join("lwjgl").join(&artifact).join(&version);
                if !dir.is_dir() {
                    return Err(format!("the EAC runtime has no natives for {artifact} {version}"));
                }
                if !lwjgl_dirs.contains(&dir) {
                    lwjgl_dirs.push(dir);
                }
            }
            continue;
        }

        if artifact.as_deref() == Some("jna") && file.starts_with("jna-") {
            if let Some(version) = version {
                let dir = launch.natives_dir.join("jna").join(&version);
                if !dir.is_dir() {
                    return Err(format!("the EAC runtime has no native for JNA {version}"));
                }
                jna_dir = Some(dir);
            }
        }
        kept.push(entry.to_string());
    }

    let mut out: Vec<String> = arguments
        .iter()
        .take(cp_index)
        .filter(|a| !a.starts_with(LIBRARY_PATH) && !a.starts_with("-Djna.boot.library.path=")
            && !a.starts_with("-Djna.nounpack=") && !a.starts_with("-Djna.nosys="))
        .cloned()
        .collect();
    if !lwjgl_dirs.is_empty() {
        let joined: Vec<String> = lwjgl_dirs.iter().map(|d| d.display().to_string()).collect();
        out.push(format!("{LIBRARY_PATH}{}", joined.join(&separator.to_string())));
    }
    if let Some(dir) = jna_dir {
        out.push(format!("-Djna.boot.library.path={}", dir.display()));
        out.push("-Djna.nounpack=true".to_string());
        out.push("-Djna.nosys=true".to_string());
    }
    out.push(arguments[cp_index].clone());
    out.push(kept.join(&separator.to_string()));
    out.extend(arguments.iter().skip(cp_index + 2).cloned());
    Ok(out)
}

/// `(artifact, version)` of a jar in a Maven layout: `.../<artifact>/<version>/<file>.jar`.
fn maven_coordinates(path: &Path) -> (Option<String>, Option<String>) {
    let version_dir = path.parent();
    let version = version_dir.and_then(|p| p.file_name()).and_then(|f| f.to_str()).map(str::to_string);
    let artifact = version_dir
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|f| f.to_str())
        .map(str::to_string);
    (artifact, version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sep() -> &'static str {
        if cfg!(windows) { ";" } else { ":" }
    }

    fn os() -> &'static str {
        if cfg!(windows) { "windows" } else { "linux" }
    }

    #[test]
    fn natives_jars_leave_the_classpath_and_point_lwjgl_and_jna_at_the_runtime() {
        let tmp = std::env::temp_dir().join(format!("lighty-protected-{}", std::process::id()));
        let natives = tmp.join("natives");
        std::fs::create_dir_all(natives.join("lwjgl").join("lwjgl").join("3.3.3")).unwrap();
        std::fs::create_dir_all(natives.join("lwjgl").join("lwjgl-glfw").join("3.3.3")).unwrap();
        std::fs::create_dir_all(natives.join("jna").join("5.14.0")).unwrap();
        let launch = ProtectedLaunch { java_binary: "java".into(), launcher: "eac".into(), natives_dir: natives.clone() };

        let lib = |p: &str| tmp.join("libraries").join(p).display().to_string();
        let cp = [
            lib(&format!("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar")),
            lib(&format!("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-{}.jar", os())),
            lib(&format!("org/lwjgl/lwjgl-glfw/3.3.3/lwjgl-glfw-3.3.3-natives-{}.jar", os())),
            lib(&format!("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-{}-arm64.jar", os())),
            lib("net/java/dev/jna/jna/5.14.0/jna-5.14.0.jar"),
            lib("com/mojang/minecraft/1.21.1/minecraft-1.21.1-client.jar"),
        ]
        .join(sep());
        let args = vec![
            "-Xmx2G".to_string(),
            "-Dorg.lwjgl.librarypath=/elsewhere".to_string(),
            "-cp".to_string(),
            cp,
            "net.minecraft.client.main.Main".to_string(),
            "--username".to_string(),
            "Steve".to_string(),
        ];
        let out = rewrite_arguments(args, &launch).unwrap();

        assert_eq!(out[0], "-Xmx2G");
        let lib_path = out.iter().find(|a| a.starts_with(LIBRARY_PATH)).unwrap();
        assert!(lib_path.contains(&natives.join("lwjgl").join("lwjgl").join("3.3.3").display().to_string()));
        assert!(lib_path.contains(&natives.join("lwjgl").join("lwjgl-glfw").join("3.3.3").display().to_string()));
        assert!(!lib_path.contains("/elsewhere"));
        assert_eq!(out.iter().filter(|a| a.starts_with(LIBRARY_PATH)).count(), 1);
        assert!(out.contains(&format!("-Djna.boot.library.path={}", natives.join("jna").join("5.14.0").display())));
        let cp_at = out.iter().position(|a| a == "-cp").unwrap();
        let new_cp = &out[cp_at + 1];
        assert!(!new_cp.contains("-natives-"));
        assert!(new_cp.contains("lwjgl-3.3.3.jar") && new_cp.contains("jna-5.14.0.jar") && new_cp.contains("minecraft-1.21.1-client.jar"));
        assert_eq!(&out[cp_at + 2..], ["net.minecraft.client.main.Main", "--username", "Steve"]);

        // A natives jar the runtime does not have fails the launch
        let missing = vec![
            "-cp".to_string(),
            lib(&format!("org/lwjgl/lwjgl-sdl/3.4.3/lwjgl-sdl-3.4.3-natives-{}.jar", os())),
            "Main".to_string(),
        ];
        assert!(rewrite_arguments(missing, &launch).unwrap_err().contains("lwjgl-sdl 3.4.3"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
