import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { explorerRows, RepoContextRealtimeView, type ExplorerViewFrame, type ExplorerViewTemplate } from './repoContextRealtimeView.js';

test('shared View resumes an Explorer submit without authorizing it twice', async context => {
    const runtimeName = '@lazily-hub/lazily-js/realtime-view';
    const runtime = await import(runtimeName).catch((error: { code?: string }) => {
        if (error.code !== 'ERR_PACKAGE_PATH_NOT_EXPORTED') throw error;
        return undefined;
    });
    if (!runtime) {
        assert.notEqual(process.env.AGENT_DOC_REQUIRE_REALTIME_VIEW, '1', 'Candidate package must export the receiver');
        context.skip('requires the Lazily realtime View candidate package');
        return;
    }
    const template = JSON.parse(readFileSync(new URL('../media/repoContextView.json', import.meta.url), 'utf8')) as ExplorerViewTemplate;
    const view = new RepoContextRealtimeView(runtime, template, 6);
    const rows = explorerRows('results', [
        { file: 'first.md', line: 1, endLine: 2, name: 'first', kind: 'heading' },
        { file: 'second.md', line: 4, endLine: 4, name: 'second', kind: 'heading' },
        { file: 'third.kt', line: 5, endLine: 5, name: 'private query', kind: 'source match' },
    ]);
    const available = { selection: true, session: true, answer: false };
    const related = explorerRows('related', [
        { file: 'ref.md', line: 5, endLine: 5, name: 'reference', relation: 'Links to' },
    ]);
    const initial = view.publish(rows, [], available) as Array<{ type: string; revision?: { view_instance: string } }>;
    assert.deepEqual(initial.map(message => message.type), ['view', 'view-values']);
    const frame: ExplorerViewFrame = {
        version: 1, view_instance: initial[0].revision!.view_instance, displayed_revision: 1,
        node_id: 'submit-question', event_id: 'question-1', event: 'submit', payload: 'Private draft',
    };

    let runs = 0;
    const submit = (event: ExplorerViewFrame) => {
        const result = view.authorize(event, action => action === 'ask');
        if (result.status === 'accepted') runs++;
        return result.status;
    };
    assert.equal(view.authorize(frame, () => false).status, 'denied');
    assert.equal(submit(frame), 'accepted');
    assert.equal(view.observations().at(-1)?.kind, 'route');

    const [first, second, third] = rows;
    assert.equal(third.id.includes('private query'), false);
    const update = view.publish([second, first, third], related, available) as Array<{ type: string; relatedCount?: number }>;
    assert.deepEqual(update.map(message => message.type), ['view-delta', 'view', 'view-values']);
    assert.equal(update[2].relatedCount, 1);
    assert.equal(submit({ ...frame, event_id: 'question-stale' }), 'stale');
    const [attach] = view.publish([second, first, third], related, available, true) as Array<{ snapshot?: unknown }>;
    assert.ok(attach.snapshot);
    assert.equal(submit(frame), 'duplicate');
    const unavailable = { ...frame, displayed_revision: 2, node_id: 'missing-node', event_id: 'unavailable' };
    assert.equal(submit(unavailable), 'unavailable');
    assert.equal(runs, 1);
    assert.deepEqual(view.observations().map(entry => entry.kind === 'route' ? entry.outcome.status : entry.update),
        ['graph', 'revision', 'stale', 'attached', 'duplicate', 'unavailable']);
    const firstProjection = view.observations()[0];
    assert.equal(firstProjection.kind, 'projection');
    assert.deepEqual(firstProjection.changedProperties, ['related-count.text']);
    assert.doesNotMatch(JSON.stringify(view.observations()), /private draft|private query/i);
    view.dispose();
    assert.deepEqual(view.observations(), []);
    assert.equal(submit(frame), 'duplicate');
    assert.deepEqual(view.observations(), []);
});
