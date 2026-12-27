<script lang="ts">
	import { invalidate } from '$app/navigation';
	import { onDestroy } from 'svelte';
	import { apiFetch, severityBucket, type Finding } from '#lib';

	let {
		finding,
		reviewId,
		repo
	}: {
		finding: Finding;
		reviewId: string;
		repo: string;
	} = $props();

	let copiedPatch = $state(false);
	let copiedPrompt = $state(false);
	let markingFalsePositive = $state(false);
	let localDismissed = $state(false);
	let feedbackError = $state('');
	let clipboardError = $state('');
	let promptFallback = $state('');
	let synthesizingRule = $state(false);
	let synthesizedRule = $state<{ id: string; yaml: string; path?: string } | null>(null);
	let synthesizeError = $state('');

	let copyPatchTimer: ReturnType<typeof setTimeout> | undefined;
	let copyPromptTimer: ReturnType<typeof setTimeout> | undefined;

	onDestroy(() => {
		if (copyPatchTimer !== undefined) clearTimeout(copyPatchTimer);
		if (copyPromptTimer !== undefined) clearTimeout(copyPromptTimer);
	});

	const bucket = $derived(severityBucket(finding.severity));
	const isDismissed = $derived(
		localDismissed ||
			finding.feedback === 'false_positive' ||
			finding.feedback === 'dismissed'
	);

	function copyPatch() {
		clipboardError = '';
		promptFallback = '';
		if (!navigator.clipboard?.writeText) {
			clipboardError = 'Clipboard unavailable — copy manually from the snippet above.';
			return;
		}
		const patchContent = finding.snippet || finding.body;
		navigator.clipboard
			.writeText(patchContent)
			.then(() => {
				copiedPatch = true;
				if (copyPatchTimer !== undefined) clearTimeout(copyPatchTimer);
				copyPatchTimer = setTimeout(() => {
					copiedPatch = false;
					copyPatchTimer = undefined;
				}, 2000);
			})
			.catch(() => {
				clipboardError = 'Clipboard unavailable — copy manually from the snippet above.';
			});
	}

	function copyAgentPrompt() {
		clipboardError = '';
		promptFallback = '';
		const prompt = `Review finding in ${finding.file}:${finding.line}:
Severity: ${finding.severity.toUpperCase()}
Issue: ${finding.title}
Explanation: ${finding.body}
${finding.snippet ? `\nSuggested code fix:\n\`\`\`\n${finding.snippet}\n\`\`\`\n` : ''}
Task for Agent:
Please review this file, apply the recommended fix or architectural adjustment, and verify that the tests and checks pass.`;

		if (!navigator.clipboard?.writeText) {
			clipboardError = 'Clipboard unavailable — copy prompt manually below.';
			promptFallback = prompt;
			return;
		}
		navigator.clipboard
			.writeText(prompt)
			.then(() => {
				copiedPrompt = true;
				if (copyPromptTimer !== undefined) clearTimeout(copyPromptTimer);
				copyPromptTimer = setTimeout(() => {
					copiedPrompt = false;
					copyPromptTimer = undefined;
				}, 2000);
			})
			.catch(() => {
				clipboardError = 'Clipboard unavailable — copy prompt manually below.';
				promptFallback = prompt;
			});
	}

	async function markFalsePositive() {
		markingFalsePositive = true;
		feedbackError = '';
		try {
			const res = await apiFetch('/api/feedback', {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({
					review_id: reviewId,
					repo,
					file_path: finding.file,
					issue_title: finding.title,
					feedback_type: 'false_positive',
					reason: 'Dismissed by engineer via Revue web dashboard'
				})
			});
			if (res.ok) {
				localDismissed = true;
				await invalidate('app:reviews');
			} else {
				const errText = await res.text();
				feedbackError = errText || `Failed to save feedback (HTTP ${res.status})`;
			}
		} catch (e) {
			feedbackError = e instanceof Error ? e.message : 'Network error submitting feedback';
		} finally {
			markingFalsePositive = false;
		}
	}

	async function synthesizeAstRule() {
		synthesizingRule = true;
		synthesizeError = '';
		try {
			const res = await apiFetch('/api/rules/synthesize', {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({
					repo,
					file: finding.file,
					line: finding.line,
					title: finding.title,
					comment: finding.body,
					snippet: finding.snippet,
					commit: true
				})
			});
			const raw = await res.text();
			let data: {
				success?: boolean;
				rule_id?: string;
				yaml?: string;
				saved_path?: string;
				error?: string;
			} | null = null;
			try {
				data = raw ? JSON.parse(raw) : null;
			} catch {
				// Non-JSON response body (e.g. proxy error page)
			}
			if (res.ok && data?.success && data.rule_id && data.yaml) {
				synthesizedRule = {
					id: data.rule_id,
					yaml: data.yaml,
					path: data.saved_path
				};
			} else {
				synthesizeError =
					data?.error || raw || `Failed to synthesize valid Semgrep rule (HTTP ${res.status})`;
			}
		} catch (e) {
			synthesizeError = e instanceof Error ? e.message : 'Network error synthesizing rule';
		} finally {
			synthesizingRule = false;
		}
	}
</script>

<div class="finding-card {bucket}">
	<div class="finding-top">
		<span class="severity-badge {bucket}">
			{finding.severity.toUpperCase()}
		</span>
		<span class="category-badge">
			{finding.category ?? 'Code Review'}
		</span>
		<span class="location">
			<code>{finding.file}:{finding.line}</code>
		</span>
		{#if finding.confidence}
			<span class="confidence">
				Judge Confidence: {finding.confidence}/10
			</span>
		{/if}
	</div>

	<h4>{finding.title}</h4>
	<p class="finding-body">{finding.body}</p>

	{#if finding.snippet}
		<div class="snippet-wrap">
			<div class="snippet-header">
				<span>Suggested Fix / Committable Diff</span>
			</div>
			<pre class="snippet"><code>{finding.snippet}</code></pre>
		</div>
	{/if}

	<div class="finding-actions">
		<button
			type="button"
			class="action-btn patch-btn"
			onclick={copyPatch}
			title="Copy git patch or suggested code to clipboard"
		>
			{#if copiedPatch}
				<span class="success-icon">✓</span> Copied Git Patch!
			{:else}
				<span>📋</span> Copy Git Patch
			{/if}
		</button>

		<button
			type="button"
			class="action-btn agent-btn"
			onclick={copyAgentPrompt}
			title="Copy pre-formatted prompt for your coding agent to apply this fix"
		>
			{#if copiedPrompt}
				<span class="success-icon">✓</span> Copied Agent Prompt!
			{:else}
				<span>🤖</span> Prompt for AI Agent
			{/if}
		</button>

		<button
			type="button"
			class="action-btn ast-btn"
			disabled={synthesizingRule}
			onclick={synthesizeAstRule}
			title="Synthesize a deterministic Semgrep AST YAML rule so this anti-pattern is caught locally"
		>
			{#if synthesizingRule}
				<span>⚡</span> Synthesizing...
			{:else if synthesizedRule}
				<span class="success-icon">✓</span> Rule Learned!
			{:else}
				<span>⚡</span> Synthesize AST Rule
			{/if}
		</button>

		{#if isDismissed}
			<span
				class="feedback-badge dismissed"
				title="Revue learned this was a false alarm and will prune similar findings for {repo}"
			>
				<span>🚫</span> Dismissed as False Alarm (Learned)
			</span>
		{:else}
			<button
				type="button"
				class="action-btn dismiss-btn"
				disabled={markingFalsePositive}
				onclick={markFalsePositive}
				title="Mark this finding as a false positive so future reviews of {repo} suppress it"
			>
				{#if markingFalsePositive}
					<span>⏳</span> Saving...
				{:else}
					<span>👎</span> False Alarm
				{/if}
			</button>
		{/if}
	</div>

	{#if feedbackError}
		<div class="synthesized-error-box" role="alert">
			<span>⚠️ {feedbackError}</span>
		</div>
	{/if}

	{#if clipboardError}
		<div class="synthesized-error-box" role="alert">
			<span>⚠️ {clipboardError}</span>
			{#if promptFallback}
				<textarea class="prompt-fallback" readonly rows="6" value={promptFallback}></textarea>
			{/if}
		</div>
	{/if}

	{#if synthesizedRule}
		<div class="synthesized-rule-box">
			<div class="synthesized-header">
				<span class="rule-badge">
					🎯 Learned AST Rule: <code>{synthesizedRule.id}</code>
				</span>
				{#if synthesizedRule.path}
					<span class="rule-path">
						Saved to <code>{synthesizedRule.path}</code>
					</span>
				{/if}
			</div>
			<pre class="rule-yaml"><code>{synthesizedRule.yaml}</code></pre>
		</div>
	{/if}

	{#if synthesizeError}
		<div class="synthesized-error-box" role="alert">
			<span>⚠️ {synthesizeError}</span>
		</div>
	{/if}
</div>

<style>
	.finding-card {
		border: 1px solid var(--color-line);
		background: var(--color-surface);
		border-radius: var(--ui-radius-md);
		padding: 1.25rem;
		display: flex;
		flex-direction: column;
		gap: 0.85rem;
	}

	.finding-card.critical {
		border-left: 4px solid var(--color-status-danger);
	}

	.finding-card.major {
		border-left: 4px solid var(--color-status-warning);
	}

	.finding-card.minor {
		border-left: 4px solid var(--color-status-info);
	}

	.finding-top {
		display: flex;
		align-items: center;
		gap: 0.65rem;
		flex-wrap: wrap;
	}

	.severity-badge {
		font-size: var(--ui-text-xs);
		font-weight: 700;
		padding: 0.2rem 0.5rem;
		border-radius: var(--ui-radius-xs);
	}

	.severity-badge.critical {
		background: var(--color-status-danger-soft);
		color: var(--color-status-danger);
	}

	.severity-badge.major {
		background: var(--color-status-warning-soft);
		color: var(--color-status-warning);
	}

	.severity-badge.minor {
		background: var(--color-status-info-soft);
		color: var(--color-status-info);
	}

	.category-badge {
		font-size: var(--ui-text-xs);
		font-weight: 600;
		background: var(--color-surface-high);
		color: var(--color-fg);
		padding: 0.2rem 0.55rem;
		border-radius: var(--ui-radius-full);
	}

	.location code {
		font-size: var(--ui-text-sm);
		font-family: var(--font-mono);
		color: var(--color-status-info);
		background: var(--color-status-info-soft);
		padding: 0.2rem 0.5rem;
		border-radius: var(--ui-radius-xs);
	}

	.confidence {
		font-size: var(--ui-text-xs);
		color: var(--color-muted);
		margin-left: auto;
	}

	h4 {
		font-size: var(--ui-text-lg);
		font-weight: 600;
		color: var(--color-heading);
		margin: 0;
	}

	.finding-body {
		font-size: var(--ui-text-sm);
		color: var(--color-fg);
		margin: 0;
		line-height: 1.6;
	}

	.snippet-wrap {
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-sm);
		overflow: hidden;
		background: var(--color-bg);
	}

	.snippet-header {
		padding: 0.45rem 0.85rem;
		background: var(--color-surface-high);
		border-bottom: 1px solid var(--color-line);
		font-size: var(--ui-text-xs);
		font-weight: 600;
		color: var(--color-fg);
	}

	.snippet {
		padding: 0.85rem;
		font-family: var(--font-mono);
		font-size: var(--ui-text-sm);
		color: var(--color-heading);
		overflow-x: auto;
		margin: 0;
	}

	.finding-actions {
		display: flex;
		gap: 0.75rem;
		margin-top: 0.25rem;
		flex-wrap: wrap;
	}

	.action-btn {
		display: inline-flex;
		align-items: center;
		gap: 0.45rem;
		padding: 0.45rem 0.95rem;
		border-radius: var(--ui-radius-sm);
		font-size: var(--ui-text-sm);
		font-weight: 600;
		cursor: pointer;
		transition: all 0.15s ease;
		border: 1px solid var(--color-outline);
	}

	.patch-btn {
		background: var(--color-surface-high);
		color: var(--color-heading);
	}

	.patch-btn:hover {
		border-color: var(--color-accent);
	}

	.agent-btn {
		background: var(--color-accent-soft);
		border-color: var(--color-accent);
		color: var(--color-accent-soft-fg);
	}

	.agent-btn:hover {
		background: var(--color-accent);
		color: var(--color-accent-fg);
	}

	.ast-btn {
		background: var(--color-status-info-soft);
		border-color: var(--color-status-info-border);
		color: var(--color-status-info);
	}

	.ast-btn:hover:not(:disabled) {
		border-color: var(--color-status-info);
	}

	.ast-btn:disabled {
		opacity: 0.6;
		cursor: wait;
	}

	.synthesized-rule-box {
		margin-top: 0.5rem;
		background: var(--color-bg);
		border: 1px solid var(--color-status-info-border);
		border-radius: var(--ui-radius-sm);
		padding: 0.85rem;
	}

	.synthesized-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: 0.5rem;
		margin-bottom: 0.6rem;
		font-size: var(--ui-text-sm);
	}

	.rule-badge {
		color: var(--color-status-info);
		font-weight: 600;
	}

	.rule-badge code {
		font-family: var(--font-mono);
		background: var(--color-status-info-soft);
		padding: 0.15rem 0.4rem;
		border-radius: var(--ui-radius-xs);
	}

	.rule-path {
		color: var(--color-muted);
		font-size: var(--ui-text-xs);
	}

	.rule-yaml {
		margin: 0;
		padding: 0.75rem;
		background: var(--color-surface-high);
		border-radius: var(--ui-radius-sm);
		overflow-x: auto;
		font-family: var(--font-mono);
		font-size: var(--ui-text-xs);
		line-height: 1.4;
		color: var(--color-heading);
	}

	.synthesized-error-box {
		margin-top: 0.5rem;
		padding: 0.5rem 0.8rem;
		background: var(--color-status-danger-soft);
		border: 1px solid var(--color-status-danger-border);
		border-radius: var(--ui-radius-sm);
		color: var(--color-status-danger);
		font-size: var(--ui-text-sm);
	}

	.prompt-fallback {
		width: 100%;
		margin-top: 0.5rem;
		padding: 0.5rem;
		background: var(--color-bg);
		color: var(--color-fg);
		border: 1px solid var(--color-line);
		border-radius: var(--ui-radius-xs);
		font-family: var(--font-mono);
		font-size: var(--ui-text-sm);
		box-sizing: border-box;
	}

	.dismiss-btn {
		background: var(--color-status-danger-soft);
		border-color: var(--color-status-danger-border);
		color: var(--color-status-danger);
	}

	.dismiss-btn:hover:not(:disabled) {
		border-color: var(--color-status-danger);
	}

	.dismiss-btn:disabled {
		opacity: 0.6;
		cursor: not-allowed;
	}

	.feedback-badge.dismissed {
		display: inline-flex;
		align-items: center;
		gap: 0.4rem;
		padding: 0.45rem 0.85rem;
		border-radius: var(--ui-radius-sm);
		background: var(--color-status-ai-soft);
		border: 1px solid var(--color-status-ai-border);
		color: var(--color-status-ai);
		font-size: var(--ui-text-sm);
		font-weight: 500;
	}

	.success-icon {
		color: var(--color-status-success);
		font-weight: 700;
	}
</style>
