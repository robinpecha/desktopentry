//! niri backend: newline-delimited JSON IPC over the socket at `$NIRI_SOCKET`.
//!
//! One request per connection: write a single-line JSON `Request`, read a
//! single-line reply of the shape `{"Ok":<response>}` or `{"Err":"<message>"}`.

use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

const TOTAL_TIMEOUT: Duration = Duration::from_secs(3);
/// Guards against unbounded buffering if the peer streams data without a newline.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

enum IpcError {
	/// Could not reach the socket at all — the backend is not applicable.
	Connect(String),
	/// Post-connect I/O failure or timeout — the compositor exists but is
	/// unhealthy, so a "no window" conclusion would be unsafe.
	Io(String),
	/// The peer speaks a different protocol shape — fall through to other tiers.
	Protocol(String),
}

impl IpcError {
	fn message(self) -> String {
		match self {
			IpcError::Connect(m) | IpcError::Io(m) | IpcError::Protocol(m) => m,
		}
	}
}

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let socket_path = match std::env::var("NIRI_SOCKET") {
		Ok(path) if !path.is_empty() => path,
		_ => return FocusAttempt::Unavailable("NIRI_SOCKET not set".to_owned()),
	};
	try_focus_at(&socket_path, spec, dry_run)
}

fn try_focus_at(socket_path: &str, spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	// One deadline bounds both round trips (list + activate).
	let deadline = Instant::now() + TOTAL_TIMEOUT;

	let payload = match request(socket_path, &windows_request(), deadline) {
		Ok(payload) => payload,
		Err(IpcError::Io(reason)) => {
			// niri is reachable but wedged — windows may well exist.
			return FocusAttempt::Failed(format!("Windows request: {reason}"));
		}
		Err(e) => return FocusAttempt::Unavailable(format!("Windows request: {}", e.message())),
	};
	let (ids, windows) = match parse_windows(&payload) {
		Ok(parsed) => parsed,
		Err(reason) => return FocusAttempt::Unavailable(format!("Windows reply: {reason}")),
	};

	let Some(index) = matching::pick(&windows, spec) else {
		return FocusAttempt::NoMatch;
	};

	if dry_run {
		let mut lines = vec![format!(
			"would focus: {}",
			matching::describe(&windows[index])
		)];
		for window in &windows {
			lines.push(format!("  - {}", matching::describe(window)));
		}
		return FocusAttempt::Focused(lines.join("\n"));
	}

	match request(socket_path, &focus_window_request(ids[index]), deadline) {
		Ok(_) => FocusAttempt::Focused(matching::describe(&windows[index])),
		Err(e) => FocusAttempt::Failed(format!("FocusWindow action: {}", e.message())),
	}
}

fn windows_request() -> String {
	"\"Windows\"".to_owned()
}

fn focus_window_request(id: u64) -> String {
	serde_json::json!({ "Action": { "FocusWindow": { "id": id } } }).to_string()
}

/// One IPC round trip: connect, send one request line, read one reply line,
/// unwrap the `Ok`/`Err` envelope and return the `Ok` payload.
fn request(socket_path: &str, request: &str, deadline: Instant) -> Result<Value, IpcError> {
	let mut stream = super::connect_unix_with_deadline(std::path::Path::new(socket_path), deadline)
		.map_err(IpcError::Connect)?;
	stream
		.set_write_timeout(Some(remaining(deadline).map_err(IpcError::Io)?))
		.map_err(|e| IpcError::Io(format!("set write timeout: {e}")))?;
	stream
		.write_all(request.as_bytes())
		.and_then(|()| stream.write_all(b"\n"))
		.and_then(|()| stream.flush())
		.map_err(|e| IpcError::Io(format!("write request: {e}")))?;
	// Signal end-of-requests so niri replies and closes promptly.
	let _ = stream.shutdown(Shutdown::Write);
	let line = read_reply_line(&mut stream, deadline).map_err(IpcError::Io)?;
	parse_reply(&line).map_err(IpcError::Protocol)
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
	let left = deadline.saturating_duration_since(Instant::now());
	if left.is_zero() {
		Err("timed out".to_owned())
	} else {
		Ok(left)
	}
}

fn read_reply_line(stream: &mut UnixStream, deadline: Instant) -> Result<String, String> {
	let mut buf = Vec::new();
	let mut chunk = [0u8; 4096];
	loop {
		// Re-arm the timeout each read so a drip-feeding peer cannot extend the deadline.
		stream
			.set_read_timeout(Some(remaining(deadline)?))
			.map_err(|e| format!("set read timeout: {e}"))?;
		match stream.read(&mut chunk) {
			Ok(0) => break,
			Ok(n) => {
				let got_newline = chunk[..n].contains(&b'\n');
				buf.extend_from_slice(&chunk[..n]);
				if got_newline {
					break;
				}
				if buf.len() > MAX_REPLY_BYTES {
					return Err("reply exceeds size limit".to_owned());
				}
			}
			Err(e) if e.kind() == ErrorKind::Interrupted => continue,
			Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
				return Err("timed out reading reply".to_owned());
			}
			Err(e) => return Err(format!("read reply: {e}")),
		}
	}
	let end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
	buf.truncate(end);
	if buf.is_empty() {
		return Err("empty reply".to_owned());
	}
	String::from_utf8(buf).map_err(|_| "reply is not valid UTF-8".to_owned())
}

/// Unwrap the reply envelope: `{"Ok":<response>}` → payload, `{"Err":"…"}` → error.
fn parse_reply(line: &str) -> Result<Value, String> {
	let value: Value =
		serde_json::from_str(line.trim()).map_err(|e| format!("malformed reply JSON: {e}"))?;
	let Some(object) = value.as_object() else {
		return Err(format!("unexpected reply shape: {}", snippet(line)));
	};
	if let Some(err) = object.get("Err") {
		let message = err
			.as_str()
			.map(str::to_owned)
			.unwrap_or_else(|| err.to_string());
		return Err(format!("compositor error: {message}"));
	}
	object
		.get("Ok")
		.cloned()
		.ok_or_else(|| format!("unexpected reply shape: {}", snippet(line)))
}

/// Extract windows from a `Windows` response payload, most recently used first
/// (`focus_timestamp` descending where present — niri >= 26.04 — with the
/// focused window forced to the front as a fallback for older versions).
/// Unknown fields are ignored; null `title`/`app_id` become empty strings;
/// entries without a numeric `id` are skipped since they could not be
/// activated anyway.
fn parse_windows(payload: &Value) -> Result<(Vec<u64>, Vec<TopWindow>), String> {
	let Some(entries) = payload.get("Windows").and_then(Value::as_array) else {
		return Err(format!(
			"missing Windows array in {}",
			snippet(&payload.to_string())
		));
	};
	let mut items: Vec<(u64, TopWindow, Option<(u64, u64)>)> = Vec::with_capacity(entries.len());
	for entry in entries {
		let Some(id) = entry.get("id").and_then(Value::as_u64) else {
			log::debug!(
				"niri: skipping window entry without id: {}",
				snippet(&entry.to_string())
			);
			continue;
		};
		let text = |name: &str| {
			entry
				.get(name)
				.and_then(Value::as_str)
				.unwrap_or_default()
				.to_owned()
		};
		// niri-ipc Timestamp serializes as { "secs": u64, "nanos": u32 }.
		let timestamp = entry.get("focus_timestamp").and_then(|value| {
			Some((
				value.get("secs")?.as_u64()?,
				value.get("nanos")?.as_u64().unwrap_or(0),
			))
		});
		let window = TopWindow {
			stable_key: id,
			app_id: text("app_id"),
			instance: String::new(),
			title: text("title"),
			focused: entry
				.get("is_focused")
				.and_then(Value::as_bool)
				.unwrap_or(false),
		};
		items.push((id, window, timestamp));
	}
	// Stable sort: newest focus first, timestamp-less entries last in server order.
	items.sort_by(|a, b| match (&a.2, &b.2) {
		(Some(x), Some(y)) => y.cmp(x),
		(Some(_), None) => std::cmp::Ordering::Less,
		(None, Some(_)) => std::cmp::Ordering::Greater,
		(None, None) => std::cmp::Ordering::Equal,
	});
	if let Some(position) = items.iter().position(|(_, window, _)| window.focused) {
		let item = items.remove(position);
		items.insert(0, item);
	}
	Ok(items
		.into_iter()
		.map(|(id, window, _)| (id, window))
		.unzip())
}

fn snippet(text: &str) -> String {
	text.chars().take(120).collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn request_serialization() {
		assert_eq!(windows_request(), "\"Windows\"");
		assert_eq!(
			focus_window_request(42),
			r#"{"Action":{"FocusWindow":{"id":42}}}"#
		);
	}

	#[test]
	fn reply_envelope() {
		assert_eq!(
			parse_reply("{\"Ok\":\"Handled\"}\n").unwrap(),
			Value::String("Handled".to_owned())
		);
		let err = parse_reply(r#"{"Err":"no such window"}"#).unwrap_err();
		assert!(err.contains("no such window"), "{err}");
		assert!(parse_reply("garbage").is_err());
		assert!(parse_reply("[1,2]").is_err());
		assert!(parse_reply(r#"{"Something":1}"#).is_err());
	}

	#[test]
	fn windows_reply_parsing() {
		// Canned sample matching niri-ipc 26.4.0 field set, plus tolerated oddities.
		let line = concat!(
			r#"{"Ok":{"Windows":["#,
			r#"{"id":1,"title":"Terminal","app_id":"Alacritty","pid":100,"workspace_id":1,"#,
			r#""is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"pos_in_scrolling_layout":[1,1]}},"#,
			r#"{"id":7,"title":null,"app_id":null,"is_focused":false},"#,
			r#"{"title":"no id"},"#,
			r#"{"id":2,"title":"Inbox — Mozilla Firefox","app_id":"firefox","is_focused":true}"#,
			r#"]}}"#,
		);
		let payload = parse_reply(line).unwrap();
		let (ids, windows) = parse_windows(&payload).unwrap();
		// Focused window first, the rest in server order; the id-less entry is skipped.
		assert_eq!(ids, vec![2, 1, 7]);
		assert_eq!(windows.len(), 3);
		assert!(windows[0].focused);
		assert_eq!(windows[0].app_id, "firefox");
		assert_eq!(windows[1].title, "Terminal");
		assert_eq!(windows[1].instance, "");
		assert_eq!(windows[2].app_id, "");
		assert_eq!(windows[2].title, "");
	}

	/// Mock niri server: accepts `count` connections, each one request line →
	/// one canned reply line ("one request per connection" like the real thing).
	fn mock_server(windows_reply: &'static str, count: usize) -> std::path::PathBuf {
		use std::io::{BufRead, BufReader};
		use std::os::unix::net::UnixListener;

		let dir = std::env::temp_dir().join(format!("niri-mock-{}-{count}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let path = dir.join("niri.sock");
		let _ = std::fs::remove_file(&path);
		let listener = UnixListener::bind(&path).unwrap();
		std::thread::spawn(move || {
			for stream in listener.incoming().take(count) {
				let Ok(mut stream) = stream else { return };
				let mut line = String::new();
				let mut reader = BufReader::new(match stream.try_clone() {
					Ok(clone) => clone,
					Err(_) => return,
				});
				if reader.read_line(&mut line).is_err() {
					return;
				}
				let reply = if line.trim() == "\"Windows\"" {
					windows_reply
				} else if line.contains("\"FocusWindow\"") && line.contains("\"id\":2") {
					"{\"Ok\":\"Handled\"}"
				} else {
					"{\"Err\":\"unexpected request\"}"
				};
				let _ = stream.write_all(reply.as_bytes());
				let _ = stream.write_all(b"\n");
			}
		});
		path
	}

	fn spec(candidate: &str) -> MatchSpec {
		MatchSpec {
			candidates: vec![candidate.to_owned()],
			substring_ok: true,
			match_title: false,
			cycle: false,
		}
	}

	const MOCK_WINDOWS: &str = concat!(
		r#"{"Ok":{"Windows":["#,
		r#"{"id":1,"title":"shell","app_id":"kitty","is_focused":true},"#,
		r#"{"id":2,"title":"Inbox","app_id":"firefox","is_focused":false}"#,
		r#"]}}"#,
	);

	#[test]
	fn end_to_end_against_mock_server() {
		let path = mock_server(MOCK_WINDOWS, 4);
		let socket = path.to_str().unwrap();

		match try_focus_at(socket, &spec("firefox"), true) {
			FocusAttempt::Focused(description) => {
				let mut lines = description.lines();
				assert_eq!(lines.next().unwrap(), "would focus: \"Inbox\" (firefox)");
				// Focused window is listed first.
				assert_eq!(lines.next().unwrap(), "  - \"shell\" (kitty, focused)");
				assert_eq!(lines.next().unwrap(), "  - \"Inbox\" (firefox)");
			}
			_ => panic!("expected Focused in dry run"),
		}

		match try_focus_at(socket, &spec("firefox"), false) {
			FocusAttempt::Focused(description) => {
				assert_eq!(description, "\"Inbox\" (firefox)");
			}
			_ => panic!("expected Focused"),
		}

		assert!(matches!(
			try_focus_at(socket, &spec("nosuchapp"), false),
			FocusAttempt::NoMatch
		));

		let _ = std::fs::remove_file(&path);
		// Connection refused / missing socket must fail fast as Unavailable.
		assert!(matches!(
			try_focus_at(socket, &spec("firefox"), false),
			FocusAttempt::Unavailable(_)
		));
	}

	#[test]
	fn activation_error_is_failed() {
		// Window id 1 → mock replies Err to the FocusWindow request.
		let path = mock_server(
			r#"{"Ok":{"Windows":[{"id":1,"title":"shell","app_id":"kitty","is_focused":false}]}}"#,
			2,
		);
		let socket = path.to_str().unwrap();
		match try_focus_at(socket, &spec("kitty"), false) {
			FocusAttempt::Failed(reason) => {
				assert!(reason.contains("unexpected request"), "{reason}")
			}
			_ => panic!("expected Failed"),
		}
		let _ = std::fs::remove_file(&path);
	}

	#[test]
	fn windows_are_mru_ordered_by_focus_timestamp() {
		let payload = serde_json::json!({ "Windows": [
			{ "id": 1, "title": "old", "app_id": "a", "is_focused": false,
				"focus_timestamp": { "secs": 100, "nanos": 0 } },
			{ "id": 2, "title": "newest", "app_id": "b", "is_focused": true,
				"focus_timestamp": { "secs": 300, "nanos": 5 } },
			{ "id": 3, "title": "middle", "app_id": "c", "is_focused": false,
				"focus_timestamp": { "secs": 200, "nanos": 0 } },
			{ "id": 4, "title": "no timestamp", "app_id": "d", "is_focused": false },
		]});
		let (ids, windows) = parse_windows(&payload).unwrap();
		assert_eq!(ids, vec![2, 3, 1, 4]);
		assert!(windows[0].focused);
		assert_eq!(windows[0].stable_key, 2);
	}

	#[test]
	fn windows_reply_wrong_shape() {
		assert!(parse_windows(&serde_json::json!({ "Outputs": {} })).is_err());
		assert!(parse_windows(&serde_json::json!({ "Windows": 3 })).is_err());
		let (ids, windows) = parse_windows(&serde_json::json!({ "Windows": [] })).unwrap();
		assert!(ids.is_empty() && windows.is_empty());
	}
}
