// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! Java process execution wrapper.

use crate::errors::{JavaRuntimeError, JavaRuntimeResult};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::{Child, Command};

/// Wrapper around a Java binary path for process execution
pub struct JavaRuntime(pub PathBuf);

impl JavaRuntime {
    /// Creates a new JavaRuntime from a binary path
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// Spawns a Java process with the given arguments in `game_dir`.
    pub async fn execute(&self, arguments: Vec<String>, game_dir: &Path) -> JavaRuntimeResult<Child> {
        self.execute_with_env(arguments, game_dir, &HashMap::new()).await
    }

    /// Like [`Self::execute`], with extra environment variables that only the spawned process gets.
    pub async fn execute_with_env(
        &self,
        arguments: Vec<String>,
        game_dir: &Path,
        env: &HashMap<String, String>,
    ) -> JavaRuntimeResult<Child> {
        if !self.0.exists() {
            return Err(JavaRuntimeError::NotFound {
                path: self.0.clone(),
            });
        }

        lighty_core::trace_debug!("Spawning Java process: {:?}", &self.0);

        let mut command = Command::new(&self.0);
        command
            .current_dir(game_dir)
            .args(arguments)
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        remove_dyld_variables(command.as_std_mut());

        // On Linux, keep the game on X11 (XWayland under Wayland) whenever an X server is
        // reachable: a native Wayland window is invisible to X11-based tools such as window
        // detection or screen capture. Removing WAYLAND_DISPLAY is not enough, because libwayland
        // then falls back to the default `wayland-0` socket; pointing it at a socket that does
        // not exist makes GLFW's Wayland backend fail and fall back to X11.
        #[cfg(target_os = "linux")]
        if std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()) {
            command.env("WAYLAND_DISPLAY", "lighty-x11-only");
        }

        // On Windows, hide the console window
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let child = command.spawn()?;

        #[cfg(windows)]
        end_with_this_process(&child);

        lighty_core::trace_info!("Java process spawned successfully");
        Ok(child)
    }
}

/// Takes every `DYLD_*` variable out of the environment of `command` on macOS: Java is signed to accept them, so
/// `DYLD_INSERT_LIBRARIES` would load any library into the game before its first line runs.
#[cfg(unix)]
pub fn remove_dyld_variables(command: &mut std::process::Command) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let inherited = std::env::vars_os().map(|(key, _)| key);
    let added: Vec<_> = command.get_envs().map(|(key, _)| key.to_os_string()).collect();
    for key in inherited.chain(added).filter(|key| is_dyld_variable(key)) {
        command.env_remove(key);
    }
}

#[cfg(any(unix, test))]
fn is_dyld_variable(key: &std::ffi::OsStr) -> bool {
    key.to_string_lossy().starts_with("DYLD_")
}

/// Puts the game in a Job Object that kills it when its last handle closes. The handle is never closed, so it
/// lives exactly as long as this process: when the launcher exits, crashes or is killed, Windows closes it and the
/// game (and whatever the game started) ends with it instead of running on unidentified.
#[cfg(windows)]
fn end_with_this_process(child: &Child) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    let Some(process) = child.raw_handle() else {
        return;
    };
    // SAFETY: plain Win32 calls on a job created here and on the handle of a child this process owns
    unsafe {
        let job = match CreateJobObjectW(None, windows::core::PCWSTR::null()) {
            Ok(job) => job,
            Err(e) => {
                lighty_core::trace_warn!("Could not create the Job Object of the game: {}", e);
                return;
            }
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if let Err(e) = configured.and_then(|()| AssignProcessToJobObject(job, HANDLE(process))) {
            lighty_core::trace_warn!("Could not tie the game to the launcher's lifetime: {}", e);
            let _ = CloseHandle(job);
        }
        // On success the job handle is left open on purpose (see above)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::JavaRuntime;
    use std::collections::HashMap;

    #[tokio::test]
    async fn the_spawned_process_ends_with_the_launcher() {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::IsProcessInJob;

        let program = std::env::var("COMSPEC").unwrap();
        let mut child = JavaRuntime::new(program.into())
            .execute_with_env(vec!["/c".into(), "ping".into(), "-n".into(), "3".into(), "127.0.0.1".into()], &std::env::temp_dir(), &HashMap::new())
            .await
            .unwrap();
        let mut in_job = windows::core::BOOL(0);
        // SAFETY: the handle belongs to the child spawned above, alive until it is waited for
        unsafe { IsProcessInJob(HANDLE(child.raw_handle().unwrap()), None, &mut in_job).unwrap() };
        assert!(in_job.as_bool());
        child.kill().await.ok();
    }
}

#[cfg(test)]
mod environment_tests {
    use super::is_dyld_variable;

    #[test]
    fn dyld_variables_are_told_apart() {
        for key in ["DYLD_INSERT_LIBRARIES", "DYLD_LIBRARY_PATH", "DYLD_FRAMEWORK_PATH"] {
            assert!(is_dyld_variable(key.as_ref()), "{key}");
        }
        for key in ["PATH", "NEOLOADER_CLASS_KEY", "LD_PRELOAD", "MY_DYLD_X"] {
            assert!(!is_dyld_variable(key.as_ref()), "{key}");
        }
    }
}
