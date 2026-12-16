// SPDX-License-Identifier: AGPL-3.0-or-later
// Prevents additional console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod asset_ops;
mod assets;
mod automations;
mod blend_preview;
mod db;
mod editor;
mod ffmpeg;
mod garnet_metadata;
mod image_io;
mod indexer;
mod library;
mod media_server;
mod music;
mod native_metadata;
mod pinned_sources;
mod plugins;
mod settings;
mod startup_timing;
mod texturing;
mod thumbnails;
mod video_editor;
mod watcher;
mod workspaces;

use asset_ops::{
	copy_asset, move_asset, move_file, rename_asset, rename_assets, restore_from_trash,
	trash_asset, trash_file,
};
use assets::{
	describe_file, find_duplicates, get_asset, list_asset_formats, list_assets, search_assets,
};
use automations::{
	delete_automation_preset, load_automation_presets, preview_automation, run_automation,
	save_automation_preset,
};
use editor::{commit_edit, preview_edit};
use garnet_metadata::{
	add_garnet_metadata_value, list_garnet_metadata, list_garnet_metadata_values_for_key,
	remove_garnet_metadata_key, remove_garnet_metadata_value, set_garnet_metadata_key,
};
use image_io::{
	list_directory, list_image_files, load_image_as_base64, load_image_channel, load_image_info,
	load_image_with_preview, save_viewport,
};
use library::{
	list_library_roots, register_library_root, remove_library_root, scan_library_root,
};
use music::{
	audio_load, audio_pause, audio_play, audio_seek, audio_set_volume, audio_stop,
	get_audio_peaks, list_music_library, load_album_art, prewarm_peaks,
};
use native_metadata::list_asset_metadata;
use plugins::list_plugins;
use pinned_sources::{list_pinned_sources, pin_source, unpin_source};
use settings::{load_settings, save_settings};
use texturing::{
	blend_normals, delete_user_preset, export_normal_result, export_packed, export_swizzled,
	export_unpacked, flip_normal_green, get_builtin_presets, height_to_normal, load_user_presets,
	normalize_map, pack_channels, save_user_preset, swizzle_channels, unpack_channels,
};
use startup_timing::{
	finalize_startup_timings, get_startup_timings, mark_startup_phase, StartupTimings,
	StartupTimingsState,
};
use std::sync::{Arc, Mutex};
use thumbnails::{ensure_thumbnail, get_thumbnail, save_model_thumbnail};
use video_editor::{commit_video_edit, video_frame, video_info};
use workspaces::{
	create_workspace, delete_workspace, list_workspaces, rename_workspace, reorder_workspaces,
	update_workspace_config,
};
use tauri::{Emitter, Manager};
use tracing_subscriber::EnvFilter;

pub struct AppState {
	pub db: Mutex<rusqlite::Connection>,
	pub media_port: u16,
	pub media_token: String,
}

/// Run a blocking closure on Tokio's blocking pool from an async Tauri command,
/// mapping a task join failure to the standard error string. Async commands
/// keep filesystem and database work off the main thread.
pub(crate) async fn run_blocking<T, F>(f: F) -> Result<T, String>
where
	T: Send + 'static,
	F: FnOnce() -> Result<T, String> + Send + 'static,
{
	tokio::task::spawn_blocking(f)
		.await
		.map_err(|e| format!("Task failed: {e}"))?
}

#[derive(serde::Serialize)]
struct MediaServerConfig {
	port: u16,
	token: String,
}

#[tauri::command]
fn get_media_server(state: tauri::State<AppState>) -> MediaServerConfig {
	MediaServerConfig {
		port: state.media_port,
		token: state.media_token.clone(),
	}
}

/// Holds a file path Garnet was launched with — e.g. via "Open with Garnet" /
/// double-clicking a file in the file manager. Stashed at startup (see
/// `file_arg`) and drained once by the frontend on mount. `None` on a normal
/// launch.
struct PendingOpen(Mutex<Option<String>>);

#[tauri::command]
fn take_pending_open(state: tauri::State<PendingOpen>) -> Option<String> {
	state.0.lock().ok().and_then(|mut g| g.take())
}

/// Pick the first launch argument that names an existing file — the path the OS
/// hands us for a file-association / "Open with Garnet" launch. Skips the binary
/// path (argv[0]) and any flags, so a normal launch (or `cargo run`) yields
/// `None`.
fn file_arg(args: &[String]) -> Option<String> {
	args.iter()
		.skip(1)
		.find(|a| !a.starts_with('-') && std::path::Path::new(a).is_file())
		.cloned()
}

/// Reveal the main window. It is created hidden (`visible: false` in
/// tauri.conf.json) so the OS never shows the unpainted webview, the static
/// `index.html` fallback, or the live `set_size` resize in `.setup()`. The
/// frontend calls this once the splash has actually painted, so the window's
/// first on-screen frame is the splash itself. A setup-side safety timer
/// (see `main`) reveals the window anyway if the frontend never calls.
#[tauri::command]
fn show_main_window(app: tauri::AppHandle) {
	if let Some(window) = app.get_webview_window("main") {
		let _ = window.show();
		let _ = window.set_focus();
	}
}

/// Swap the running window's icon to the gem matching the chosen accent preset
/// (see frontend lib/accent.ts). Affects only the live window — titlebar/taskbar
/// on Linux/Windows, dock on macOS; the installed launcher icon is baked at
/// build time and unchanged. The PNGs are produced by
/// resources/icons/generate-icons.sh and embedded so this stays self-contained.
#[tauri::command]
fn set_app_icon(app: tauri::AppHandle, preset: String) -> Result<(), String> {
	let bytes: &[u8] = match preset.as_str() {
		"garnet" => include_bytes!("../../../../resources/icons/presets/garnet.png"),
		"citrine" => include_bytes!("../../../../resources/icons/presets/citrine.png"),
		"emerald" => include_bytes!("../../../../resources/icons/presets/emerald.png"),
		"sapphire" => include_bytes!("../../../../resources/icons/presets/sapphire.png"),
		"amethyst" => include_bytes!("../../../../resources/icons/presets/amethyst.png"),
		"rose" => include_bytes!("../../../../resources/icons/presets/rose.png"),
		other => return Err(format!("unknown accent preset: {other}")),
	};
	let img = image::load_from_memory(bytes)
		.map_err(|e| e.to_string())?
		.to_rgba8();
	let (w, h) = (img.width(), img.height());
	let icon = tauri::image::Image::new_owned(img.into_raw(), w, h);
	if let Some(window) = app.get_webview_window("main") {
		window.set_icon(icon).map_err(|e| e.to_string())?;
	}
	Ok(())
}

/// Enumerate registered library roots from a fresh SQLite connection. Used by
/// the startup auto-scan, which runs on a blocking task with no access to
/// `AppState`.
fn collect_roots() -> anyhow::Result<Vec<(i64, String)>> {
	let path = db::db_path()?;
	let conn = rusqlite::Connection::open(&path)?;
	let mut stmt = conn.prepare("SELECT id, path FROM library_roots ORDER BY added_at ASC")?;
	let rows: Vec<(i64, String)> = stmt
		.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
		.filter_map(|r| r.ok())
		.collect();
	Ok(rows)
}

fn init_logging() {
	let log_dir = match dirs::config_dir() {
		Some(d) => d.join("garnet").join("logs"),
		None => {
			eprintln!("Warning: could not determine config directory, logging to /tmp/garnet/logs");
			std::path::PathBuf::from("/tmp/garnet/logs")
		}
	};
	std::fs::create_dir_all(&log_dir).ok();

	let file_appender = tracing_appender::rolling::daily(&log_dir, "garnet.log");

	tracing_subscriber::fmt()
		.with_env_filter(
			EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("garnet=info")),
		)
		.with_writer(file_appender)
		.with_ansi(false)
		.init();

	tracing::info!("Garnet starting up");
}

fn main() {
	init_logging();

	let timings = Arc::new(StartupTimings::new());

	let db = match timings.time("open and migrate DB", db::open_and_migrate) {
		Ok(c) => c,
		Err(e) => {
			tracing::error!("Failed to open database: {e:#}");
			eprintln!("Failed to open database: {e:#}");
			std::process::exit(1);
		}
	};

	let media = match timings.time("start media server", media_server::spawn) {
		Ok(info) => info,
		Err(e) => {
			tracing::error!("Failed to start media server: {e}");
			eprintln!("Failed to start media server: {e}");
			std::process::exit(1);
		}
	};
	let media_port = media.port;
	let media_token = media.token;

	// The file path (if any) Garnet was launched with — drained by the frontend
	// once it mounts. Captured before the builder so the very first launch's
	// argv isn't lost.
	let pending_open = file_arg(&std::env::args().collect::<Vec<_>>());

	let timings_for_setup = Arc::clone(&timings);
	tauri::Builder::default()
		// Must be the first plugin (per the plugin's docs). When a second
		// "Open with Garnet" fires while we're running, route its file into the
		// existing window instead of spawning a duplicate process.
		.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
			if let Some(path) = file_arg(&argv) {
				let _ = app.emit("open-file", path);
			}
			if let Some(window) = app.get_webview_window("main") {
				let _ = window.show();
				let _ = window.set_focus();
			}
		}))
		.plugin(tauri_plugin_dialog::init())
		.plugin(tauri_plugin_fs::init())
		.plugin(tauri_plugin_opener::init())
		.manage(AppState {
			db: Mutex::new(db),
			media_port,
			media_token,
		})
		.manage(StartupTimingsState(Arc::clone(&timings)))
		.manage(PendingOpen(Mutex::new(pending_open)))
		.setup(move |app| {
			let t = timings_for_setup;

			t.time("load + apply window settings", || {
				if let Ok(settings) = settings::load_settings() {
					if let (Some(w), Some(h)) = (settings.window_width, settings.window_height) {
						if let Some(window) = app.get_webview_window("main") {
							let size = tauri::LogicalSize::new(w as f64, h as f64);
							let _ = window.set_size(size);
						}
					}
				}
			});

			// Safety net for the hidden-until-painted window. The frontend calls
			// `show_main_window` once the splash has painted; if it never does
			// (bundle failed to load/parse, render threw before the error
			// boundary, etc.) we'd otherwise strand an invisible-but-running
			// window. Reveal it unconditionally after a grace period. `show()`
			// is idempotent, so racing the frontend's call is harmless.
			let safety_handle = app.handle().clone();
			std::thread::spawn(move || {
				std::thread::sleep(std::time::Duration::from_secs(5));
				if let Some(window) = safety_handle.get_webview_window("main") {
					if !window.is_visible().unwrap_or(true) {
						tracing::warn!(
							"frontend never called show_main_window; revealing via safety net"
						);
						let _ = window.show();
						let _ = window.set_focus();
					}
				}
			});

			// Install the filesystem watcher and start watching the existing
			// roots. The watcher debounces OS-native events (~1.5s) and
			// enqueues a scan on the affected root when a batch fires, reusing
			// the diff-aware indexer for the actual work.
			let handle = app.handle().clone();
			let mut watcher = match t.time("init watcher debouncer", || watcher::FileWatcher::new(handle.clone())) {
				Ok(w) => w,
				Err(e) => {
					tracing::error!("watcher init failed: {e}");
					return Err(anyhow::anyhow!(e).into());
				}
			};
			let initial_roots = t.time("collect roots from DB", || collect_roots().unwrap_or_default());
			for (id, path) in &initial_roots {
				let p = path.clone();
				t.time_with_note(format!("watch root: {p}"), || {
					let result = watcher.watch(*id, std::path::Path::new(&p));
					if let Err(e) = &result {
						tracing::warn!("watcher: failed to watch root_id={}: {}", id, e);
					}
					((), Some(format!("root_id={id}")))
				});
			}
			t.time("manage WatcherState", || {
				app.manage(watcher::WatcherState(std::sync::Mutex::new(watcher)));
			});

			// Native audio player thread (Music Library plugin). Owns the OS
			// audio sink; transport commands flow through a channel and
			// position/state come back as `audio:*` events. Spawned here
			// because the audio thread needs the AppHandle to emit.
			t.time("spawn audio player", || {
				let sender = music::audio::spawn(app.handle().clone());
				app.manage(std::sync::Mutex::new(sender));
			});

			// Background auto-scan: enumerate every registered library root
			// and spawn a scan for each. Each scan opens its own SQLite
			// connection (WAL mode), so they don't block IPC commands on the
			// shared `AppState.db` mutex. Frontend listens for `scan:completed`
			// events and refreshes its views.
			t.time_with_note("dispatch auto-scan tasks", || {
				let count = initial_roots.len();
				tauri::async_runtime::spawn_blocking(move || {
					if initial_roots.is_empty() {
						tracing::info!("startup auto-scan: no library roots registered");
						return;
					}
					tracing::info!(
						"startup auto-scan: queueing {} root(s)",
						initial_roots.len()
					);
					for (id, path) in initial_roots {
						library::spawn_scan(handle.clone(), id, std::path::PathBuf::from(path));
					}
				});
				((), Some(format!("{count} root(s)")))
			});

			// NOTE: we intentionally do NOT finalize here. Setup returns long
			// before the window paints, the frontend mounts, or the initial
			// data lands. The frontend calls `finalize_startup_timings` after
			// its own splash dismissal so the report covers the full boot.

			Ok(())
		})
		.on_window_event(|window, event| {
			if let tauri::WindowEvent::CloseRequested { .. } = event {
				if let Ok(size) = window.inner_size() {
					if let Ok(scale) = window.scale_factor() {
						let logical_w = (size.width as f64 / scale).round() as u32;
						let logical_h = (size.height as f64 / scale).round() as u32;
						if let Ok(mut current) = settings::load_settings() {
							current.window_width = Some(logical_w);
							current.window_height = Some(logical_h);
							let _ = settings::save_settings(current);
						}
					}
				}
			}
		})
		.invoke_handler(tauri::generate_handler![
			show_main_window,
			set_app_icon,
			load_settings,
			save_settings,
			register_library_root,
			list_library_roots,
			remove_library_root,
			scan_library_root,
			list_assets,
			search_assets,
			get_asset,
			describe_file,
			take_pending_open,
			list_asset_formats,
			find_duplicates,
			rename_asset,
			rename_assets,
			move_asset,
			move_file,
			copy_asset,
			trash_asset,
			trash_file,
			restore_from_trash,
			list_asset_metadata,
			get_thumbnail,
			ensure_thumbnail,
			save_model_thumbnail,
			get_startup_timings,
			mark_startup_phase,
			finalize_startup_timings,
			list_garnet_metadata,
			set_garnet_metadata_key,
			add_garnet_metadata_value,
			remove_garnet_metadata_value,
			remove_garnet_metadata_key,
			list_garnet_metadata_values_for_key,
			list_pinned_sources,
			pin_source,
			unpin_source,
			list_plugins,
			get_media_server,
			preview_edit,
			commit_edit,
			video_info,
			video_frame,
			commit_video_edit,
			list_workspaces,
			create_workspace,
			rename_workspace,
			update_workspace_config,
			reorder_workspaces,
			delete_workspace,
			load_image_info,
			load_image_with_preview,
			load_image_as_base64,
			load_image_channel,
			list_directory,
			list_image_files,
			save_viewport,
			preview_automation,
			run_automation,
			save_automation_preset,
			load_automation_presets,
			delete_automation_preset,
			pack_channels,
			export_packed,
			unpack_channels,
			export_unpacked,
			swizzle_channels,
			export_swizzled,
			flip_normal_green,
			height_to_normal,
			blend_normals,
			normalize_map,
			export_normal_result,
			get_builtin_presets,
			load_user_presets,
			save_user_preset,
			delete_user_preset,
			list_music_library,
			load_album_art,
			audio_load,
			audio_play,
			audio_pause,
			audio_seek,
			audio_stop,
			audio_set_volume,
			get_audio_peaks,
			prewarm_peaks,
		])
		.run(tauri::generate_context!())
		.expect("error while running tauri application");
}
