import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { GeneratedView, type ViewBody, type ViewEvent, type ViewRevision } from './generatedView.js';

type Action = 'submit' | 'open';
function body(order = ['row-a'], disabled = false): ViewBody<Action> {
    return {
        definition: {
            id: 'test.panel', root: 'root',
            nodes: {
                root: { role: 'region', children: ['rows', 'question', 'submit'] },
                rows: { role: 'list', children: order },
                question: { role: 'field' },
                submit: { role: 'button', disabled },
                ...Object.fromEntries(order.map(id => [id, { role: 'button' }])),
            },
        },
        bindings: {},
        actions: { submit: { submit: 'submit' }, 'row-a': { activate: 'open' } },
    };
}

function gesture(revision: ViewRevision<Action>, overrides: Partial<ViewEvent> = {}): ViewEvent {
    return {
        version: 1,
        view_instance: revision.view_instance,
        displayed_revision: revision.revision,
        node_id: 'submit',
        event_id: 'receipt',
        event: 'submit',
        payload: 'draft during a row update',
        ...overrides,
    };
}

test('reordered keyed rows preserve the instance and reconnect replays one accepted gesture', () => {
    const panel = new GeneratedView<Action>();
    const first = panel.publish('sample.md', body());
    const updated = panel.publish('sample.md', body(['row-b', 'row-a']));
    assert.equal(updated.view_instance, first.view_instance);
    assert.equal(updated.revision, first.revision + 1);
    assert.deepEqual(updated.definition.nodes.rows.children, ['row-b', 'row-a']);
    assert.equal(panel.route(gesture(first), () => true).status, 'stale');

    let runs = 0;
    const submit = gesture(updated);
    const route = (event: ViewEvent) => {
        const decision = panel.route(event, (action, frame) =>
            action === 'submit' && typeof frame.payload === 'string' ? frame.payload : undefined);
        if (decision.status === 'accepted') {
            assert.equal(decision.command, submit.payload);
            runs++;
        }
        return decision.status;
    };
    assert.equal(route(submit), 'accepted');
    assert.equal(panel.publish('sample.md', body(['row-b', 'row-a'])), updated);
    panel.publish('sample.md', body(['row-a', 'row-b']));
    assert.equal(route(submit), 'duplicate');
    assert.equal(route({ ...submit, payload: 'changed' }), 'conflict');
    assert.equal(runs, 1);
});

test('crossing the session invalidates previous receipts and new events still need the current capability', () => {
    const panel = new GeneratedView<Action>();
    const first = panel.publish('first.md', body());
    const submit = gesture(first);
    assert.equal(panel.route(submit, () => true).status, 'accepted');

    const second = panel.publish('second.md', body(['row-a'], true));
    assert.notEqual(second.view_instance, first.view_instance);
    assert.equal(panel.route(submit, () => assert.fail('wrong session')).status, 'wrong-instance');
    assert.equal(panel.route(gesture(second), () => assert.fail('disabled control')).status, 'unavailable');

    const open = gesture(second, { node_id: 'row-a', event: 'activate', payload: null });
    assert.equal(panel.route(open, () => undefined).status, 'denied');
    assert.equal(panel.route(open, action => action).status, 'accepted');
    assert.equal(panel.route(open, () => assert.fail('replayed action')).status, 'duplicate');
    assert.equal(panel.route({ ...open, payload: 'not an activation payload' }, () => true).status, 'invalid');
});
