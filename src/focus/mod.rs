//! Cross-desktop "focus an existing window" support.
//!
//! Each backend implements `try_focus(spec, dry_run) -> FocusAttempt`, doing its own
//! listing, matching (via [`matching::pick`]) and activation in one connection session.
//! [`focus_window`] detects the session type and walks the applicable backends in order.
//!
//! Backends must bound every external wait (D-Bus call, socket read, X reply) to a few
//! seconds so a wedged compositor never hangs the key handler.
//!
//! In `dry_run` mode a backend that can list windows returns `Focused` without
//! activating anything; the description's first line is the would-be-focused window
//! and subsequent lines enumerate every window it saw.

pub mod matching;

mod cosmic;
mod gnome;
mod hyprland;
mod kwin;
mod niri;
mod sway;
mod wlr;
mod x11;

use matching::MatchSpec;

pub enum FocusAttempt {
	/// Backend not applicable or not reachable in this session — try the next tier.
	Unavailable(String),
	/// Backend works and is authoritative; no window matched — caller should launch.
	NoMatch,
	/// A matching window was activated (or would be, in a dry run).
	Focused(String),
	/// Backend applicable but activation failed — the window likely exists,
	/// so the caller should not blindly launch a second instance.
	Failed(String),
}

type Backend = (&'static str, fn(&MatchSpec, bool) -> FocusAttempt);

fn env_set(name: &str) -> bool {
	std::env::var(name).is_ok_and(|v| !v.is_empty())
}

fn backends() -> Vec<Backend> {
	let wayland = env_set("WAYLAND_DISPLAY");
	let x11_possible = env_set("DISPLAY");
	let desktop = std::env::var("XDG_CURRENT_DESKTOP")
		.unwrap_or_default()
		.to_uppercase();

	let mut tiers: Vec<Backend> = Vec::new();
	if wayland {
		if desktop.contains("KDE") {
			tiers.push(("kwin", kwin::try_focus));
		} else if desktop.contains("GNOME") {
			tiers.push(("gnome", gnome::try_focus));
		} else {
			if env_set("SWAYSOCK") {
				tiers.push(("sway", sway::try_focus));
			}
			if env_set("NIRI_SOCKET") {
				tiers.push(("niri", niri::try_focus));
			}
			if env_set("HYPRLAND_INSTANCE_SIGNATURE") {
				tiers.push(("hyprland", hyprland::try_focus));
			}
			if desktop.contains("COSMIC") {
				tiers.push(("cosmic", cosmic::try_focus));
			}
			tiers.push(("wlr", wlr::try_focus));
		}
		// XWayland last resort: only sees X11 windows, so only its positive
		// matches are meaningful — but a miss leads to launching either way.
		if x11_possible {
			tiers.push(("x11-xwayland", x11::try_focus));
		}
	} else if x11_possible {
		tiers.push(("x11", x11::try_focus));
	}
	tiers
}

/// Try to focus a window matching `spec` using the best backend for this session.
pub fn focus_window(spec: &MatchSpec, dry_run: bool) -> FocusAttempt {
	let tiers = backends();
	if tiers.is_empty() {
		return FocusAttempt::Unavailable(
			"no graphical session detected (neither WAYLAND_DISPLAY nor DISPLAY is set)".to_owned(),
		);
	}

	let mut failures: Vec<String> = Vec::new();
	let mut unavailable: Vec<String> = Vec::new();

	for (name, backend) in tiers {
		match backend(spec, dry_run) {
			FocusAttempt::Focused(description) => {
				return FocusAttempt::Focused(format!("[{name}] {description}"));
			}
			FocusAttempt::NoMatch => {
				log::debug!("focus backend {name}: no matching window");
				// A prior backend failed mid-activation, so a window likely
				// exists that this (possibly less capable) backend cannot see —
				// report the failure instead of triggering a duplicate launch.
				if !failures.is_empty() {
					break;
				}
				return FocusAttempt::NoMatch;
			}
			FocusAttempt::Unavailable(reason) => {
				log::debug!("focus backend {name}: unavailable: {reason}");
				unavailable.push(format!("{name}: {reason}"));
			}
			FocusAttempt::Failed(reason) => {
				log::warn!("focus backend {name}: failed: {reason}");
				failures.push(format!("{name}: {reason}"));
			}
		}
	}

	if !failures.is_empty() {
		FocusAttempt::Failed(failures.join("; "))
	} else {
		FocusAttempt::Unavailable(unavailable.join("; "))
	}
}
