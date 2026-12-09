export const SECTION_PICKER_CONTEXT = 'agentDoc.sectionPickerActive';

interface Section {
    label: string;
    depth: number;
    line: number;
    end_line?: number;
}

export interface SectionChoice {
    label: string;
    description: string;
    line: number;
    end: boolean;
}

export function sectionChoices(response: string | null, lineCount: number): SectionChoice[] | undefined {
    if (!response) return undefined;
    let nodes: Section[] | undefined;
    try {
        nodes = (JSON.parse(response) as { output?: { nodes?: Section[] } }).output?.nodes;
    } catch {
        return undefined;
    }
    if (!Array.isArray(nodes)) return undefined;

    const validLine = (line: number) => Number.isInteger(line) && line >= 1 && line <= lineCount;
    const parents: Section[] = [];
    const choices: SectionChoice[] = [];
    for (const node of nodes) {
        if (!node || typeof node.label !== 'string' || !validLine(node.line) ||
            !Number.isInteger(node.depth) || node.depth < 0) continue;
        while (parents.length && parents[parents.length - 1].depth >= node.depth) parents.pop();

        const label = '\u00a0\u00a0'.repeat(parents.length) + node.label;
        const path = parents.slice(1).map(parent => parent.label).join(' › ');
        const describe = (boundary: string, line: number) =>
            path ? `${boundary} · line ${line} · ${path}` : `${boundary} · line ${line}`;
        choices.push({ label, description: describe('Start', node.line), line: node.line, end: false });
        if (node.end_line !== undefined && validLine(node.end_line) && node.end_line > node.line) {
            choices.push({
                label,
                description: describe('End', node.end_line),
                line: node.end_line,
                end: true,
            });
        }
        parents.push(node);
    }
    return choices;
}
