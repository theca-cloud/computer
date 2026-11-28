<script lang="ts">
	// The question, asked once (after the first sign-in, until it is answered): a daily summary
	// of rounded counts to theca.rs, with two equal buttons. No answer is no: nothing is sent.
	import { invoke } from '@tauri-apps/api/core';
	import { openUrl } from '@tauri-apps/plugin-opener';
	import { Button } from '#lib/components/ui/button/index.js';
	import * as Card from '#lib/components/ui/card/index.js';
	import { attempt, reload } from '#lib/app.svelte.js';
	import { m } from '#lib/paraglide/messages.js';

	let busy = $state(false);

	async function answer(on: boolean) {
		busy = true;
		await attempt(() => invoke('set_statistics', { on }));
		await attempt(reload);
		busy = false;
	}
</script>

<Card.Root id="statistics-card" class="mb-4">
	<Card.Header>
		<Card.Title>{m.statistics_title()}</Card.Title>
		<Card.Description>{m.statistics_text()}</Card.Description>
	</Card.Header>
	<Card.Content class="flex flex-wrap items-center gap-2">
		<Button variant="outline" disabled={busy} onclick={() => answer(true)}>
			{m.statistics_send()}
		</Button>
		<Button variant="outline" disabled={busy} onclick={() => answer(false)}>
			{m.statistics_dont()}
		</Button>
		<Button variant="link" onclick={() => attempt(() => openUrl('https://theca.rs/privacy'))}>
			{m.statistics_what()}
		</Button>
	</Card.Content>
</Card.Root>
