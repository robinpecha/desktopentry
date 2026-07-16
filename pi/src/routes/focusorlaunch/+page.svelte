<script lang="ts">
	import { actionSettings, eventTarget } from "@openaction/svelte-pi";

	interface AppInfo {
		path: string;
		name: string;
		exec: string;
		icon: string | null;
		terminal: boolean;
	}

	let apps: AppInfo[] = $state([]);
	let selectedApp = $derived($actionSettings.app ?? "");

	eventTarget.addEventListener("sendToPropertyInspector", (event: any) => {
		if (event.detail.payload.apps) apps = event.detail.payload.apps;
	});

	function handleSelect(event: Event) {
		const value = (event.target as HTMLSelectElement).value;
		$actionSettings = { ...$actionSettings, app: value };
	}

	function handleArgs(event: Event) {
		const value = (event.target as HTMLInputElement).value;
		$actionSettings = { ...$actionSettings, args: value };
	}

	function handleWindowMatch(event: Event) {
		const value = (event.target as HTMLInputElement).value;
		$actionSettings = { ...$actionSettings, window_match: value };
	}

	function handleMatchMode(event: Event) {
		const value = (event.target as HTMLSelectElement).value;
		$actionSettings = { ...$actionSettings, match_mode: value };
	}

	function handleCycle(event: Event) {
		const value = (event.target as HTMLInputElement).checked;
		$actionSettings = { ...$actionSettings, cycle_windows: value };
	}
</script>

<div class="space-y-4">
	<div class="select-wrapper">
		<select value={selectedApp} onchange={handleSelect} class="w-full">
			<option value="">Select an app</option>
			<option disabled>──────────</option>
			{#each apps as app}
				<option value={app.path}>{app.name}</option>
			{/each}
		</select>
	</div>

	{#if selectedApp}
		<p class="text-sm text-neutral-400">
			Focuses the app's window if it is already running; launches it otherwise.
		</p>

		<div>
			<label for="args" class="mb-1 block text-sm font-medium text-neutral-400">
				Custom arguments (when launching)
			</label>
			<input
				id="args"
				type="text"
				value={$actionSettings.args}
				oninput={handleArgs}
				placeholder="e.g. --fullscreen --debug"
				class="w-full rounded-lg border border-neutral-600 bg-neutral-700 px-3 py-2 text-sm text-neutral-100 placeholder-neutral-500 focus:border-neutral-600 focus:ring-1 focus:ring-neutral-600 focus:outline-none"
			/>
		</div>

		<div>
			<label for="window-match" class="mb-1 block text-sm font-medium text-neutral-400">
				Window match override (optional)
			</label>
			<input
				id="window-match"
				type="text"
				value={$actionSettings.window_match}
				oninput={handleWindowMatch}
				placeholder="window class, e.g. firefox"
				class="w-full rounded-lg border border-neutral-600 bg-neutral-700 px-3 py-2 text-sm text-neutral-100 placeholder-neutral-500 focus:border-neutral-600 focus:ring-1 focus:ring-neutral-600 focus:outline-none"
			/>
		</div>

		<div>
			<label for="match-mode" class="mb-1 block text-sm font-medium text-neutral-400">
				Match by
			</label>
			<div class="select-wrapper">
				<select
					id="match-mode"
					value={$actionSettings.match_mode ?? "auto"}
					onchange={handleMatchMode}
					class="w-full"
				>
					<option value="auto">Auto (window class, fuzzy)</option>
					<option value="class">Window class (exact)</option>
					<option value="title">Window class + title</option>
				</select>
			</div>
		</div>

		<label class="flex items-center gap-2 text-sm font-medium text-neutral-400">
			<input
				type="checkbox"
				checked={$actionSettings.cycle_windows ?? true}
				onchange={handleCycle}
			/>
			Cycle through the app's windows on repeated presses
		</label>
	{/if}
</div>
