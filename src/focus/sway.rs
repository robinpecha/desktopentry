//! sway / i3 focus backend: list views from the i3 IPC `GET_TREE` reply and
//! activate the match with a `[con_id=…] focus` command (blocking `swayipc`).

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use swayipc::{Connection, Node};

use super::FocusAttempt;
use super::matching::{self, MatchSpec, TopWindow};

/// Wall-clock budget for all IPC in one attempt, so a wedged compositor
/// cannot hang the key handler.
const IPC_BUDGET: Duration = Duration::from_secs(3);

/// Re-arms socket timeouts to whatever remains of the budget. The stream is a
/// dup of the `Connection`'s socket, and `SO_RCVTIMEO`/`SO_SNDTIMEO` live on
/// the shared file description, so the timeouts apply to the crate's I/O too.
struct DeadlineSocket {
	stream: UnixStream,
	deadline: Instant,
}

impl DeadlineSocket {
	fn rearm(&self) -> Result<(), String> {
		let remaining = self
			.deadline
			.checked_duration_since(Instant::now())
			.filter(|d| !d.is_zero())
			.ok_or_else(|| format!("IPC budget of {IPC_BUDGET:?} exhausted"))?;
		self.stream
			.set_read_timeout(Some(remaining))
			.and_then(|()| self.stream.set_write_timeout(Some(remaining)))
			.map_err(|e| format!("cannot set socket timeout: {e}"))
	}
}

fn connect() -> Result<(Connection, DeadlineSocket), String> {
	// Resolve the socket ourselves instead of `Connection::new()`: the crate's
	// discovery would fall back to spawning `i3/sway --get-socketpath`, and we
	// need our own handle on the stream to enforce timeouts.
	let path = ["SWAYSOCK", "I3SOCK"]
		.iter()
		.find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
		.ok_or_else(|| "SWAYSOCK is not set".to_owned())?;
	let deadline = Instant::now() + IPC_BUDGET;
	let stream = super::connect_unix_with_deadline(std::path::Path::new(&path), deadline)?;
	let socket = DeadlineSocket {
		stream: stream
			.try_clone()
			.map_err(|e| format!("cannot clone socket: {e}"))?,
		deadline,
	};
	Ok((Connection::from(stream), socket))
}

/// A view (window) node carries `shell` / `app_id` (sway) or an X11 window id
/// with `window_properties` (XWayland, i3); containers have none of these.
fn view_of(node: &Node) -> Option<TopWindow> {
	let props = node.window_properties.as_ref();
	if node.shell.is_none() && node.app_id.is_none() && node.window.is_none() && props.is_none() {
		return None;
	}
	Some(TopWindow {
		stable_key: node.id as u64,
		app_id: node
			.app_id
			.clone()
			.or_else(|| props.and_then(|p| p.class.clone()))
			.unwrap_or_default(),
		instance: props.and_then(|p| p.instance.clone()).unwrap_or_default(),
		title: node
			.name
			.clone()
			.or_else(|| props.and_then(|p| p.title.clone()))
			.unwrap_or_default(),
		focused: node.focused,
	})
}

fn collect_views(node: &Node, windows: &mut Vec<TopWindow>, con_ids: &mut Vec<i64>) {
	if let Some(window) = view_of(node) {
		windows.push(window);
		con_ids.push(node.id);
		return; // views are leaves
	}
	// Visit children in `focus` order (most recently used first) so the flat
	// list is globally MRU-ordered; children absent from `focus` follow in
	// tree order. Scratchpad windows are floating children of the
	// `__i3_scratch` workspace and are collected like any others.
	let children: Vec<&Node> = node
		.nodes
		.iter()
		.chain(node.floating_nodes.iter())
		.collect();
	let mut visited = vec![false; children.len()];
	for id in &node.focus {
		if let Some(position) = children.iter().position(|child| child.id == *id) {
			if !visited[position] {
				visited[position] = true;
				collect_views(children[position], windows, con_ids);
			}
		}
	}
	for (position, child) in children.iter().enumerate() {
		if !visited[position] {
			collect_views(child, windows, con_ids);
		}
	}
}

pub fn try_focus(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let (mut connection, socket) = match connect() {
		Ok(pair) => pair,
		Err(reason) => return FocusAttempt::Unavailable(reason),
	};

	// Post-connect failures are Failed, not Unavailable: the compositor is
	// there but unhealthy, so "no window" cannot be concluded and launching
	// a duplicate would be wrong.
	if let Err(reason) = socket.rearm() {
		return FocusAttempt::Failed(reason);
	}
	let tree = match connection.get_tree() {
		Ok(tree) => tree,
		Err(e) => return FocusAttempt::Failed(format!("GET_TREE failed: {e}")),
	};

	let mut windows: Vec<TopWindow> = Vec::new();
	let mut con_ids: Vec<i64> = Vec::new();
	collect_views(&tree, &mut windows, &mut con_ids);
	log::debug!("sway: {} views in tree", windows.len());

	let Some(index) = matching::pick(&windows, spec) else {
		return FocusAttempt::NoMatch;
	};

	if dry_run {
		let mut report = format!("would focus: {}", matching::describe(&windows[index]));
		for window in &windows {
			report.push_str("\n  - ");
			report.push_str(&matching::describe(window));
		}
		return FocusAttempt::Focused(report);
	}

	// `[con_id=…] focus` also pulls scratchpad/hidden views onto the current
	// workspace, so one command suffices for every window we listed.
	let command = format!("[con_id={}] focus", con_ids[index]);
	if let Err(reason) = socket.rearm() {
		return FocusAttempt::Failed(reason);
	}
	match connection.run_command(&command) {
		Ok(outcomes) if outcomes.is_empty() => {
			FocusAttempt::Failed(format!("`{command}` returned no outcome"))
		}
		Ok(outcomes) => {
			let errors: Vec<String> = outcomes
				.iter()
				.filter_map(|outcome| outcome.as_ref().err())
				.map(ToString::to_string)
				.collect();
			if errors.is_empty() {
				FocusAttempt::Focused(matching::describe(&windows[index]))
			} else {
				FocusAttempt::Failed(format!("`{command}` failed: {}", errors.join("; ")))
			}
		}
		Err(e) => FocusAttempt::Failed(format!("`{command}` failed: {e}")),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::{Value, json};

	/// Minimal valid tree node; `extra` overrides/extends the boilerplate.
	fn node(id: i64, node_type: &str, extra: Value) -> Value {
		let rect = json!({ "x": 0, "y": 0, "width": 0, "height": 0 });
		let mut base = json!({
			"id": id,
			"name": null,
			"type": node_type,
			"border": "none",
			"current_border_width": 0,
			"layout": "splith",
			"orientation": "none",
			"percent": null,
			"rect": rect,
			"window_rect": rect,
			"deco_rect": rect,
			"geometry": rect,
			"urgent": false,
			"focused": false,
			"focus": [],
			"nodes": [],
			"floating_nodes": [],
			"sticky": false,
		});
		if let (Some(map), Value::Object(extra)) = (base.as_object_mut(), extra) {
			map.extend(extra);
		}
		base
	}

	fn collect(tree: Value) -> (Vec<TopWindow>, Vec<i64>) {
		let root: Node = serde_json::from_value(tree).expect("canned tree deserializes");
		let mut windows = Vec::new();
		let mut con_ids = Vec::new();
		collect_views(&root, &mut windows, &mut con_ids);
		(windows, con_ids)
	}

	fn sample_tree() -> Value {
		let firefox = node(
			30,
			"con",
			json!({
				"name": "Page — Mozilla Firefox",
				"app_id": "firefox",
				"shell": "xdg_shell",
				"pid": 100,
			}),
		);
		let gimp = node(
			40,
			"con",
			json!({
				"name": "img.png – GIMP",
				"app_id": null,
				"shell": "xwayland",
				"window": 7777,
				"window_properties": {
					"class": "Gimp", "instance": "gimp", "title": "img.png – GIMP",
				},
				"focused": true,
			}),
		);
		let split = node(
			25,
			"con",
			json!({ "focus": [40, 30], "nodes": [firefox, gimp] }),
		);
		let keepass = node(
			50,
			"floating_con",
			json!({ "name": "KeePassXC", "app_id": "org.keepassxc.KeePassXC", "shell": "xdg_shell" }),
		);
		let workspace = node(
			20,
			"workspace",
			json!({ "name": "1", "focus": [50, 25], "nodes": [split], "floating_nodes": [keepass] }),
		);
		let output = node(
			10,
			"output",
			json!({ "name": "eDP-1", "focus": [20], "nodes": [workspace] }),
		);
		// Scratchpad view intentionally missing from every `focus` array.
		let scratch_term = node(
			60,
			"floating_con",
			json!({ "name": "scratch", "app_id": "scratchterm", "shell": "xdg_shell" }),
		);
		let scratch_ws = node(
			1001,
			"workspace",
			json!({ "name": "__i3_scratch", "floating_nodes": [scratch_term] }),
		);
		let scratch_out = node(
			1000,
			"output",
			json!({ "name": "__i3", "nodes": [scratch_ws] }),
		);
		node(
			1,
			"root",
			json!({ "focus": [10], "nodes": [scratch_out, output] }),
		)
	}

	#[test]
	fn collects_views_in_focus_order_with_scratchpad_last() {
		let (windows, con_ids) = collect(sample_tree());
		// Focus order: keepass (50), then inside split gimp (40) before
		// firefox (30); the scratchpad view (60) is never in a focus array
		// and comes last even though its output is first in tree order.
		assert_eq!(con_ids, vec![50, 40, 30, 60]);
		assert_eq!(windows.len(), 4);
		assert_eq!(windows[0].app_id, "org.keepassxc.KeePassXC");
		assert!(!windows[0].focused);
		assert_eq!(windows[3].app_id, "scratchterm");
	}

	#[test]
	fn xwayland_view_maps_class_and_instance() {
		let (windows, _) = collect(sample_tree());
		let gimp = &windows[1];
		assert_eq!(gimp.app_id, "Gimp");
		assert_eq!(gimp.instance, "gimp");
		assert_eq!(gimp.title, "img.png – GIMP");
		assert!(gimp.focused);
	}

	#[test]
	fn containers_and_workspaces_are_not_views() {
		let (_, con_ids) = collect(sample_tree());
		for structural in [1i64, 10, 20, 25, 1000, 1001] {
			assert!(!con_ids.contains(&structural));
		}
	}

	#[test]
	fn view_without_app_id_is_still_listed() {
		// A native view whose client never set an app id: only `shell` marks it.
		let view = node(
			70,
			"con",
			json!({ "name": "bare", "shell": "xdg_shell", "pid": 7 }),
		);
		let ws = node(20, "workspace", json!({ "nodes": [view] }));
		let (windows, con_ids) = collect(node(1, "root", json!({ "nodes": [ws] })));
		assert_eq!(con_ids, vec![70]);
		assert_eq!(windows[0].app_id, "");
		assert_eq!(windows[0].title, "bare");
	}
}
