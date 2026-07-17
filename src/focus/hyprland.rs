//! Hyprland IPC backend: list clients and focus by address over `.socket.sock`.
//!
//! One connection per request (like hyprctl): connect, write the request string,
//! read the reply to EOF. Since v0.55 the running instance may use either the
//! classic hyprlang config or the new Lua config, and the `dispatch` payload
//! syntax differs between the two — probe with `status` and branch.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

/// Total wall-clock budget for all IPC requests in one `try_focus` call.
const TOTAL_BUDGET: Duration = Duration::from_secs(3);
const MAX_REPLY: usize = 4 * 1024 * 1024;

enum IpcError {
	Connect(String),
	Io(String),
}

impl IpcError {
	fn message(self) -> String {
		match self {
			IpcError::Connect(msg) | IpcError::Io(msg) => msg,
		}
	}
}

fn socket_path() -> Option<PathBuf> {
	let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
	let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
	if signature.is_empty() || runtime_dir.is_empty() {
		return None;
	}
	Some(
		PathBuf::from(runtime_dir)
			.join("hypr")
			.join(signature)
			.join(".socket.sock"),
	)
}

fn remaining(deadline: Instant) -> Result<Duration, IpcError> {
	let left = deadline.saturating_duration_since(Instant::now());
	if left.is_zero() {
		Err(IpcError::Io("IPC deadline exceeded".to_owned()))
	} else {
		Ok(left)
	}
}

/// Send one request on a fresh connection and read the reply to EOF,
/// never blocking past `deadline`.
fn request(socket: &Path, payload: &str, deadline: Instant) -> Result<String, IpcError> {
	let mut stream =
		super::connect_unix_with_deadline(socket, deadline).map_err(IpcError::Connect)?;

	stream
		.set_write_timeout(Some(remaining(deadline)?))
		.map_err(|e| IpcError::Io(format!("set write timeout: {e}")))?;
	stream
		.write_all(payload.as_bytes())
		.map_err(|e| IpcError::Io(format!("write request: {e}")))?;

	let mut reply = Vec::new();
	let mut chunk = [0u8; 8192];
	loop {
		stream
			.set_read_timeout(Some(remaining(deadline)?))
			.map_err(|e| IpcError::Io(format!("set read timeout: {e}")))?;
		match stream.read(&mut chunk) {
			Ok(0) => break,
			Ok(n) => {
				reply.extend_from_slice(&chunk[..n]);
				if reply.len() > MAX_REPLY {
					return Err(IpcError::Io("reply exceeds size limit".to_owned()));
				}
			}
			Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
			Err(e)
				if e.kind() == std::io::ErrorKind::WouldBlock
					|| e.kind() == std::io::ErrorKind::TimedOut =>
			{
				return Err(IpcError::Io("timed out reading reply".to_owned()));
			}
			Err(e) => return Err(IpcError::Io(format!("read reply: {e}"))),
		}
	}
	Ok(String::from_utf8_lossy(&reply).into_owned())
}

/// Tolerant subset of a `j/clients` element; Hyprland adds/removes fields
/// between releases, so everything defaults and unknown fields are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Client {
	address: String,
	class: String,
	#[serde(rename = "initialClass")]
	initial_class: String,
	title: String,
	#[serde(rename = "focusHistoryID")]
	focus_history_id: Option<i64>,
	mapped: Option<bool>,
}

/// The address must round-trip verbatim into the dispatch payload (it is
/// exact-compared server-side and, in Lua mode, spliced into a Lua string),
/// so accept only the `0x<hex>` shape `j/clients` emits.
fn valid_address(address: &str) -> bool {
	address
		.strip_prefix("0x")
		.is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Stable per-window key for cycling: the client address is a pointer value,
/// so the hex digits themselves are the identity.
fn address_key(address: &str) -> u64 {
	let hex = address.strip_prefix("0x").unwrap_or(address);
	u64::from_str_radix(hex, 16).unwrap_or_else(|_| {
		use std::hash::{Hash, Hasher};
		let mut hasher = std::collections::hash_map::DefaultHasher::new();
		address.hash(&mut hasher);
		hasher.finish()
	})
}

/// Extract the focused window's address from `j/activewindow` (an empty JSON
/// object when nothing is focused).
fn active_window_address(json: &str) -> Option<String> {
	#[derive(Default, Deserialize)]
	#[serde(default)]
	struct ActiveWindow {
		address: String,
	}
	let active: ActiveWindow = serde_json::from_str(json).ok()?;
	if valid_address(&active.address) {
		Some(active.address)
	} else {
		None
	}
}

/// Parse `j/clients` output into `(window, address)` pairs, most recently
/// focused first. `focusHistoryID` 0 only means *most recently* focused (it
/// stays 0 when no window has focus), so the focused flag comes from the
/// `j/activewindow` address when available.
fn parse_clients(
	json: &str,
	active_address: Option<&str>,
) -> Result<Vec<(TopWindow, String)>, String> {
	let mut clients: Vec<Client> =
		serde_json::from_str(json).map_err(|e| format!("unexpected clients JSON: {e}"))?;

	clients.retain(|client| {
		if !valid_address(&client.address) {
			log::debug!(
				"hyprland: skipping client with bad address {:?}",
				client.address
			);
			return false;
		}
		client.mapped.unwrap_or(true)
	});
	clients.sort_by_key(|client| match client.focus_history_id {
		Some(id) if id >= 0 => id,
		_ => i64::MAX,
	});

	Ok(clients
		.into_iter()
		.map(|client| {
			let app_id = if client.class.is_empty() {
				client.initial_class.clone()
			} else {
				client.class.clone()
			};
			let instance = if client.initial_class != app_id {
				client.initial_class
			} else {
				String::new()
			};
			let window = TopWindow {
				stable_key: address_key(&client.address),
				app_id,
				instance,
				title: client.title,
				focused: match active_address {
					Some(active) => client.address == active,
					None => client.focus_history_id == Some(0),
				},
			};
			(window, client.address)
		})
		.collect())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ConfigMode {
	Hyprlang,
	Lua,
}

/// `status` was added in v0.55.0 alongside the Lua config; older instances
/// reply `unknown request`, which safely falls through to hyprlang syntax.
fn config_mode_from_status(reply: &str) -> ConfigMode {
	if reply.contains("configProvider: lua") {
		ConfigMode::Lua
	} else {
		ConfigMode::Hyprlang
	}
}

fn dispatch_request(mode: ConfigMode, address: &str) -> String {
	match mode {
		ConfigMode::Hyprlang => format!("dispatch focuswindow address:{address}"),
		// In Lua mode the payload is evaluated as `return hl.dispatch(<payload>)`,
		// so it must be a Lua expression producing a dispatcher object.
		ConfigMode::Lua => format!("dispatch hl.dsp.focus({{ window = \"address:{address}\" }})"),
	}
}

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let Some(socket) = socket_path() else {
		return FocusAttempt::Unavailable(
			"HYPRLAND_INSTANCE_SIGNATURE or XDG_RUNTIME_DIR not set".to_owned(),
		);
	};
	if !socket.exists() {
		return FocusAttempt::Unavailable(format!("no socket at {}", socket.display()));
	}
	let deadline = Instant::now() + TOTAL_BUDGET;

	let reply = match request(&socket, "j/clients", deadline) {
		Ok(reply) => reply,
		// Connection refused likely means a stale socket dir — not our session.
		Err(IpcError::Connect(msg)) => return FocusAttempt::Unavailable(msg),
		Err(IpcError::Io(msg)) => return FocusAttempt::Failed(format!("clients request: {msg}")),
	};
	let active = match request(&socket, "j/activewindow", deadline) {
		Ok(reply) => active_window_address(&reply),
		Err(e) => {
			log::debug!(
				"hyprland: activewindow probe failed ({}); falling back to focusHistoryID",
				e.message()
			);
			None
		}
	};
	let windows = match parse_clients(&reply, active.as_deref()) {
		Ok(windows) => windows,
		Err(msg) => return FocusAttempt::Failed(msg),
	};
	log::debug!("hyprland: {} mapped clients", windows.len());

	let Some(index) = matching::pick(
		&windows.iter().map(|(w, _)| w.clone()).collect::<Vec<_>>(),
		spec,
	) else {
		return FocusAttempt::NoMatch;
	};
	let (window, address) = &windows[index];

	if dry_run {
		let mut lines = vec![format!("would focus: {}", matching::describe(window))];
		for (seen, _) in &windows {
			lines.push(format!("  - {}", matching::describe(seen)));
		}
		return FocusAttempt::Focused(lines.join("\n"));
	}

	let mode = match request(&socket, "status", deadline) {
		Ok(reply) => config_mode_from_status(&reply),
		Err(e) => return FocusAttempt::Failed(format!("status request: {}", e.message())),
	};
	log::debug!("hyprland: config mode {mode:?}, focusing {address}");

	match request(&socket, &dispatch_request(mode, address), deadline) {
		Ok(reply) if reply.trim() == "ok" => FocusAttempt::Focused(matching::describe(window)),
		Ok(reply) => FocusAttempt::Failed(format!("dispatch replied: {}", reply.trim())),
		Err(e) => FocusAttempt::Failed(format!("dispatch request: {}", e.message())),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dispatch_string_hyprlang() {
		assert_eq!(
			dispatch_request(ConfigMode::Hyprlang, "0x55e3a2b4c1d0"),
			"dispatch focuswindow address:0x55e3a2b4c1d0"
		);
	}

	#[test]
	fn dispatch_string_lua() {
		assert_eq!(
			dispatch_request(ConfigMode::Lua, "0x55e3a2b4c1d0"),
			"dispatch hl.dsp.focus({ window = \"address:0x55e3a2b4c1d0\" })"
		);
	}

	#[test]
	fn config_mode_detection() {
		assert_eq!(
			config_mode_from_status("configProvider: lua\nbackend: drm\n"),
			ConfigMode::Lua
		);
		assert_eq!(
			config_mode_from_status("configProvider: hyprlang\nbackend: drm\n"),
			ConfigMode::Hyprlang
		);
		// Hyprland <= 0.54 has no `status` command and thus no Lua mode.
		assert_eq!(
			config_mode_from_status("unknown request"),
			ConfigMode::Hyprlang
		);
	}

	#[test]
	fn address_validation() {
		assert!(valid_address("0x55e3a2b4c1d0"));
		assert!(!valid_address("0x"));
		assert!(!valid_address("55e3a2b4c1d0"));
		assert!(!valid_address("0x55e3\" }); evil"));
	}

	// Shaped like Hyprland v0.55.4 `j/clients` output (extra fields must be ignored).
	const CLIENTS_SAMPLE: &str = r#"[
		{
			"address": "0x55e3a2b4c1d0",
			"mapped": true,
			"hidden": false,
			"visible": true,
			"acceptsInput": true,
			"at": [10, 10],
			"size": [800, 600],
			"workspace": {"id": 1, "name": "1"},
			"floating": false,
			"monitor": 0,
			"class": "firefox",
			"title": "Example — Mozilla Firefox",
			"initialClass": "firefox",
			"initialTitle": "Mozilla Firefox",
			"pid": 1234,
			"xwayland": false,
			"pinned": false,
			"fullscreen": 0,
			"fullscreenClient": 0,
			"overFullscreen": false,
			"grouped": [],
			"tags": [],
			"swallowing": "0x0",
			"focusHistoryID": 1,
			"inhibitingIdle": false,
			"xdgTag": "",
			"xdgDescription": "",
			"contentType": "none",
			"stableId": "abc"
		},
		{
			"address": "0x55e3a2b4c2e0",
			"mapped": true,
			"class": "kitty",
			"initialClass": "kitty-init",
			"title": "~",
			"pid": 2345,
			"xwayland": false,
			"focusHistoryID": 0
		},
		{
			"address": "0x55e3a2b4c3f0",
			"mapped": false,
			"class": "unmapped-app",
			"initialClass": "unmapped-app",
			"title": "should be skipped",
			"focusHistoryID": 2
		},
		{
			"address": "0x55e3a2b4c4a0",
			"mapped": true,
			"class": "",
			"initialClass": "steam",
			"title": "Steam",
			"focusHistoryID": -1
		}
	]"#;

	#[test]
	fn active_window_address_parsing() {
		assert_eq!(active_window_address("{}"), None);
		assert_eq!(active_window_address("unknown request"), None);
		assert_eq!(
			active_window_address(r#"{"address": "0x55e3a2b4c1d0", "class": "firefox"}"#),
			Some("0x55e3a2b4c1d0".to_owned())
		);
	}

	#[test]
	fn parse_clients_focus_from_active_address() {
		let windows =
			parse_clients(CLIENTS_SAMPLE, Some("0x55e3a2b4c1d0")).expect("sample must parse");
		let focused: Vec<&str> = windows
			.iter()
			.filter(|(w, _)| w.focused)
			.map(|(_, a)| a.as_str())
			.collect();
		assert_eq!(
			focused,
			vec!["0x55e3a2b4c1d0"],
			"only the active window is focused, not focusHistoryID 0"
		);
	}

	#[test]
	fn stable_keys_from_addresses() {
		let windows = parse_clients(CLIENTS_SAMPLE, None).expect("sample must parse");
		assert_eq!(windows[0].0.stable_key, 0x55e3a2b4c2e0);
		assert_eq!(windows[1].0.stable_key, 0x55e3a2b4c1d0);
	}

	#[test]
	fn parse_clients_sample() {
		let windows = parse_clients(CLIENTS_SAMPLE, None).expect("sample must parse");
		assert_eq!(windows.len(), 3, "unmapped client must be skipped");

		// Sorted most-recently-used first: focusHistoryID 0, 1, then negative last.
		let (kitty, kitty_address) = &windows[0];
		assert_eq!(kitty.app_id, "kitty");
		assert_eq!(kitty.instance, "kitty-init");
		assert!(kitty.focused);
		assert_eq!(kitty_address, "0x55e3a2b4c2e0");

		let (firefox, _) = &windows[1];
		assert_eq!(firefox.app_id, "firefox");
		assert_eq!(
			firefox.instance, "",
			"matching initialClass leaves instance empty"
		);
		assert_eq!(firefox.title, "Example — Mozilla Firefox");
		assert!(!firefox.focused);

		let (steam, _) = &windows[2];
		assert_eq!(
			steam.app_id, "steam",
			"empty class falls back to initialClass"
		);
		assert_eq!(
			steam.instance, "",
			"fallback must not duplicate into instance"
		);
		assert!(!steam.focused);
	}

	#[test]
	fn parse_clients_rejects_garbage() {
		assert!(parse_clients("unknown request", None).is_err());
		assert!(parse_clients("{}", None).is_err());
	}

	#[test]
	fn request_roundtrip_over_unix_socket() {
		let dir = std::env::temp_dir().join(format!("hypr-test-{}", std::process::id()));
		std::fs::create_dir_all(&dir).expect("create test dir");
		let path = dir.join("roundtrip.sock");
		let _ = std::fs::remove_file(&path);
		let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind test socket");

		let server = std::thread::spawn(move || {
			let (mut stream, _) = listener.accept().expect("accept");
			let mut buf = [0u8; 256];
			let n = stream.read(&mut buf).expect("server read");
			assert_eq!(&buf[..n], b"status");
			// Write in two chunks so the client must read to EOF.
			stream.write_all(b"configProvider: ").expect("server write");
			stream.write_all(b"hyprlang\n").expect("server write");
		});

		let deadline = Instant::now() + TOTAL_BUDGET;
		let reply = request(&path, "status", deadline).map_err(IpcError::message);
		assert_eq!(reply, Ok("configProvider: hyprlang\n".to_owned()));
		server.join().expect("server thread");
		let _ = std::fs::remove_file(&path);
	}

	#[test]
	fn request_respects_deadline() {
		let dir = std::env::temp_dir().join(format!("hypr-test-{}", std::process::id()));
		std::fs::create_dir_all(&dir).expect("create test dir");
		let path = dir.join("stall.sock");
		let _ = std::fs::remove_file(&path);
		let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind test socket");

		// Accept but never reply; the client must give up at the deadline.
		let server = std::thread::spawn(move || listener.accept().map(|(s, _)| s));

		let deadline = Instant::now() + Duration::from_millis(200);
		let start = Instant::now();
		let result = request(&path, "j/clients", deadline);
		assert!(result.is_err());
		assert!(start.elapsed() < Duration::from_secs(2));
		drop(server.join());
		let _ = std::fs::remove_file(&path);
	}
}
