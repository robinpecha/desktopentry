//! GNOME Shell (Wayland) backend, tiered over the session bus:
//! 1. Window Calls extension — full window list (JSON) + `Activate(u id)`.
//! 2. Activate Window By Title extension — blind activate-by-class calls.
//! 3. `org.freedesktop.Application.Activate` on the app's own bus name; without
//!    an activation token mutter only shows an "app is ready" notification.
//!
//! Any D-Bus error on an extension tier means that extension is absent or
//! broken, so the next tier is tried; version tables are never trusted.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::zvariant::Value;

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

const SHELL_DEST: &str = "org.gnome.Shell";
const WINDOW_CALLS_PATH: &str = "/org/gnome/Shell/Extensions/Windows";
const WINDOW_CALLS_IFACE: &str = "org.gnome.Shell.Extensions.Windows";
const AWBT_PATH: &str = "/de/lucaswerkmeister/ActivateWindowByTitle";
const AWBT_IFACE: &str = "de.lucaswerkmeister.ActivateWindowByTitle";
const DEADLINE: Duration = Duration::from_secs(3);

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	// zbus::blocking has no per-call timeout, so the whole D-Bus conversation
	// runs on a detached worker bounded by one overall deadline; a wedged
	// gnome-shell must never hang the key handler.
	let (tx, rx) = mpsc::channel();
	let spec = spec.clone();
	let worker = std::thread::Builder::new()
		.name("gnome-focus".to_owned())
		.spawn(move || {
			let _ = tx.send(run_tiers(&spec, dry_run));
		});
	if let Err(error) = worker {
		return FocusAttempt::Failed(format!("could not spawn gnome D-Bus worker: {error}"));
	}
	match rx.recv_timeout(DEADLINE) {
		Ok(attempt) => attempt,
		// Not Unavailable: a wedged shell means windows may well exist, so the
		// caller should not blindly launch a second instance.
		Err(mpsc::RecvTimeoutError::Timeout) => FocusAttempt::Failed(format!(
			"gnome-shell D-Bus did not respond within {}s",
			DEADLINE.as_secs()
		)),
		Err(mpsc::RecvTimeoutError::Disconnected) => {
			FocusAttempt::Failed("gnome D-Bus worker died unexpectedly".to_owned())
		}
	}
}

fn run_tiers(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let connection = match Connection::session() {
		Ok(connection) => connection,
		Err(error) => {
			return FocusAttempt::Unavailable(format!("cannot connect to session bus: {error}"));
		}
	};

	match window_calls_tier(&connection, spec, dry_run) {
		Ok(attempt) => return attempt,
		Err(error) => log::debug!("gnome: Window Calls extension unavailable: {error}"),
	}
	if dry_run {
		return FocusAttempt::Unavailable("dry-run requires the Window Calls extension".to_owned());
	}
	match activate_by_title_tier(&connection, spec) {
		Ok(FocusAttempt::Unavailable(reason)) => log::debug!("gnome: {reason}"),
		Ok(attempt) => return attempt,
		Err(error) => {
			log::debug!("gnome: Activate Window By Title extension unavailable: {error}");
		}
	}
	fdo_application_tier(&connection, spec)
}

/// Fields of one entry in Window Calls' `List` JSON (unknown fields ignored).
#[derive(Debug, serde::Deserialize)]
struct RawWindow {
	id: u64,
	wm_class: Option<String>,
	wm_class_instance: Option<String>,
	title: Option<String>,
	#[serde(default)]
	focus: bool,
	window_type: Option<i64>,
}

struct ListedWindow {
	id: u64,
	/// v14 of the extension (GNOME 40–44) omits `title` from `List`.
	has_title: bool,
	window: TopWindow,
}

fn parse_window_list(json: &str) -> Result<Vec<ListedWindow>, serde_json::Error> {
	let entries: Vec<serde_json::Value> = serde_json::from_str(json)?;
	let mut listed = Vec::new();
	for entry in entries {
		let Ok(raw) = serde_json::from_value::<RawWindow>(entry) else {
			log::debug!("gnome: skipping unparseable Window Calls list entry");
			continue;
		};
		// window_type 0 is a normal window; docks, menus etc. are not focus targets.
		if raw.window_type.is_some_and(|t| t != 0) {
			continue;
		}
		listed.push(ListedWindow {
			id: raw.id,
			has_title: raw.title.is_some(),
			window: TopWindow {
				stable_key: raw.id,
				app_id: raw.wm_class.unwrap_or_default(),
				instance: raw.wm_class_instance.unwrap_or_default(),
				title: raw.title.unwrap_or_default(),
				focused: raw.focus,
			},
		});
	}
	Ok(listed)
}

fn dry_run_report(windows: &[TopWindow], index: usize) -> String {
	let mut report = format!("would focus: {}", matching::describe(&windows[index]));
	for window in windows {
		report.push_str("\n  - ");
		report.push_str(&matching::describe(window));
	}
	report
}

/// Tier 1: Window Calls. `Err` means the extension is absent — try the next tier.
fn window_calls_tier(
	connection: &Connection,
	spec: &MatchSpec,
	dry_run: bool,
) -> zbus::Result<FocusAttempt> {
	let reply = connection.call_method(
		Some(SHELL_DEST),
		WINDOW_CALLS_PATH,
		Some(WINDOW_CALLS_IFACE),
		"List",
		&(),
	)?;
	let json: String = reply.body().deserialize()?;
	let mut listed = match parse_window_list(&json) {
		Ok(listed) => listed,
		Err(error) => {
			return Ok(FocusAttempt::Failed(format!(
				"Window Calls List returned unparseable JSON: {error}"
			)));
		}
	};
	// The extension maps global.get_window_actors(), which is stacking order
	// bottom-to-top; pick() prefers the first best match, so put topmost first.
	listed.reverse();

	if spec.match_title {
		for entry in &mut listed {
			if !entry.has_title {
				match get_title(connection, entry.id) {
					Some(title) => entry.window.title = title,
					None => log::debug!("gnome: GetTitle({}) failed", entry.id),
				}
			}
		}
	}

	let windows: Vec<TopWindow> = listed.iter().map(|entry| entry.window.clone()).collect();
	let Some(index) = matching::pick(&windows, spec) else {
		return Ok(FocusAttempt::NoMatch);
	};
	if dry_run {
		return Ok(FocusAttempt::Focused(dry_run_report(&windows, index)));
	}

	let Ok(id) = u32::try_from(listed[index].id) else {
		// The D-Bus signature of Activate is `u` although mutter ids are 64-bit.
		return Ok(FocusAttempt::Failed(format!(
			"window id {} does not fit Window Calls' u32 Activate argument",
			listed[index].id
		)));
	};
	match connection.call_method(
		Some(SHELL_DEST),
		WINDOW_CALLS_PATH,
		Some(WINDOW_CALLS_IFACE),
		"Activate",
		&(id,),
	) {
		Ok(_) => Ok(FocusAttempt::Focused(matching::describe(&windows[index]))),
		Err(error) => Ok(FocusAttempt::Failed(format!(
			"Window Calls Activate({id}) failed: {error}"
		))),
	}
}

fn get_title(connection: &Connection, id: u64) -> Option<String> {
	let id = u32::try_from(id).ok()?;
	let reply = connection
		.call_method(
			Some(SHELL_DEST),
			WINDOW_CALLS_PATH,
			Some(WINDOW_CALLS_IFACE),
			"GetTitle",
			&(id,),
		)
		.ok()?;
	// GetTitle returns the raw title string, not JSON.
	reply.body().deserialize().ok()
}

/// Tier 2: Activate Window By Title. `Err` means the extension is absent.
fn activate_by_title_tier(connection: &Connection, spec: &MatchSpec) -> zbus::Result<FocusAttempt> {
	for candidate in &spec.candidates {
		let mut methods = vec!["activateByWmClass", "activateByWmClassInstance"];
		if spec.match_title {
			methods.push("activateBySubstring");
		}
		for method in methods {
			let reply = connection.call_method(
				Some(SHELL_DEST),
				AWBT_PATH,
				Some(AWBT_IFACE),
				method,
				&(candidate.as_str(),),
			)?;
			let found: bool = reply.body().deserialize()?;
			if found {
				return Ok(FocusAttempt::Focused(format!(
					"activated window matching \"{candidate}\" via {method} (Activate Window By Title)"
				)));
			}
		}
	}
	// An exact, case-sensitive miss is ambiguous (a window whose class differs
	// only in case would be invisible here), so let later tiers try instead of
	// authoritatively reporting NoMatch and triggering a duplicate launch.
	Ok(FocusAttempt::Unavailable(
		"Activate Window By Title found no exact wm-class match (its matching is exact and case-sensitive)"
			.to_owned(),
	))
}

/// Tier 3: extension-free `org.freedesktop.Application` activation. Only apps
/// owning their app-id bus name (GApplications) are visible here, so a miss is
/// `Unavailable` — never `NoMatch` — letting the dispatcher's XWayland tier try.
fn fdo_application_tier(connection: &Connection, spec: &MatchSpec) -> FocusAttempt {
	let mut tried: Vec<&str> = Vec::new();
	for candidate in &spec.candidates {
		let Some(path) = app_object_path(candidate) else {
			continue;
		};
		tried.push(candidate.as_str());
		match name_has_owner(connection, candidate) {
			Ok(true) => {}
			Ok(false) => continue,
			Err(error) => {
				log::debug!("gnome: NameHasOwner({candidate}) failed: {error}");
				continue;
			}
		}
		// The name is owned, so this cannot D-Bus-activate (launch) anything.
		let platform_data: HashMap<&str, Value> = HashMap::new();
		return match connection.call_method(
			Some(candidate.as_str()),
			path.as_str(),
			Some("org.freedesktop.Application"),
			"Activate",
			&(platform_data,),
		) {
			Ok(_) => FocusAttempt::Focused(format!(
				"sent org.freedesktop.Application.Activate to {candidate} (without a GNOME extension this may only show an 'app is ready' notification)"
			)),
			Err(error) => FocusAttempt::Failed(format!(
				"org.freedesktop.Application.Activate on {candidate} failed: {error}"
			)),
		};
	}
	FocusAttempt::Unavailable(if tried.is_empty() {
		"no candidate is a valid D-Bus application name".to_owned()
	} else {
		format!(
			"no D-Bus name owner among [{}] (app not running as a GApplication)",
			tried.join(", ")
		)
	})
}

fn name_has_owner(connection: &Connection, name: &str) -> zbus::Result<bool> {
	let reply = connection.call_method(
		Some("org.freedesktop.DBus"),
		"/org/freedesktop/DBus",
		Some("org.freedesktop.DBus"),
		"NameHasOwner",
		&(name,),
	)?;
	reply.body().deserialize()
}

/// A desktop-file id usable as a D-Bus well-known name: at most 255 chars, at
/// least two non-empty dot-separated elements of `[A-Za-z0-9_-]`, no element
/// starting with a digit.
fn valid_dbus_app_name(name: &str) -> bool {
	name.len() <= 255
		&& name.contains('.')
		&& name.split('.').all(|element| {
			!element.is_empty()
				&& !element.starts_with(|c: char| c.is_ascii_digit())
				&& element
					.chars()
					.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
		})
}

/// Desktop Entry spec, D-Bus activation: object path is "/" + the bus name
/// with '.' -> '/' and '-' -> '_'.
fn app_object_path(name: &str) -> Option<String> {
	if !valid_dbus_app_name(name) {
		return None;
	}
	Some(format!("/{}", name.replace('.', "/").replace('-', "_")))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn object_path_derivation() {
		assert_eq!(
			app_object_path("org.gnome.Calculator").as_deref(),
			Some("/org/gnome/Calculator")
		);
		assert_eq!(
			app_object_path("org.gnome.font-viewer").as_deref(),
			Some("/org/gnome/font_viewer")
		);
		assert_eq!(
			app_object_path("io.github.some_app").as_deref(),
			Some("/io/github/some_app")
		);
	}

	#[test]
	fn invalid_dbus_names_rejected() {
		assert_eq!(app_object_path("firefox"), None); // no dot
		assert_eq!(app_object_path("org..Broken"), None); // empty element
		assert_eq!(app_object_path(".org.gnome"), None); // leading dot
		assert_eq!(app_object_path("org.gnome."), None); // trailing dot
		assert_eq!(app_object_path("org.1password"), None); // element starts with digit
		assert_eq!(app_object_path("org.gnome.Bad App"), None); // invalid character
		assert_eq!(app_object_path(""), None);
	}

	#[test]
	fn parse_window_calls_list() {
		let json = r#"[
			{"in_current_workspace": true, "wm_class": "firefox", "wm_class_instance": "Navigator",
			 "pid": 1234, "id": 1, "frame_type": 0, "window_type": 0, "focus": false,
			 "title": "Page - Mozilla Firefox", "x": 0, "y": 0, "width": 800, "height": 600},
			{"wm_class": null, "wm_class_instance": null, "pid": 99, "id": 2,
			 "window_type": 0, "focus": true},
			{"wm_class": "gnome-shell", "wm_class_instance": "gnome-shell", "pid": 50,
			 "id": 3, "window_type": 6, "focus": false},
			{"not_a_window": true}
		]"#;
		let listed = parse_window_list(json).expect("valid JSON parses");
		// Non-normal window filtered, malformed entry skipped.
		assert_eq!(listed.len(), 2);
		assert_eq!(listed[0].id, 1);
		assert!(listed[0].has_title);
		assert_eq!(listed[0].window.app_id, "firefox");
		assert_eq!(listed[0].window.instance, "Navigator");
		assert_eq!(listed[0].window.title, "Page - Mozilla Firefox");
		assert!(!listed[0].window.focused);
		assert_eq!(listed[1].id, 2);
		assert!(!listed[1].has_title);
		assert_eq!(listed[1].window.app_id, "");
		assert_eq!(listed[1].window.title, "");
		assert!(listed[1].window.focused);
	}

	#[test]
	fn parse_window_calls_list_rejects_non_json() {
		assert!(parse_window_list("not json").is_err());
	}

	#[test]
	fn dry_run_report_format() {
		let windows = vec![
			TopWindow {
				stable_key: 1,
				app_id: "firefox".to_owned(),
				instance: "Navigator".to_owned(),
				title: "one".to_owned(),
				focused: false,
			},
			TopWindow {
				stable_key: 2,
				app_id: "code".to_owned(),
				instance: "code".to_owned(),
				title: "two".to_owned(),
				focused: true,
			},
		];
		let report = dry_run_report(&windows, 1);
		let mut lines = report.lines();
		assert_eq!(
			lines.next(),
			Some(r#"would focus: "two" (code, instance code, focused)"#)
		);
		assert_eq!(
			lines.next(),
			Some(r#"  - "one" (firefox, instance Navigator)"#)
		);
		assert_eq!(
			lines.next(),
			Some(r#"  - "two" (code, instance code, focused)"#)
		);
		assert_eq!(lines.next(), None);
	}
}
