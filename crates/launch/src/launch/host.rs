//! Hands a prepared game to someone else to start it.
//!
//! Android does not let an app run a Java program of its own: the JVM has to be loaded inside a process of the app.
//! There the pipeline installs everything and builds the arguments as always, and a [`GameHost`] takes over where the
//! game process would be spawned.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use lighty_loaders::types::version_metadata::Version;

/// Everything needed to start the game.
#[derive(Debug, Clone)]
pub struct PreparedGame {
    pub instance_name: String,
    pub java_major: u8,
    /// JVM options, classpath (`-cp`), main class and game arguments, as `java` would take them
    pub arguments: Vec<String>,
    /// Working directory of the game
    pub runtime_dir: PathBuf,
    pub natives_dir: PathBuf,
    /// Variables for the game process only. They may hold secrets: never put them in a command line or a log
    pub env: HashMap<String, String>,
}

/// A game that is already running.
pub struct HostedGame {
    pub pid: u32,
    /// Resolves with the exit code, if known, when the game ends
    pub exited: Pin<Box<dyn Future<Output = Option<i32>> + Send>>,
}

/// Starts games in place of the child process of [`crate::launch::LaunchBuilder::run`].
pub trait GameHost: Send + Sync {
    /// Changes what is installed for this version, e.g. the libraries that have native code.
    fn adapt(&self, version: &mut Version) -> Result<(), String>;

    fn start(&self, game: PreparedGame) -> Pin<Box<dyn Future<Output = Result<HostedGame, String>> + Send + '_>>;
}
