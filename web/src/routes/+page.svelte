<script lang="ts">
	import ProviderCard from '#lib/components/ProviderCard.svelte';
	import ReviewTable from '#lib/components/ReviewTable.svelte';
	import TriageCard from '#lib/components/TriageCard.svelte';
	import {
		computeNoiseReductionPct,
		type ReviewRecord,
		type ProviderStatus,
		type DaemonMetrics
	} from '#lib';
	import type { PageData } from './$types';
	import { pushState, invalidate } from '$app/navigation';
	import { onMount } from 'svelte';

	let { data }: { data: PageData } = $props();

	let layoutMode = $state<'kanban' | 'table'>('kanban');
	let searchQuery = $state('');

	const reviews = $derived<ReviewRecord[]>(data.reviews ?? []);
	const metrics = $derived<DaemonMetrics>(data.metrics);
	const providers = $derived<ProviderStatus[]>(data.providers ?? []);

	const filterEfficiencyPct = $derived(
		computeNoiseReductionPct(metrics.pass1_candidates, metrics.verified_findings)
	);

	const filteredReviews = $derived(
		reviews.filter(
			(r: ReviewRecord) =>
				(r?.repo ?? '').toLowerCase().includes((searchQuery ?? '').toLowerCase()) ||
				String(r?.pr_number ?? '').includes(searchQuery ?? '')
		)
	);

	const nowReviews = $derived(
		filteredReviews.filter(
			(r: ReviewRecord) => (r.findings ?? []).length > 0 || r.triage_status === 'now'
		)
	);

	const nextReviews = $derived(
		filteredReviews.filter(
			(r: ReviewRecord) => (r.findings ?? []).length === 0 && r.triage_status !== 'now'
		)
	);

	function openReview(review: ReviewRecord) {
		pushState(`?review=${review.id}`, { selectedReviewId: review.id });
	}

	function openTriggerModal() {
		pushState('', { isTriggerOpen: true });
	}

	function retryReviews() {
		invalidate('app:reviews');
	}

	onMount(() => {
		const interval = setInterval(() => {
			invalidate('app:status');
			invalidate('app:reviews');
		}, 10000);
		return () => clearInterval(interval);
	});
</script>

<svelte:head>
	<title>Revue Dashboard — AI Code Review</title>
</svelte:head>

<section class="metrics-grid">
	<div class="metric-card">
		<span class="metric-label">Estimated SaaS Savings</span>
		<span class="metric-value">{metrics.avg_cost_saved}</span>
		<span class="metric-sub">vs $24–$30/seat/mo commercial tools</span>
	</div>

	<div class="metric-card">
		<span class="metric-label">Two-Pass Filter Efficiency</span>
		<span class="metric-value">
			{filterEfficiencyPct !== null ? `${filterEfficiencyPct}%` : '—'}
		</span>
		<span class="metric-sub">{metrics.pass2_filtered} false positives pruned</span>
	</div>

	<div class="metric-card">
		<span class="metric-label">Total Verified Reviews</span>
		<span class="metric-value">{metrics.total_reviews}</span>
		<span class="metric-sub">Forgejo & GitHub webhooks</span>
	</div>

	<div class="metric-card highlight">
		<span class="metric-label">Autonomous Review Daemon</span>
		{#if data.statusOk}
			<span class="metric-value live-pill">
				<span class="dot"></span>
				Live Active
			</span>
		{:else}
			<span class="metric-value offline-pill">
				<span class="dot offline"></span>
				Offline / Stale
			</span>
		{/if}
		<span class="metric-sub">Universal MCP & Webhook Engine</span>
	</div>
</section>

<section class="section">
	<div class="section-header">
		<div>
			<h2>Multi-Provider Cascade Status</h2>
			<span class="sub">Failover priority: Primary → Fallback 1 → Fallback 2</span>
		</div>
	</div>

	<div class="providers-grid">
		{#each providers as provider (provider.id ?? provider.name)}
			<ProviderCard {provider} />
		{/each}
	</div>
</section>

<section class="section">
	<div class="section-header">
		<div>
			<h2>Code Review Feed</h2>
			<span class="sub">Two-Pass Detective & Judge execution history</span>
		</div>

		<div class="header-actions">
			<div class="view-toggle" role="group" aria-label="Layout mode">
				<button
					type="button"
					class={['toggle-btn', layoutMode === 'kanban' && 'active']}
					onclick={() => (layoutMode = 'kanban')}
					title="Kanban Triage View"
				>
					<span>📋</span> Kanban
				</button>
				<button
					type="button"
					class={['toggle-btn', layoutMode === 'table' && 'active']}
					onclick={() => (layoutMode = 'table')}
					title="Compact Table View"
				>
					<span>☰</span> Table
				</button>
			</div>

			<input
				type="search"
				placeholder="Search repo, PR #..."
				aria-label="Search reviews by repository or PR number"
				class="search-input"
				bind:value={searchQuery}
			/>

			<button type="button" class="trigger-btn" onclick={openTriggerModal}>
				+ Trigger Review
			</button>
		</div>
	</div>

	{#if !data.reviewsOk && !data.authRequired}
		<div class="reviews-error-banner" role="alert">
			<span>
				⚠️ {reviews.length > 0
					? 'Could not refresh review history — showing cached reviews.'
					: 'Could not load review history from the daemon.'}
			</span>
			<button type="button" class="retry-btn" onclick={retryReviews}>Retry</button>
		</div>
	{/if}

	{#if layoutMode === 'kanban'}
		<div class="kanban-grid">
			<div class="kanban-col">
				<div class="col-header">
					<div class="col-title">
						<span class="dot-status now"></span>
						<h3>Action Required (Now)</h3>
					</div>
					<span class="count-badge">{nowReviews.length}</span>
				</div>

				<div class="cards-col">
					{#if nowReviews.length === 0}
						<div class="empty-column">No open PRs require action. Clean slate! ✨</div>
					{:else}
						{#each nowReviews as review (review.id)}
							<TriageCard {review} variant="now" onSelect={openReview} />
						{/each}
					{/if}
				</div>
			</div>

			<div class="kanban-col">
				<div class="col-header">
					<div class="col-title">
						<span class="dot-status next"></span>
						<h3>Clean & Verified (Next)</h3>
					</div>
					<span class="count-badge clean">{nextReviews.length}</span>
				</div>

				<div class="cards-col">
					{#if nextReviews.length === 0}
						<div class="empty-column">No clean PRs in backlog.</div>
					{:else}
						{#each nextReviews as review (review.id)}
							<TriageCard {review} variant="next" onSelect={openReview} />
						{/each}
					{/if}
				</div>
			</div>
		</div>
	{:else}
		<ReviewTable reviews={filteredReviews} onSelect={openReview} />
	{/if}
</section>

<style>
	.metrics-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
		gap: 1.25rem;
	}

	.metric-card {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-md);
		padding: 1.25rem 1.5rem;
		display: flex;
		flex-direction: column;
		gap: 0.45rem;
		box-shadow: var(--shadow-elevation-1);
	}

	.metric-card.highlight {
		border-color: var(--color-accent);
		background: linear-gradient(135deg, var(--color-accent-soft) 0%, var(--color-surface) 100%);
	}

	.metric-label {
		font-size: var(--ui-text-sm);
		font-weight: 500;
		color: var(--color-muted);
	}

	.metric-value {
		font-size: var(--ui-text-2xl);
		font-weight: 700;
		letter-spacing: -0.02em;
		color: var(--color-heading);
	}

	.metric-value.live-pill {
		display: inline-flex;
		align-items: center;
		gap: 0.6rem;
		font-size: var(--ui-text-xl);
		color: var(--color-status-success);
	}

	.metric-value.offline-pill {
		display: inline-flex;
		align-items: center;
		gap: 0.6rem;
		font-size: var(--ui-text-xl);
		color: var(--color-status-danger);
	}

	.dot {
		width: 10px;
		height: 10px;
		border-radius: var(--ui-radius-full);
		background: var(--color-status-success);
		box-shadow: 0 0 10px var(--color-status-success);
		animation: pulseDot 2s ease-in-out infinite;
	}

	.dot.offline {
		background: var(--color-status-danger);
		box-shadow: none;
		animation: none;
	}

	@keyframes pulseDot {
		0%,
		100% {
			opacity: 1;
			transform: scale(1);
		}
		50% {
			opacity: 0.45;
			transform: scale(0.85);
		}
	}

	.metric-sub {
		font-size: var(--ui-text-xs);
		color: var(--color-muted);
	}

	.section {
		display: flex;
		flex-direction: column;
		gap: 1.25rem;
	}

	.section-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: 1rem;
	}

	.section-header h2 {
		font-size: var(--ui-text-xl);
		font-weight: 600;
		margin: 0;
		letter-spacing: -0.01em;
		color: var(--color-heading);
	}

	.section-header .sub {
		font-size: var(--ui-text-sm);
		color: var(--color-muted);
	}

	.header-actions {
		display: flex;
		align-items: center;
		gap: 0.85rem;
		flex-wrap: wrap;
	}

	.view-toggle {
		display: flex;
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-sm);
		padding: 0.2rem;
		gap: 0.2rem;
	}

	.toggle-btn {
		background: transparent;
		border: none;
		color: var(--color-muted);
		font-size: var(--ui-text-sm);
		font-weight: 600;
		padding: 0.35rem 0.65rem;
		border-radius: var(--ui-radius-xs);
		cursor: pointer;
		display: flex;
		align-items: center;
		gap: 0.35rem;
		transition: all 0.15s ease;
	}

	.toggle-btn:hover {
		color: var(--color-heading);
	}

	.toggle-btn.active {
		background: var(--color-surface-high);
		color: var(--color-accent-soft-fg);
		box-shadow: var(--shadow-elevation-1);
	}

	.search-input {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-sm);
		padding: 0.45rem 0.85rem;
		color: var(--color-fg);
		font-size: var(--ui-text-sm);
		outline: none;
		min-width: 220px;
		transition: border-color 0.2s ease;
	}

	.search-input:focus {
		border-color: var(--color-accent);
	}

	.trigger-btn {
		background: var(--color-accent);
		color: var(--color-accent-fg);
		border: none;
		border-radius: var(--ui-radius-sm);
		padding: 0.5rem 1rem;
		font-size: var(--ui-text-sm);
		font-weight: 600;
		cursor: pointer;
		display: inline-flex;
		align-items: center;
		gap: 0.4rem;
		transition: background 0.15s ease;
	}

	.trigger-btn:hover {
		background: var(--color-accent-hover);
	}

	.reviews-error-banner {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 1rem;
		flex-wrap: wrap;
		padding: 0.85rem 1.15rem;
		border-radius: var(--ui-radius-md);
		background: var(--color-status-danger-soft);
		border: 1px solid var(--color-status-danger);
		color: var(--color-status-danger);
		font-size: var(--ui-text-sm);
		font-weight: 500;
	}

	.retry-btn {
		background: var(--color-surface);
		color: var(--color-heading);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-sm);
		padding: 0.35rem 0.8rem;
		font-size: var(--ui-text-xs);
		font-weight: 600;
		cursor: pointer;
	}

	.retry-btn:hover {
		border-color: var(--color-outline);
	}

	.providers-grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(260px, 1fr));
		gap: 1.15rem;
	}

	.kanban-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(360px, 1fr));
		gap: 1.5rem;
		align-items: start;
	}

	.kanban-col {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-md);
		padding: 1.25rem;
		display: flex;
		flex-direction: column;
		gap: 1rem;
	}

	.col-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding-bottom: 0.75rem;
		border-bottom: 1px solid var(--color-line);
	}

	.col-title {
		display: flex;
		align-items: center;
		gap: 0.6rem;
	}

	.col-title h3 {
		font-size: var(--ui-text-base);
		font-weight: 600;
		margin: 0;
		letter-spacing: -0.01em;
		color: var(--color-heading);
	}

	.dot-status {
		width: 8px;
		height: 8px;
		border-radius: var(--ui-radius-full);
	}

	.dot-status.now {
		background: var(--color-accent);
	}

	.dot-status.next {
		background: var(--color-status-info);
	}

	.count-badge {
		font-size: var(--ui-text-xs);
		font-weight: 700;
		background: var(--color-accent-soft);
		color: var(--color-accent-soft-fg);
		padding: 0.15rem 0.55rem;
		border-radius: var(--ui-radius-full);
	}

	.count-badge.clean {
		background: var(--color-status-info-soft);
		color: var(--color-status-info);
	}

	.cards-col {
		display: flex;
		flex-direction: column;
		gap: 0.85rem;
	}

	.empty-column {
		text-align: center;
		padding: 2.5rem 1rem;
		color: var(--color-muted);
		font-size: var(--ui-text-sm);
		border: 1px dashed var(--color-outline);
		border-radius: var(--ui-radius-sm);
	}
</style>
