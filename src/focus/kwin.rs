//! KWin backend: list and activate windows via the KWin scripting D-Bus API
//! (`org.kde.KWin /Scripting`), which works on both KDE X11 and KDE Wayland.
//!
//! A one-shot JavaScript file is loaded into KWin; it reports back by calling
//! a method on a reply object we serve on our own connection (KWin's
//! `callDBus` can target a unique bus name). Two script phases: one lists all
//! toplevels as JSON, then — after Rust-side matching — a second activates the
//! picked window by its `internalId`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

const KWIN_SERVICE: &str = "org.kde.KWin";
const REPLY_PATH: &str = "/reply";
const REPLY_IFACE: &str = "org.oadesktopentry.KWinReply";
/// Total budget for all external waits (bus setup + both script runs).
const TOTAL_TIMEOUT: Duration = Duration::from_secs(3);

/// Reply from a script run: `Ok(payload)` from the script's `result` call,
/// `Err(reason)` from its `error` call or from a Rust-side failure.
type ScriptReply = Result<String, String>;

/// D-Bus object the injected KWin scripts call back into.
struct KwinReply {
	tx: Sender<ScriptReply>,
}

// KWin's callDBus sends a real interface name only because our script passes
// one explicitly (kdotool sends ""); zbus dispatches by interface, so the
// name here must match REPLY_IFACE embedded in the scripts.
#[zbus::interface(name = "org.oadesktopentry.KWinReply")]
impl KwinReply {
	#[zbus(name = "result")]
	fn result(&self, payload: String) {
		let _ = self.tx.send(Ok(payload));
	}

	#[zbus(name = "error")]
	fn error(&self, message: String) {
		let _ = self.tx.send(Err(message));
	}
}

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let deadline = Instant::now() + TOTAL_TIMEOUT;
	let (tx, rx) = std::sync::mpsc::channel::<ScriptReply>();

	let reply_tx = tx.clone();
	let connection = match with_timeout(remaining(deadline), "session bus setup", move || {
		connect(reply_tx)
	}) {
		Ok(Ok(connection)) => connection,
		Ok(Err(reason)) | Err(reason) => return FocusAttempt::Unavailable(reason),
	};
	let Some(bus_name) = connection.unique_name().map(|name| name.to_string()) else {
		return FocusAttempt::Unavailable("session bus connection has no unique name".to_owned());
	};

	let payload = match run_script(&connection, &tx, &rx, deadline, list_script(&bus_name)) {
		Ok(payload) => payload,
		Err(reason) => return FocusAttempt::Failed(format!("window list script: {reason}")),
	};
	let kwin_windows = match parse_window_list(&payload) {
		Ok(windows) => windows,
		Err(reason) => return FocusAttempt::Failed(reason),
	};
	log::debug!("kwin: {} toplevel windows", kwin_windows.len());
	let windows: Vec<TopWindow> = kwin_windows.iter().map(to_top_window).collect();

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

	let script = activate_script(&bus_name, &kwin_windows[index].internal_id);
	match run_script(&connection, &tx, &rx, deadline, script) {
		Ok(_) => FocusAttempt::Focused(matching::describe(&windows[index])),
		Err(reason) => FocusAttempt::Failed(format!("activation script: {reason}")),
	}
}

fn remaining(deadline: Instant) -> Duration {
	deadline.saturating_duration_since(Instant::now())
}

/// Run `f` on a throwaway thread so a wedged bus/compositor cannot hang the
/// caller; on timeout the thread is abandoned (it only holds its own clones).
fn with_timeout<T: Send + 'static>(
	limit: Duration,
	what: &str,
	f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
	let (tx, rx) = std::sync::mpsc::channel();
	std::thread::Builder::new()
		.name("kwin-focus".to_owned())
		.spawn(move || {
			let _ = tx.send(f());
		})
		.map_err(|err| format!("cannot spawn worker thread: {err}"))?;
	rx.recv_timeout(limit)
		.map_err(|_| format!("{what} timed out"))
}

/// Connect to the session bus, verify KWin is present and serve the reply
/// object. Errors here mean the backend is unavailable.
fn connect(tx: Sender<ScriptReply>) -> Result<zbus::blocking::Connection, String> {
	let connection = zbus::blocking::Connection::session()
		.map_err(|err| format!("cannot connect to session bus: {err}"))?;
	let dbus = zbus::blocking::Proxy::new(
		&connection,
		"org.freedesktop.DBus",
		"/org/freedesktop/DBus",
		"org.freedesktop.DBus",
	)
	.map_err(|err| format!("cannot create bus proxy: {err}"))?;
	let has_owner: bool = dbus
		.call("NameHasOwner", &KWIN_SERVICE)
		.map_err(|err| format!("NameHasOwner({KWIN_SERVICE}) failed: {err}"))?;
	if !has_owner {
		return Err(format!("{KWIN_SERVICE} has no owner on the session bus"));
	}
	connection
		.object_server()
		.at(REPLY_PATH, KwinReply { tx })
		.map_err(|err| format!("cannot serve reply object: {err}"))?;
	Ok(connection)
}

/// Load `script` into KWin, run it and wait for its reply on `rx`.
/// The load/run/unload sequence happens on a worker thread so the wait stays
/// bounded even if KWin wedges mid-run; cleanup still happens when it recovers.
fn run_script(
	connection: &zbus::blocking::Connection,
	tx: &Sender<ScriptReply>,
	rx: &Receiver<ScriptReply>,
	deadline: Instant,
	script: String,
) -> Result<String, String> {
	// Discard stray messages from a previous phase.
	while rx.try_recv().is_ok() {}

	let connection = connection.clone();
	let tx = tx.clone();
	std::thread::Builder::new()
		.name("kwin-script".to_owned())
		.spawn(move || {
			if let Err(reason) = load_and_run(&connection, &script) {
				let _ = tx.send(Err(reason));
			}
		})
		.map_err(|err| format!("cannot spawn script runner thread: {err}"))?;

	match rx.recv_timeout(remaining(deadline)) {
		Ok(Ok(payload)) => Ok(payload),
		Ok(Err(reason)) => Err(reason),
		Err(_) => Err("timed out waiting for the KWin script to reply".to_owned()),
	}
}

/// Removes the temp script file on drop. KWin only reads the file inside
/// `run()`, so it must outlive that call.
struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
	fn drop(&mut self) {
		if let Err(err) = std::fs::remove_file(&self.0) {
			log::debug!(
				"kwin: cannot remove temp script {}: {err}",
				self.0.display()
			);
		}
	}
}

/// Unloads the script on drop, so it never stays registered in KWin — a
/// leftover plugin name would make future `loadScript` calls return -1.
struct LoadedScript {
	scripting: zbus::blocking::Proxy<'static>,
	plugin_name: String,
}

impl Drop for LoadedScript {
	fn drop(&mut self) {
		if let Err(err) = self
			.scripting
			.call::<_, _, bool>("unloadScript", &self.plugin_name)
		{
			log::warn!("kwin: unloadScript({}) failed: {err}", self.plugin_name);
		}
	}
}

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn load_and_run(connection: &zbus::blocking::Connection, script: &str) -> Result<(), String> {
	let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
	let plugin_name = format!("oadesktopentry-focus-{}-{sequence}", std::process::id());
	let path = std::env::temp_dir().join(format!("{plugin_name}.js"));
	std::fs::write(&path, script)
		.map_err(|err| format!("cannot write {}: {err}", path.display()))?;
	let _temp_file = TempFile(path.clone());
	let Some(path_str) = path.to_str() else {
		return Err(format!(
			"temp script path {} is not valid UTF-8",
			path.display()
		));
	};

	let scripting: zbus::blocking::Proxy<'static> = zbus::blocking::Proxy::new(
		connection,
		KWIN_SERVICE,
		"/Scripting",
		"org.kde.kwin.Scripting",
	)
	.map_err(|err| format!("scripting proxy: {err}"))?;
	let id: i32 = scripting
		.call("loadScript", &(path_str, plugin_name.as_str()))
		.map_err(|err| format!("loadScript: {err}"))?;
	if id < 0 {
		return Err(format!("loadScript returned {id} (plugin name collision)"));
	}
	// Declared after _temp_file so it drops first: unload, then delete the file.
	let _loaded = LoadedScript {
		scripting: scripting.clone(),
		plugin_name,
	};

	// run() only replies after the script has been evaluated. Plasma 6 exports
	// the script object at /Scripting/Script{id}, Plasma 5 at /{id}.
	if let Err(err6) = run_at(connection, &format!("/Scripting/Script{id}")) {
		run_at(connection, &format!("/{id}")).map_err(|err5| {
			format!("run() failed on both Plasma 6 ({err6}) and Plasma 5 ({err5}) object paths")
		})?;
	}
	Ok(())
}

fn run_at(connection: &zbus::blocking::Connection, path: &str) -> Result<(), zbus::Error> {
	let script = zbus::blocking::Proxy::new(connection, KWIN_SERVICE, path, "org.kde.kwin.Script")?;
	script.call::<_, _, ()>("run", &())
}

/// Escape a string as a JS string literal (JSON is a subset of JS), so
/// window ids or bus names can never inject script code.
fn js_string(value: &str) -> String {
	serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn reply_helper_js(bus_name: &str) -> String {
	format!(
		"function reply(member, payload) {{\n\tcallDBus({}, \"{REPLY_PATH}\", \"{REPLY_IFACE}\", member, String(payload));\n}}\n",
		js_string(bus_name),
	)
}

/// Script phase 1: emit all normal toplevels as a JSON array.
/// Feature-detects the Plasma 6 (`windowList`) vs Plasma 5 (`clientList`) API.
fn list_script(bus_name: &str) -> String {
	reply_helper_js(bus_name)
		+ r#"try {
	var wins = (typeof workspace.windowList === "function")
		? workspace.windowList()
		: workspace.clientList();
	var out = [];
	for (var i = 0; i < wins.length; ++i) {
		var w = wins[i];
		if (!w.normalWindow) continue;
		out.push({
			internalId: String(w.internalId),
			resourceClass: String(w.resourceClass),
			resourceName: String(w.resourceName),
			caption: String(w.caption),
			active: w.active === true,
			minimized: w.minimized === true
		});
	}
	reply("result", JSON.stringify(out));
} catch (e) {
	reply("error", "window list script failed: " + e);
}
"#
}

/// Script phase 2: activate the window picked by Rust-side matching.
fn activate_script(bus_name: &str, internal_id: &str) -> String {
	reply_helper_js(bus_name)
		+ &format!("var wanted = {};\n", js_string(internal_id))
		+ r#"try {
	var wins = (typeof workspace.windowList === "function")
		? workspace.windowList()
		: workspace.clientList();
	var target = null;
	for (var i = 0; i < wins.length; ++i) {
		if (String(wins[i].internalId) === wanted) {
			target = wins[i];
			break;
		}
	}
	if (target === null) {
		reply("error", "window " + wanted + " no longer exists");
	} else {
		target.minimized = false;
		if (workspace.activeWindow !== undefined) {
			workspace.activeWindow = target;
		} else {
			workspace.activeClient = target;
		}
		reply("result", "ok");
	}
} catch (e) {
	reply("error", "activate script failed: " + e);
}
"#
}

#[derive(Clone, Debug, serde::Deserialize)]
struct KwinWindow {
	#[serde(rename = "internalId", default)]
	internal_id: String,
	#[serde(rename = "resourceClass", default)]
	resource_class: String,
	#[serde(rename = "resourceName", default)]
	resource_name: String,
	#[serde(default)]
	caption: String,
	#[serde(default)]
	active: bool,
}

/// Parse the list script's JSON. KWin gives no MRU/stacking order, so at
/// least surface the active window first — `pick` prefers earlier windows;
/// cycling order comes from the stable key, not the list order.
fn parse_window_list(payload: &str) -> Result<Vec<KwinWindow>, String> {
	let mut windows: Vec<KwinWindow> = serde_json::from_str(payload)
		.map_err(|err| format!("cannot parse window list JSON: {err}"))?;
	windows.sort_by_key(|window| !window.active);
	Ok(windows)
}

fn to_top_window(window: &KwinWindow) -> TopWindow {
	TopWindow {
		// internalId is a UUID string; a deterministic hash of it is stable
		// across presses, which is all cycling needs.
		stable_key: {
			use std::hash::{Hash, Hasher};
			let mut hasher = std::collections::hash_map::DefaultHasher::new();
			window.internal_id.hash(&mut hasher);
			hasher.finish()
		},
		app_id: window.resource_class.clone(),
		instance: window.resource_name.clone(),
		title: window.caption.clone(),
		focused: window.active,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reply_interface_name_matches_scripts() {
		use zbus::object_server::Interface;
		assert_eq!(<KwinReply as Interface>::name().as_str(), REPLY_IFACE);
	}

	#[test]
	fn scripts_escape_injection() {
		let script = list_script(":1.42\"; evil();//");
		assert!(script.contains(
			r#"callDBus(":1.42\"; evil();//", "/reply", "org.oadesktopentry.KWinReply""#
		));
		let script = activate_script(":1.7", "{abc}\"; hack();//");
		assert!(script.contains(r#"var wanted = "{abc}\"; hack();//";"#));
	}

	#[test]
	fn scripts_cover_both_plasma_versions() {
		let script = list_script(":1.1");
		assert!(script.contains("workspace.windowList()"));
		assert!(script.contains("workspace.clientList()"));
		let script = activate_script(":1.1", "{some-id}");
		assert!(script.contains("workspace.activeWindow = target"));
		assert!(script.contains("workspace.activeClient = target"));
	}

	#[test]
	fn parse_orders_active_first_and_maps_fields() {
		let payload = r#"[
			{"internalId": "{aaa}", "resourceClass": "firefox", "resourceName": "Navigator",
			 "caption": "Some Page", "active": false, "minimized": true},
			{"internalId": "{bbb}", "resourceClass": "org.kde.konsole", "resourceName": "konsole",
			 "caption": "Shell", "active": true, "minimized": false}
		]"#;
		let windows = parse_window_list(payload).expect("valid JSON");
		assert_eq!(windows.len(), 2);
		assert_eq!(windows[0].internal_id, "{bbb}");
		assert!(windows[0].active);
		let top = to_top_window(&windows[1]);
		assert_eq!(top.app_id, "firefox");
		assert_eq!(top.instance, "Navigator");
		assert_eq!(top.title, "Some Page");
		assert!(!top.focused);
	}

	#[test]
	fn parse_tolerates_missing_fields_and_rejects_garbage() {
		let windows = parse_window_list(r#"[{"internalId": "{x}"}]"#).expect("valid JSON");
		assert_eq!(windows[0].resource_class, "");
		assert!(!windows[0].active);
		assert!(parse_window_list("not json").is_err());
	}
}
