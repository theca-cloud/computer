<script lang="ts">
	// The OS notifications of a sync finished and a new library, one switch for
	// the whole computer. A stop and an update waiting are always said.
	import { invoke } from '@tauri-apps/api/core';
	import { Label } from '#lib/components/ui/label/index.js';
	import { Switch } from '#lib/components/ui/switch/index.js';
	import { app, attempt, reload } from '#lib/app.svelte.js';
	import { m } from '#lib/paraglide/messages.js';

	async function set(on: boolean) {
		await attempt(() => invoke('set_notifications', { on }));
		await attempt(reload);
	}
</script>

<div id="notifications-settings" class="grid gap-1">
	<div class="flex items-center gap-2">
		<Switch
			id="notifications"
			checked={app.status?.notifications ?? true}
			onCheckedChange={set}
			aria-describedby="notifications-hint"
		/>
		<Label for="notifications">{m.notifications()}</Label>
	</div>
	<p id="notifications-hint" class="text-xs text-muted-foreground">{m.notifications_hint()}</p>
</div>
