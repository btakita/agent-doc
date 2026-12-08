import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

describe('markdown header bold', () => {
    it('header decoration sets font weight only', () => {
        const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'extension.ts'), 'utf-8');
        const start = source.indexOf('private readonly headerDecoration');
        assert.ok(start >= 0, 'header decoration should exist');
        const end = source.indexOf('private readonly', start + 'private readonly'.length);
        assert.ok(end > start, 'header decoration should be followed by another field');
        const decl = source.slice(start, end);
        assert.match(decl, /fontWeight:\s*'bold'/);
        assert.equal(decl.includes('color:'), false);
        assert.equal(decl.includes('backgroundColor:'), false);
        assert.equal(decl.includes('fontStyle:'), false);
        assert.ok(source.includes("case 'header':"));
        assert.ok(source.includes('ranges.header.push(range);'));
        assert.ok(source.includes('editor.setDecorations(this.headerDecoration, ranges.header);'));
        assert.ok(source.includes('editor.setDecorations(this.headerDecoration, []);'));
        assert.ok(source.includes('this.headerDecoration,'));
    });
});
