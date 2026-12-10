<script lang="ts">
	import { cn, type WithElementRef } from '#lib/utils.js';
	import type { HTMLAttributes } from 'svelte/elements';

	let {
		ref = $bindable(null),
		class: className,
		children,
		as: tag = 'div',
		...restProps
	}: WithElementRef<HTMLAttributes<HTMLElement>> & { as?: 'div' | 'h1' | 'h2' | 'h3' } = $props();
</script>

<svelte:element
	this={tag}
	bind:this={ref}
	data-slot="card-title"
	class={cn('text-base leading-snug font-medium group-data-[size=sm]/card:text-sm', className)}
	{...restProps}
>
	{@render children?.()}
</svelte:element>
