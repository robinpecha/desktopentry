//! Shared window-matching logic used by all focus backends.

use std::path::Path;

use freedesktop_desktop_entry::DesktopEntry;

/// How windows should be matched against the selected application.
#[derive(Clone, Debug)]
pub struct MatchSpec {
	/// Candidate strings for app id / window class matching, highest priority first.
	pub candidates: Vec<String>,
	/// Allow substring matches on class/instance (match modes "auto" and "title").
	pub substring_ok: bool,
	/// Also match window titles by substring (match mode "title").
	pub match_title: bool,
	/// Cycle through multiple matching windows when one of them is already focused.
	pub cycle: bool,
}

/// A toplevel window as reported by a focus backend.
///
/// `app_id` is the Wayland app id, or the class (second) part of X11 WM_CLASS.
/// `instance` is the instance (first) part of WM_CLASS where applicable, else empty.
/// Backends should order the list topmost/most-recently-used first when they can,
/// since [`pick`] prefers the first best match and cycles in list order.
#[derive(Clone, Debug)]
pub struct TopWindow {
	/// Backend-stable identity (window id, address, handle sequence). Only used
	/// to give cycling an order that doesn't change between presses; it does not
	/// need to be meaningful across sessions.
	pub stable_key: u64,
	pub app_id: String,
	pub instance: String,
	pub title: String,
	pub focused: bool,
}

/// Build a [`MatchSpec`] from the action settings.
pub fn build_spec(
	app_path: &str,
	window_match: Option<&str>,
	match_mode: &str,
	cycle: bool,
) -> MatchSpec {
	let (substring_ok, match_title) = match match_mode {
		"class" => (false, false),
		"title" => (true, true),
		_ => (true, false), // "auto"
	};

	let candidates = match window_match.map(str::trim).filter(|s| !s.is_empty()) {
		Some(explicit) => vec![explicit.to_owned()],
		None => derive_candidates(app_path),
	};

	MatchSpec {
		candidates,
		substring_ok,
		match_title,
		cycle,
	}
}

fn push_unique(candidates: &mut Vec<String>, value: &str) {
	let value = value.trim();
	if !value.is_empty() && !candidates.iter().any(|c| c.eq_ignore_ascii_case(value)) {
		candidates.push(value.to_owned());
	}
}

/// Derive window-class candidates from a desktop entry, in decreasing priority:
/// `StartupWMClass`, the desktop file id stem (e.g. `org.gnome.Calculator`), its
/// last dot-segment (`Calculator`), and the binary name from `Exec`.
pub fn derive_candidates(app_path: &str) -> Vec<String> {
	let locales: &[&str] = &[];
	let mut candidates = Vec::new();
	let path = Path::new(app_path);

	let entry = DesktopEntry::from_path(path, locales.into()).ok();

	if let Some(wm_class) = entry.as_ref().and_then(|e| e.startup_wm_class()) {
		push_unique(&mut candidates, wm_class);
	}

	if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
		push_unique(&mut candidates, stem);
		if let Some(last) = stem.rsplit('.').next() {
			if last.len() > 2 && !last.eq_ignore_ascii_case(stem) {
				push_unique(&mut candidates, last);
			}
		}
	}

	if let Some(exec) = entry.as_ref().and_then(|e| e.exec()) {
		for candidate in exec_candidates(exec) {
			push_unique(&mut candidates, &candidate);
		}
	}

	candidates
}

/// Extract likely window-class candidates from an `Exec=` line, skipping
/// `VAR=value` prefixes and wrapper commands (`env`, `flatpak run`, `snap run`, …).
pub fn exec_candidates(exec: &str) -> Vec<String> {
	let mut tokens = exec
		.split_whitespace()
		.map(|t| t.trim_matches(|c| c == '"' || c == '\''))
		.filter(|t| !t.is_empty())
		// Skip VAR=value environment prefixes (but not paths or flags).
		.skip_while(|t| t.contains('=') && !t.starts_with('/') && !t.starts_with('-'));

	let Some(first) = tokens.next() else {
		return Vec::new();
	};
	let base = basename(first);

	match base {
		"env" => {
			// Skip env's own flags and VAR=value assignments.
			for token in tokens {
				if token.starts_with('-') || token.contains('=') {
					continue;
				}
				return vec![basename(token).to_owned()];
			}
			Vec::new()
		}
		"sh" | "bash" | "zsh" => Vec::new(), // shell one-liners: nothing reliable
		"flatpak" => {
			// `flatpak run [options] <app-id>`: the app id is usually the window class,
			// and its last segment is a common fallback.
			let mut seen_run = false;
			for token in tokens {
				if !seen_run {
					seen_run = token == "run";
					continue;
				}
				if token.starts_with('-') {
					continue;
				}
				let mut out = vec![token.to_owned()];
				if let Some(last) = token.rsplit('.').next() {
					if !last.eq_ignore_ascii_case(token) {
						out.push(last.to_owned());
					}
				}
				return out;
			}
			Vec::new()
		}
		"snap" => {
			let mut seen_run = false;
			for token in tokens {
				if !seen_run {
					seen_run = token == "run";
					continue;
				}
				if !token.starts_with('-') {
					return vec![basename(token).to_owned()];
				}
			}
			Vec::new()
		}
		"gtk-launch" | "gapplication" | "gio" => tokens
			.find(|t| !t.starts_with('-'))
			.map(|t| vec![basename(t).to_owned()])
			.unwrap_or_default(),
		_ => vec![base.to_owned()],
	}
}

fn basename(token: &str) -> &str {
	token.rsplit('/').next().unwrap_or(token)
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
	haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Pick the window to focus: the first window with the best (candidate priority,
/// match quality) score. If cycling is enabled and one of the equally-matching
/// windows is already focused, pick the next one in `stable_key` order instead —
/// list order changes between presses on MRU-ordered backends (the activated
/// window jumps to the front), which would make list-order cycling ping-pong
/// between the two most recent windows and never reach a third.
pub fn pick(windows: &[TopWindow], spec: &MatchSpec) -> Option<usize> {
	const NO_SCORE: u32 = u32::MAX;

	let score_of = |window: &TopWindow| -> u32 {
		let mut best = NO_SCORE;
		for (priority, candidate) in spec.candidates.iter().enumerate() {
			let quality = if window.app_id == *candidate || window.instance == *candidate {
				Some(0)
			} else if window.app_id.eq_ignore_ascii_case(candidate)
				|| window.instance.eq_ignore_ascii_case(candidate)
			{
				Some(1)
			} else if spec.substring_ok
				&& (contains_ci(&window.app_id, candidate)
					|| contains_ci(&window.instance, candidate))
			{
				Some(2)
			} else if spec.match_title && contains_ci(&window.title, candidate) {
				Some(3)
			} else {
				None
			};
			if let Some(quality) = quality {
				best = best.min(priority as u32 * 4 + quality);
			}
		}
		best
	};

	let scores: Vec<u32> = windows.iter().map(score_of).collect();
	let best = scores.iter().copied().min().filter(|&s| s != NO_SCORE)?;
	let matches: Vec<usize> = (0..windows.len()).filter(|&i| scores[i] == best).collect();

	if spec.cycle && matches.len() > 1 {
		if let Some(focused) = matches.iter().find(|&&i| windows[i].focused) {
			let mut order = matches.clone();
			order.sort_by_key(|&i| windows[i].stable_key);
			let position = order.iter().position(|i| i == focused).unwrap_or(0);
			return Some(order[(position + 1) % order.len()]);
		}
	}

	matches.first().copied()
}

/// Human-readable one-line description of a window, for logs and dry runs.
pub fn describe(window: &TopWindow) -> String {
	format!(
		"\"{}\" ({}{}{})",
		window.title,
		window.app_id,
		if window.instance.is_empty() {
			String::new()
		} else {
			format!(", instance {}", window.instance)
		},
		if window.focused { ", focused" } else { "" },
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn window(app_id: &str, instance: &str, title: &str, focused: bool) -> TopWindow {
		TopWindow {
			// Distinct, list-order-aligned keys are assigned by spec()/pick() callers
			// via with_keys(); tests that don't care use 0.
			stable_key: 0,
			app_id: app_id.to_owned(),
			instance: instance.to_owned(),
			title: title.to_owned(),
			focused,
		}
	}

	fn with_keys(mut windows: Vec<TopWindow>) -> Vec<TopWindow> {
		for (i, window) in windows.iter_mut().enumerate() {
			window.stable_key = i as u64 + 1;
		}
		windows
	}

	fn spec(candidates: &[&str]) -> MatchSpec {
		MatchSpec {
			candidates: candidates.iter().map(|s| s.to_string()).collect(),
			substring_ok: true,
			match_title: false,
			cycle: true,
		}
	}

	#[test]
	fn exec_plain_path() {
		assert_eq!(exec_candidates("/usr/bin/firefox %u"), vec!["firefox"]);
	}

	#[test]
	fn exec_env_prefix_and_wrapper() {
		assert_eq!(
			exec_candidates("env GDK_BACKEND=x11 /opt/app/bin/myapp --flag"),
			vec!["myapp"]
		);
		assert_eq!(
			exec_candidates("QT_QPA_PLATFORM=xcb kdenlive %f"),
			vec!["kdenlive"]
		);
	}

	#[test]
	fn exec_flatpak_run() {
		assert_eq!(
			exec_candidates("/usr/bin/flatpak run --branch=stable --arch=x86_64 org.gimp.GIMP //"),
			vec!["org.gimp.GIMP", "GIMP"]
		);
	}

	#[test]
	fn exec_snap_and_shell() {
		assert_eq!(exec_candidates("snap run firefox %u"), vec!["firefox"]);
		assert_eq!(exec_candidates("sh -c 'foo | bar'"), Vec::<String>::new());
	}

	#[test]
	fn pick_prefers_exact_over_substring() {
		let windows = [
			window("firefox-esr", "Navigator", "A page", false),
			window("firefox", "Navigator", "Another page", false),
		];
		assert_eq!(pick(&windows, &spec(&["firefox"])), Some(1));
	}

	#[test]
	fn pick_respects_candidate_priority() {
		let windows = [
			window("code", "code", "editor", false),
			window("Code", "code-oss", "editor", false),
		];
		// First candidate wins even though the second candidate matches window 0 exactly.
		assert_eq!(pick(&windows, &spec(&["Code", "code"])), Some(1));
	}

	#[test]
	fn pick_cycles_when_focused() {
		let windows = with_keys(vec![
			window("firefox", "Navigator", "one", false),
			window("firefox", "Navigator", "two", true),
			window("firefox", "Navigator", "three", false),
		]);
		assert_eq!(pick(&windows, &spec(&["firefox"])), Some(2));
		let windows = with_keys(vec![
			window("firefox", "Navigator", "one", false),
			window("firefox", "Navigator", "two", false),
			window("firefox", "Navigator", "three", true),
		]);
		assert_eq!(pick(&windows, &spec(&["firefox"])), Some(0));
	}

	#[test]
	fn pick_cycles_all_windows_under_mru_reordering() {
		// MRU-first backends re-sort the freshly activated window to the front of
		// the list on the next press; cycling must still visit every window.
		let mru = |keys: &[u64], focused_key: u64| -> Vec<TopWindow> {
			keys.iter()
				.map(|&k| TopWindow {
					stable_key: k,
					app_id: "firefox".to_owned(),
					instance: String::new(),
					title: format!("w{k}"),
					focused: k == focused_key,
				})
				.collect()
		};
		let s = spec(&["firefox"]);
		// Press 1: window 1 focused and topmost.
		let windows = mru(&[1, 2, 3], 1);
		assert_eq!(windows[pick(&windows, &s).unwrap()].stable_key, 2);
		// Press 2: window 2 was activated, so it is now focused and topmost.
		let windows = mru(&[2, 1, 3], 2);
		assert_eq!(windows[pick(&windows, &s).unwrap()].stable_key, 3);
		// Press 3: window 3 focused and topmost; the cycle wraps back to 1.
		let windows = mru(&[3, 2, 1], 3);
		assert_eq!(windows[pick(&windows, &s).unwrap()].stable_key, 1);
	}

	#[test]
	fn pick_no_cycle_returns_first() {
		let mut s = spec(&["firefox"]);
		s.cycle = false;
		let windows = [
			window("firefox", "", "one", true),
			window("firefox", "", "two", false),
		];
		assert_eq!(pick(&windows, &s), Some(0));
	}

	#[test]
	fn pick_single_focused_window_is_idempotent() {
		let windows = [window("firefox", "", "one", true)];
		assert_eq!(pick(&windows, &spec(&["firefox"])), Some(0));
	}

	#[test]
	fn pick_title_matching_is_gated() {
		let windows = [window("someapp", "", "My Great Document", false)];
		assert_eq!(pick(&windows, &spec(&["Great"])), None);
		let mut s = spec(&["Great"]);
		s.match_title = true;
		assert_eq!(pick(&windows, &s), Some(0));
	}

	#[test]
	fn pick_class_mode_disables_substring() {
		let mut s = spec(&["fire"]);
		s.substring_ok = false;
		let windows = [window("firefox", "", "page", false)];
		assert_eq!(pick(&windows, &s), None);
	}
}
