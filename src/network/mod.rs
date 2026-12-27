// SPDX-License-Identifier: GPL-3.0-only
//! Loader-level network interception library.
//!
//! Owns the WinHTTP hook group, request table, bounded body codec, rule
//! matching and replay machinery shared by every built-in loader fix and
//! feature. Feature modules (`fixes`, `cosmetics`) register rules and
//! rewrite handlers through [`Feature`]; they never install WinHTTP hooks
//! or talk to WinHTTP directly.

pub mod codec;
pub mod debug;
pub mod diagnostics;
pub mod rules;
mod winhttp;

pub use rules::{Config, Mode, Rule};
pub use winhttp::inside_game_callback;

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A built-in loader module contributing HTTP rules to the network layer.
pub trait Feature: Send + Sync {
    /// Logging scope (for example `fixes` or `cosmetics`).
    fn scope(&self) -> &'static str;
    /// Dynamic enable switch; disabled features neither match nor rewrite.
    fn enabled(&self) -> bool {
        true
    }
    /// Rules owned by this feature (matched after host/path/method checks).
    fn rules(&self) -> Vec<Rule> {
        Vec::new()
    }
    /// Host served entirely from memory (virtual assets, no upstream call).
    fn virtual_host(&self) -> Option<&'static str> {
        None
    }
    /// `(body, is_png)` for a path on the feature's virtual host.
    fn asset(&self, _path: &str) -> Option<(Vec<u8>, bool)> {
        None
    }
    /// Local PlayFab catalog metadata for a product UUID.
    fn catalog_lookup(&self, _item_id: &str) -> Option<Vec<u8>> {
        None
    }
    /// Rewrites or observes a matched response body. `base` is the loader
    /// data directory (overrides/config files for file-backed rules).
    fn rewrite_rule(
        &self,
        _base: &Path,
        _rule: &Rule,
        _request: &[u8],
        _body: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    /// One-time preparation before the hooks become active.
    fn prepare(&self) {}
    /// Diagnostic count of local resources registered by this feature.
    fn local_item_count(&self) -> usize {
        0
    }
}

/// Registers all built-in features, prepares them and installs the WinHTTP
/// hook group. Must run before the game's OEP.
pub fn install(root: &Path, features: Vec<Arc<dyn Feature>>) -> Result<(), String> {
    winhttp::install_engine(root.to_path_buf(), features)
}
