import { describe, it } from 'node:test';
import assert from 'node:assert';
import { readFileSync } from 'node:fs';
import * as path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
    DEFAULT_QUEUE_VIEW_LENS,
    QUEUE_VIEW_DEFAULT_COLUMNS,
    QUEUE_VIEW_MIN_COLUMNS,
    QUEUE_VIEW_NO_DOCUMENT,
    isQueueViewRow,
    parseQueueViewJson,
    queueViewColumns,
    queueViewHtml,
    queueViewMessage,
    queueViewOptionsJson,
    sanitizeQueueViewLens,
} from './queueView.js';
import { buildPrimaryPopupMenuItems } from './popupMenu.js';

const packageJson = JSON.parse(readFileSync(path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'package.json'), 'utf8'));

const VIEW = JSON.stringify({
    text: '2 rows: 1 decide · 1 running\n▾ Decide (1)\n🙋 Y pick the channel   q-aaa\n▾ Running (1)\n🏃 W ship beta   q-bbb\n',
    lines: [
        { text: '2 rows: 1 decide · 1 running', kind: 'summary' },
        { text: '▾ Decide (1)', kind: 'group' },
        { text: '🙋 Y pick the channel   q-aaa', kind: 'row', line: 4, id: 'q-aaa' },
        { text: '▾ Running (1)', kind: 'group' },
        { text: '🏃 W ship beta   q-bbb', kind: 'row', line: 9, id: 'q-bbb' },
        { text: '+1 more', kind: 'more' },
        { kind: 'row', line: 3 },
    ],
    states: [{ value: 'live', label: 'Live rows' }, { value: 'decide', label: 'Decide' }, { label: 'no value' }],
    group_bys: [{ value: 'state', label: 'By state' }, { value: 'queue' }],
    limits: [{ value: '0', label: 'All rows' }, { value: '5', label: '5 per group' }],
});

describe('queue view (#queueviewpane)', () => {
    it('parses the native answer into verbatim lines with row targets and lens choices', () => {
        const answer = parseQueueViewJson(VIEW)!;
        assert.strictEqual(answer.lines.length, 6, 'a line without text is dropped');
        assert.strictEqual(answer.lines[2]?.text, '🙋 Y pick the channel   q-aaa');
        assert.strictEqual(answer.lines[2]?.line, 4);
        assert.ok(isQueueViewRow(answer.lines[2]!));
        assert.ok(!isQueueViewRow(answer.lines[1]!), 'a group line is not a jump target');
        assert.ok(!isQueueViewRow(answer.lines[5]!), 'a +N more line is not a jump target');
        assert.deepStrictEqual(answer.states.map((choice) => choice.value), ['live', 'decide']);
        assert.deepStrictEqual(answer.group_bys[1], { value: 'queue', label: 'queue' });
        assert.ok(answer.text.startsWith('2 rows: 1 decide'));
    });

    it('rejects an answer that is not a queue view', () => {
        assert.strictEqual(parseQueueViewJson('{"nodes":[]}'), null);
        assert.strictEqual(parseQueueViewJson('not json'), null);
    });

    it('turns the lens into native options and omits what the binary defaults', () => {
        assert.deepStrictEqual(JSON.parse(queueViewOptionsJson(DEFAULT_QUEUE_VIEW_LENS, 72.6)), {
            mine: false,
            width: 72,
        });
        assert.deepStrictEqual(
            JSON.parse(queueViewOptionsJson({ mine: true, state: 'waiting', groupBy: 'person', limit: 5 }, 10)),
            { mine: true, states: ['waiting'], group_by: 'person', limit: 5, width: QUEUE_VIEW_MIN_COLUMNS },
        );
        assert.strictEqual(queueViewColumns(undefined), QUEUE_VIEW_DEFAULT_COLUMNS);
        assert.strictEqual(queueViewColumns(0), QUEUE_VIEW_DEFAULT_COLUMNS);
    });

    it('resets a malformed posted lens to its defaults', () => {
        assert.deepStrictEqual(sanitizeQueueViewLens(null), DEFAULT_QUEUE_VIEW_LENS);
        assert.deepStrictEqual(sanitizeQueueViewLens({ mine: 'yes', state: 4, groupBy: 'queue', limit: '10' }), {
            mine: false,
            state: '',
            groupBy: 'queue',
            limit: 10,
        });
        assert.strictEqual(sanitizeQueueViewLens({ limit: -3 }).limit, 0);
    });

    it('keeps the last lines and choices while the document does not parse', () => {
        const lens = DEFAULT_QUEUE_VIEW_LENS;
        const shown = queueViewMessage('plan.md', parseQueueViewJson(VIEW), lens);
        assert.strictEqual(shown.status, 'plan.md');
        assert.strictEqual(shown.lines?.length, 6);
        const midEdit = queueViewMessage('plan.md', null, lens, shown);
        assert.strictEqual(midEdit.lines, null, 'null keeps the rows already shown');
        assert.deepStrictEqual(midEdit.states, shown.states);
        assert.match(midEdit.status, /does not parse right now/);
        const none = queueViewMessage('', 'no-document', lens, shown);
        assert.deepStrictEqual(none.lines, []);
        assert.strictEqual(none.status, QUEUE_VIEW_NO_DOCUMENT);
        assert.match(queueViewMessage('notes.md', 'no-queue', lens).status, /notes\.md: This document has no agent:queue/);
        assert.match(queueViewMessage('plan.md', 'unavailable', lens).status, /agent_doc_queue_view_json/);
    });

    it('renders a script-nonce webview that never interpolates document text', () => {
        const html = queueViewHtml('abc123');
        assert.match(html, /default-src 'none'; style-src 'nonce-abc123'; script-src 'nonce-abc123'/);
        assert.match(html, /<script nonce="abc123">/);
        assert.ok(!html.includes('innerHTML'), 'rows are set through textContent');
        for (const id of ['mine', 'state', 'groupBy', 'limit', 'rows', 'status']) {
            assert.ok(html.includes(`id="${id}"`), `missing #${id}`);
        }
    });

    it('is a command reachable from the palette and the popup menu', () => {
        const command = packageJson.contributes.commands.find(
            (entry: { command: string }) => entry.command === 'agentDoc.queueView',
        );
        assert.strictEqual(command?.title, 'Agent Doc: Queue View');
        const paletteGate = packageJson.contributes.menus.commandPalette.find(
            (entry: { command: string }) => entry.command === 'agentDoc.queueView',
        );
        assert.strictEqual(paletteGate, undefined, 'the panel opens from any editor');
        const item = buildPrimaryPopupMenuItems().find((entry) => entry.id === 'queueView');
        assert.strictEqual(item?.label, '[27] $(list-flat) Queue View');
    });
});
