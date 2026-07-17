use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use base64::{Engine as _, engine::general_purpose};
use freedesktop_desktop_entry::{DesktopEntry, Iter, default_paths};
use openaction::*;
use serde::{Deserialize, Serialize};
use tux_icons::icon_fetcher::IconFetcher;

mod focus;

use focus::FocusAttempt;
use focus::matching;

fn is_flatpak() -> bool {
	use std::env::var;
	var("FLATPAK_ID").is_ok()
		|| var("container")
			.map(|x| x.to_lowercase().trim() == "flatpak")
			.unwrap_or(false)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AppInfo {
	pub path: String,
	pub name: String,
	pub exec: String,
	pub icon: Option<String>,
	pub terminal: bool,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct LaunchAppSettings {
	pub app: Option<String>,
	pub args: Option<String>,
}

pub struct LaunchAppAction;

#[async_trait]
impl Action for LaunchAppAction {
	const UUID: ActionUuid = "me.amankhanna.oadesktopentry.launchapp";
	type Settings = LaunchAppSettings;

	async fn will_appear(
		&self,
		instance: &Instance,
		_settings: &Self::Settings,
	) -> OpenActionResult<()> {
		send_apps_to_pi(instance).await
	}

	async fn did_receive_settings(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		update_icon(instance, settings.app.as_deref()).await
	}

	async fn property_inspector_did_appear(
		&self,
		instance: &Instance,
		_settings: &Self::Settings,
	) -> OpenActionResult<()> {
		send_apps_to_pi(instance).await
	}

	async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
		send_apps_to_pi(instance).await?;
		launch_app(settings.app.as_deref(), settings.args.as_deref());
		Ok(())
	}

	async fn dial_up(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.key_up(instance, settings).await
	}
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct FocusOrLaunchSettings {
	pub app: Option<String>,
	pub args: Option<String>,
	/// Manual window match override (class/app id, or title in "title" mode).
	pub window_match: Option<String>,
	/// "auto" (default), "class" (exact class only) or "title" (also match titles).
	pub match_mode: Option<String>,
	/// Cycle through an app's windows on repeated presses (default true).
	pub cycle_windows: Option<bool>,
}

impl FocusOrLaunchSettings {
	fn match_spec(&self, app_path: &str) -> matching::MatchSpec {
		matching::build_spec(
			app_path,
			self.window_match.as_deref(),
			self.match_mode.as_deref().unwrap_or("auto"),
			self.cycle_windows.unwrap_or(true),
		)
	}
}

pub struct FocusOrLaunchAction;

#[async_trait]
impl Action for FocusOrLaunchAction {
	const UUID: ActionUuid = "me.amankhanna.oadesktopentry.focusorlaunch";
	type Settings = FocusOrLaunchSettings;

	async fn will_appear(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		send_apps_to_pi(instance).await?;
		update_icon(instance, settings.app.as_deref()).await
	}

	async fn did_receive_settings(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		update_icon(instance, settings.app.as_deref()).await
	}

	async fn property_inspector_did_appear(
		&self,
		instance: &Instance,
		_settings: &Self::Settings,
	) -> OpenActionResult<()> {
		send_apps_to_pi(instance).await
	}

	async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
		let Some(app_path) = settings.app.clone().filter(|s| !s.is_empty()) else {
			return instance.show_alert().await;
		};

		// One attempt per key at a time: a second press while a slow compositor is
		// still being queried would race the first (and double-cycle). Keyed by
		// instance so one slow button never blocks the others; the guard's Drop
		// releases the key on every exit path, including panics in the task.
		static IN_FLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
			std::sync::LazyLock::new(Default::default);
		struct InFlightGuard(String);
		impl Drop for InFlightGuard {
			fn drop(&mut self) {
				if let Ok(mut in_flight) = IN_FLIGHT.lock() {
					in_flight.remove(&self.0);
				}
			}
		}
		{
			let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
			if !in_flight.insert(instance.instance_id.clone()) {
				log::debug!("Focus attempt already in flight for this key; ignoring press");
				return Ok(());
			}
		}
		let guard = InFlightGuard(instance.instance_id.clone());

		// Run detached so a slow backend cannot stall the plugin's serial event
		// loop; desktop-entry parsing, backend IPC and launching are all blocking,
		// so they run on the blocking pool.
		let Some(instance) = get_instance(instance.instance_id.clone()).await else {
			return Ok(());
		};
		let settings = settings.clone();
		tokio::spawn(async move {
			let _guard = guard;
			let attempt = tokio::task::spawn_blocking(move || {
				let spec = settings.match_spec(&app_path);
				let attempt = focus::focus_window(&spec, false);
				match &attempt {
					FocusAttempt::NoMatch => {
						log::info!("No matching window; launching app");
						launch_app(settings.app.as_deref(), settings.args.as_deref());
					}
					FocusAttempt::Unavailable(reason) => {
						log::warn!("No usable focus backend ({reason}); launching app");
						launch_app(settings.app.as_deref(), settings.args.as_deref());
					}
					_ => {}
				}
				attempt
			})
			.await
			.unwrap_or_else(|e| FocusAttempt::Failed(format!("focus task panicked: {e}")));

			let feedback = match attempt {
				FocusAttempt::Focused(description) => {
					log::info!("Focused existing window: {description}");
					instance.show_ok().await
				}
				FocusAttempt::Failed(reason) => {
					// The window most likely exists but could not be activated;
					// launching another instance would make things worse.
					log::error!("Focusing failed: {reason}");
					instance.show_alert().await
				}
				_ => instance.show_ok().await,
			};
			if let Err(error) = feedback {
				log::warn!("Failed to send key feedback: {error}");
			}
		});
		Ok(())
	}

	async fn dial_up(
		&self,
		instance: &Instance,
		settings: &Self::Settings,
	) -> OpenActionResult<()> {
		self.key_up(instance, settings).await
	}
}

async fn update_icon(instance: &Instance, app: Option<&str>) -> OpenActionResult<()> {
	let icon = app
		.filter(|s| !s.is_empty())
		.and_then(|path| IconFetcher::new().get_icon_path_from_desktop(path))
		.and_then(|path| icon_to_base64(&path))
		.unwrap_or_else(|| "icon".to_owned());

	instance.set_image(Some(icon), None).await
}

async fn send_apps_to_pi(instance: &Instance) -> OpenActionResult<()> {
	let apps = get_installed_apps();
	log::debug!("Sending {} apps to property inspector", apps.len());
	instance
		.send_to_property_inspector(serde_json::json!({ "apps": apps }))
		.await
}

fn launch_app(app_path: Option<&str>, custom_args: Option<&str>) {
	let Some(app) = app_path.filter(|s| !s.is_empty()).and_then(find_app) else {
		return;
	};

	let exec = app
		.exec
		.replace("%u", "")
		.replace("%U", "")
		.replace("%f", "")
		.replace("%F", "")
		.replace("%i", "")
		.replace("%c", "")
		.replace("%k", "")
		.replace("%%", "%");
	let exec = exec.trim();

	let full_command = match custom_args.filter(|s| !s.trim().is_empty()) {
		Some(args) => format!("{} {}", exec, args),
		None => exec.to_owned(),
	};

	let full_command = if app.terminal {
		let terminals = [
			("x-terminal-emulator", "-e"),
			("gnome-terminal", "--"),
			("konsole", "-e"),
			("xfce4-terminal", "-e"),
			("mate-terminal", "-e"),
			("tilix", "-e"),
			("alacritty", "-e"),
			("kitty", "--"),
			("foot", ""),
			("xterm", "-e"),
		];
		let (terminal, flag) = terminals
			.iter()
			.find(|(t, _)| {
				Command::new("which")
					.arg(t)
					.output()
					.is_ok_and(|o| o.status.success())
			})
			.unwrap_or_else(|| {
				log::warn!("No terminal emulator found, defaulting to xterm");
				&("xterm", "-e")
			});
		if flag.is_empty() {
			format!("{} {}", terminal, full_command)
		} else {
			format!("{} {} {}", terminal, flag, full_command)
		}
	} else {
		full_command
	};

	let (command, args): (&str, Vec<&str>) = if is_flatpak() {
		("flatpak-spawn", vec!["--host", "sh", "-c", &full_command])
	} else {
		("sh", vec!["-c", &full_command])
	};

	log::info!("Launching: {}", full_command);
	if let Err(e) = Command::new(command)
		.args(args)
		.current_dir(std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_owned()))
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
	{
		log::error!("Failed to launch {}: {e}", full_command);
	}
}

fn find_app(path: &str) -> Option<AppInfo> {
	let locales: &[&str] = &[];

	let path = Path::new(path);
	let entry = DesktopEntry::from_path(path, locales.into()).ok()?;

	Some(AppInfo {
		path: path.to_string_lossy().into_owned(),
		name: entry.name(locales)?.into_owned(),
		exec: entry.exec()?.to_owned(),
		icon: entry.icon().map(|s| s.to_owned()),
		terminal: entry.terminal(),
	})
}

fn get_installed_apps() -> Vec<AppInfo> {
	let locales: &[&str] = &[];

	let mut apps: Vec<AppInfo> = Iter::new(default_paths())
		.filter_map(|path| {
			let entry = DesktopEntry::from_path(&path, locales.into()).ok()?;

			if entry.no_display() || entry.hidden() {
				return None;
			}

			Some(AppInfo {
				path: path.to_string_lossy().into_owned(),
				name: entry.name(locales)?.into_owned(),
				exec: entry.exec()?.to_owned(),
				icon: entry.icon().map(|s| s.to_owned()),
				terminal: entry.terminal(),
			})
		})
		.collect();

	apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
	apps
}

fn icon_to_base64(path: &Path) -> Option<String> {
	let data = fs::read(path).ok()?;
	let mime = match path.extension()?.to_str()? {
		"svg" => "svg+xml",
		"png" => "png",
		"xpm" => "x-xpixmap",
		"ico" => "x-icon",
		"jpg" | "jpeg" => "jpeg",
		_ => path.extension()?.to_str()?,
	};
	Some(format!(
		"data:image/{mime};base64,{}",
		general_purpose::STANDARD.encode(&data)
	))
}

#[tokio::main]
async fn main() -> OpenActionResult<()> {
	{
		use simplelog::*;
		if let Err(error) = TermLogger::init(
			LevelFilter::Debug,
			Config::default(),
			TerminalMode::Stdout,
			ColorChoice::Never,
		) {
			eprintln!("Logger initialization failed: {}", error);
		}
	}

	let args: Vec<String> = std::env::args().collect();
	if args.get(1).map(String::as_str) == Some("focus-test") {
		focus_test(&args[2..]);
		return Ok(());
	}

	register_action(LaunchAppAction).await;
	register_action(FocusOrLaunchAction).await;

	run(args).await
}

/// Hidden CLI mode for testing the focus backends without Stream Deck hardware:
/// `oadesktopentry focus-test [--match S] [--mode auto|class|title] [--no-cycle]
///  [--dry-run] [--launch] <desktop-file-or-name>`.
/// Exit codes: 0 focused, 2 no match, 3 no usable backend, 4 activation failed.
fn focus_test(args: &[String]) {
	let mut window_match: Option<String> = None;
	let mut mode = "auto".to_owned();
	let mut cycle = true;
	let mut dry_run = false;
	let mut allow_launch = false;
	let mut target: Option<String> = None;

	let mut iter = args.iter();
	while let Some(arg) = iter.next() {
		match arg.as_str() {
			"--match" => window_match = iter.next().cloned(),
			"--mode" => mode = iter.next().cloned().unwrap_or(mode),
			"--no-cycle" => cycle = false,
			"--dry-run" => dry_run = true,
			"--launch" => allow_launch = true,
			other if !other.starts_with('-') => target = Some(other.to_owned()),
			other => {
				eprintln!("unknown flag: {other}");
				std::process::exit(64);
			}
		}
	}

	let Some(target) = target else {
		eprintln!(
			"usage: focus-test [--match S] [--mode auto|class|title] [--no-cycle] [--dry-run] [--launch] <desktop-file-or-name>"
		);
		std::process::exit(64);
	};

	// Resolve the target to a desktop file if possible; otherwise treat it as a raw match string.
	let app_path = if Path::new(&target).is_file() {
		Some(target.clone())
	} else {
		let bare = target.strip_suffix(".desktop").unwrap_or(&target);
		get_installed_apps()
			.into_iter()
			.find(|app| {
				app.name.eq_ignore_ascii_case(&target)
					|| Path::new(&app.path)
						.file_stem()
						.and_then(|s| s.to_str())
						.is_some_and(|stem| stem.eq_ignore_ascii_case(bare))
			})
			.map(|app| app.path)
	};

	let spec = match &app_path {
		Some(path) => {
			println!("desktop entry: {path}");
			matching::build_spec(path, window_match.as_deref(), &mode, cycle)
		}
		None => {
			println!("no desktop entry found for \"{target}\"; using it as a raw match string");
			matching::build_spec(
				"",
				Some(window_match.as_deref().unwrap_or(&target)),
				&mode,
				cycle,
			)
		}
	};
	println!("match candidates: {:?}", spec.candidates);

	match focus::focus_window(&spec, dry_run) {
		FocusAttempt::Focused(description) => {
			println!("FOCUSED {description}");
		}
		FocusAttempt::NoMatch => {
			println!("NO MATCH — would launch");
			if allow_launch {
				if let Some(path) = &app_path {
					launch_app(Some(path), None);
					println!("launched {path}");
				}
			}
			std::process::exit(2);
		}
		FocusAttempt::Unavailable(reason) => {
			println!("NO BACKEND: {reason}");
			std::process::exit(3);
		}
		FocusAttempt::Failed(reason) => {
			println!("FAILED: {reason}");
			std::process::exit(4);
		}
	}
}
