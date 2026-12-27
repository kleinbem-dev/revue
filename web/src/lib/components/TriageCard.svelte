<script lang="ts">
	import type { ReviewRecord } from '#lib';

	let {
		review,
		variant,
		onSelect
	}: {
		review: ReviewRecord;
		variant: 'now' | 'next';
		onSelect: (review: ReviewRecord) => void;
	} = $props();

	function priorityMeta(risk?: ReviewRecord['risk_level']): { cls: string; label: string } {
		if (risk === 'high') return { cls: 'p1', label: '● P1 High' };
		if (risk === 'medium') return { cls: 'p2', label: '● P2 Medium' };
		return { cls: 'p3', label: '● P3 Low' };
	}

	const isClean = $derived(variant === 'next');
	const prio = $derived(priorityMeta(review.risk_level));

	function handleActivateKeydown(e: KeyboardEvent) {
		if (e.key === 'Enter' || e.key === ' ') {
			e.preventDefault();
			onSelect(review);
		}
	}
</script>

<div
	class={['triage-card', isClean && 'clean-card']}
	onclick={() => onSelect(review)}
	role="button"
	tabindex="0"
	onkeydown={handleActivateKeydown}
>
	<div class="card-top-row">
		{#if review.status === 'failed'}
			<span class="badge error">❌ Review Failed</span>
		{:else if review.status === 'running'}
			<span class="badge running">
				{isClean ? '⏳ Analyzing (Pass 1 & 2)...' : '⏳ Analyzing...'}
			</span>
		{:else if review.status === 'pending'}
			<span class="badge pending">⏳ Pending...</span>
		{:else if isClean}
			<span class="badge clean">✔ Approved Clean</span>
		{:else}
			<span class="priority-pill {prio.cls}">{prio.label}</span>
		{/if}
		<span class="forge-pill {review.forge}">{review.forge}</span>
		{#if review.lines_added !== undefined && review.lines_removed !== undefined}
			<span class="diff-chip">
				+{review.lines_added} −{review.lines_removed}
			</span>
		{/if}
	</div>

	<div class="card-pr-name">
		{review.repo} #{review.pr_number}
	</div>
	<div class="card-pr-title">{review.title}</div>

	<div class={['ai-summary-callout', isClean && 'clean']}>
		<span class="callout-icon">✨</span>
		<p>{review.summary}</p>
	</div>

	<div class="card-footer-row">
		<span class="author-tag">@{review.author ?? 'unknown'} · {review.created_at}</span>
		<div class="card-action-btn">{isClean ? 'View Details →' : 'Inspect & Fix →'}</div>
	</div>
</div>

<style>
	.triage-card {
		background: var(--color-bg);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-md);
		padding: 1.1rem;
		display: flex;
		flex-direction: column;
		gap: 0.75rem;
		cursor: pointer;
		transition: all 0.2s cubic-bezier(0.16, 1, 0.3, 1);
		text-align: left;
	}

	.triage-card:hover,
	.triage-card:focus-visible {
		border-color: var(--color-accent);
		transform: translateY(-2px);
		box-shadow: var(--shadow-elevation-2);
		outline: none;
	}

	.triage-card.clean-card:hover,
	.triage-card.clean-card:focus-visible {
		border-color: var(--color-status-info);
	}

	.card-top-row {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		flex-wrap: wrap;
	}

	.priority-pill {
		font-size: var(--ui-text-xs);
		font-weight: 700;
		padding: 0.15rem 0.5rem;
		border-radius: var(--ui-radius-xs);
		letter-spacing: 0.02em;
	}

	.priority-pill.p1 {
		background: var(--color-status-danger-soft);
		color: var(--color-status-danger);
	}

	.priority-pill.p2 {
		background: var(--color-status-warning-soft);
		color: var(--color-status-warning);
	}

	.priority-pill.p3 {
		background: var(--color-status-info-soft);
		color: var(--color-status-info);
	}

	.forge-pill {
		font-size: var(--ui-text-xs);
		font-weight: 700;
		padding: 0.15rem 0.45rem;
		border-radius: var(--ui-radius-xs);
		text-transform: uppercase;
		background: var(--color-surface-high);
		color: var(--color-fg);
	}

	.forge-pill.forgejo {
		background: var(--color-status-success-soft);
		color: var(--color-status-success);
	}

	.diff-chip {
		font-size: var(--ui-text-xs);
		font-family: var(--font-mono);
		color: var(--color-fg);
		background: var(--color-surface-high);
		padding: 0.1rem 0.4rem;
		border-radius: var(--ui-radius-xs);
		margin-left: auto;
	}

	.card-pr-name {
		font-size: var(--ui-text-sm);
		font-weight: 600;
		color: var(--color-accent-soft-fg);
		letter-spacing: -0.01em;
	}

	.clean-card .card-pr-name {
		color: var(--color-status-info);
	}

	.card-pr-title {
		font-size: var(--ui-text-base);
		font-weight: 600;
		color: var(--color-heading);
		line-height: 1.35;
		margin-top: -0.25rem;
	}

	.ai-summary-callout {
		background: var(--color-accent-soft);
		border-left: 2px solid var(--color-accent);
		padding: 0.6rem 0.8rem;
		border-radius: 0 var(--ui-radius-sm) var(--ui-radius-sm) 0;
		display: flex;
		gap: 0.5rem;
		align-items: flex-start;
	}

	.ai-summary-callout.clean {
		background: var(--color-status-info-soft);
		border-left-color: var(--color-status-info);
	}

	.callout-icon {
		font-size: var(--ui-text-sm);
		line-height: 1.2;
	}

	.ai-summary-callout p {
		margin: 0;
		font-size: var(--ui-text-xs);
		color: var(--color-fg);
		line-height: 1.45;
		display: -webkit-box;
		-webkit-line-clamp: 2;
		line-clamp: 2;
		-webkit-box-orient: vertical;
		overflow: hidden;
	}

	.card-footer-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		margin-top: 0.25rem;
		padding-top: 0.5rem;
		border-top: 1px solid var(--color-line);
	}

	.author-tag {
		font-size: var(--ui-text-xs);
		color: var(--color-muted);
	}

	.card-action-btn {
		font-size: var(--ui-text-xs);
		font-weight: 600;
		color: var(--color-accent-soft-fg);
		display: flex;
		align-items: center;
		gap: 0.25rem;
	}

	.clean-card .card-action-btn {
		color: var(--color-status-info);
	}

	.badge {
		font-size: var(--ui-text-xs);
		font-weight: 600;
		padding: 0.2rem 0.6rem;
		border-radius: var(--ui-radius-full);
	}

	.badge.clean {
		background: var(--color-status-success-soft);
		color: var(--color-status-success);
	}

	.badge.pending {
		background: var(--color-surface-high);
		color: var(--color-fg);
		border: 1px solid var(--color-outline);
	}

	.badge.error {
		background: var(--color-status-danger-soft);
		color: var(--color-status-danger);
		border: 1px solid var(--color-status-danger-border);
	}

	.badge.running {
		background: var(--color-status-warning-soft);
		color: var(--color-status-warning);
		border: 1px solid var(--color-status-warning-border);
		animation: badgePulse 1.5s ease-in-out infinite;
	}

	@keyframes badgePulse {
		0%,
		100% {
			opacity: 1;
			transform: scale(1);
		}
		50% {
			opacity: 0.7;
			transform: scale(0.98);
		}
	}
</style>
