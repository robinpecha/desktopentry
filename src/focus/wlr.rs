//! Generic Wayland backend using `wlr-foreign-toplevel-management-unstable-v1`.
//!
//! Covers sway, Hyprland, niri, river, Wayfire, labwc, phoc, Mir and other
//! wlroots-family compositors; Mutter, KWin and COSMIC do not implement it.
//! The protocol exposes only app_id/title/state per toplevel (no pid, no
//! stable id) and gives no stacking or MRU order, so windows are reported in
//! the order the compositor announces them.

use std::io::ErrorKind;
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{
	self, ZwlrForeignToplevelHandleV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{
	self, ZwlrForeignToplevelManagerV1,
};

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

/// Total wall-time budget for every wait on the compositor combined.
const TIMEOUT: Duration = Duration::from_secs(3);
/// Sleep granularity of the bounded read loop (see [`roundtrip`]).
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Default)]
struct Toplevel {
	app_id: String,
	title: String,
	activated: bool,
	done: bool,
	closed: bool,
}

#[derive(Default)]
struct State {
	manager: Option<ZwlrForeignToplevelManagerV1>,
	seat: Option<wl_seat::WlSeat>,
	/// Toplevels in the order the compositor announced them.
	toplevels: Vec<(ZwlrForeignToplevelHandleV1, Toplevel)>,
	finished: bool,
	pending_syncs: usize,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
	fn event(
		state: &mut Self,
		registry: &wl_registry::WlRegistry,
		event: wl_registry::Event,
		_: &(),
		_: &Connection,
		qh: &QueueHandle<Self>,
	) {
		if let wl_registry::Event::Global {
			name,
			interface,
			version,
		} = event
		{
			match interface.as_str() {
				"zwlr_foreign_toplevel_manager_v1" if state.manager.is_none() => {
					state.manager = Some(registry.bind(name, version.min(3), qh, ()));
				}
				// Version 1 suffices: the seat is only passed by reference to activate().
				"wl_seat" if state.seat.is_none() => {
					state.seat = Some(registry.bind(name, 1, qh, ()));
				}
				_ => {}
			}
		}
	}
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
	fn event(
		state: &mut Self,
		_: &ZwlrForeignToplevelManagerV1,
		event: zwlr_foreign_toplevel_manager_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
				state.toplevels.push((toplevel, Toplevel::default()));
			}
			zwlr_foreign_toplevel_manager_v1::Event::Finished => state.finished = true,
			_ => {}
		}
	}

	event_created_child!(State, ZwlrForeignToplevelManagerV1, [
		zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
	]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
	fn event(
		state: &mut Self,
		handle: &ZwlrForeignToplevelHandleV1,
		event: zwlr_foreign_toplevel_handle_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some((_, data)) = state
			.toplevels
			.iter_mut()
			.find(|(h, _)| h.id() == handle.id())
		else {
			return;
		};
		match event {
			zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => data.app_id = app_id,
			zwlr_foreign_toplevel_handle_v1::Event::Title { title } => data.title = title,
			zwlr_foreign_toplevel_handle_v1::Event::State { state } => {
				data.activated = states_contain_activated(&state);
			}
			zwlr_foreign_toplevel_handle_v1::Event::Done => data.done = true,
			zwlr_foreign_toplevel_handle_v1::Event::Closed => data.closed = true,
			_ => {}
		}
	}
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
	fn event(
		state: &mut Self,
		_: &wl_callback::WlCallback,
		event: wl_callback::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let wl_callback::Event::Done { .. } = event {
			state.pending_syncs = state.pending_syncs.saturating_sub(1);
		}
	}
}

delegate_noop!(State: ignore wl_seat::WlSeat);

/// The `state` event carries a wl_array of native-endian u32 values.
fn states_contain_activated(bytes: &[u8]) -> bool {
	bytes
		.chunks_exact(4)
		.map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
		.any(|value| value == u32::from(zwlr_foreign_toplevel_handle_v1::State::Activated))
}

/// Bounded replacement for `EventQueue::roundtrip`, which polls the socket with
/// an infinite timeout and can hang on a wedged compositor. The rust backend's
/// `ReadEventsGuard::read` is non-blocking (recvmsg with MSG_DONTWAIT), so a
/// short sleep between empty reads gives a fully bounded wait with only std.
fn roundtrip(
	conn: &Connection,
	queue: &mut EventQueue<State>,
	state: &mut State,
	deadline: Instant,
) -> Result<(), String> {
	conn.display().sync(&queue.handle(), ());
	state.pending_syncs += 1;

	loop {
		queue
			.dispatch_pending(state)
			.map_err(|e| format!("wayland dispatch error: {e}"))?;
		if state.pending_syncs == 0 {
			return Ok(());
		}
		// Flush before the deadline check: even on a timed-out roundtrip every
		// queued request (in particular a pending activate) must reach the wire.
		queue
			.flush()
			.map_err(|e| format!("wayland flush error: {e}"))?;
		if Instant::now() >= deadline {
			return Err("timed out waiting for the compositor".to_owned());
		}
		// `prepare_read` returns None when events are already queued; loop dispatches them.
		if let Some(guard) = queue.prepare_read() {
			match guard.read() {
				Ok(_) => {}
				Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
					std::thread::sleep(POLL_INTERVAL);
				}
				Err(e) => return Err(format!("wayland read error: {e}")),
			}
		}
	}
}

fn dry_run_report(windows: &[TopWindow], picked: usize) -> String {
	let mut report = format!("would focus: {}", matching::describe(&windows[picked]));
	for window in windows {
		report.push_str(&format!("\n  - {}", matching::describe(window)));
	}
	report
}

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	// connect_to_env has no timeout of its own; a wedged compositor socket must
	// not hang the key handler, so connect on a sacrificial thread.
	let conn = {
		let (tx, rx) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			let _ = tx.send(Connection::connect_to_env());
		});
		match rx.recv_timeout(TIMEOUT) {
			Ok(Ok(conn)) => conn,
			Ok(Err(e)) => {
				return FocusAttempt::Unavailable(format!(
					"cannot connect to wayland display: {e}"
				));
			}
			Err(_) => {
				return FocusAttempt::Unavailable(
					"timed out connecting to the wayland display".to_owned(),
				);
			}
		}
	};
	let mut queue = conn.new_event_queue();
	conn.display().get_registry(&queue.handle(), ());

	let mut state = State::default();
	let deadline = Instant::now() + TIMEOUT;

	// Roundtrip 1: registry globals arrive; the manager and seat binds are queued.
	if let Err(reason) = roundtrip(&conn, &mut queue, &mut state, deadline) {
		return FocusAttempt::Unavailable(reason);
	}
	if state.manager.is_none() {
		return FocusAttempt::Unavailable(
			"compositor does not support wlr-foreign-toplevel-management".to_owned(),
		);
	}

	// Collect the initial burst: each toplevel is announced and then described by
	// property events ending in `done`. One roundtrip after the bind normally
	// suffices; keep going until the set is stable in case the compositor lags.
	let mut last_count = None;
	for _ in 0..5 {
		if let Err(reason) = roundtrip(&conn, &mut queue, &mut state, deadline) {
			return FocusAttempt::Failed(format!("listing toplevels failed: {reason}"));
		}
		let count = state.toplevels.len();
		let settled = state.toplevels.iter().all(|(_, t)| t.done || t.closed);
		if state.finished || (settled && last_count == Some(count)) {
			break;
		}
		last_count = Some(count);
	}

	let (handles, windows): (Vec<ZwlrForeignToplevelHandleV1>, Vec<TopWindow>) = state
		.toplevels
		.iter()
		.filter(|(_, t)| !t.closed)
		.enumerate()
		.map(|(index, (handle, t))| {
			(
				handle.clone(),
				TopWindow {
					// The protocol has no stable window id; the announce position
					// is the best proxy (compositors announce their toplevel list
					// in a consistent order), keeping cycling stable across presses.
					stable_key: index as u64,
					app_id: t.app_id.clone(),
					instance: String::new(),
					title: t.title.clone(),
					focused: t.activated,
				},
			)
		})
		.unzip();
	log::debug!("wlr: compositor reported {} toplevels", windows.len());

	let Some(picked) = matching::pick(&windows, spec) else {
		return FocusAttempt::NoMatch;
	};

	if dry_run {
		return FocusAttempt::Focused(dry_run_report(&windows, picked));
	}

	let Some(seat) = state.seat.clone() else {
		return FocusAttempt::Failed("compositor advertised no wl_seat".to_owned());
	};

	// sway, Hyprland, Wayfire and labwc honor this unconditionally (it bypasses
	// their focus-on-activate settings), but river >= 0.4 registers no handler
	// for it and silently ignores it — a Focused result there is optimistic.
	// Give the confirmation roundtrip a small budget of its own so a listing
	// that consumed the whole allowance cannot starve the activate flush.
	handles[picked].activate(&seat);
	let activate_deadline = deadline.max(Instant::now() + Duration::from_millis(500));
	match roundtrip(&conn, &mut queue, &mut state, activate_deadline) {
		Ok(()) => FocusAttempt::Focused(matching::describe(&windows[picked])),
		Err(reason) => FocusAttempt::Failed(format!("activate failed: {reason}")),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn state_array_detects_activated() {
		let mut bytes = Vec::new();
		for value in [0u32, 3] {
			bytes.extend_from_slice(&value.to_ne_bytes());
		}
		assert!(!states_contain_activated(&bytes));
		bytes.extend_from_slice(&2u32.to_ne_bytes());
		assert!(states_contain_activated(&bytes));
		assert!(!states_contain_activated(&[]));
	}

	#[test]
	fn state_array_ignores_partial_chunks() {
		let mut bytes = 2u32.to_ne_bytes().to_vec();
		bytes.push(0xff);
		assert!(states_contain_activated(&bytes));
		// A lone truncated entry yields no complete u32 at all.
		assert!(!states_contain_activated(&2u32.to_ne_bytes()[..3]));
	}

	#[test]
	fn dry_run_report_lists_all_windows() {
		let windows = [
			TopWindow {
				stable_key: 0,
				app_id: "firefox".to_owned(),
				instance: String::new(),
				title: "a page".to_owned(),
				focused: false,
			},
			TopWindow {
				stable_key: 1,
				app_id: "kitty".to_owned(),
				instance: String::new(),
				title: "shell".to_owned(),
				focused: true,
			},
		];
		let report = dry_run_report(&windows, 0);
		let lines: Vec<&str> = report.lines().collect();
		assert_eq!(lines.len(), 3);
		assert!(lines[0].starts_with("would focus: "));
		assert!(lines[0].contains("firefox"));
		assert!(lines[1].starts_with("  - ") && lines[1].contains("firefox"));
		assert!(lines[2].starts_with("  - ") && lines[2].contains("kitty"));
	}
}
