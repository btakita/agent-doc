import { findCodeBlockRanges, findComponentRange, stripTransientHeadMarkers } from './patchPlan.js';

function collectReHeadings(content: string): Set<string> {
    const codeRanges = findCodeBlockRanges(content);
    const headings = new Set<string>();
    let offset = 0;

    for (const line of content.split('\n')) {
        const inCode = codeRanges.some(([start, end]) => offset >= start && offset < end);
        if (!inCode) {
            const trimmed = line.trimStart();
            const hashCount = trimmed.match(/^#+/)?.[0].length ?? 0;
            const afterHash = trimmed.slice(hashCount);
            if (hashCount > 0 && hashCount <= 6 && afterHash.startsWith(' ') && afterHash.trimStart().startsWith('Re:')) {
                headings.add(line.trimStart().trimEnd().replace(/ \(HEAD\)$/, ''));
            }
        }
        offset += line.length + 1;
    }

    return headings;
}

function annotateReHeadingsWithHead(content: string, baseline: Set<string>): string {
    const codeRanges = findCodeBlockRanges(content);
    const lines = content.split('\n');
    const reIndices: number[] = [];
    let offset = 0;

    for (let idx = 0; idx < lines.length; idx += 1) {
        const line = lines[idx];
        const inCode = codeRanges.some(([start, end]) => offset >= start && offset < end);
        offset += line.length + 1;
        if (inCode) continue;

        const trimmed = line.trimStart();
        const hashCount = trimmed.match(/^#+/)?.[0].length ?? 0;
        const afterHash = trimmed.slice(hashCount);
        if (hashCount === 0 || hashCount > 6 || !afterHash.startsWith(' ') || !afterHash.trimStart().startsWith('Re:')) {
            continue;
        }

        lines[idx] = line.trimEnd().replace(/ \(HEAD\)$/, '');
        reIndices.push(idx);
    }

    const markIndices = reIndices.filter((idx) => !baseline.has(lines[idx].trimStart().trimEnd()));
    const finalIndices = markIndices.length > 0 ? markIndices : reIndices.slice(-1);
    for (const idx of finalIndices) {
        lines[idx] = `${lines[idx]} (HEAD)`;
    }

    return lines.join('\n');
}

export function annotateExchangeHeadingsAgainstBaseline(
    doc: string,
    component: string,
    baselineDoc: string,
): string | null {
    const currentRange = findComponentRange(doc, component);
    if (!currentRange) return null;
    const [contentStart, closeIdx] = currentRange;
    const baselineRange = findComponentRange(baselineDoc, component);

    const currentContent = doc.substring(contentStart, closeIdx);
    const baselineContent = baselineRange
        ? baselineDoc.substring(baselineRange[0], baselineRange[1])
        : '';
    const normalizeForCompare = (value: string) =>
        stripTransientHeadMarkers(value)
            .split('\n')
            .filter((line) => !line.trim().startsWith('<!-- agent:boundary:'))
            .join('\n');
    if (normalizeForCompare(currentContent) === normalizeForCompare(baselineContent)) {
        return doc;
    }

    const annotated = annotateReHeadingsWithHead(currentContent, collectReHeadings(baselineContent));
    if (annotated === currentContent) {
        return doc;
    }

    return doc.substring(0, contentStart) + annotated + doc.substring(closeIdx);
}

export function repositionBoundaryToEnd(doc: string, component: string, boundaryId?: string): string | null {
    return repositionBoundary(doc, component, boundaryId, false);
}

export function repositionBoundaryToEndPreserveHead(doc: string, component: string, boundaryId?: string): string | null {
    return repositionBoundary(doc, component, boundaryId, true);
}

function repositionBoundary(
    doc: string,
    component: string,
    boundaryId: string | undefined,
    preserveHead: boolean,
): string | null {
    const range = findComponentRange(doc, component);
    if (!range) return null;

    const [contentStart, closeIdx] = range;
    let content = doc.substring(contentStart, closeIdx);

    // If no boundary markers exist, nothing to reposition
    if (!/<!-- agent:boundary:[a-z0-9][a-z0-9:-]* -->/.test(content)) return null;

    content = content.replace(/<!-- agent:boundary:[a-z0-9][a-z0-9:-]* -->\n?/g, '');

    const id = boundaryId ?? Array.from({ length: 8 }, () =>
        Math.floor(Math.random() * 16).toString(16)
    ).join('');

    const trimmed = (preserveHead ? content : stripTransientHeadMarkers(content)).trimEnd();
    const newContent = `${trimmed}\n<!-- agent:boundary:${id} -->\n`;

    return doc.substring(0, contentStart) + newContent + doc.substring(closeIdx);
}
