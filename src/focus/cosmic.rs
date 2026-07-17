//! COSMIC (cosmic-comp) focus backend.
//!
//! cosmic-comp does not implement wlr-foreign-toplevel-management; instead it ships
//! `ext_foreign_toplevel_list_v1` (v1) for enumeration plus its own
//! `zcosmic_toplevel_info_v1` (v3) and `zcosmic_toplevel_manager_v1` (v4). The flow is:
//! collect ext handles (app_id/title), attach a cosmic handle per ext handle via
//! `get_cosmic_toplevel` (carries the activated/minimized state), then
//! `manager.activate(cosmic_handle, seat)` — which unminimizes, switches workspace and
//! focuses. All three globals are hidden from sandboxed (e.g. Flatpak) clients.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::{
	self, ZcosmicToplevelHandleV1,
};
use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_info_v1::{
	self, ZcosmicToplevelInfoV1,
};
use cosmic_protocols::toplevel_management::v1::client::zcosmic_toplevel_manager_v1::{
	self, ZcosmicToplevelManagerV1,
};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::{
	self, ExtForeignToplevelHandleV1,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{
	self, ExtForeignToplevelListV1,
};

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

const TIMEOUT: Duration = Duration::from_secs(3);

/// `zcosmic_toplelevel_management_capabilities_v1.activate` (enum name typo is in the XML).
const CAP_ACTIVATE: u32 = 2;

struct Entry {
	ext: ExtForeignToplevelHandleV1,
	cosmic: Option<ZcosmicToplevelHandleV1>,
	app_id: String,
	title: String,
	activated: bool,
	/// Whether the cosmic handle received a `state` event. cosmic-comp creates an
	/// "empty" cosmic handle (which must never be activated — doing so panics the
	/// compositor) when `get_cosmic_toplevel` races a closing window; empty handles
	/// never emit `state`, so this doubles as a liveness check.
	got_state: bool,
	closed: bool,
}

#[derive(Default)]
struct Collector {
	globals: Vec<(u32, String, u32)>,
	entries: Vec<Entry>,
	capabilities: Option<Vec<u32>>,
}

impl Collector {
	fn global(&self, interface: &str) -> Option<(u32, u32)> {
		self.globals
			.iter()
			.find(|(_, iface, _)| iface == interface)
			.map(|&(name, _, version)| (name, version))
	}
}

/// Native-endian u32 sequence from a `wl_array`, as used by both the toplevel `state`
/// and the manager `capabilities` events.
fn parse_u32_array(bytes: &[u8]) -> Vec<u32> {
	bytes
		.chunks_exact(4)
		.map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
		.collect()
}

fn dry_run_report(windows: &[TopWindow], best: usize) -> String {
	let mut out = format!("would focus: {}", matching::describe(&windows[best]));
	for window in windows {
		out.push_str("\n  - ");
		out.push_str(&matching::describe(window));
	}
	out
}

/// The Wayland protocol work runs on a worker thread and the caller waits with
/// `recv_timeout`: wayland-client offers no timed roundtrip on stable Rust, so a
/// wedged compositor is contained by abandoning the worker (the leaked thread is
/// blocked on a dead session and costs nothing).
pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let spec = spec.clone();
	let deadline = Instant::now() + TIMEOUT;
	let (tx, rx) = mpsc::channel();
	let worker = std::thread::Builder::new()
		.name("cosmic-focus".to_owned())
		.spawn(move || {
			let _ = tx.send(run(&spec, dry_run, deadline));
		});
	if let Err(e) = worker {
		return FocusAttempt::Failed(format!("cannot spawn worker thread: {e}"));
	}
	match rx.recv_timeout(TIMEOUT) {
		Ok(attempt) => attempt,
		Err(_) => FocusAttempt::Failed("timed out waiting for compositor".to_owned()),
	}
}

fn run(spec: &MatchSpec, dry_run: bool, deadline: Instant) -> FocusAttempt {
	let conn = match Connection::connect_to_env() {
		Ok(conn) => conn,
		Err(e) => return FocusAttempt::Unavailable(format!("cannot connect to Wayland: {e}")),
	};
	let mut queue = conn.new_event_queue::<Collector>();
	let qh = queue.handle();
	let registry = conn.display().get_registry(&qh, ());
	let mut state = Collector::default();

	if let Err(e) = queue.roundtrip(&mut state) {
		return FocusAttempt::Unavailable(format!("registry roundtrip failed: {e}"));
	}

	let Some((list_name, list_version)) = state.global("ext_foreign_toplevel_list_v1") else {
		return FocusAttempt::Unavailable("no ext_foreign_toplevel_list_v1 global".to_owned());
	};
	let Some((info_name, info_version)) = state.global("zcosmic_toplevel_info_v1") else {
		return FocusAttempt::Unavailable("no zcosmic_toplevel_info_v1 global".to_owned());
	};
	if info_version < 2 {
		// v1 predates get_cosmic_toplevel; no COSMIC release in the field advertises it.
		return FocusAttempt::Unavailable(format!(
			"zcosmic_toplevel_info_v1 v{info_version} too old (need >= 2)"
		));
	}
	let Some((manager_name, manager_version)) = state.global("zcosmic_toplevel_manager_v1") else {
		return FocusAttempt::Unavailable("no zcosmic_toplevel_manager_v1 global".to_owned());
	};
	let Some((seat_name, _)) = state.global("wl_seat") else {
		return FocusAttempt::Unavailable("no wl_seat global".to_owned());
	};

	let _list: ExtForeignToplevelListV1 = registry.bind(list_name, list_version.min(1), &qh, ());
	let info: ZcosmicToplevelInfoV1 = registry.bind(info_name, info_version.min(3), &qh, ());
	let manager: ZcosmicToplevelManagerV1 =
		registry.bind(manager_name, manager_version.min(4), &qh, ());
	let seat: wl_seat::WlSeat = registry.bind(seat_name, 1, &qh, ());

	// The list global replays every existing toplevel with its app_id/title burst.
	if let Err(e) = queue.roundtrip(&mut state) {
		return FocusAttempt::Failed(format!("toplevel listing failed: {e}"));
	}

	// Attach cosmic handles to learn each window's activated state.
	for entry in state.entries.iter_mut().filter(|e| !e.closed) {
		entry.cosmic = Some(info.get_cosmic_toplevel(&entry.ext, &qh, ()));
	}
	if let Err(e) = queue.roundtrip(&mut state) {
		return FocusAttempt::Failed(format!("toplevel state query failed: {e}"));
	}

	let live: Vec<&Entry> = state.entries.iter().filter(|e| !e.closed).collect();
	let windows: Vec<TopWindow> = live
		.iter()
		.enumerate()
		.map(|(index, entry)| TopWindow {
			// No stable window id in the protocol; the announce position is a
			// consistent-enough proxy to keep cycling stable across presses.
			stable_key: index as u64,
			app_id: entry.app_id.clone(),
			instance: String::new(),
			title: entry.title.clone(),
			focused: entry.activated,
		})
		.collect();
	log::debug!("cosmic: {} toplevels", windows.len());

	let Some(best) = matching::pick(&windows, spec) else {
		return FocusAttempt::NoMatch;
	};

	if dry_run {
		return FocusAttempt::Focused(dry_run_report(&windows, best));
	}

	if let Some(capabilities) = &state.capabilities {
		if !capabilities.contains(&CAP_ACTIVATE) {
			return FocusAttempt::Failed(
				"compositor does not advertise the activate capability".to_owned(),
			);
		}
	}
	let entry = live[best];
	let Some(cosmic) = entry.cosmic.as_ref().filter(|_| entry.got_state) else {
		// Never activate a handle without a state event: it may be an "empty" handle
		// from a get_cosmic_toplevel race, and activating one panics cosmic-comp.
		return FocusAttempt::Failed("matched window vanished during state query".to_owned());
	};

	// The caller abandons this worker at the deadline and may launch the app in
	// response; a late activation after that point would steal focus, so the only
	// side-effecting request must not be sent once the budget is exhausted.
	if Instant::now() >= deadline {
		return FocusAttempt::Failed("timed out before activation; not activating late".to_owned());
	}
	manager.activate(cosmic, &seat);
	match queue.roundtrip(&mut state) {
		Ok(_) => FocusAttempt::Focused(matching::describe(&windows[best])),
		Err(e) => FocusAttempt::Failed(format!("activate failed: {e}")),
	}
}

impl Dispatch<wl_registry::WlRegistry, ()> for Collector {
	fn event(
		state: &mut Self,
		_: &wl_registry::WlRegistry,
		event: wl_registry::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		match event {
			wl_registry::Event::Global {
				name,
				interface,
				version,
			} => state.globals.push((name, interface, version)),
			wl_registry::Event::GlobalRemove { name } => {
				state.globals.retain(|&(n, _, _)| n != name);
			}
			_ => {}
		}
	}
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Collector {
	fn event(
		state: &mut Self,
		_: &ExtForeignToplevelListV1,
		event: ext_foreign_toplevel_list_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
			state.entries.push(Entry {
				ext: toplevel,
				cosmic: None,
				app_id: String::new(),
				title: String::new(),
				activated: false,
				got_state: false,
				closed: false,
			});
		}
	}

	event_created_child!(Collector, ExtForeignToplevelListV1, [
		ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
	]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Collector {
	fn event(
		state: &mut Self,
		proxy: &ExtForeignToplevelHandleV1,
		event: ext_foreign_toplevel_handle_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(entry) = state.entries.iter_mut().find(|e| e.ext.id() == proxy.id()) else {
			return;
		};
		match event {
			ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => entry.app_id = app_id,
			ext_foreign_toplevel_handle_v1::Event::Title { title } => entry.title = title,
			ext_foreign_toplevel_handle_v1::Event::Closed => entry.closed = true,
			_ => {}
		}
	}
}

impl Dispatch<ZcosmicToplevelInfoV1, ()> for Collector {
	fn event(
		_: &mut Self,
		_: &ZcosmicToplevelInfoV1,
		_: zcosmic_toplevel_info_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}

	// The standalone `toplevel` event is deprecated since v2 and never sent to us
	// (we bind >= 2), but the dispatch table still needs a child constructor for it.
	event_created_child!(Collector, ZcosmicToplevelInfoV1, [
		zcosmic_toplevel_info_v1::EVT_TOPLEVEL_OPCODE => (ZcosmicToplevelHandleV1, ()),
	]);
}

impl Dispatch<ZcosmicToplevelHandleV1, ()> for Collector {
	fn event(
		state: &mut Self,
		proxy: &ZcosmicToplevelHandleV1,
		event: zcosmic_toplevel_handle_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let Some(entry) = state
			.entries
			.iter_mut()
			.find(|e| e.cosmic.as_ref().is_some_and(|c| c.id() == proxy.id()))
		else {
			return;
		};
		match event {
			zcosmic_toplevel_handle_v1::Event::State { state: bytes } => {
				entry.got_state = true;
				entry.activated = parse_u32_array(&bytes)
					.contains(&(zcosmic_toplevel_handle_v1::State::Activated as u32));
			}
			zcosmic_toplevel_handle_v1::Event::Closed => entry.closed = true,
			_ => {}
		}
	}
}

impl Dispatch<ZcosmicToplevelManagerV1, ()> for Collector {
	fn event(
		state: &mut Self,
		_: &ZcosmicToplevelManagerV1,
		event: zcosmic_toplevel_manager_v1::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let zcosmic_toplevel_manager_v1::Event::Capabilities { capabilities } = event {
			state.capabilities = Some(parse_u32_array(&capabilities));
		}
	}
}

impl Dispatch<wl_seat::WlSeat, ()> for Collector {
	fn event(
		_: &mut Self,
		_: &wl_seat::WlSeat,
		_: wl_seat::Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn ne_array(values: &[u32]) -> Vec<u8> {
		values.iter().flat_map(|v| v.to_ne_bytes()).collect()
	}

	#[test]
	fn parse_u32_array_native_endian() {
		assert_eq!(parse_u32_array(&ne_array(&[0, 2, 4])), vec![0, 2, 4]);
		assert_eq!(parse_u32_array(&[]), Vec::<u32>::new());
	}

	#[test]
	fn parse_u32_array_ignores_trailing_partial_chunk() {
		let mut bytes = ne_array(&[1, 2]);
		bytes.extend_from_slice(&[0xff, 0xff]);
		assert_eq!(parse_u32_array(&bytes), vec![1, 2]);
	}

	#[test]
	fn activated_state_detection() {
		let activated = zcosmic_toplevel_handle_v1::State::Activated as u32;
		assert!(parse_u32_array(&ne_array(&[0, 2])).contains(&activated));
		assert!(!parse_u32_array(&ne_array(&[0, 1, 3])).contains(&activated));
	}

	#[test]
	fn capabilities_contain_activate() {
		// The capability set cosmic-comp is known to advertise.
		let caps = parse_u32_array(&ne_array(&[1, 2, 3, 4, 6]));
		assert!(caps.contains(&CAP_ACTIVATE));
	}

	#[test]
	fn dry_run_report_format() {
		let windows = [
			TopWindow {
				stable_key: 0,
				app_id: "firefox".to_owned(),
				instance: String::new(),
				title: "Page".to_owned(),
				focused: false,
			},
			TopWindow {
				stable_key: 1,
				app_id: "org.gnome.Calculator".to_owned(),
				instance: String::new(),
				title: "Calculator".to_owned(),
				focused: true,
			},
		];
		let report = dry_run_report(&windows, 1);
		let lines: Vec<&str> = report.lines().collect();
		assert_eq!(lines.len(), 3);
		assert!(lines[0].starts_with("would focus: \"Calculator\""));
		assert!(lines[1].starts_with("  - \"Page\""));
		assert!(lines[2].starts_with("  - \"Calculator\""));
	}
}
