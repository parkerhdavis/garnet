// SPDX-License-Identifier: AGPL-3.0-or-later
//! Library scanner: walks a library root, populates the `assets` table, and
//! extracts per-format metadata into `asset_metadata`. Handles three change
//! shapes between scans:
//!
//! - **Unchanged** — `(size, mtime)` matches the existing row at the same
//!   relative path; nothing to do.
//! - **Modified** — same path, different `(size, mtime)`; re-hash, refresh
//!   `format`/`size`/`mtime`/`content_hash`, drop+re-extract metadata.
//! - **Renamed/moved** — file at a new path whose `content_hash` matches an
//!   unseen existing row; update that row's `relative_path` (metadata
//!   preserved — the underlying content didn't change).
//! - **Deleted** — rows present before the scan whose paths weren't visited;
//!   removed via `DELETE`, which also cascades `asset_metadata`,
//!   `asset_tags`, and `collection_assets`.

use anyhow::{bail, Context};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ScanReport {
	pub root_id: i64,
	pub files_seen: u64,
	pub files_inserted: u64,
	pub files_updated: u64,
	pub files_renamed: u64,
	pub files_deleted: u64,
	pub files_skipped: u64,
	pub metadata_extracted: u64,
}

#[derive(Debug, Clone)]
struct ExistingRow {
	id: i64,
	size: Option<i64>,
	mtime: Option<i64>,
	content_hash: Option<String>,
}

/// Maximum number of catalog mutations applied per write transaction during a
/// scan. Between batches the connection holds no transaction, so interactive
/// writes from other connections (tags, workspace edits, pins) can interleave
/// with a long scan instead of hitting `SQLITE_BUSY`.
const SCAN_WRITE_BATCH: usize = 256;

/// One catalog mutation planned during the read-only filesystem pass of a
/// scan and applied during the short write batches.
enum ScanOp {
	Update {
		id: i64,
		size: i64,
		mtime: Option<i64>,
		format: Option<String>,
		hash: Option<String>,
		metadata: Vec<(&'static str, String)>,
	},
	Rename {
		id: i64,
		relative: String,
		size: i64,
		mtime: Option<i64>,
		format: Option<String>,
	},
	Insert {
		root_id: i64,
		relative: String,
		abs: PathBuf,
		size: i64,
		mtime: Option<i64>,
		format: Option<String>,
		hash: Option<String>,
		metadata: Vec<(&'static str, String)>,
	},
	Backfill {
		id: i64,
		metadata: Vec<(&'static str, String)>,
	},
	Delete {
		id: i64,
	},
}

/// Scan a library root, syncing the `assets` table to reflect the current
/// filesystem state. Returns counters describing what changed.
///
/// Runs in two phases: a read-only filesystem walk that stats, hashes, and
/// extracts metadata outside any transaction, then short batched write
/// transactions apply the planned catalog changes so interactive writes can
/// interleave with a long scan. Refuses to run against a missing root, and
/// refuses to delete rows when the root yields no files while catalog rows
/// exist — an unmounted drive or a temporarily empty mount point must not
/// wipe the catalog.
pub fn scan_root(conn: &Connection, root_id: i64, root_path: &Path) -> anyhow::Result<ScanReport> {
	scan_root_with_hook(conn, root_id, root_path, |_| {})
}

fn scan_root_with_hook<F: FnMut(usize)>(
	conn: &Connection,
	root_id: i64,
	root_path: &Path,
	on_batch_committed: F,
) -> anyhow::Result<ScanReport> {
	let meta = std::fs::metadata(root_path)
		.with_context(|| format!("library root unavailable: {}", root_path.display()))?;
	if !meta.is_dir() {
		bail!("library root is not a directory: {}", root_path.display());
	}
	let mut report = ScanReport {
		root_id,
		..Default::default()
	};

	// Snapshot existing rows for this root, keyed by relative_path.
	let mut by_path: HashMap<String, ExistingRow> = HashMap::new();
	{
		let mut stmt = conn.prepare(
			"SELECT id, relative_path, size, mtime, content_hash FROM assets WHERE root_id = ?1",
		)?;
		let rows = stmt.query_map([root_id], |r| {
			Ok((
				r.get::<_, String>(1)?,
				ExistingRow {
					id: r.get(0)?,
					size: r.get(2)?,
					mtime: r.get(3)?,
					content_hash: r.get(4)?,
				},
			))
		})?;
		for row in rows {
			let (rel, existing) = row?;
			by_path.insert(rel, existing);
		}
	}

	let mut seen_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
	let mut ops: Vec<ScanOp> = Vec::new();

	// Asset ids in this root that already carry extracted metadata. Used to
	// backfill files indexed *before* a given extractor existed: an unchanged
	// file is otherwise skipped by the fast path forever, so audio assets
	// catalogued before the audio-tag extractor landed would never get their
	// `audio.*` rows. We re-extract for handled formats that have no rows yet.
	let mut has_metadata: std::collections::HashSet<i64> = std::collections::HashSet::new();
	{
		let mut stmt = conn.prepare(
			"SELECT DISTINCT m.asset_id FROM asset_metadata m
			 JOIN assets a ON a.id = m.asset_id WHERE a.root_id = ?1",
		)?;
		let rows = stmt.query_map([root_id], |r| r.get::<_, i64>(0))?;
		for id in rows {
			has_metadata.insert(id?);
		}
	}

	// Audio assets that already carry the *current* audio extractor's output,
	// keyed off the `audio.sample_rate` marker. Audio files without it are
	// re-extracted even when otherwise unchanged — so assets indexed by an
	// earlier extractor (e.g. before sample-rate/bit-depth/channels) pick up the
	// new fields on the next scan, not just brand-new files.
	let mut audio_indexed: std::collections::HashSet<i64> = std::collections::HashSet::new();
	{
		let mut stmt = conn.prepare(
			"SELECT DISTINCT m.asset_id FROM asset_metadata m
			 JOIN assets a ON a.id = m.asset_id
			 WHERE a.root_id = ?1 AND m.key = 'audio.sample_rate'",
		)?;
		let rows = stmt.query_map([root_id], |r| r.get::<_, i64>(0))?;
		for id in rows {
			audio_indexed.insert(id?);
		}
	}

	for entry in WalkDir::new(root_path)
		.follow_links(false)
		.into_iter()
		.filter_map(|e| e.ok())
	{
		if !entry.file_type().is_file() {
			continue;
		}
		report.files_seen += 1;

		let abs = entry.path();
		let relative = match abs.strip_prefix(root_path) {
			Ok(p) => p.to_string_lossy().to_string(),
			Err(_) => {
				report.files_skipped += 1;
				continue;
			}
		};

		let meta = match entry.metadata() {
			Ok(m) => m,
			Err(_) => {
				report.files_skipped += 1;
				continue;
			}
		};
		let size = meta.len() as i64;
		let mtime = meta
			.modified()
			.ok()
			.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
			.map(|d| d.as_secs() as i64);
		let format = abs
			.extension()
			.and_then(|s| s.to_str())
			.map(|s| s.to_ascii_lowercase());

		let existing = by_path.get(&relative).cloned();

		if let Some(row) = existing {
			if row.size == Some(size) && row.mtime == mtime {
				// Unchanged — fast path. Backfill metadata for files indexed
				// before (a newer version of) their extractor existed: audio
				// files missing the current extractor's marker, or other
				// handled formats with no metadata at all.
				let needs_backfill = match format.as_deref() {
					Some(ext) if AUDIO_EXTS.contains(&ext) => !audio_indexed.contains(&row.id),
					Some(ext) if extracts_metadata(ext) => !has_metadata.contains(&row.id),
					_ => false,
				};
				if needs_backfill {
					let metadata = extract_metadata(abs, format.as_deref());
					ops.push(ScanOp::Backfill { id: row.id, metadata });
					report.metadata_extracted += 1;
				}
				seen_ids.insert(row.id);
				continue;
			}

			// Same path, different size/mtime → modified.
			let hash = hash_file(abs).ok();
			let metadata = extract_metadata(abs, format.as_deref());
			ops.push(ScanOp::Update {
				id: row.id,
				size,
				mtime,
				format,
				hash,
				metadata,
			});
			report.files_updated += 1;
			report.metadata_extracted += 1;
			seen_ids.insert(row.id);
			continue;
		}

		// File at a path we don't have a row for. Maybe a brand-new asset,
		// maybe a rename of an unseen row.
		let hash = hash_file(abs).ok();
		let rename_target = match &hash {
			Some(h) => find_unseen_by_hash(&by_path, &seen_ids, h),
			None => None,
		};

		if let Some(target_id) = rename_target {
			ops.push(ScanOp::Rename {
				id: target_id,
				relative,
				size,
				mtime,
				format,
			});
			report.files_renamed += 1;
			seen_ids.insert(target_id);
			continue;
		}

		// Brand-new insert. Metadata extraction happens here, outside any
		// transaction; the mirror seed runs at apply time once the row id
		// exists.
		let metadata = extract_metadata(abs, format.as_deref());
		ops.push(ScanOp::Insert {
			root_id,
			relative,
			abs: abs.to_path_buf(),
			size,
			mtime,
			format,
			hash,
			metadata,
		});
		report.files_inserted += 1;
		report.metadata_extracted += 1;
	}

	// A root that vanished or returns no files while rows exist is treated
	// as unavailable, not as "every file was deleted" — bail before applying
	// anything and leave the catalog intact. This covers an unmounted drive,
	// an offline network mount, and a temporarily empty mount point.
	if report.files_seen == 0 && !by_path.is_empty() {
		tracing::warn!(
			"scan: root_id={} yielded no files but has {} cataloged asset(s); leaving rows intact",
			root_id,
			by_path.len()
		);
		bail!(
			"library root {} yielded no files while {} cataloged asset(s) exist; leaving catalog intact",
			root_path.display(),
			by_path.len()
		);
	}

	// Anything in by_path whose id wasn't seen is a deletion. Deletions go
	// last so rename targets are re-pathed before their old paths are swept.
	for (_rel, row) in by_path.iter() {
		if !seen_ids.contains(&row.id) {
			ops.push(ScanOp::Delete { id: row.id });
			report.files_deleted += 1;
		}
	}

	apply_scan_ops_batched(conn, &ops, on_batch_committed)?;

	tracing::info!(
		"scan complete: root_id={} seen={} inserted={} updated={} renamed={} deleted={} skipped={}",
		root_id,
		report.files_seen,
		report.files_inserted,
		report.files_updated,
		report.files_renamed,
		report.files_deleted,
		report.files_skipped,
	);
	Ok(report)
}

/// Above this many changed paths, a bulk operation is in play (folder
/// copy/move/delete) and one full `scan_root` is simpler and cheaper than many
/// per-path updates.
const MAX_TARGETED_PATHS: usize = 64;

/// Incrementally sync just the given changed paths — same modify / insert /
/// rename / delete semantics as [`scan_root`], but without walking the whole
/// tree. This is the watcher's fast path: editing a file in place touches one
/// row instead of stat-ing every file in the root.
///
/// Returns `Ok(None)` when the change set is ambiguous enough that a full scan
/// is the safe choice, and the caller should fall back to [`scan_root`]:
/// - a changed path is currently a directory (a folder was created/moved — its
///   subtree needs walking),
/// - a deleted path still has tracked children (a directory was removed — its
///   subtree needs the full-scan "rows not visited → delete" sweep),
/// - the batch is large (a bulk operation).
///
/// All risk checks run read-only *before* any writes, so a fallback decision
/// never leaves partial mutations behind.
pub fn update_paths(
	conn: &Connection,
	root_id: i64,
	root_path: &Path,
	paths: &[PathBuf],
) -> rusqlite::Result<Option<ScanReport>> {
	if !root_path.is_dir() {
		// The root itself is gone; fall back to a full scan, which refuses to
		// run against a missing root and reports the failure instead of
		// deleting rows here.
		return Ok(None);
	}
	let mut existing_files: Vec<(PathBuf, String)> = Vec::new(); // (abs, relative)
	let mut missing_rels: Vec<String> = Vec::new();
	let mut seen_rel: std::collections::HashSet<String> = std::collections::HashSet::new();

	for abs in paths {
		let rel = match abs.strip_prefix(root_path) {
			Ok(r) if !r.as_os_str().is_empty() => r.to_string_lossy().to_string(),
			// Outside the root, or the root dir itself — nothing to index.
			_ => continue,
		};
		if !seen_rel.insert(rel.clone()) {
			continue; // duplicate path within the batch
		}
		if seen_rel.len() > MAX_TARGETED_PATHS {
			return Ok(None); // bulk op → full scan
		}
		match std::fs::symlink_metadata(abs) {
			Ok(m) if m.is_dir() => return Ok(None), // directory event → full scan
			Ok(m) if m.is_file() => existing_files.push((abs.clone(), rel)),
			// Symlinks / sockets / etc. — mirror scan_root's is_file() filter.
			Ok(_) => {}
			// Gone: a deletion, or the source half of a rename.
			Err(_) => missing_rels.push(rel),
		}
	}

	// A removed path that still has tracked descendants means a directory was
	// deleted; pruning the subtree needs the full-scan sweep.
	for rel in &missing_rels {
		if has_tracked_children(conn, root_id, rel)? {
			return Ok(None);
		}
	}

	let mut report = ScanReport {
		root_id,
		..Default::default()
	};
	let mut ops: Vec<ScanOp> = Vec::new();
	let mut renamed_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();

	// Creates / modifies / rename targets first, so a rename re-paths the
	// existing row before its old path is considered for deletion below.
	// All stat/hash/metadata work happens read-only on `conn` before any
	// write transaction opens.
	for (abs, rel) in &existing_files {
		report.files_seen += 1;
		let meta = match std::fs::metadata(abs) {
			Ok(m) => m,
			Err(_) => {
				report.files_skipped += 1;
				continue;
			}
		};
		let size = meta.len() as i64;
		let mtime = meta
			.modified()
			.ok()
			.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
			.map(|d| d.as_secs() as i64);
		let format = abs
			.extension()
			.and_then(|s| s.to_str())
			.map(|s| s.to_ascii_lowercase());

		if let Some(row) = select_existing(conn, root_id, rel)? {
			if row.size == Some(size) && row.mtime == mtime {
				report.files_skipped += 1; // unchanged
				continue;
			}
			let hash = hash_file(abs).ok();
			let metadata = extract_metadata(abs, format.as_deref());
			ops.push(ScanOp::Update {
				id: row.id,
				size,
				mtime,
				format,
				hash,
				metadata,
			});
			report.files_updated += 1;
			report.metadata_extracted += 1;
			continue;
		}

		// No row at this path: brand-new, or a rename whose source is now gone.
		let hash = hash_file(abs).ok();
		if let Some(src_id) = find_rename_source(conn, root_id, root_path, hash.as_deref())? {
			if !renamed_ids.contains(&src_id) {
				ops.push(ScanOp::Rename {
					id: src_id,
					relative: rel.clone(),
					size,
					mtime,
					format,
				});
				renamed_ids.insert(src_id);
				report.files_renamed += 1;
				continue;
			}
		}

		let metadata = extract_metadata(abs, format.as_deref());
		ops.push(ScanOp::Insert {
			root_id,
			relative: rel.clone(),
			abs: abs.clone(),
			size,
			mtime,
			format,
			hash,
			metadata,
		});
		report.files_inserted += 1;
		report.metadata_extracted += 1;
	}

	// Deletions: a gone path whose row wasn't just re-pathed by a rename above.
	for rel in &missing_rels {
		if let Some(row) = select_existing(conn, root_id, rel)? {
			if renamed_ids.contains(&row.id) {
				continue;
			}
			ops.push(ScanOp::Delete { id: row.id });
			report.files_deleted += 1;
		}
	}

	apply_scan_ops_batched(conn, &ops, |_| {})?;
	tracing::info!(
		"targeted update: root_id={} seen={} inserted={} updated={} renamed={} deleted={} skipped={}",
		root_id,
		report.files_seen,
		report.files_inserted,
		report.files_updated,
		report.files_renamed,
		report.files_deleted,
		report.files_skipped,
	);
	Ok(Some(report))
}

/// One existing asset row by relative path, if any.
fn select_existing(
	conn: &Connection,
	root_id: i64,
	rel: &str,
) -> rusqlite::Result<Option<ExistingRow>> {
	conn.query_row(
		"SELECT id, size, mtime, content_hash FROM assets WHERE root_id = ?1 AND relative_path = ?2",
		params![root_id, rel],
		|r| {
			Ok(ExistingRow {
				id: r.get(0)?,
				size: r.get(1)?,
				mtime: r.get(2)?,
				content_hash: r.get(3)?,
			})
		},
	)
	.optional()
}

/// An existing row in this root whose content hash matches and whose on-disk
/// path no longer exists — i.e. the source of a rename to some new path.
fn find_rename_source(
	conn: &Connection,
	root_id: i64,
	root_path: &Path,
	hash: Option<&str>,
) -> rusqlite::Result<Option<i64>> {
	let Some(h) = hash else { return Ok(None) };
	let mut stmt =
		conn.prepare("SELECT id, relative_path FROM assets WHERE root_id = ?1 AND content_hash = ?2")?;
	let rows = stmt.query_map(params![root_id, h], |r| {
		Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
	})?;
	for row in rows {
		let (id, rel) = row?;
		if !root_path.join(&rel).exists() {
			return Ok(Some(id));
		}
	}
	Ok(None)
}

/// Whether any tracked asset sits beneath `rel` (i.e. `rel` was a directory).
fn has_tracked_children(conn: &Connection, root_id: i64, rel: &str) -> rusqlite::Result<bool> {
	let pattern = format!("{}/%", escape_like(rel));
	conn.query_row(
		"SELECT EXISTS(SELECT 1 FROM assets WHERE root_id = ?1 AND relative_path LIKE ?2 ESCAPE '\\')",
		params![root_id, pattern],
		|r| r.get::<_, bool>(0),
	)
}

/// Escape LIKE wildcards so a path is matched literally (with `ESCAPE '\'`).
fn escape_like(s: &str) -> String {
	s.replace('\\', "\\\\")
		.replace('%', "\\%")
		.replace('_', "\\_")
}

fn find_unseen_by_hash(
	by_path: &HashMap<String, ExistingRow>,
	seen: &std::collections::HashSet<i64>,
	hash: &str,
) -> Option<i64> {
	for row in by_path.values() {
		if seen.contains(&row.id) {
			continue;
		}
		if row.content_hash.as_deref() == Some(hash) {
			return Some(row.id);
		}
	}
	None
}

fn hash_file(path: &Path) -> std::io::Result<String> {
	let f = File::open(path)?;
	let mut reader = BufReader::with_capacity(64 * 1024, f);
	let mut hasher = blake3::Hasher::new();
	let mut buf = [0u8; 64 * 1024];
	loop {
		let n = reader.read(&mut buf)?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
	}
	Ok(hasher.finalize().to_hex().to_string())
}

/// Apply planned scan operations in short per-batch transactions, calling
/// `on_batch_committed` after each commit so callers (and tests) can observe
/// that the connection holds no transaction between batches.
fn apply_scan_ops_batched<F: FnMut(usize)>(
	conn: &Connection,
	ops: &[ScanOp],
	mut on_batch_committed: F,
) -> rusqlite::Result<()> {
	for (batch_index, chunk) in ops.chunks(SCAN_WRITE_BATCH).enumerate() {
		let tx = conn.unchecked_transaction()?;
		for op in chunk {
			apply_scan_op(&tx, op)?;
		}
		tx.commit()?;
		on_batch_committed(batch_index + 1);
	}
	Ok(())
}

fn apply_scan_op(conn: &Connection, op: &ScanOp) -> rusqlite::Result<()> {
	match op {
		ScanOp::Update {
			id,
			size,
			mtime,
			format,
			hash,
			metadata,
		} => {
			conn.execute(
				"UPDATE assets SET size = ?1, mtime = ?2, format = ?3, content_hash = ?4 WHERE id = ?5",
				params![size, mtime, format.as_deref(), hash.as_deref(), id],
			)?;
			replace_metadata(conn, *id, metadata)?;
		}
		ScanOp::Rename {
			id,
			relative,
			size,
			mtime,
			format,
		} => {
			conn.execute(
				"UPDATE assets SET relative_path = ?1, size = ?2, mtime = ?3, format = ?4 WHERE id = ?5",
				params![relative, size, mtime, format.as_deref(), id],
			)?;
		}
		ScanOp::Insert {
			root_id,
			relative,
			abs,
			size,
			mtime,
			format,
			hash,
			metadata,
		} => {
			conn.execute(
				"INSERT INTO assets (root_id, relative_path, size, mtime, format, content_hash)
				 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
				params![root_id, relative, size, mtime, format.as_deref(), hash.as_deref()],
			)?;
			let new_id = conn.last_insert_rowid();
			replace_metadata(conn, new_id, metadata)?;
			// Seed user-editable metadata from the file's xattr/ADS mirror, if
			// any. Lets metadata that travelled with the file (copied from
			// another machine, restored from backup) repopulate the DB without
			// the user re-entering it. No-op when no mirror is present.
			crate::garnet_metadata::seed_from_mirror(conn, new_id, abs);
		}
		ScanOp::Backfill { id, metadata } => {
			replace_metadata(conn, *id, metadata)?;
		}
		ScanOp::Delete { id } => {
			conn.execute("DELETE FROM assets WHERE id = ?1", params![id])?;
		}
	}
	Ok(())
}

/// Replace all stored `asset_metadata` rows for one asset with `pairs`.
fn replace_metadata(
	conn: &Connection,
	asset_id: i64,
	pairs: &[(&'static str, String)],
) -> rusqlite::Result<()> {
	conn.execute(
		"DELETE FROM asset_metadata WHERE asset_id = ?1",
		params![asset_id],
	)?;
	if !pairs.is_empty() {
		let mut stmt = conn
			.prepare("INSERT INTO asset_metadata (asset_id, key, value) VALUES (?1, ?2, ?3)")?;
		for (k, v) in pairs {
			stmt.execute(params![asset_id, *k, v.as_str()])?;
		}
	}
	Ok(())
}

/// Extract per-format metadata pairs for one file. Pure filesystem/format work
/// — no database access — so scans can run it outside any write transaction.
fn extract_metadata(abs_path: &Path, format: Option<&str>) -> Vec<(&'static str, String)> {
	let mut pairs: Vec<(&'static str, String)> = Vec::new();

	if let Some(ext) = format {
		match ext {
			"png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif" | "tiff" | "webp" => {
				if let Ok((w, h)) = image::image_dimensions(abs_path) {
					pairs.push(("image.width", w.to_string()));
					pairs.push(("image.height", h.to_string()));
				}
			}
			_ => {}
		}
		if matches!(ext, "jpg" | "jpeg" | "tif" | "tiff") {
			if let Some(exif_pairs) = read_exif(abs_path) {
				pairs.extend(exif_pairs);
			}
		}
		if AUDIO_EXTS.contains(&ext) {
			if let Some(audio_pairs) = read_audio_tags(abs_path) {
				pairs.extend(audio_pairs);
			}
		}
	}
	pairs
}

fn read_exif(path: &Path) -> Option<Vec<(&'static str, String)>> {
	let file = File::open(path).ok()?;
	let mut br = BufReader::new(file);
	let reader = exif::Reader::new().read_from_container(&mut br).ok()?;
	let mut out: Vec<(&'static str, String)> = Vec::new();
	for (key, tag) in &[
		("exif.date_original", exif::Tag::DateTimeOriginal),
		("exif.date", exif::Tag::DateTime),
		("exif.make", exif::Tag::Make),
		("exif.model", exif::Tag::Model),
		("exif.exposure_time", exif::Tag::ExposureTime),
		("exif.f_number", exif::Tag::FNumber),
		("exif.iso", exif::Tag::PhotographicSensitivity),
		("exif.focal_length", exif::Tag::FocalLength),
		("exif.lens_model", exif::Tag::LensModel),
		("exif.orientation", exif::Tag::Orientation),
	] {
		if let Some(field) = reader.get_field(*tag, exif::In::PRIMARY) {
			let v = field.display_value().to_string();
			if !v.is_empty() {
				out.push((*key, v));
			}
		}
	}
	if out.is_empty() {
		None
	} else {
		Some(out)
	}
}

/// Audio extensions whose tags the indexer extracts. Mirrors the frontend's
/// `AUDIO_FORMATS`, minus MIDI (which carries no readable tags). lofty handles
/// ID3v2 (MP3), Vorbis comments (FLAC/OGG/Opus), MP4 atoms (M4A/AAC), and more.
const AUDIO_EXTS: &[&str] = &[
	"mp3", "wav", "flac", "aac", "ogg", "oga", "m4a", "opus", "wma", "aif", "aiff", "ape", "ac3",
];

/// Formats whose metadata `extract_metadata` extracts (image dimensions / EXIF,
/// audio tags). Gate for the unchanged-file metadata backfill.
fn extracts_metadata(ext: &str) -> bool {
	matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif" | "tiff" | "webp")
		|| AUDIO_EXTS.contains(&ext)
}

/// Read tags + duration from an audio file into `audio.*` metadata pairs.
/// Returns None when the file has no readable tags/properties (e.g. unsupported
/// container) so nothing is written. The mapping itself lives in the pure
/// `build_audio_pairs` so it's unit-testable without a real audio fixture.
fn read_audio_tags(path: &Path) -> Option<Vec<(&'static str, String)>> {
	use lofty::file::{AudioFile, TaggedFileExt};
	use lofty::tag::{Accessor, ItemKey};

	let tagged = lofty::read_from_path(path).ok()?;
	let props = tagged.properties();
	let duration_secs = props.duration().as_secs();
	let sample_rate = props.sample_rate();
	let bit_depth = props.bit_depth();
	let channels = props.channels();
	let pairs = match tagged.primary_tag().or_else(|| tagged.first_tag()) {
		Some(tag) => build_audio_pairs(
			AudioProps { duration_secs, sample_rate, bit_depth, channels },
			tag.title().as_deref(),
			tag.artist().as_deref(),
			tag.album().as_deref(),
			tag.get_string(ItemKey::AlbumArtist),
			tag.genre().as_deref(),
			tag.track(),
			tag.disk(),
			// MP3/ID3 stores the year in `Year`; FLAC/Vorbis uses `DATE`
			// (lofty's `RecordingDate`). Try both.
			tag.get_string(ItemKey::Year)
				.or_else(|| tag.get_string(ItemKey::RecordingDate))
				.and_then(parse_year),
			tag.picture_count() > 0,
		),
		None => build_audio_pairs(
			AudioProps { duration_secs, sample_rate, bit_depth, channels },
			None,
			None,
			None,
			None,
			None,
			None,
			None,
			None,
			false,
		),
	};
	if pairs.is_empty() {
		None
	} else {
		Some(pairs)
	}
}

/// Pull the leading 4-digit year out of a date-ish tag value ("2001",
/// "2001-05-04", "May 2001" all → 2001).
fn parse_year(s: &str) -> Option<u32> {
	let digits: String = s.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
	digits.parse().ok()
}

/// Push a trimmed, non-empty string value under `key`.
fn push_audio_str(out: &mut Vec<(&'static str, String)>, key: &'static str, val: Option<&str>) {
	if let Some(v) = val {
		let t = v.trim();
		if !t.is_empty() {
			out.push((key, t.to_string()));
		}
	}
}

/// Codec/stream properties (independent of tags) lofty reads from the file.
#[derive(Clone, Copy, Default)]
struct AudioProps {
	duration_secs: u64,
	sample_rate: Option<u32>,
	bit_depth: Option<u8>,
	channels: Option<u8>,
}

/// Pure mapping from extracted tag fields to `audio.*` metadata pairs. Empty/
/// whitespace strings and zero numeric values are skipped so the row set stays
/// lean. `audio.sample_rate` doubles as the marker that the current audio
/// extractor has run (used to re-extract files indexed by an earlier version).
#[allow(clippy::too_many_arguments)]
fn build_audio_pairs(
	props: AudioProps,
	title: Option<&str>,
	artist: Option<&str>,
	album: Option<&str>,
	album_artist: Option<&str>,
	genre: Option<&str>,
	track: Option<u32>,
	disc: Option<u32>,
	year: Option<u32>,
	has_cover: bool,
) -> Vec<(&'static str, String)> {
	let mut out: Vec<(&'static str, String)> = Vec::new();
	if props.duration_secs > 0 {
		out.push(("audio.duration_secs", props.duration_secs.to_string()));
	}
	if let Some(sr) = props.sample_rate.filter(|v| *v > 0) {
		out.push(("audio.sample_rate", sr.to_string()));
	}
	if let Some(bd) = props.bit_depth.filter(|v| *v > 0) {
		out.push(("audio.bit_depth", bd.to_string()));
	}
	if let Some(ch) = props.channels.filter(|v| *v > 0) {
		out.push(("audio.channels", ch.to_string()));
	}
	push_audio_str(&mut out, "audio.title", title);
	push_audio_str(&mut out, "audio.artist", artist);
	push_audio_str(&mut out, "audio.album", album);
	push_audio_str(&mut out, "audio.album_artist", album_artist);
	push_audio_str(&mut out, "audio.genre", genre);
	if let Some(n) = track {
		out.push(("audio.track", n.to_string()));
	}
	if let Some(n) = disc {
		out.push(("audio.disc", n.to_string()));
	}
	if let Some(y) = year {
		out.push(("audio.year", y.to_string()));
	}
	if has_cover {
		out.push(("audio.has_cover", "1".to_string()));
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::db::MIGRATIONS;

	fn fresh_db() -> Connection {
		let conn = Connection::open_in_memory().unwrap();
		// Apply migrations directly to keep tests self-contained.
		conn.execute_batch(
			"CREATE TABLE migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
		)
		.unwrap();
		for (v, sql) in MIGRATIONS {
			conn.execute_batch(sql).unwrap();
			conn.execute(
				"INSERT INTO migrations (version, applied_at) VALUES (?1, strftime('%s','now'))",
				[v],
			)
			.unwrap();
		}
		conn
	}

	fn fresh_db_file(path: &Path) -> Connection {
		let conn = Connection::open(path).unwrap();
		conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 200;")
			.unwrap();
		conn.execute_batch(
			"CREATE TABLE migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
		)
		.unwrap();
		for (v, sql) in MIGRATIONS {
			conn.execute_batch(sql).unwrap();
			conn.execute(
				"INSERT INTO migrations (version, applied_at) VALUES (?1, strftime('%s','now'))",
				[v],
			)
			.unwrap();
		}
		conn
	}

	fn register_root(conn: &Connection, path: &Path) -> i64 {
		conn.execute(
			"INSERT INTO library_roots (path, added_at) VALUES (?1, strftime('%s','now'))",
			[path.to_string_lossy()],
		)
		.unwrap();
		conn.last_insert_rowid()
	}

	#[test]
	fn detects_new_files() {
		let tmp = tempfile::tempdir().unwrap();
		std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
		std::fs::write(tmp.path().join("b.txt"), b"world").unwrap();

		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		let r = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(r.files_inserted, 2);
		assert_eq!(r.files_seen, 2);
	}

	#[test]
	fn no_op_rescan_is_unchanged() {
		let tmp = tempfile::tempdir().unwrap();
		std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();
		let r2 = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(r2.files_inserted, 0);
		assert_eq!(r2.files_updated, 0);
		assert_eq!(r2.files_deleted, 0);
	}

	#[test]
	fn detects_renames_via_content_hash() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a.txt");
		std::fs::write(&a, b"some content").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		// Move to a new name; same content, same hash.
		let b = tmp.path().join("renamed.txt");
		std::fs::rename(&a, &b).unwrap();
		let r2 = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(r2.files_renamed, 1, "expected one rename");
		assert_eq!(r2.files_inserted, 0);
		assert_eq!(r2.files_deleted, 0);

		// Row count unchanged, path updated.
		let count: i64 = conn
			.query_row("SELECT COUNT(*) FROM assets WHERE root_id = ?1", [root_id], |r| r.get(0))
			.unwrap();
		assert_eq!(count, 1);
		let path: String = conn
			.query_row(
				"SELECT relative_path FROM assets WHERE root_id = ?1",
				[root_id],
				|r| r.get(0),
			)
			.unwrap();
		assert_eq!(path, "renamed.txt");
	}

	#[test]
	fn detects_deletions() {
		let tmp = tempfile::tempdir().unwrap();
		std::fs::write(tmp.path().join("a.txt"), b"a").unwrap();
		std::fs::write(tmp.path().join("b.txt"), b"b").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		std::fs::remove_file(tmp.path().join("a.txt")).unwrap();
		let r2 = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(r2.files_deleted, 1);
		let count: i64 = conn
			.query_row("SELECT COUNT(*) FROM assets WHERE root_id = ?1", [root_id], |r| r.get(0))
			.unwrap();
		assert_eq!(count, 1);
	}

	#[test]
	fn missing_root_errors_and_preserves_rows() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join("root");
		std::fs::create_dir(&root).unwrap();
		std::fs::write(root.join("a.txt"), b"hello").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, &root);
		scan_root(&conn, root_id, &root).unwrap();
		assert_eq!(row_count(&conn, root_id), 1);

		// Root disappears (disconnected drive / unmounted volume).
		std::fs::remove_dir_all(&root).unwrap();
		let err = scan_root(&conn, root_id, &root).unwrap_err();
		assert!(err.to_string().contains("unavailable"), "unexpected error: {err}");
		assert_eq!(
			row_count(&conn, root_id),
			1,
			"catalog rows survive a missing root"
		);
	}

	#[test]
	fn empty_root_with_existing_rows_is_not_wiped() {
		let tmp = tempfile::tempdir().unwrap();
		std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		// All files gone while the directory still exists (empty mount point or
		// a sync tool clearing the folder mid-scan) — refuse to delete.
		std::fs::remove_file(tmp.path().join("a.txt")).unwrap();
		let err = scan_root(&conn, root_id, tmp.path()).unwrap_err();
		assert!(err.to_string().contains("yielded no files"), "unexpected error: {err}");
		assert_eq!(row_count(&conn, root_id), 1);
	}

	#[test]
	fn empty_new_root_scans_cleanly() {
		let tmp = tempfile::tempdir().unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		let report = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(report.files_seen, 0);
		assert_eq!(row_count(&conn, root_id), 0);
	}

	#[test]
	fn another_connection_can_write_between_scan_batches() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join("root");
		std::fs::create_dir(&root).unwrap();
		for i in 0..(SCAN_WRITE_BATCH + 1) {
			std::fs::write(root.join(format!("f{i:03}.txt")), b"x").unwrap();
		}
		let db_path = tmp.path().join("library.sqlite");
		let conn = fresh_db_file(&db_path);
		let root_id = register_root(&conn, &root);

		let writer_path = db_path.clone();
		let mut batches = 0usize;
		let report = scan_root_with_hook(&conn, root_id, &root, |batch| {
			batches += 1;
			assert_eq!(batch, batches, "hook called once per committed batch");
			let other = Connection::open(&writer_path).unwrap();
			other.execute_batch("PRAGMA busy_timeout = 200;").unwrap();
			other
				.execute(
					"INSERT INTO workspaces (name, type, config, sort_order, created_at)
					 VALUES (?1, 'library', '{}', 0, 0)",
					params![format!("w{batch}")],
				)
				.expect("another connection must be able to write between scan batches");
		})
		.unwrap();

		assert_eq!(report.files_inserted, (SCAN_WRITE_BATCH + 1) as u64);
		assert!(
			batches >= 2,
			"expected at least two write batches, got {batches}"
		);
		let written: i64 = conn
			.query_row("SELECT COUNT(*) FROM workspaces", [], |r| r.get(0))
			.unwrap();
		assert_eq!(written as usize, batches);
		let assets: i64 = conn
			.query_row(
				"SELECT COUNT(*) FROM assets WHERE root_id = ?1",
				[root_id],
				|r| r.get(0),
			)
			.unwrap();
		assert_eq!(assets, SCAN_WRITE_BATCH as i64 + 1);
	}

	#[test]
	fn detects_modifications() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a.txt");
		std::fs::write(&a, b"old content").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		// Bump the mtime artificially so the fast-path check fires modified.
		std::thread::sleep(std::time::Duration::from_millis(1100));
		std::fs::write(&a, b"new content with different length").unwrap();
		let r2 = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(r2.files_updated, 1);
		assert_eq!(r2.files_inserted, 0);
	}

	#[test]
	fn cascades_metadata_on_delete() {
		let tmp = tempfile::tempdir().unwrap();
		std::fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
		// A second file keeps the root non-empty so the scan is allowed to
		// process the deletion (a root with zero files is treated as offline).
		std::fs::write(tmp.path().join("b.txt"), b"world").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		let asset_id: i64 = conn
			.query_row(
				"SELECT id FROM assets WHERE relative_path = 'a.txt'",
				[],
				|r| r.get(0),
			)
			.unwrap();
		conn.execute(
			"INSERT INTO asset_metadata (asset_id, key, value) VALUES (?1, 'k', 'v')",
			[asset_id],
		)
		.unwrap();

		std::fs::remove_file(tmp.path().join("a.txt")).unwrap();
		scan_root(&conn, root_id, tmp.path()).unwrap();

		let md_count: i64 = conn
			.query_row("SELECT COUNT(*) FROM asset_metadata", [], |r| r.get(0))
			.unwrap();
		assert_eq!(md_count, 0);
	}

	#[test]
	fn backfills_metadata_for_unchanged_files_missing_it() {
		// Simulates an asset indexed before an extractor existed: its row has
		// no metadata, the file is unchanged, yet a rescan should re-extract.
		let tmp = tempfile::tempdir().unwrap();
		let png = tmp.path().join("a.png");
		image::RgbaImage::from_pixel(8, 6, image::Rgba([1, 2, 3, 255]))
			.save(&png)
			.unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		let count = |c: &Connection| -> i64 {
			c.query_row(
				"SELECT COUNT(*) FROM asset_metadata WHERE key LIKE 'image.%'",
				[],
				|r| r.get(0),
			)
			.unwrap()
		};
		assert!(count(&conn) >= 2, "first scan extracts width+height");

		// Wipe metadata to mimic a pre-extractor row, then rescan unchanged.
		conn.execute("DELETE FROM asset_metadata", []).unwrap();
		let r2 = scan_root(&conn, root_id, tmp.path()).unwrap();
		assert_eq!(r2.files_updated, 0, "file is unchanged (fast path)");
		assert!(count(&conn) >= 2, "metadata is backfilled on rescan");
	}

	#[test]
	fn extracts_metadata_covers_audio_and_images() {
		assert!(extracts_metadata("flac"));
		assert!(extracts_metadata("m4a"));
		assert!(extracts_metadata("png"));
		assert!(!extracts_metadata("txt"));
		assert!(!extracts_metadata("obj"));
	}

	#[test]
	fn builds_audio_pairs_from_full_tags() {
		let pairs = build_audio_pairs(
			AudioProps {
				duration_secs: 215,
				sample_rate: Some(48000),
				bit_depth: Some(24),
				channels: Some(2),
			},
			Some("Song"),
			Some("Artist"),
			Some("Album"),
			Some("Various Artists"),
			Some("Rock"),
			Some(3),
			Some(1),
			Some(2001),
			true,
		);
		let map: std::collections::HashMap<_, _> = pairs.into_iter().collect();
		assert_eq!(map["audio.title"], "Song");
		assert_eq!(map["audio.artist"], "Artist");
		assert_eq!(map["audio.album"], "Album");
		assert_eq!(map["audio.album_artist"], "Various Artists");
		assert_eq!(map["audio.genre"], "Rock");
		assert_eq!(map["audio.track"], "3");
		assert_eq!(map["audio.disc"], "1");
		assert_eq!(map["audio.year"], "2001");
		assert_eq!(map["audio.duration_secs"], "215");
		assert_eq!(map["audio.sample_rate"], "48000");
		assert_eq!(map["audio.bit_depth"], "24");
		assert_eq!(map["audio.channels"], "2");
		assert_eq!(map["audio.has_cover"], "1");
	}

	#[test]
	fn audio_pairs_skip_empty_zero_and_false() {
		let pairs = build_audio_pairs(
			AudioProps { duration_secs: 0, sample_rate: Some(0), bit_depth: None, channels: None },
			Some("   "),
			None,
			Some("Album"),
			None,
			None,
			None,
			None,
			None,
			false,
		);
		let keys: Vec<_> = pairs.iter().map(|(k, _)| *k).collect();
		assert!(!keys.contains(&"audio.duration_secs"), "zero duration omitted");
		assert!(!keys.contains(&"audio.sample_rate"), "zero sample rate omitted");
		assert!(!keys.contains(&"audio.title"), "whitespace-only title omitted");
		assert!(!keys.contains(&"audio.has_cover"), "no cover omitted");
		assert!(keys.contains(&"audio.album"));
	}

	fn row_count(conn: &Connection, root_id: i64) -> i64 {
		conn.query_row(
			"SELECT COUNT(*) FROM assets WHERE root_id = ?1",
			[root_id],
			|r| r.get(0),
		)
		.unwrap()
	}

	#[test]
	fn targeted_update_modifies_in_place() {
		let tmp = tempfile::tempdir().unwrap();
		let f = tmp.path().join("a.txt");
		std::fs::write(&f, b"hello").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();
		let hash_before: Option<String> = conn
			.query_row(
				"SELECT content_hash FROM assets WHERE root_id = ?1 AND relative_path = 'a.txt'",
				[root_id],
				|r| r.get(0),
			)
			.unwrap();

		// Different length → size differs → detected as a modification.
		std::fs::write(&f, b"hello, a much longer body now").unwrap();
		let report = update_paths(&conn, root_id, tmp.path(), std::slice::from_ref(&f))
			.unwrap()
			.expect("targeted, not fallback");
		assert_eq!(report.files_updated, 1);
		assert_eq!(report.files_inserted, 0);
		assert_eq!(row_count(&conn, root_id), 1);
		let hash_after: Option<String> = conn
			.query_row(
				"SELECT content_hash FROM assets WHERE root_id = ?1 AND relative_path = 'a.txt'",
				[root_id],
				|r| r.get(0),
			)
			.unwrap();
		assert_ne!(hash_before, hash_after, "content hash re-derived");
	}

	#[test]
	fn targeted_update_inserts_new_file() {
		let tmp = tempfile::tempdir().unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		let f = tmp.path().join("new.txt");
		std::fs::write(&f, b"fresh").unwrap();
		let report = update_paths(&conn, root_id, tmp.path(), &[f])
			.unwrap()
			.expect("targeted");
		assert_eq!(report.files_inserted, 1);
		assert_eq!(row_count(&conn, root_id), 1);
	}

	#[test]
	fn targeted_update_deletes_missing() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a.txt");
		let b = tmp.path().join("b.txt");
		std::fs::write(&a, b"a").unwrap();
		std::fs::write(&b, b"b").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		std::fs::remove_file(&a).unwrap();
		let report = update_paths(&conn, root_id, tmp.path(), &[a])
			.unwrap()
			.expect("targeted");
		assert_eq!(report.files_deleted, 1);
		assert_eq!(row_count(&conn, root_id), 1);
	}

	#[test]
	fn targeted_update_handles_rename() {
		let tmp = tempfile::tempdir().unwrap();
		let a = tmp.path().join("a.txt");
		std::fs::write(&a, b"stable content").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();
		let id_before: i64 = conn
			.query_row(
				"SELECT id FROM assets WHERE root_id = ?1 AND relative_path = 'a.txt'",
				[root_id],
				|r| r.get(0),
			)
			.unwrap();

		let b = tmp.path().join("b.txt");
		std::fs::rename(&a, &b).unwrap();
		let report = update_paths(&conn, root_id, tmp.path(), &[a, b])
			.unwrap()
			.expect("targeted");
		assert_eq!(report.files_renamed, 1);
		assert_eq!(report.files_deleted, 0);
		assert_eq!(report.files_inserted, 0);
		assert_eq!(row_count(&conn, root_id), 1, "same row, new path");
		// Identity preserved: same id now at the new path (so tags travel with it).
		let id_after: i64 = conn
			.query_row(
				"SELECT id FROM assets WHERE root_id = ?1 AND relative_path = 'b.txt'",
				[root_id],
				|r| r.get(0),
			)
			.unwrap();
		assert_eq!(id_before, id_after);
	}

	#[test]
	fn targeted_update_falls_back_on_directory() {
		let tmp = tempfile::tempdir().unwrap();
		let sub = tmp.path().join("sub");
		std::fs::create_dir(&sub).unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		// A directory in the change set → None (caller runs a full scan).
		assert!(update_paths(&conn, root_id, tmp.path(), &[sub])
			.unwrap()
			.is_none());
	}

	#[test]
	fn targeted_update_falls_back_on_dir_deletion() {
		let tmp = tempfile::tempdir().unwrap();
		let sub = tmp.path().join("sub");
		std::fs::create_dir(&sub).unwrap();
		std::fs::write(sub.join("x.txt"), b"x").unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		scan_root(&conn, root_id, tmp.path()).unwrap();

		std::fs::remove_dir_all(&sub).unwrap();
		// `sub` is gone but still has a tracked child → None.
		assert!(update_paths(&conn, root_id, tmp.path(), &[sub])
			.unwrap()
			.is_none());
	}

	#[test]
	fn targeted_update_falls_back_when_root_missing() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join("root");
		std::fs::create_dir(&root).unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, &root);
		std::fs::remove_dir_all(&root).unwrap();
		// Missing root → full-scan fallback, which reports the root unavailable.
		assert!(update_paths(&conn, root_id, &root, &[root.join("a.txt")])
			.unwrap()
			.is_none());
	}

	#[test]
	fn targeted_update_falls_back_on_bulk() {
		let tmp = tempfile::tempdir().unwrap();
		let conn = fresh_db();
		let root_id = register_root(&conn, tmp.path());
		let paths: Vec<PathBuf> = (0..MAX_TARGETED_PATHS + 1)
			.map(|i| tmp.path().join(format!("f{i}.txt")))
			.collect();
		assert!(update_paths(&conn, root_id, tmp.path(), &paths)
			.unwrap()
			.is_none());
	}
}
