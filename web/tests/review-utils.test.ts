import assert from 'node:assert/strict';
import test from 'node:test';
import { authEvents, buildApiHeaders, getStoredApiKey, setStoredApiKey } from '../src/lib/api.ts';
import {
	computeNoiseReductionPct,
	generateRevueYaml,
	mapApiFinding,
	normalizeSeverity,
	severityBucket
} from '../src/lib/review-utils.ts';

test('normalizeSeverity and severityBucket classify all backend severities', () => {
	assert.equal(normalizeSeverity('SECURITY'), 'security');
	assert.equal(severityBucket('security'), 'critical');
	assert.equal(severityBucket('critical'), 'critical');

	assert.equal(severityBucket('bug'), 'major');
	assert.equal(severityBucket('error'), 'major');

	assert.equal(severityBucket('performance'), 'minor');
	assert.equal(severityBucket('warning'), 'minor');
	assert.equal(severityBucket('info'), 'minor');

	assert.equal(normalizeSeverity('unexpected-value'), 'warning');
	assert.equal(normalizeSeverity(undefined), 'warning');
});

test('mapApiFinding preserves feedback, aliases, and fallbacks', () => {
	const mapped = mapApiFinding({
		file: 'src/db.rs',
		line: 42,
		severity: 'security',
		title: 'SQL injection',
		comment: 'Use parameterized query',
		suggestion: 'sqlx::query(...).bind(id)',
		confidence: 9,
		feedback: 'false_positive'
	});

	assert.equal(mapped.file, 'src/db.rs');
	assert.equal(mapped.line, 42);
	assert.equal(mapped.severity, 'security');
	assert.equal(mapped.body, 'Use parameterized query');
	assert.equal(mapped.snippet, 'sqlx::query(...).bind(id)');
	assert.equal(mapped.feedback, 'false_positive');
});

test('computeNoiseReductionPct returns null on zero candidates instead of fake metrics', () => {
	assert.equal(computeNoiseReductionPct(0, 0), null);
	assert.equal(computeNoiseReductionPct(-5, 2), null);
	assert.equal(computeNoiseReductionPct(10, 3), 70);
	assert.equal(computeNoiseReductionPct(10, 0), 100);
	assert.equal(computeNoiseReductionPct(4, 10), 0);
});

test('generateRevueYaml emits plain globs without negated ! prefixes', () => {
	const yaml = generateRevueYaml({
		min_severity: 'warning',
		summary: false,
		two_pass: true,
		semgrep: true,
		ignore_lockfiles: true,
		ignore_vendor: true,
		ignore_generated: false,
		tone: 'Direct and pragmatic.',
		custom_guidelines: 'Never use unwrap() in handlers.\nPrefer structured errors.'
	});

	assert.match(yaml, /version: 1/);
	assert.match(yaml, /summary: false/);
	assert.match(yaml, /"(\*\*\/Cargo\.lock)"/);
	assert.doesNotMatch(yaml, /!\*\*\//);
	assert.match(yaml, /Never use unwrap\(\) in handlers\./);
});

test('generateRevueYaml writes an explicit empty ignore list when nothing is ticked', () => {
	const yaml = generateRevueYaml({
		min_severity: 'warning',
		two_pass: true,
		semgrep: true,
		ignore_lockfiles: false,
		ignore_vendor: false,
		ignore_generated: false,
		tone: '',
		custom_guidelines: ''
	});

	assert.match(yaml, /^ {2}ignore: \[\]$/m);
});

test('buildApiHeaders attaches X-Revue-Key only when non-empty and absent', () => {
	const withKey = buildApiHeaders({ 'Content-Type': 'application/json' }, '  secret-123  ');
	assert.equal(withKey.get('X-Revue-Key'), 'secret-123');
	assert.equal(withKey.get('Content-Type'), 'application/json');

	const withoutKey = buildApiHeaders(undefined, '   ');
	assert.equal(withoutKey.get('X-Revue-Key'), null);
});

test('storage helpers survive blocked localStorage getter and emit authEvents', () => {
	const prevDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
	Object.defineProperty(globalThis, 'localStorage', {
		configurable: true,
		get() {
			throw new Error('SecurityError: storage blocked');
		}
	});
	try {
		assert.equal(getStoredApiKey(), '');
		let notified = 0;
		const onAuth = () => {
			notified += 1;
		};
		authEvents.addEventListener('change', onAuth);
		try {
			setStoredApiKey('token-1');
			assert.equal(notified, 1);
			assert.equal(getStoredApiKey(), 'token-1');
			assert.equal(buildApiHeaders().get('X-Revue-Key'), 'token-1');
			setStoredApiKey('');
			assert.equal(getStoredApiKey(), '');
			assert.equal(buildApiHeaders().get('X-Revue-Key'), null);
		} finally {
			authEvents.removeEventListener('change', onAuth);
		}
	} finally {
		if (prevDescriptor) {
			Object.defineProperty(globalThis, 'localStorage', prevDescriptor);
		} else {
			// @ts-expect-error test cleanup
			delete globalThis.localStorage;
		}
	}
});

test('session override takes precedence over stale localStorage when setItem or removeItem throws', () => {
	const prevDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
	let storedValue: string | null = null;
	let failWrites = false;
	const fakeStorage = {
		getItem: () => storedValue,
		setItem: (_k: string, v: string) => {
			if (failWrites) throw new Error('QuotaExceededError');
			storedValue = v;
		},
		removeItem: () => {
			if (failWrites) throw new Error('SecurityError');
			storedValue = null;
		}
	};
	Object.defineProperty(globalThis, 'localStorage', {
		configurable: true,
		value: fakeStorage
	});
	try {
		setStoredApiKey('stale-key-A');
		assert.equal(getStoredApiKey(), 'stale-key-A');

		failWrites = true;
		setStoredApiKey('fresh-key-B');
		assert.equal(getStoredApiKey(), 'fresh-key-B');
		assert.equal(buildApiHeaders().get('X-Revue-Key'), 'fresh-key-B');

		setStoredApiKey('');
		assert.equal(getStoredApiKey(), '');
		assert.equal(buildApiHeaders().get('X-Revue-Key'), null);
	} finally {
		failWrites = false;
		setStoredApiKey('');
		if (prevDescriptor) {
			Object.defineProperty(globalThis, 'localStorage', prevDescriptor);
		} else {
			// @ts-expect-error test cleanup
			delete globalThis.localStorage;
		}
	}
});
