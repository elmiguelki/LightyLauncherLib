// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Launching through an anti-cheat bootstrapper (Easy Anti-Cheat).
//!
//! The bootstrapper takes the same arguments `java` would and starts the Java runtime it protects itself. That
//! runtime only loads native libraries listed in its signed catalog, so the natives the game normally unpacks from
//! the `*-natives-*` jars on the classpath must come from the runtime instead: those jars leave the classpath and
//! LWJGL / JNA are pointed at the runtime's copies (`natives/lwjgl/<module>/<version>`, `natives/jna/<version>`).
//! Launchers that unpack the natives beforehand (`-Djava.library.path=<instance>/natives`, no natives jars on the
//! classpath) get the same: the LWJGL modules and versions come from the plain LWJGL jars, and java.library.path
//! points at the runtime, since the unpacked copies are not in the catalog and EAC refuses to load them.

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
const JAVA_LIBRARY_PATH: &str = "-Djava.library.path=";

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

        // A plain LWJGL jar (org/lwjgl/<module>/<version>/<module>-<version>.jar): its natives, when the runtime has
        // them (not every module ships natives); the core module must have them
        if is_lwjgl_jar(path) {
            if let (Some(artifact), Some(version)) = (artifact.as_deref(), version.as_deref()) {
                let dir = launch.natives_dir.join("lwjgl").join(artifact).join(version);
                if dir.is_dir() {
                    if !lwjgl_dirs.contains(&dir) {
                        lwjgl_dirs.push(dir);
                    }
                } else if artifact == "lwjgl" {
                    return Err(format!("the EAC runtime has no natives for lwjgl {version}"));
                }
            }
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
            && !a.starts_with("-Djna.nounpack=") && !a.starts_with("-Djna.nosys=")
            && !(a.starts_with(JAVA_LIBRARY_PATH) && !lwjgl_dirs.is_empty()))
        .cloned()
        .collect();
    if !lwjgl_dirs.is_empty() {
        let joined: Vec<String> = lwjgl_dirs.iter().map(|d| d.display().to_string()).collect();
        let joined = joined.join(&separator.to_string());
        out.push(format!("{LIBRARY_PATH}{joined}"));
        out.push(format!("{JAVA_LIBRARY_PATH}{joined}"));
    }
    if let Some(dir) = jna_dir {
        out.push(format!("-Djna.boot.library.path={}", dir.display()));
        out.push("-Djna.nounpack=true".to_string());
        out.push("-Djna.nosys=true".to_string());
    }
    // The bootstrapper starts the game in the runtime's folder: the game's folder comes back through user.dir, and
    // the log configuration (Minecraft's own uses logs/latest.log, relative) gets absolute paths into it
    if let Some(game_dir) = arguments.iter().position(|a| a == "--gameDir").and_then(|i| arguments.get(i + 1)) {
        if !out.iter().any(|a| a.starts_with("-Duser.dir=")) {
            out.push(format!("-Duser.dir={game_dir}"));
        }
        let has_log_config = out.iter().any(|a| a.starts_with("-Dlog4j.configurationFile=") || a.starts_with("-Dlog4j2.configurationFile="));
        if !has_log_config {
            if let Some(config) = write_log_config(Path::new(game_dir)) {
                out.push(format!("-Dlog4j.configurationFile={}", config.display()));
            }
        }
    }
    out.push(arguments[cp_index].clone());
    out.push(kept.join(&separator.to_string()));
    out.extend(arguments.iter().skip(cp_index + 2).cloned());
    Ok(out)
}

/// A log4j2 configuration like Minecraft's (console + logs/latest.log, rolled on start) with absolute paths into
/// `game_dir`. Kept in the temp dir, one per game folder, so it never lands among the instance's files.
fn write_log_config(game_dir: &Path) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let logs = game_dir.join("logs").display().to_string().replace('\\', "/");
    let escape = |s: &str| s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
    let logs = escape(&logs);
    let pattern = "[%d{HH:mm:ss}] [%t/%level]: %msg{nolookups}%n";
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Configuration status="WARN">
  <Appenders>
    <Console name="SysOut" target="SYSTEM_OUT"><PatternLayout pattern="{pattern}"/></Console>
    <RollingRandomAccessFile name="File" fileName="{logs}/latest.log" filePattern="{logs}/%d{{yyyy-MM-dd}}-%i.log.gz">
      <PatternLayout pattern="{pattern}"/>
      <Policies><TimeBasedTriggeringPolicy/><OnStartupTriggeringPolicy/></Policies>
      <DefaultRolloverStrategy max="99"/>
    </RollingRandomAccessFile>
  </Appenders>
  <Loggers>
    <Root level="info"><AppenderRef ref="SysOut"/><AppenderRef ref="File"/></Root>
  </Loggers>
</Configuration>
"#
    );
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    game_dir.hash(&mut hasher);
    let dir = std::env::temp_dir().join("lighty-protected-logs");
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{:016x}.xml", hasher.finish()));
    std::fs::write(&file, xml).ok()?;
    Some(file)
}

/// Whether `path` is a jar of the org.lwjgl group (`.../org/lwjgl/<module>/<version>/<file>.jar`).
fn is_lwjgl_jar(path: &Path) -> bool {
    let group: Vec<&str> = path
        .ancestors()
        .skip(3)
        .take(2)
        .filter_map(|p| p.file_name().and_then(|f| f.to_str()))
        .collect();
    group == ["lwjgl", "org"] && path.extension().is_some_and(|e| e == "jar")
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

        // Natives unpacked beforehand: no natives jars, java.library.path at the unpacked copies
        let unpacked = vec![
            "-Djava.library.path=/instance/natives".to_string(),
            "-cp".to_string(),
            [
                lib("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar"),
                lib("org/lwjgl/lwjgl-glfw/3.3.3/lwjgl-glfw-3.3.3.jar"),
                lib("org/lwjgl/lwjgl-opengl/3.3.3/lwjgl-opengl-3.3.3.jar"),
            ]
            .join(sep()),
            "Main".to_string(),
        ];
        let out = rewrite_arguments(unpacked, &launch).unwrap();
        let lib_path = out.iter().find(|a| a.starts_with(LIBRARY_PATH)).unwrap();
        assert!(lib_path.contains(&natives.join("lwjgl").join("lwjgl").join("3.3.3").display().to_string()));
        assert!(lib_path.contains(&natives.join("lwjgl").join("lwjgl-glfw").join("3.3.3").display().to_string()));
        assert!(!out.iter().any(|a| a == "-Djava.library.path=/instance/natives"));
        assert!(out.iter().any(|a| a.starts_with(JAVA_LIBRARY_PATH) && a.contains("lwjgl-glfw")));
        // The game's folder comes back as user.dir, with an absolute log configuration
        let with_dir = vec![
            "-cp".to_string(),
            lib("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar"),
            "Main".to_string(),
            "--gameDir".to_string(),
            tmp.join("game").display().to_string(),
        ];
        let out = rewrite_arguments(with_dir, &launch).unwrap();
        assert!(out.contains(&format!("-Duser.dir={}", tmp.join("game").display())));
        let config = out.iter().find_map(|a| a.strip_prefix("-Dlog4j.configurationFile=")).unwrap();
        let xml = std::fs::read_to_string(config).unwrap();
        assert!(xml.contains(&format!("{}/latest.log", tmp.join("game").join("logs").display().to_string().replace('\\', "/"))));
        // ...and an LWJGL version the runtime lacks still fails
        let unknown = vec!["-cp".to_string(), lib("org/lwjgl/lwjgl/9.9.9/lwjgl-9.9.9.jar"), "Main".to_string()];
        assert!(rewrite_arguments(unknown, &launch).unwrap_err().contains("lwjgl 9.9.9"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
