// SPDX-License-Identifier: AGPL-3.0-or-later
//! Localhost HTTP file server for inline media playback.
//!
//! webkit2gtk's `<video>`/`<audio>` elements on Linux refuse to play through
//! Tauri's custom asset:// URI scheme (MediaError code 4 — SRC_NOT_SUPPORTED)
//! even when the underlying scheme handler serves valid bytes with proper
//! range support. The pragmatic workaround used by most production Tauri-on-
//! Linux media apps is a short-lived HTTP server bound to a random loopback
//! port, used as the `src` for media elements only. Images continue to load
//! through the asset protocol where it works fine.
//!
//! The server binds to `127.0.0.1` (loopback only — never the LAN) and serves
//! one route: `GET /file?path=<urlencoded-absolute-path>&token=<per-launch>`.
//! tower-http's `ServeFile` provides range-request handling and content-type
//! sniffing out of the box.
//!
//! Loopback binding alone is not access control: any local web page can probe
//! localhost ports, and a permissive CORS policy would let it read the
//! response. Two guards close that: every request must carry the random
//! per-launch token (returned to the frontend with the port), and CORS only
//! allows the app's own webview origins so other origins cannot read
//! responses even if they guessed the token.

use axum::{
	extract::{Query, State},
	http::{header, HeaderValue, Method, StatusCode},
	response::{IntoResponse, Response},
	routing::get,
	Router,
};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeFile;

#[derive(Deserialize)]
struct FileQuery {
	path: String,
	#[serde(default)]
	token: String,
}

#[derive(Clone)]
struct ServerState {
	token: Arc<String>,
}

/// Constant-time comparison so a caller cannot learn the token one byte at a
/// time from response timing.
fn token_matches(expected: &str, provided: &str) -> bool {
	let a = expected.as_bytes();
	let b = provided.as_bytes();
	if a.len() != b.len() {
		return false;
	}
	let mut diff = 0u8;
	for (x, y) in a.iter().zip(b.iter()) {
		diff |= x ^ y;
	}
	diff == 0
}

async fn handle(
	State(state): State<ServerState>,
	Query(q): Query<FileQuery>,
	req: axum::extract::Request,
) -> Response {
	if !token_matches(&state.token, &q.token) {
		return (StatusCode::FORBIDDEN, "forbidden").into_response();
	}
	let path = PathBuf::from(&q.path);
	if !path.is_file() {
		return (StatusCode::NOT_FOUND, "no such file").into_response();
	}
	match ServeFile::new(path).oneshot(req).await {
		Ok(r) => r.into_response(),
		Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "io error").into_response(),
	}
}

fn build_app(token: String) -> Router {
	// CORS: the webview's origin (tauri://localhost in prod, http://localhost:5173
	// in dev) is distinct from this server's origin (http://127.0.0.1:<port>), so
	// without CORS headers webkit will taint any canvas drawn from a <video>
	// element backed by this server — `canvas.toDataURL` then throws
	// SecurityError. Allow only the app's own origins rather than any origin:
	// the token is the primary guard, and this keeps a stray origin from
	// reading a response even if it ever learned the token.
	let origins = Vec::from([
		HeaderValue::from_static("tauri://localhost"),
		HeaderValue::from_static("http://tauri.localhost"),
		HeaderValue::from_static("https://tauri.localhost"),
		HeaderValue::from_static("http://localhost:5173"),
		HeaderValue::from_static("http://127.0.0.1:5173"),
	]);
	let cors = CorsLayer::new()
		.allow_origin(origins)
		.allow_methods([Method::GET, Method::HEAD])
		.allow_headers([header::RANGE]);

	Router::new()
		.route("/file", get(handle))
		.layer(cors)
		.with_state(ServerState {
			token: Arc::new(token),
		})
}

/// Port and per-launch access token for the media server.
pub struct MediaServerInfo {
	pub port: u16,
	pub token: String,
}

/// Random per-launch token. `RandomState` is seeded from OS entropy; hashing
/// several fresh samples through blake3 yields 32 unpredictable bytes.
fn generate_token() -> String {
	use std::collections::hash_map::RandomState;
	use std::hash::{BuildHasher, Hasher};
	let mut hasher = blake3::Hasher::new();
	for _ in 0..4 {
		let mut h = RandomState::new().build_hasher();
		h.write_u64(std::process::id() as u64);
		hasher.update(&h.finish().to_le_bytes());
	}
	hasher.finalize().to_hex().to_string()
}

/// Bind synchronously to a random loopback port, return the port and token
/// immediately, and serve in the background on Tauri's tokio runtime. Binding
/// before spawn guarantees the frontend can be told the port before any media
/// URL is constructed.
pub fn spawn() -> std::io::Result<MediaServerInfo> {
	let token = generate_token();
	let app = build_app(token.clone());
	let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
	listener.set_nonblocking(true)?;
	let port = listener.local_addr()?.port();

	tauri::async_runtime::spawn(async move {
		let listener = tokio::net::TcpListener::from_std(listener).unwrap();
		if let Err(e) = axum::serve(listener, app).await {
			tracing::error!("media server: {e}");
		}
	});

	tracing::info!("media server listening on 127.0.0.1:{port}");
	Ok(MediaServerInfo { port, token })
}

#[cfg(test)]
mod tests {
	use super::*;
	use axum::body::Body;
	use axum::http::Request;

	fn block_on<F: std::future::Future>(f: F) -> F::Output {
		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(f)
	}

	#[test]
	fn token_matches_is_exact() {
		assert!(token_matches("abc123", "abc123"));
		assert!(!token_matches("abc123", "abc124"));
		assert!(!token_matches("abc123", "abc"));
		assert!(!token_matches("abc123", ""));
	}

	#[test]
	fn generated_tokens_are_hex_and_unique() {
		let a = generate_token();
		let b = generate_token();
		assert_eq!(a.len(), 64);
		assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
		assert_ne!(a, b);
	}

	fn get(uri: &str) -> Response {
		let app = build_app("secret".to_string());
		let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
		block_on(app.oneshot(req)).unwrap()
	}

	#[test]
	fn rejects_missing_or_wrong_token() {
		let tmp = tempfile::tempdir().unwrap();
		let file = tmp.path().join("clip.mp4");
		std::fs::write(&file, b"data").unwrap();
		let path = file.to_string_lossy();

		let missing = get(&format!("/file?path={path}"));
		assert_eq!(missing.status(), StatusCode::FORBIDDEN);
		let wrong = get(&format!("/file?path={path}&token=nope"));
		assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
	}

	#[test]
	fn serves_with_valid_token_and_404s_missing_file() {
		let tmp = tempfile::tempdir().unwrap();
		let file = tmp.path().join("clip.mp4");
		std::fs::write(&file, b"data").unwrap();
		let path = file.to_string_lossy();

		let ok = get(&format!("/file?path={path}&token=secret"));
		assert_eq!(ok.status(), StatusCode::OK);

		let missing = get("/file?path=/definitely/not/a/real/file&token=secret");
		assert_eq!(missing.status(), StatusCode::NOT_FOUND);
	}
}
