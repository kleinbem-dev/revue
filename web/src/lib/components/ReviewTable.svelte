<script lang="ts">
	import type { ReviewRecord } from '#lib';

	let {
		reviews,
		onSelect
	}: {
		reviews: ReviewRecord[];
		onSelect: (review: ReviewRecord) => void;
	} = $props();

	function handleActivateKeydown(e: KeyboardEvent, review: ReviewRecord) {
		if (e.key === 'Enter' || e.key === ' ') {
			e.preventDefault();
			onSelect(review);
		}
	}
</script>

<div class="reviews-table-wrap">
	<table class="reviews-table">
		<thead>
			<tr>
				<th>Pull Request</th>
				<th>Forge</th>
				<th>Duration</th>
				<th>Engine</th>
				<th>Two-Pass Filtering</th>
				<th>Findings</th>
				<th>Action</th>
			</tr>
		</thead>
		<tbody>
			{#if reviews.length === 0}
				<tr>
					<td colspan="7" class="empty">No review records found matching query.</td>
				</tr>
			{:else}
				{#each reviews as review (review.id)}
					<tr
						tabindex="0"
						onclick={() => onSelect(review)}
						onkeydown={(e) => handleActivateKeydown(e, review)}
					>
						<td>
							<div class="pr-cell">
								<span class="repo-pr">{review.repo} #{review.pr_number}</span>
								<span class="title-preview">{review.title || 'Untitled Pull Request'}</span>
							</div>
						</td>
						<td>
							<span class="forge-pill {review.forge}">{review.forge}</span>
						</td>
						<td>{review.duration_secs}s</td>
						<td>{review.provider_used}</td>
						<td>
							<span class="filter-stat">
								{review.pass1_candidates} detected → {review.pass2_verified} judge-approved
							</span>
						</td>
						<td>
							{#if review.status === 'running'}
								<span class="badge running">Analyzing</span>
							{:else if review.status === 'pending'}
								<span class="badge pending">Pending</span>
							{:else if review.status === 'failed'}
								<span class="badge error">Failed</span>
							{:else if (review.findings ?? []).length === 0}
								<span class="badge clean">Clean (0)</span>
							{:else}
								<span class="badge issues">{review.findings.length} flagged</span>
							{/if}
						</td>
						<td>
							<button
								type="button"
								class="view-btn"
								onclick={(e) => {
									e.stopPropagation();
									onSelect(review);
								}}
							>
								Inspect
							</button>
						</td>
					</tr>
				{/each}
			{/if}
		</tbody>
	</table>
</div>

<style>
	.reviews-table-wrap {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-md);
		overflow-x: auto;
	}

	.reviews-table {
		width: 100%;
		border-collapse: collapse;
		font-size: var(--ui-text-sm);
		text-align: left;
	}

	.reviews-table th {
		background: var(--color-surface-high);
		padding: 0.85rem 1.15rem;
		color: var(--color-fg);
		font-weight: 600;
		border-bottom: 1px solid var(--color-line);
	}

	.reviews-table td {
		padding: 1rem 1.15rem;
		border-bottom: 1px solid var(--color-line);
		color: var(--color-fg);
	}

	.reviews-table tbody tr {
		cursor: pointer;
		transition: background 0.15s ease;
	}

	.reviews-table tbody tr:hover,
	.reviews-table tbody tr:focus-visible {
		background: var(--color-surface-high);
		outline: none;
	}

	.pr-cell {
		display: flex;
		flex-direction: column;
		gap: 0.2rem;
	}

	.repo-pr {
		font-weight: 600;
		color: var(--color-accent-soft-fg);
	}

	.title-preview {
		font-size: var(--ui-text-xs);
		color: var(--color-muted);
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

	.badge.issues {
		background: var(--color-status-warning-soft);
		color: var(--color-status-warning);
	}

	.filter-stat {
		font-size: var(--ui-text-sm);
		color: var(--color-muted);
	}

	.view-btn {
		background: var(--color-surface-high);
		border: 1px solid var(--color-outline);
		color: var(--color-heading);
		padding: 0.35rem 0.75rem;
		border-radius: var(--ui-radius-sm);
		font-size: var(--ui-text-sm);
		cursor: pointer;
		transition: all 0.15s ease;
	}

	.view-btn:hover {
		border-color: var(--color-accent);
		color: var(--color-accent-soft-fg);
	}

	.empty {
		text-align: center;
		padding: 2.5rem;
		color: var(--color-muted);
	}
</style>
