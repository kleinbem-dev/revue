<script lang="ts">
	import FindingCard from '#lib/components/FindingCard.svelte';
	import {
		computeNoiseReductionPct,
		modalDialog,
		severityBucket,
		type Finding,
		type ReviewRecord,
		type SeverityBucket
	} from '#lib';

	let {
		review,
		onClose
	}: {
		review: ReviewRecord;
		onClose: () => void;
	} = $props();

	let filter = $state<'all' | SeverityBucket>('all');

	const findingsList = $derived(review?.findings ?? []);

	const indexedFindings = $derived(
		findingsList
			.filter((f): f is Finding => Boolean(f))
			.map((finding, index) => ({
				finding,
				findingKey: `${review.id}:${finding.file}:${finding.line}:${finding.title}:${index}`
			}))
	);

	const filteredFindings = $derived(
		filter === 'all'
			? indexedFindings
			: indexedFindings.filter(({ finding }) => severityBucket(finding.severity) === filter)
	);

	const criticalCount = $derived(
		findingsList.filter((f) => severityBucket(f.severity) === 'critical').length
	);
	const majorCount = $derived(
		findingsList.filter((f) => severityBucket(f.severity) === 'major').length
	);
	const minorCount = $derived(
		findingsList.filter((f) => severityBucket(f.severity) === 'minor').length
	);

	const filterPrunedCount = $derived(
		Math.max(0, (review.pass1_candidates ?? 0) - (review.pass2_verified ?? 0))
	);

	const filterRatePercent = $derived(
		computeNoiseReductionPct(review.pass1_candidates, review.pass2_verified)
	);

	const linesAdded = $derived(review.lines_added);
	const linesRemoved = $derived(review.lines_removed);
</script>

<dialog
	{@attach modalDialog(onClose)}
	class="review-dialog"
	closedby="any"
	aria-labelledby="review-dialog-title"
	onclose={onClose}
>
	<div class="modal-header">
		<div class="title-meta">
			<span class="forge-tag {review.forge}">{review.forge}</span>
			<h2 id="review-dialog-title">{review.repo} #{review.pr_number}</h2>
			{#if review.title}
				<span class="pr-title">{review.title}</span>
			{/if}
		</div>
		<button type="button" class="close-btn" onclick={onClose} aria-label="Close review details">
			✕
		</button>
	</div>

	<div class="hero-stats">
		<div class="hero-card">
			<div class="hero-label">Lines Changed</div>
			{#if linesAdded !== undefined && linesRemoved !== undefined}
				<div class="hero-val">
					<span class="add">+{linesAdded}</span>
					<span class="del">−{linesRemoved}</span>
				</div>
				<div class="delta-bar-wrap">
					<div
						class="delta-bar-add"
						style="width: {(linesAdded / (linesAdded + linesRemoved || 1)) * 100}%"
					></div>
					<div
						class="delta-bar-del"
						style="width: {(linesRemoved / (linesAdded + linesRemoved || 1)) * 100}%"
					></div>
				</div>
			{:else}
				<div class="hero-val">
					<span>—</span>
				</div>
			{/if}
		</div>

		<div class="hero-card">
			<div class="hero-label">Findings Breakdown</div>
			<div class="severity-chips">
				{#if criticalCount > 0}
					<span class="sev-chip critical">{criticalCount} Critical</span>
				{/if}
				<span class="sev-chip major">{majorCount} Major</span>
				<span class="sev-chip minor">{minorCount} Minor</span>
			</div>
			<div class="hero-sub">{findingsList.length} actionable suggestions</div>
		</div>

		<div class="hero-card highlight">
			<div class="hero-label">Two-Pass Judge Efficiency</div>
			<div class="hero-val rate">
				{filterRatePercent !== null ? `${filterRatePercent}% Pruned` : '—'}
			</div>
			<div class="hero-sub">
				{review.pass1_candidates} candidates → {review.pass2_verified} verified ({filterPrunedCount}
				false positives pruned)
			</div>
		</div>
	</div>

	<div class="modal-body">
		<section class="summary-section">
			<div class="section-title-wrap">
				<span class="icon">✨</span>
				<h3>AI Executive Summary</h3>
			</div>
			<div class="summary-content">
				<p>{review.summary}</p>
			</div>
		</section>

		<section class="findings-section">
			<div class="findings-header">
				<h3>Findings ({filteredFindings.length})</h3>
				<div class="filter-pills">
					<button
						type="button"
						class={['pill', filter === 'all' && 'active']}
						onclick={() => (filter = 'all')}
					>
						All ({findingsList.length})
					</button>
					{#if criticalCount > 0}
						<button
							type="button"
							class={['pill', filter === 'critical' && 'active']}
							onclick={() => (filter = 'critical')}
						>
							Critical ({criticalCount})
						</button>
					{/if}
					<button
						type="button"
						class={['pill', filter === 'major' && 'active']}
						onclick={() => (filter = 'major')}
					>
						Major ({majorCount})
					</button>
					<button
						type="button"
						class={['pill', filter === 'minor' && 'active']}
						onclick={() => (filter = 'minor')}
					>
						Minor ({minorCount})
					</button>
				</div>
			</div>

			<div class="findings-list">
				{#if filteredFindings.length === 0}
					<div class="empty-state">
						{#if findingsList.length > 0 && filter !== 'all'}
							No {filter} findings matching this filter.
						{:else if review.status === 'failed'}
							Review failed — no findings recorded.
						{:else if review.status === 'pending' || review.status === 'running'}
							Review in progress — no findings yet.
						{:else}
							No findings matching this filter. Clean diff! ✨
						{/if}
					</div>
				{/if}
				{#each indexedFindings as { finding, findingKey } (findingKey)}
					<div
						class="finding-slot"
						hidden={filter !== 'all' && severityBucket(finding.severity) !== filter}
					>
						<FindingCard {finding} reviewId={review.id} repo={review.repo} />
					</div>
				{/each}
			</div>
		</section>
	</div>
</dialog>

<style>
	.review-dialog {
		padding: 0;
		border: 1px solid var(--color-outline);
		border-radius: var(--ui-radius-lg);
		background: var(--color-bg);
		color: var(--color-fg);
		max-width: min(920px, calc(100vw - 2rem));
		width: 100%;
		max-height: 92vh;
		overflow: hidden;
		box-shadow: var(--shadow-elevation-3);
	}

	.review-dialog[open] {
		display: flex;
		flex-direction: column;
	}

	.modal-header {
		padding: 1.25rem 1.75rem;
		border-bottom: 1px solid var(--color-line);
		display: flex;
		align-items: center;
		justify-content: space-between;
		background: var(--color-surface);
	}

	.title-meta {
		display: flex;
		align-items: center;
		gap: 0.75rem;
		flex-wrap: wrap;
	}

	h2 {
		font-size: var(--ui-text-xl);
		font-weight: 700;
		color: var(--color-heading);
		margin: 0;
	}

	.pr-title {
		color: var(--color-muted);
		font-size: var(--ui-text-base);
	}

	.forge-tag {
		font-size: var(--ui-text-xs);
		font-weight: 600;
		padding: 0.15rem 0.5rem;
		border-radius: var(--ui-radius-full);
		text-transform: uppercase;
		background: var(--color-surface-high);
		color: var(--color-fg);
	}

	.forge-tag.forgejo {
		background: var(--color-status-success-soft);
		color: var(--color-status-success);
	}

	.close-btn {
		background: none;
		border: none;
		color: var(--color-muted);
		font-size: var(--ui-text-lg);
		cursor: pointer;
		padding: 0.25rem 0.5rem;
		border-radius: var(--ui-radius-xs);
		transition: all 0.15s ease;
	}

	.close-btn:hover {
		color: var(--color-heading);
		background: var(--color-surface-high);
	}

	.hero-stats {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
		gap: 1rem;
		padding: 1.25rem 1.75rem;
		background: var(--color-surface);
		border-bottom: 1px solid var(--color-line);
	}

	.hero-card {
		background: var(--color-bg);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-md);
		padding: 1rem 1.15rem;
		display: flex;
		flex-direction: column;
		gap: 0.4rem;
	}

	.hero-card.highlight {
		border-color: var(--color-accent);
		background: linear-gradient(135deg, var(--color-accent-soft) 0%, var(--color-bg) 100%);
	}

	.hero-label {
		font-size: var(--ui-text-xs);
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		color: var(--color-muted);
	}

	.hero-val {
		font-size: var(--ui-text-xl);
		font-weight: 700;
		color: var(--color-heading);
		display: flex;
		align-items: center;
		gap: 0.5rem;
	}

	.hero-val .add {
		color: var(--color-status-success);
	}

	.hero-val .del {
		color: var(--color-status-danger);
	}

	.hero-val.rate {
		color: var(--color-accent-soft-fg);
	}

	.delta-bar-wrap {
		width: 100%;
		height: 6px;
		background: var(--color-surface-high);
		border-radius: var(--ui-radius-full);
		display: flex;
		overflow: hidden;
		margin-top: 0.25rem;
	}

	.delta-bar-add {
		background: var(--color-status-success);
		height: 100%;
	}

	.delta-bar-del {
		background: var(--color-status-danger);
		height: 100%;
	}

	.severity-chips {
		display: flex;
		gap: 0.45rem;
		flex-wrap: wrap;
	}

	.sev-chip {
		font-size: var(--ui-text-xs);
		font-weight: 600;
		padding: 0.15rem 0.5rem;
		border-radius: var(--ui-radius-full);
	}

	.sev-chip.critical {
		background: var(--color-status-danger-soft);
		color: var(--color-status-danger);
	}

	.sev-chip.major {
		background: var(--color-status-warning-soft);
		color: var(--color-status-warning);
	}

	.sev-chip.minor {
		background: var(--color-status-info-soft);
		color: var(--color-status-info);
	}

	.hero-sub {
		font-size: var(--ui-text-xs);
		color: var(--color-muted);
	}

	.modal-body {
		padding: 1.75rem;
		overflow-y: auto;
		display: flex;
		flex-direction: column;
		gap: 1.75rem;
	}

	.section-title-wrap {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		margin-bottom: 0.75rem;
	}

	.section-title-wrap .icon {
		font-size: var(--ui-text-lg);
	}

	h3 {
		font-size: var(--ui-text-base);
		font-weight: 600;
		color: var(--color-heading);
		margin: 0;
	}

	.summary-content {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-md);
		padding: 1.15rem;
		color: var(--color-fg);
		font-size: var(--ui-text-base);
		line-height: 1.6;
	}

	.summary-content p {
		margin: 0;
	}

	.findings-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		margin-bottom: 1rem;
		flex-wrap: wrap;
		gap: 0.75rem;
	}

	.filter-pills {
		display: flex;
		gap: 0.45rem;
		flex-wrap: wrap;
	}

	.pill {
		background: var(--color-surface);
		border: 1px solid var(--color-line);
		color: var(--color-muted);
		padding: 0.3rem 0.75rem;
		border-radius: var(--ui-radius-full);
		font-size: var(--ui-text-xs);
		font-weight: 600;
		cursor: pointer;
		transition: all 0.15s ease;
	}

	.pill:hover,
	.pill.active {
		background: var(--color-surface-high);
		color: var(--color-heading);
		border-color: var(--color-outline);
	}

	.findings-list {
		display: flex;
		flex-direction: column;
		gap: 1.15rem;
	}

	.finding-slot[hidden] {
		display: none;
	}

	.empty-state {
		padding: 2.5rem;
		text-align: center;
		color: var(--color-muted);
		font-size: var(--ui-text-base);
	}
</style>
