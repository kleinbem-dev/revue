<script lang="ts">
	import { page } from '$app/state';

	function hardReset() {
		try {
			localStorage.clear();
			sessionStorage.clear();
		} catch {}
		window.location.href = '/' + '?t=' + Date.now();
	}
</script>

<svelte:head>
	<title>{page.status} — Revue</title>
</svelte:head>

<div class="error-container">
	<h2>{page.status}</h2>
	<p class="error-msg">{page.error?.message ?? 'An unexpected error occurred'}</p>
	{#if page.error?.stack}
		<pre class="error-stack">{page.error.stack}</pre>
	{/if}
	<div class="actions">
		<a href="/">Back to Dashboard</a>
		<button class="reset-btn" onclick={hardReset}>Hard Reset & Clear Cache</button>
	</div>
</div>

<style>
	.error-container {
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		min-height: 80vh;
		color: var(--color-fg);
		font-family: var(--font-sans);
		gap: 1rem;
		padding: 2rem;
		max-width: 800px;
		margin: 0 auto;
	}
	h2 {
		font-size: var(--ui-text-display);
		color: var(--color-status-danger);
		margin: 0;
	}
	.error-msg {
		color: var(--color-muted);
		font-size: var(--ui-text-lg);
		text-align: center;
	}
	.error-stack {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		padding: 1rem;
		border-radius: var(--ui-radius-sm);
		color: var(--color-status-danger);
		font-family: var(--font-mono);
		font-size: var(--ui-text-sm);
		overflow-x: auto;
		max-width: 100%;
		white-space: pre-wrap;
	}
	.actions {
		display: flex;
		gap: 1rem;
		margin-top: 1rem;
	}
	a {
		color: var(--color-accent-soft-fg);
		text-decoration: none;
		padding: 0.5rem 1rem;
		border: 1px solid var(--color-accent);
		border-radius: var(--ui-radius-sm);
		font-size: var(--ui-text-sm);
		font-weight: 600;
		transition: background 0.15s ease, color 0.15s ease;
	}
	a:hover {
		background: var(--color-accent-soft);
		color: var(--color-accent-soft-fg);
	}
	.reset-btn {
		background: var(--color-status-danger-soft);
		color: var(--color-status-danger);
		border: 1px solid var(--color-status-danger-border);
		padding: 0.5rem 1rem;
		border-radius: var(--ui-radius-sm);
		font-size: var(--ui-text-sm);
		cursor: pointer;
		font-weight: 600;
		transition: border-color 0.15s ease;
	}
	.reset-btn:hover {
		border-color: var(--color-status-danger);
	}
</style>
