import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { SECTION_PICKER_CONTEXT, sectionChoices } from './sectionNavigationModel.js';

describe('Go to Section', () => {
    it('shows nested live-buffer ranges and offers both boundaries of a multiline section', () => {
        const response = JSON.stringify({ output: { nodes: [
            { label: 'Document', depth: 0, line: 1, end_line: 400 },
            { label: 'Queue', depth: 1, line: 12, end_line: 200 },
            { label: 'Review', depth: 3, line: 198, end_line: 198 },
            { label: 'Backlog', depth: 1, line: 202, end_line: 399 },
        ] } });

        const choices = sectionChoices(response, 400);
        assert.deepEqual(choices?.map(item => [item.label.trim(), item.line, item.end]), [
            ['Document', 1, false], ['Document', 400, true],
            ['Queue', 12, false], ['Queue', 200, true],
            ['Review', 198, false],
            ['Backlog', 202, false], ['Backlog', 399, true],
        ]);
        assert.equal(choices?.[4].label, '\u00a0\u00a0\u00a0\u00a0Review');
        assert.equal(choices?.[4].description, 'Start · line 198 · Queue');
    });

    it('rejects unavailable outlines and out-of-range jumps', () => {
        assert.equal(sectionChoices(null, 1), undefined);
        assert.equal(sectionChoices('bad json', 1), undefined);
        assert.equal(sectionChoices('{"output":{"error":"invalid document"}}', 1), undefined);
        const response = JSON.stringify({ output: { nodes: [
            { label: 'Valid', depth: 0, line: 1, end_line: 5 },
            { label: 'Invalid', depth: 1, line: 8 },
        ] } });
        assert.deepEqual(sectionChoices(response, 4), [
            { label: 'Valid', description: 'Start · line 1', line: 1, end: false },
        ]);
    });

    it('limits the Escape override to this Quick Pick', () => {
        const manifest = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
        const escape = manifest.contributes.keybindings.find(
            (binding: { command: string }) => binding.command === 'agentDoc.clearSectionPicker',
        );
        assert.deepEqual(escape, {
            command: 'agentDoc.clearSectionPicker',
            key: 'escape',
            when: `inQuickOpen && ${SECTION_PICKER_CONTEXT}`,
        });
    });
});
