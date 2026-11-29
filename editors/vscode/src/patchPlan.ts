export interface RepositionPatchShape {
    reposition_boundary?: boolean;
    patches?: unknown[];
    normalize_prefix_lines?: string[];
    unmatched?: string;
    frontmatter?: string;
    fullContent?: string;
}

export interface MinimalReplacement {
    start: number;
    deleteLength: number;
    text: string;
}

/** Caret outside `[start, end)` stays on the same character. A caret inside the span stays at [start]. */
export function mapOffsetThroughReplacement(
    offset: number,
    start: number,
    end: number,
    replacementLength: number,
): number {
    const deleted = Math.max(0, end - start);
    const delta = replacementLength - deleted;
    if (offset < start) return offset;
    if (offset >= end) return offset + delta;
    return start;
}

export function lineIndexAt(text: string, offset: number): number {
    const end = Math.max(0, Math.min(offset, text.length));
    let lines = 0;
    for (let index = 0; index < end; index += 1) {
        if (text.charCodeAt(index) === 10) lines += 1;
    }
    return lines;
}

function countNewlines(text: string): number {
    let count = 0;
    for (let index = 0; index < text.length; index += 1) {
        if (text.charCodeAt(index) === 10) count += 1;
    }
    return count;
}

/**
 * Viewport line after [edit]. An edit that ends at or above the first visible
 * line shifts that line so the same text stays on screen. A caret below the
 * edit also shifts a first visible line that sits inside the edit: a tall
 * window often shows the recap and the reading position together, and leaving
 * that line put scrolls the caret up onto the recap. A visible line above the
 * edit stays put, including when the caret itself is below the edit.
 */
export function mapVisibleLineThroughReplacement(
    visibleLine: number,
    before: string,
    edit: MinimalReplacement | null,
    caretOffset?: number,
): number {
    if (!edit) return Math.max(0, visibleLine);
    const end = edit.start + edit.deleteLength;
    const startLine = lineIndexAt(before, edit.start);
    const endLine = lineIndexAt(before, end);
    const lineDelta = countNewlines(edit.text) - (endLine - startLine);
    const caretBelow = caretOffset != null && caretOffset >= end;
    const visibleInsideEdit = visibleLine >= startLine && visibleLine < endLine;
    if (endLine <= visibleLine || (caretBelow && visibleInsideEdit)) {
        return Math.max(0, visibleLine + lineDelta);
    }
    return Math.max(0, visibleLine);
}

export function calculateMinimalReplacement(before: string, after: string): MinimalReplacement | null {
    if (before === after) {
        return null;
    }

    const minLen = Math.min(before.length, after.length);
    let prefixLen = 0;
    while (prefixLen < minLen && before.charCodeAt(prefixLen) === after.charCodeAt(prefixLen)) {
        prefixLen++;
    }

    let suffixLen = 0;
    while (
        suffixLen < before.length - prefixLen &&
        suffixLen < after.length - prefixLen &&
        before.charCodeAt(before.length - 1 - suffixLen) === after.charCodeAt(after.length - 1 - suffixLen)
    ) {
        suffixLen++;
    }

    return {
        start: prefixLen,
        deleteLength: before.length - prefixLen - suffixLen,
        text: after.substring(prefixLen, after.length - suffixLen),
    };
}

export function isFullDocumentReplacement(before: string, replacement: MinimalReplacement): boolean {
    return before.length > 0 && replacement.start === 0 && replacement.deleteLength === before.length;
}

export function isPureRepositionSignal(patch: RepositionPatchShape): boolean {
    if (!patch.reposition_boundary) {
        return false;
    }
    if ((patch.patches?.length ?? 0) > 0) {
        return false;
    }
    if ((patch.normalize_prefix_lines?.length ?? 0) > 0) {
        return false;
    }
    if ((patch.unmatched ?? '').trim() !== '') {
        return false;
    }
    if ((patch.frontmatter ?? '').trim() !== '') {
        return false;
    }
    if ((patch.fullContent ?? '') !== '') {
        return false;
    }
    return true;
}

/** Apply a component patch with the same fence-aware boundaries as replay and repositioning. */
export function applyComponentPatch(doc: string, component: string, content: string, modeOverride?: string): string {
    const bounds = findComponentBounds(doc, component);
    if (!bounds) return doc;
    const { contentStart, closeIdx, attrs } = bounds;
    const before = doc.substring(0, contentStart);
    const existing = doc.substring(contentStart, closeIdx);
    const after = doc.substring(closeIdx);
    const trimmedContent = content.trimEnd();
    const mode = componentPatchModeOverride(modeOverride)
        ?? /patch=(\S+)/.exec(attrs)?.[1]
        ?? /mode=(\S+)/.exec(attrs)?.[1]
        ?? 'replace';
    if (mode === 'append') {
        if (containsAppendPatch(existing, content)) return doc;
        return before + existing.trimEnd() + '\n' + trimmedContent + '\n' + after;
    }
    if (mode === 'prepend') {
        return before + '\n' + trimmedContent + '\n' + existing.trimStart() + after;
    }
    return before + '\n' + trimmedContent + '\n' + after;
}

function componentPatchModeOverride(op?: string): string | undefined {
    const normalized = op?.trim().toLowerCase();
    if (normalized === 'append' || normalized === 'prepend' || normalized === 'replace') {
        return normalized;
    }
    return undefined;
}

function containsAppendPatch(existing: string, content: string): boolean {
    const patch = normalizeAppendPatchContentForCompare(content);
    return patch.length > 0 && normalizeAppendPatchContentForCompare(existing).includes(patch);
}

function normalizeAppendPatchContentForCompare(content: string): string {
    return stripTransientHeadMarkers(content)
        .split('\n')
        .filter(line => {
            const trimmed = line.trim();
            return !(trimmed.startsWith('<!-- agent:boundary:') && trimmed.endsWith(' -->'));
        })
        .join('\n')
        .trim();
}

export function findComponentRange(doc: string, component: string): [number, number] | null {
    const bounds = findComponentBounds(doc, component);
    return bounds ? [bounds.contentStart, bounds.closeIdx] : null;
}

interface ComponentBounds {
    contentStart: number;
    closeIdx: number;
    attrs: string;
}

function findComponentBounds(doc: string, component: string): ComponentBounds | null {
    const openPattern = new RegExp(`<!-- agent:${escapeRegex(component)}(\\s[^>]*)? -->`, 'g');
    const closeTag = `<!-- /agent:${component} -->`;
    const codeRanges = findCodeBlockRanges(doc);

    let openMatch: RegExpExecArray | null = null;
    while ((openMatch = openPattern.exec(doc)) !== null) {
        const matchStart = openMatch.index;
        const insideCode = codeRanges.some(([start, end]) => matchStart >= start && matchStart < end);
        if (!insideCode) break;
    }
    if (!openMatch) return null;

    const contentStart = openMatch.index + openMatch[0].length;
    let searchFrom = contentStart;
    while (true) {
        const closeIdx = doc.indexOf(closeTag, searchFrom);
        if (closeIdx < 0) return null;
        const insideCode = codeRanges.some(([start, end]) => closeIdx >= start && closeIdx < end);
        if (!insideCode) return { contentStart, closeIdx, attrs: openMatch[1] ?? '' };
        searchFrom = closeIdx + closeTag.length;
    }
}

export function stripTransientHeadMarkers(content: string): string {
    const lines = content.split('\n');
    const result: string[] = [];
    let inFence = false;
    let fenceChar = '';
    let fenceLen = 0;

    for (const line of lines) {
        const trimmed = line.trimStart();
        const first = trimmed.charAt(0);
        const runLen = first ? leadingRunLength(trimmed, first) : 0;

        if (!inFence && (first === '`' || first === '~') && runLen >= 3) {
            inFence = true;
            fenceChar = first;
            fenceLen = runLen;
            result.push(line);
            continue;
        }
        if (inFence) {
            if (first === fenceChar && runLen >= fenceLen && trimmed.substring(runLen).trim() === '') {
                inFence = false;
            }
            result.push(line);
            continue;
        }

        if (/^\s*#{1,6}\s/.test(line) && line.endsWith(' (HEAD)')) {
            result.push(line.substring(0, line.length - ' (HEAD)'.length));
        } else {
            result.push(line);
        }
    }

    return result.join('\n');
}

function leadingRunLength(value: string, char: string): number {
    let count = 0;
    while (count < value.length && value.charAt(count) === char) count++;
    return count;
}

export function findCodeBlockRanges(doc: string): Array<[number, number]> {
    const ranges: Array<[number, number]> = [];
    const fencePattern = /^[ \t]*(`{3,}|~{3,})([^\r\n]*)/gm;
    let openingFence: RegExpExecArray | null = null;
    let match: RegExpExecArray | null;

    while ((match = fencePattern.exec(doc)) !== null) {
        if (!openingFence) {
            openingFence = match;
        } else if (match[1][0] === openingFence[1][0]
            && match[1].length >= openingFence[1].length && !match[2].trim()) {
            const lineEnd = doc.indexOf('\n', match.index);
            ranges.push([openingFence.index, lineEnd >= 0 ? lineEnd + 1 : doc.length]);
            openingFence = null;
        }
    }
    if (openingFence) {
        ranges.push([openingFence.index, doc.length]);
    }
    return ranges;
}

function escapeRegex(value: string): string {
    return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}
