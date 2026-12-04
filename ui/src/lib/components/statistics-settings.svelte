<script lang="ts">
	// The usage statistics: the switch, and the id this installation has at theca.rs while
	// they are on.
	import { invoke } from '@tauri-apps/api/core';
	import { openUrl } from '@tauri-apps/plugin-opener';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Label } from '#lib/components/ui/label/index.js';
	import { Switch } from '#lib/components/ui/switch/index.js';
	import { app, attempt, reload } from '#lib/app.svelte.js';
	import { m } from '#lib/paraglide/messages.js';

	const on = $derived(app.status?.statistics === 'on');
	const id = $derived(app.status?.installation_id ?? null);

	async function set(on: boolean) {
		await attempt(() => invoke('set_statistics', { on }));
		await attempt(reload);
	}
</script>

<div id="statistics-settings" class="grid gap-2">
	<h3 class="font-medium">{m.statistics_settings()}</h3>
	<div class="flex items-center gap-2">
		<Switch id="statistics" checked={on} onCheckedChange={set} />
		<Label for="statistics">{m.statistics_switch()}</Label>
		<Button
			size="sm"
			variant="link"
			onclick={() => attempt(() => openUrl('https://theca.rs/privacy'))}
		>
			{m.statistics_what()}
		</Button>
	</div>
	{#if id}
		<p class="font-mono text-xs text-muted-foreground">{m.statistics_id({ id })}</p>
	{/if}
	<p class="text-xs text-muted-foreground">{m.statistics_hint()}</p>
</div>
