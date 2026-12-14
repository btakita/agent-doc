/**
 * `#queueviewpane`: VS Code presentation of the native condensed queue view
 * (`agent_doc_queue_view_json`). The binary owns every row (glyph, owner
 * letter, shortened text, id), the grouping, the summary and the lens choice
 * lists; the panel shows each line's `text` verbatim, jumps to a row's 1-based
 * `line`, and sends the picked lens back as options. Pure: no `vscode` import,
 * so `node --test` covers it.
 */

/** One rendered line of the view. */
export interface QueueViewLine {
    /** Shown verbatim in a monospace list. */
    text: string;
    /** `summary`, `legend`, `group`, `row`, `more` or `note`. */
    kind: string;
    /** 1-based document line of a `row`. */
    line?: number;
}

/** One entry of a lens control. */
export interface QueueViewChoice {
    value: string;
    label: string;
}

/** `agent_doc_queue_view_json`. */
export interface QueueViewAnswer {
    /** The same text `agent-doc queue view FILE --once` prints. */
    text: string;
    lines: QueueViewLine[];
    states: QueueViewChoice[];
    group_bys: QueueViewChoice[];
    limits: QueueViewChoice[];
}

/** The lens the panel's controls hold. Blank strings mean the binary's default. */
export interface QueueViewLens {
    mine: boolean;
    state: string;
    groupBy: string;
    /** Rows per group; 0 shows every row. */
    limit: number;
}

export const DEFAULT_QUEUE_VIEW_LENS: QueueViewLens = { mine: false, state: '', groupBy: '', limit: 0 };
export const QUEUE_VIEW_MIN_COLUMNS = 24;
export const QUEUE_VIEW_DEFAULT_COLUMNS = 60;
export const QUEUE_VIEW_TITLE = 'Agent Doc Queue';
export const QUEUE_VIEW_NO_DOCUMENT = 'Open a markdown document with an agent:queue component.';
export const QUEUE_VIEW_NO_QUEUE = 'This document has no agent:queue component.';
export const QUEUE_VIEW_UNPARSED = 'The document does not parse right now; showing the last view.';

function parseChoices(value: unknown): QueueViewChoice[] {
    if (!Array.isArray(value)) return [];
    return value
        .filter((choice: any) => choice && typeof choice.value === 'string')
        .map((choice: any) => ({
            value: choice.value,
            label: typeof choice.label === 'string' ? choice.label : choice.value,
        }));
}

/** Parse the native JSON, or null when it is not a queue-view answer. */
export function parseQueueViewJson(raw: string): QueueViewAnswer | null {
    let parsed: any;
    try {
        parsed = JSON.parse(raw);
    } catch {
        return null;
    }
    if (!parsed || typeof parsed.text !== 'string' || !Array.isArray(parsed.lines)) return null;
    return {
        text: parsed.text,
        lines: (parsed.lines as any[])
            .filter((line) => line && typeof line.text === 'string')
            .map((line) => ({
                text: line.text,
                kind: typeof line.kind === 'string' ? line.kind : '',
                ...(Number.isInteger(line.line) && line.line >= 1 ? { line: line.line } : {}),
            })),
        states: parseChoices(parsed.states),
        group_bys: parseChoices(parsed.group_bys),
        limits: parseChoices(parsed.limits),
    };
}

/** Whether a line is a jump target. */
export function isQueueViewRow(line: QueueViewLine): boolean {
    return line.kind === 'row' && typeof line.line === 'number';
}

/** The columns to fit the view to, never fewer than the floor. */
export function queueViewColumns(columns: unknown): number {
    if (typeof columns !== 'number' || !Number.isFinite(columns) || columns <= 0) {
        return QUEUE_VIEW_DEFAULT_COLUMNS;
    }
    return Math.max(QUEUE_VIEW_MIN_COLUMNS, Math.floor(columns));
}

/** The `agent_doc_queue_view_json` options for a lens at `columns` columns. */
export function queueViewOptionsJson(lens: QueueViewLens, columns: unknown): string {
    return JSON.stringify({
        mine: lens.mine,
        ...(lens.state ? { states: [lens.state] } : {}),
        ...(lens.groupBy ? { group_by: lens.groupBy } : {}),
        ...(lens.limit > 0 ? { limit: lens.limit } : {}),
        width: queueViewColumns(columns),
    });
}

/** A lens posted by the webview, with anything malformed reset to its default. */
export function sanitizeQueueViewLens(value: unknown): QueueViewLens {
    const lens = (value ?? {}) as Record<string, unknown>;
    const limit = typeof lens.limit === 'number' ? lens.limit : Number(lens.limit);
    return {
        mine: lens.mine === true,
        state: typeof lens.state === 'string' ? lens.state : '',
        groupBy: typeof lens.groupBy === 'string' ? lens.groupBy : '',
        limit: Number.isInteger(limit) && limit > 0 ? limit : 0,
    };
}

/** What the extension posts to the webview. */
export interface QueueViewMessage {
    type: 'view';
    /** The document's name, or a reason there is nothing to show. */
    status: string;
    /** Null keeps the lines already shown (the document does not parse mid-edit). */
    lines: QueueViewLine[] | null;
    states: QueueViewChoice[];
    groupBys: QueueViewChoice[];
    limits: QueueViewChoice[];
    lens: QueueViewLens;
}

/** The message for one native answer. */
export function queueViewMessage(
    name: string,
    answer: QueueViewAnswer | null | 'unavailable' | 'no-queue' | 'no-document',
    lens: QueueViewLens,
    previous?: QueueViewMessage,
): QueueViewMessage {
    const choices = {
        states: previous?.states ?? [],
        groupBys: previous?.groupBys ?? [],
        limits: previous?.limits ?? [],
    };
    if (answer === 'no-document') {
        return { type: 'view', status: QUEUE_VIEW_NO_DOCUMENT, lines: [], ...choices, lens };
    }
    if (answer === 'no-queue') {
        return { type: 'view', status: `${name}: ${QUEUE_VIEW_NO_QUEUE}`, lines: [], ...choices, lens };
    }
    if (answer === 'unavailable') {
        return {
            type: 'view',
            status: 'Queue view needs a native agent-doc library with agent_doc_queue_view_json; update agent-doc.',
            lines: [],
            ...choices,
            lens,
        };
    }
    if (answer === null) {
        return { type: 'view', status: `${name}: ${QUEUE_VIEW_UNPARSED}`, lines: null, ...choices, lens };
    }
    return {
        type: 'view',
        status: name,
        lines: answer.lines,
        states: answer.states,
        groupBys: answer.group_bys,
        limits: answer.limits,
        lens,
    };
}

/** The webview document. Its script only renders messages and posts clicks, the lens and its width. */
export function queueViewHtml(nonce: string): string {
    return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}'">
<title>${QUEUE_VIEW_TITLE}</title>
<style nonce="${nonce}">
body { padding: 0; margin: 0; color: var(--vscode-foreground); font-family: var(--vscode-font-family); font-size: var(--vscode-font-size); }
#controls { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; padding: 6px 8px; position: sticky; top: 0; background: var(--vscode-editor-background); border-bottom: 1px solid var(--vscode-panel-border); }
#controls select { background: var(--vscode-dropdown-background); color: var(--vscode-dropdown-foreground); border: 1px solid var(--vscode-dropdown-border); }
#rows, #probe { font-family: var(--vscode-editor-font-family, monospace); font-size: var(--vscode-editor-font-size, 13px); }
#rows { margin: 0; padding: 4px 8px; }
#rows div { white-space: pre; overflow: hidden; line-height: 1.5; }
#rows div.row { cursor: pointer; }
#rows div.row:hover, #rows div.row:focus { background: var(--vscode-list-hoverBackground); outline: none; }
#rows div.group, #rows div.summary { font-weight: bold; }
#rows div.group { margin-top: 4px; }
#rows div.legend, #rows div.more, #rows div.note { color: var(--vscode-descriptionForeground); }
#status { padding: 4px 8px; color: var(--vscode-descriptionForeground); }
#probe { position: absolute; visibility: hidden; white-space: pre; }
</style>
</head>
<body>
<div id="controls">
<label><input type="checkbox" id="mine"> Mine</label>
<select id="state" title="Which rows to show"></select>
<select id="groupBy" title="How to group the rows"></select>
<select id="limit" title="Rows shown per group"></select>
</div>
<div id="rows" role="list"></div>
<div id="status"></div>
<span id="probe">mmmmmmmmmm</span>
<script nonce="${nonce}">
(function () {
    const vscode = acquireVsCodeApi();
    const rows = document.getElementById('rows');
    const status = document.getElementById('status');
    const mine = document.getElementById('mine');
    const selects = { state: document.getElementById('state'), groupBy: document.getElementById('groupBy'), limit: document.getElementById('limit') };
    let columns = 0;
    function measure() {
        const unit = document.getElementById('probe').getBoundingClientRect().width / 10;
        const width = rows.clientWidth - 16;
        return unit > 0 && width > 0 ? Math.floor(width / unit) : 0;
    }
    function reportSize(type) {
        const next = measure();
        if (type === 'resize' && next === columns) return;
        columns = next;
        vscode.postMessage({ type: type, columns: columns });
    }
    function lens() {
        return { mine: mine.checked, state: selects.state.value, groupBy: selects.groupBy.value, limit: Number(selects.limit.value) || 0 };
    }
    function fill(select, choices, selected) {
        const wanted = choices.some(function (choice) { return choice.value === selected; }) ? selected : (choices[0] ? choices[0].value : '');
        if (select.options.length !== choices.length || choices.some(function (choice, index) { return select.options[index].value !== choice.value || select.options[index].textContent !== choice.label; })) {
            select.textContent = '';
            choices.forEach(function (choice) {
                const option = document.createElement('option');
                option.value = choice.value;
                option.textContent = choice.label;
                select.appendChild(option);
            });
        }
        select.value = wanted;
    }
    function show(message) {
        status.textContent = message.status;
        mine.checked = message.lens.mine;
        fill(selects.state, message.states, message.lens.state);
        fill(selects.groupBy, message.groupBys, message.lens.groupBy);
        fill(selects.limit, message.limits, String(message.lens.limit));
        if (message.lines === null) return;
        rows.textContent = '';
        message.lines.forEach(function (line) {
            const row = document.createElement('div');
            row.textContent = line.text;
            row.className = line.kind || 'note';
            if (line.kind === 'row' && typeof line.line === 'number') {
                row.tabIndex = 0;
                row.setAttribute('role', 'listitem');
                row.dataset.line = String(line.line);
            }
            rows.appendChild(row);
        });
    }
    function open(target) {
        const row = target && target.closest ? target.closest('div.row') : null;
        if (row && row.dataset.line) vscode.postMessage({ type: 'open', line: Number(row.dataset.line) });
    }
    rows.addEventListener('click', function (event) { open(event.target); });
    rows.addEventListener('keydown', function (event) { if (event.key === 'Enter') open(event.target); });
    mine.addEventListener('change', function () { vscode.postMessage({ type: 'lens', lens: lens() }); });
    Object.keys(selects).forEach(function (key) {
        selects[key].addEventListener('change', function () { vscode.postMessage({ type: 'lens', lens: lens() }); });
    });
    window.addEventListener('message', function (event) { if (event.data && event.data.type === 'view') show(event.data); });
    window.addEventListener('resize', function () { reportSize('resize'); });
    reportSize('ready');
})();
</script>
</body>
</html>`;
}
