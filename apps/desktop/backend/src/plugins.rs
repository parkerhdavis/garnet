// SPDX-License-Identifier: AGPL-3.0-or-later
//! Disk-installed plugin manifest enumeration. Garnet's first-party plugins are
//! compiled into the binary (the decided plugin-loading model: compiled-in +
//! registry; see the Plugin System doc in the project wiki) and register through
//! the frontend contribution registry. This module reads
//! `<config_dir>/garnet/plugins/<id>/manifest.json` from disk for any future
//! third-party plugins; the in-app Plugins page currently reads only the
//! compiled-in registry, so this path is reserved.
//!
//! The repo's `plugins/*/manifest.json` files are descriptive mirrors, not
//! runtime artifacts, and nothing here executes a plugin's code.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PluginContributions {
	#[serde(default)]
	pub formats: Vec<serde_json::Value>,
	#[serde(default)]
	pub previewers: Vec<serde_json::Value>,
	#[serde(default)]
	pub operations: Vec<serde_json::Value>,
	#[serde(default)]
	pub pipelines: Vec<serde_json::Value>,
	#[serde(default)]
	pub search_facets: Vec<serde_json::Value>,
	#[serde(default)]
	pub settings: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PluginManifest {
	pub identity: String,
	pub version: String,
	pub name: String,
	#[serde(default)]
	pub description: String,
	#[serde(default)]
	pub contributions: PluginContributions,
}

fn plugins_dir() -> Option<PathBuf> {
	dirs::config_dir().map(|d| d.join("garnet").join("plugins"))
}

#[tauri::command]
pub fn list_plugins() -> Result<Vec<PluginManifest>, String> {
	let Some(dir) = plugins_dir() else {
		return Ok(Vec::new());
	};
	if !dir.exists() {
		return Ok(Vec::new());
	}

	let mut out = Vec::new();
	for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
		let entry = match entry {
			Ok(e) => e,
			Err(_) => continue,
		};
		if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
			continue;
		}
		let manifest_path = entry.path().join("manifest.json");
		if !manifest_path.exists() {
			continue;
		}
		match std::fs::read_to_string(&manifest_path)
			.map_err(|e| e.to_string())
			.and_then(|t| serde_json::from_str::<PluginManifest>(&t).map_err(|e| e.to_string()))
		{
			Ok(m) => out.push(m),
			Err(e) => tracing::warn!("skipping {manifest_path:?}: {e}"),
		}
	}
	Ok(out)
}
