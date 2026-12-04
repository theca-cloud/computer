<script lang="ts">
	// The two questions, asked once (after the first sign-in, each until it is answered): a daily
	// summary of rounded counts to theca.rs, and error reports (what failed and where in Theca's
	// code). Each line has its own two equal buttons and is shown only while it is unanswered.
	// No answer is no: nothing is sent.
	import { invoke } from '@tauri-apps/api/core';
	import { openUrl } from '@tauri-apps/plugin-opener';
	import { Button } from '#lib/components/ui/button/index.js';
	import * as Card from '#lib/components/ui/card/index.js';
	import { app, attempt, reload } from '#lib/app.svelte.js';
	import { m } from '#lib/paraglide/messages.js';

	let busy = $state(false);

	async function answer(command: 'set_statistics' | 'set_error_reports', on: boolean) {
		busy = true;
		await attempt(() => invoke(command, { on }));
		await attempt(reload);
		busy = false;
	}
</script>

<Card.Root id="statistics-card" class="mb-4">
	<Card.Header>
		<Card.Title>{m.statistics_title()}</Card.Title>
	</Card.Header>
	<Card.Content class="grid gap-4">
		{#if app.status?.statistics === null}
			<div id="statistics-question" class="grid gap-2">
				<p class="text-sm text-muted-foreground">{m.statistics_text()}</p>
				<div class="flex flex-wrap items-center gap-2">
					<Button variant="outline" disabled={busy} onclick={() => answer('set_statistics', true)}>
						{m.statistics_send()}
					</Button>
					<Button variant="outline" disabled={busy} onclick={() => answer('set_statistics', false)}>
						{m.statistics_dont()}
					</Button>
					<Button variant="link" onclick={() => attempt(() => openUrl('https://theca.rs/privacy'))}>
						{m.statistics_what()}
					</Button>
				</div>
			</div>
		{/if}
		{#if app.status?.error_reports === null}
			<div id="error-reports-question" class="grid gap-2">
				<p class="text-sm text-muted-foreground">{m.error_reports_text()}</p>
				<div class="flex flex-wrap items-center gap-2">
					<Button
						variant="outline"
						disabled={busy}
						onclick={() => answer('set_error_reports', true)}
					>
						{m.statistics_send()}
					</Button>
					<Button
						variant="outline"
						disabled={busy}
						onclick={() => answer('set_error_reports', false)}
					>
						{m.statistics_dont()}
					</Button>
					<Button variant="link" onclick={() => attempt(() => openUrl('https://theca.rs/privacy'))}>
						{m.statistics_what()}
					</Button>
				</div>
			</div>
		{/if}
	</Card.Content>
</Card.Root>
