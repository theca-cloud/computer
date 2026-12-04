<script lang="ts">
	// The error reports: the switch, and the id they carry while they are on.
	import { invoke } from '@tauri-apps/api/core';
	import { openUrl } from '@tauri-apps/plugin-opener';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Label } from '#lib/components/ui/label/index.js';
	import { Switch } from '#lib/components/ui/switch/index.js';
	import { app, attempt, reload } from '#lib/app.svelte.js';
	import { m } from '#lib/paraglide/messages.js';

	const on = $derived(app.status?.error_reports === 'on');
	const id = $derived(app.status?.error_id ?? null);

	async function set(on: boolean) {
		await attempt(() => invoke('set_error_reports', { on }));
		await attempt(reload);
	}
</script>

<div id="error-reports-settings" class="grid gap-2">
	<h3 class="font-medium">{m.error_reports_settings()}</h3>
	<div class="flex items-center gap-2">
		<Switch id="error-reports" checked={on} onCheckedChange={set} />
		<Label for="error-reports">{m.error_reports_switch()}</Label>
		<Button
			size="sm"
			variant="link"
			onclick={() => attempt(() => openUrl('https://theca.rs/privacy'))}
		>
			{m.statistics_what()}
		</Button>
	</div>
	{#if id}
		<p class="font-mono text-xs text-muted-foreground">{m.error_reports_id({ id })}</p>
	{/if}
	<p class="text-xs text-muted-foreground">{m.error_reports_hint()}</p>
</div>
