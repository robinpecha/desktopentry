//! Generic X11/EWMH focus backend, also used as the XWayland last resort.
//!
//! Lists toplevels from root `_NET_CLIENT_LIST_STACKING` (fallback `_NET_CLIENT_LIST`)
//! and activates via a `_NET_ACTIVE_WINDOW` client message with source indication 2
//! (pager / direct user action) and a fresh server timestamp. Source 2 plus a real
//! timestamp is what makes mutter, KWin, i3 and xfwm4 actually focus, raise,
//! unminimize and switch workspaces instead of just flagging demands-attention.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::properties::WmClass;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
	Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask,
	GetPropertyReply, PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

const X_TIMEOUT: Duration = Duration::from_secs(3);

/// Worker/caller handshake: the abandoned worker must never activate a window
/// after the caller has already reported the attempt as timed out (the caller
/// may launch the app in response, and a late activation would steal focus).
const STAGE_LISTING: u8 = 0;
const STAGE_ACTIVATING: u8 = 1;
const STAGE_ABANDONED: u8 = 2;

x11rb::atom_manager! {
	Atoms:
	AtomsCookie {
		_NET_SUPPORTING_WM_CHECK,
		_NET_CLIENT_LIST,
		_NET_CLIENT_LIST_STACKING,
		_NET_ACTIVE_WINDOW,
		_NET_WM_NAME,
		UTF8_STRING,
	}
}

/// An entry of the window list with the X identifiers needed for activation.
struct XWindow {
	id: Window,
	root: Window,
}

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	// RustConnection's blocking reads have no deadline, so run the whole X session on
	// a helper thread bounded by recv_timeout; a wedged server only leaks the thread.
	let spec = spec.clone();
	let stage = Arc::new(AtomicU8::new(STAGE_LISTING));
	let stage_seen = Arc::clone(&stage);
	let (tx, rx) = mpsc::channel();
	std::thread::spawn(move || {
		let _ = tx.send(run(&spec, dry_run, &stage));
	});
	match rx.recv_timeout(X_TIMEOUT) {
		Ok(attempt) => attempt,
		Err(_) => {
			// Mark the attempt abandoned; if the worker already won the race into
			// the activation stage, the window likely exists (and may yet get
			// focused), so the caller must not launch a duplicate.
			match stage_seen.compare_exchange(
				STAGE_LISTING,
				STAGE_ABANDONED,
				Ordering::AcqRel,
				Ordering::Acquire,
			) {
				Ok(_) => FocusAttempt::Unavailable("X server did not respond within 3s".to_owned()),
				Err(_) => FocusAttempt::Failed(
					"timed out waiting for the X server during activation".to_owned(),
				),
			}
		}
	}
}

fn run(spec: &MatchSpec, dry_run: bool, stage: &AtomicU8) -> FocusAttempt {
	let (conn, _screen) = match x11rb::connect(None) {
		Ok(connected) => connected,
		Err(error) => {
			return FocusAttempt::Unavailable(format!("cannot connect to X server: {error}"));
		}
	};

	let atoms = match Atoms::new(&conn)
		.map_err(|e| e.to_string())
		.and_then(|cookie| cookie.reply().map_err(|e| e.to_string()))
	{
		Ok(atoms) => atoms,
		Err(error) => {
			return FocusAttempt::Unavailable(format!("cannot intern atoms: {error}"));
		}
	};

	if !conn
		.setup()
		.roots
		.iter()
		.any(|screen| ewmh_wm_present(&conn, &atoms, screen.root))
	{
		return FocusAttempt::Unavailable("no EWMH window manager on this display".to_owned());
	}

	let (windows, handles) = match list_windows(&conn, &atoms) {
		Ok(listed) => listed,
		Err(reason) => return FocusAttempt::Unavailable(reason),
	};
	log::debug!(
		"x11: {} toplevel window(s) across {} screen(s)",
		windows.len(),
		conn.setup().roots.len()
	);

	let Some(picked) = matching::pick(&windows, spec) else {
		return FocusAttempt::NoMatch;
	};

	if dry_run {
		let mut lines = vec![format!(
			"would focus: {}",
			matching::describe(&windows[picked])
		)];
		for window in &windows {
			lines.push(format!("  - {}", matching::describe(window)));
		}
		return FocusAttempt::Focused(lines.join("\n"));
	}

	// A worker abandoned by the caller must stop before touching desktop state.
	if stage
		.compare_exchange(
			STAGE_LISTING,
			STAGE_ACTIVATING,
			Ordering::AcqRel,
			Ordering::Acquire,
		)
		.is_err()
	{
		return FocusAttempt::Failed("attempt was abandoned before activation".to_owned());
	}
	let handle = &handles[picked];
	log::debug!("x11: activating window 0x{:x}", handle.id);
	match activate(&conn, &atoms, handle.id, handle.root) {
		Ok(()) => FocusAttempt::Focused(matching::describe(&windows[picked])),
		Err(reason) => FocusAttempt::Failed(reason),
	}
}

/// Only trust this backend when a live EWMH window manager announces itself:
/// the `_NET_SUPPORTING_WM_CHECK` child window must still exist and point back
/// at itself, otherwise the root property is a leftover from a dead WM.
fn ewmh_wm_present(conn: &RustConnection, atoms: &Atoms, root: Window) -> bool {
	let Some(check) = window_property(conn, root, atoms._NET_SUPPORTING_WM_CHECK) else {
		return false;
	};
	window_property(conn, check, atoms._NET_SUPPORTING_WM_CHECK) == Some(check)
}

/// Read a single WINDOW-valued property, treating errors and 0/None as absent.
fn window_property(conn: &RustConnection, window: Window, property: Atom) -> Option<Window> {
	conn.get_property(false, window, property, AtomEnum::WINDOW, 0, 1)
		.ok()?
		.reply()
		.ok()?
		.value32()?
		.next()
		.filter(|&w| w != 0)
}

/// List all managed toplevels of every screen, topmost/newest first.
fn list_windows(
	conn: &RustConnection,
	atoms: &Atoms,
) -> Result<(Vec<TopWindow>, Vec<XWindow>), String> {
	let mut windows = Vec::new();
	let mut handles = Vec::new();
	let mut any_list = false;

	for screen in &conn.setup().roots {
		let root = screen.root;
		let Some(ids) = client_list(conn, atoms, root) else {
			continue;
		};
		any_list = true;
		let active = window_property(conn, root, atoms._NET_ACTIVE_WINDOW);

		// Pipeline all property requests before reading any reply: one roundtrip.
		let mut cookies = Vec::new();
		for &id in &ids {
			let class = WmClass::get(conn, id).map_err(|e| format!("X connection lost: {e}"))?;
			let net_name = conn
				.get_property(false, id, atoms._NET_WM_NAME, atoms.UTF8_STRING, 0, 1024)
				.map_err(|e| format!("X connection lost: {e}"))?;
			let wm_name = conn
				.get_property(false, id, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024)
				.map_err(|e| format!("X connection lost: {e}"))?;
			cookies.push((id, class, net_name, wm_name));
		}

		for (id, class, net_name, wm_name) in cookies {
			// Windows can vanish between listing and property fetch (BadWindow): skip.
			let class = match class.reply() {
				Ok(class) => class,
				Err(ReplyError::X11Error(_)) => continue,
				Err(ReplyError::ConnectionError(e)) => {
					return Err(format!("X connection lost: {e}"));
				}
			};
			let (net_name, wm_name) = match (net_name.reply(), wm_name.reply()) {
				(Ok(net_name), Ok(wm_name)) => (net_name, wm_name),
				(Err(ReplyError::ConnectionError(e)), _)
				| (_, Err(ReplyError::ConnectionError(e))) => {
					return Err(format!("X connection lost: {e}"));
				}
				_ => continue,
			};

			let (instance, app_id) = match &class {
				Some(class) => (
					String::from_utf8_lossy(class.instance()).into_owned(),
					String::from_utf8_lossy(class.class()).into_owned(),
				),
				None => (String::new(), String::new()),
			};
			windows.push(TopWindow {
				stable_key: u64::from(id),
				app_id,
				instance,
				title: decode_title(&net_name, &wm_name),
				focused: active == Some(id),
			});
			handles.push(XWindow { id, root });
		}
	}

	if any_list {
		Ok((windows, handles))
	} else {
		Err("window manager does not publish _NET_CLIENT_LIST".to_owned())
	}
}

/// Read the window ids of a root, preferring stacking order over mapping order.
/// `None` means the root has no client-list property at all (listing not covered);
/// an existing but empty list is authoritative and yields an empty Vec.
fn client_list(conn: &RustConnection, atoms: &Atoms, root: Window) -> Option<Vec<Window>> {
	for atom in [atoms._NET_CLIENT_LIST_STACKING, atoms._NET_CLIENT_LIST] {
		let Ok(cookie) = conn.get_property(false, root, atom, AtomEnum::WINDOW, 0, u32::MAX) else {
			continue;
		};
		let Ok(reply) = cookie.reply() else {
			continue;
		};
		if reply.type_ != u32::from(AtomEnum::NONE) {
			return Some(ids_topmost_first(&reply));
		}
	}
	None
}

/// EWMH `_NET_CLIENT_LIST_STACKING` is bottom-to-top and `_NET_CLIENT_LIST` is
/// oldest-first, so reversing yields topmost/newest first as `pick` prefers.
fn ids_topmost_first(reply: &GetPropertyReply) -> Vec<Window> {
	let mut ids: Vec<Window> = reply.value32().map(Iterator::collect).unwrap_or_default();
	ids.reverse();
	ids
}

/// Prefer `_NET_WM_NAME` (always UTF-8); fall back to legacy `WM_NAME`, which is
/// Latin-1 per ICCCM but written as UTF-8 by some clients.
fn decode_title(net_wm_name: &GetPropertyReply, wm_name: &GetPropertyReply) -> String {
	if net_wm_name.format == 8 && !net_wm_name.value.is_empty() {
		return String::from_utf8_lossy(&net_wm_name.value).into_owned();
	}
	match std::str::from_utf8(&wm_name.value) {
		Ok(title) => title.to_owned(),
		Err(_) => wm_name.value.iter().map(|&b| b as char).collect(),
	}
}

fn activate(
	conn: &RustConnection,
	atoms: &Atoms,
	target: Window,
	root: Window,
) -> Result<(), String> {
	// A fresh timestamp (never 0) passes focus-stealing prevention and lets the WM
	// switch workspaces itself (mutter only does that for timestamp != 0).
	let timestamp = fresh_server_timestamp(conn, root)?;
	let current_active = window_property(conn, root, atoms._NET_ACTIVE_WINDOW).unwrap_or(0);
	let event = activation_event(atoms._NET_ACTIVE_WINDOW, target, timestamp, current_active);
	conn.send_event(
		false,
		root,
		EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
		event,
	)
	.map_err(|e| format!("sending _NET_ACTIVE_WINDOW: {e}"))?
	.check()
	.map_err(|e| format!("sending _NET_ACTIVE_WINDOW: {e}"))?;
	// ICCCM Iconic-to-Normal belt-and-braces (a no-op on mapped windows); this also
	// surfaces BadWindow if the target vanished after listing.
	conn.map_window(target)
		.map_err(|e| format!("mapping window: {e}"))?
		.check()
		.map_err(|e| format!("window vanished during activation: {e}"))?;
	Ok(())
}

/// The `_NET_ACTIVE_WINDOW` message: data.l = [source indication (2 = pager /
/// direct user action), timestamp, requestor's currently active window, 0, 0].
fn activation_event(
	atom: Atom,
	target: Window,
	timestamp: u32,
	current_active: Window,
) -> ClientMessageEvent {
	ClientMessageEvent::new(32, target, atom, [2, timestamp, current_active, 0, 0])
}

/// ICCCM §2.1: a zero-length append to a property yields the current server time
/// in the resulting PropertyNotify event. Uses a scratch InputOnly window that is
/// never mapped, so nothing becomes visible and no real window is touched.
fn fresh_server_timestamp(conn: &RustConnection, root: Window) -> Result<u32, String> {
	let error = |e: &dyn std::fmt::Display| format!("fetching server timestamp: {e}");
	let win = conn.generate_id().map_err(|e| error(&e))?;
	conn.create_window(
		x11rb::COPY_DEPTH_FROM_PARENT,
		win,
		root,
		-1,
		-1,
		1,
		1,
		0,
		WindowClass::INPUT_ONLY,
		x11rb::COPY_FROM_PARENT,
		&CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
	)
	.map_err(|e| error(&e))?;
	let result = (|| {
		conn.change_property(
			PropMode::APPEND,
			win,
			AtomEnum::WM_NAME,
			AtomEnum::STRING,
			8,
			0,
			&[],
		)
		.map_err(|e| error(&e))?;
		conn.flush().map_err(|e| error(&e))?;
		loop {
			match conn.wait_for_event() {
				Ok(Event::PropertyNotify(notify)) if notify.window == win => {
					return Ok(notify.time);
				}
				// An error event here means one of our own requests above failed.
				Ok(Event::Error(e)) => return Err(error(&format!("{e:?}"))),
				Ok(_) => {}
				Err(e) => return Err(error(&e)),
			}
		}
	})();
	let _ = conn.destroy_window(win);
	let _ = conn.flush();
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	fn prop_reply(format: u8, type_: u32, value: Vec<u8>) -> GetPropertyReply {
		let unit = usize::from(format / 8).max(1);
		GetPropertyReply {
			format,
			sequence: 0,
			length: 0,
			type_,
			bytes_after: 0,
			value_len: (value.len() / unit) as u32,
			value,
		}
	}

	#[test]
	fn stacking_list_is_reversed_to_topmost_first() {
		let mut value = Vec::new();
		for id in [1u32, 2, 3] {
			value.extend_from_slice(&id.to_ne_bytes());
		}
		let reply = prop_reply(32, u32::from(AtomEnum::WINDOW), value);
		assert_eq!(ids_topmost_first(&reply), vec![3, 2, 1]);
	}

	#[test]
	fn non_format32_list_yields_nothing() {
		let reply = prop_reply(8, u32::from(AtomEnum::STRING), b"junk".to_vec());
		assert!(ids_topmost_first(&reply).is_empty());
	}

	#[test]
	fn title_prefers_net_wm_name_utf8() {
		let net = prop_reply(8, 99, "Naïve — page".as_bytes().to_vec());
		let legacy = prop_reply(8, u32::from(AtomEnum::STRING), b"ignored".to_vec());
		assert_eq!(decode_title(&net, &legacy), "Naïve — page");
	}

	#[test]
	fn title_falls_back_to_latin1_wm_name() {
		let net = prop_reply(8, 0, Vec::new());
		let legacy = prop_reply(8, u32::from(AtomEnum::STRING), vec![b'C', b'a', b'f', 0xE9]);
		assert_eq!(decode_title(&net, &legacy), "Café");
	}

	#[test]
	fn title_utf8_wm_name_is_not_mangled() {
		let net = prop_reply(8, 0, Vec::new());
		let legacy = prop_reply(8, u32::from(AtomEnum::STRING), "Straße".as_bytes().to_vec());
		assert_eq!(decode_title(&net, &legacy), "Straße");
	}

	#[test]
	fn activation_event_shape() {
		let event = activation_event(42, 0xdead, 123_456, 0xbeef);
		assert_eq!(event.format, 32);
		assert_eq!(event.window, 0xdead);
		assert_eq!(event.type_, 42);
		assert_eq!(event.data.as_data32(), [2, 123_456, 0xbeef, 0, 0]);
	}
}
