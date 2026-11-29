import * as vscode from 'vscode';
import { execFile } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { promises as fs } from 'node:fs';
import * as path from 'node:path';
import {
    currentRepoContextDefinition,
    exchangeQuestionOffset,
    formatRepoContextQuestion,
    parseRepoContextAnchors,
    parseRepoContextCalls,
    parseRepoContextMarkdownFiles,
    pathInRepo,
    planExchangePromptInsertion,
    repoContextAnswer,
    type RepoContextAnchor,
    type RepoContextLink,
    type RepoContextMode,
    type SourceLocation,
} from './repoContextModel.js';

import { GeneratedView, type ViewBody, type ViewEvent } from './generatedView.js';
import { editorDeriveJson } from './native.js';

type ExplorerAction = 'search' | 'select' | 'openLink' | 'ask' | 'openSource' |
    'chooseSession' | 'openSession' | 'openAnswer';
type ReviewAction = 'refreshDiff' | 'openDiff';

function explorerRows<T extends RepoContextAnchor | RepoContextLink>(
    group: 'results' | 'related', values: T[],
): Array<T & { id: string }> {
    const keyed = new Map(values.map(item => [
        group + ':' + JSON.stringify([item.file, item.name, item.line,
            'kind' in item ? item.kind : item.relation]),
        item,
    ]));
    return [...keyed].map(([id, item]) => ({ ...item, id }));
}

function deriveView<Action extends string>(root: string, input: object): ViewBody<Action> {
    const response = editorDeriveJson(JSON.stringify({ derivation: 'generated_view', input }), root);
    if (!response) throw new Error('Update the Agent Doc native library to use generated views.');
    const { output } = JSON.parse(response) as { output?: ViewBody<Action> };
    if (!output?.definition || !output.actions || !output.bindings) {
        throw new Error('The Agent Doc native library could not generate this view.');
    }
    return output;
}

const searchLimit = '24';
const maxSourceBytes = 4 * 1024 * 1024;
const markdownFile = /\.(md|mdx|markdown)$/i;

interface RepoContextActions {
    isSession(uri: vscode.Uri): boolean;
    runSession(uri: vscode.Uri): Promise<void>;
}

interface RepoContextSelection {
    anchor: RepoContextAnchor & { id: string };
    revision: string;
    links: RepoContextLink[];
}

interface RepoContextRequest {
    id: string;
    prompt: string;
    session: vscode.Uri;
    anchor: RepoContextAnchor;
}

function run(program: string, args: string[], cwd: string): Promise<string> {
    return new Promise((resolve, reject) => {
        execFile(program, args, { cwd, timeout: 10_000, maxBuffer: 2 * 1024 * 1024 }, (err, stdout, stderr) => {
            if (err) {
                const reason = err.code === 'ENOENT' ? `${program} is not available on the editor host's PATH`
                    : stderr.trim() || err.message;
                reject(new Error(reason));
            } else {
                resolve(stdout);
            }
        });
    });
}

async function tsift(root: string, args: string[]): Promise<unknown> {
    return JSON.parse(await run('tsift', args, root));
}

async function gitRoot(dir: string): Promise<string> {
    return fs.realpath((await run('git', ['rev-parse', '--show-toplevel'], dir)).trim());
}

async function checkedFile(root: string, file: string): Promise<string> {
    const candidate = pathInRepo(root, file);
    if (!candidate) throw new Error('The source is outside this repository.');
    const resolved = await fs.realpath(candidate);
    if (!pathInRepo(root, resolved) || await gitRoot(path.dirname(resolved)) !== root) {
        throw new Error('The source belongs to a different repository.');
    }
    return resolved;
}

function sourceDocument(file: string): vscode.TextDocument | undefined {
    return vscode.workspace.textDocuments.find(doc => doc.uri.scheme === 'file' && doc.uri.fsPath === file);
}

async function fingerprint(file: string): Promise<{ hash: string; lines: number }> {
    if (sourceDocument(file)?.isDirty) throw new Error('Save the source file before selecting its context.');
    const stat = await fs.stat(file);
    if (!stat.isFile() || stat.size > maxSourceBytes) throw new Error('The source is not a file under 4 MiB.');
    const bytes = await fs.readFile(file);
    return {
        hash: createHash('sha256').update(bytes).digest('hex'),
        lines: bytes.toString('utf8').split('\n').length,
    };
}

async function search(root: string, mode: RepoContextMode, query: string): Promise<RepoContextAnchor[]> {
    if (mode === 'docs' && markdownFile.test(query)) {
        const file = await checkedFile(root, query);
        return parseRepoContextAnchors(await tsift(root, [
            'markdown-ast', '--json', '--max-items', searchLimit, '--path', root, '--', file,
        ]), root, mode, file);
    }
    const args = ['search', '--json', '--limit', searchLimit, '--no-tagpath', '--path', root];
    if (mode === 'docs') args.push('--lang', 'markdown', '--kind', 'heading');
    return parseRepoContextAnchors(await tsift(root, [...args, '--', query]), root, mode);
}

async function documentLinks(file: string): Promise<vscode.DocumentLink[]> {
    const uri = vscode.Uri.file(file);
    await vscode.workspace.openTextDocument(uri);
    return await vscode.commands.executeCommand<vscode.DocumentLink[]>(
        'vscode.executeLinkProvider', uri, 30,
    ) ?? [];
}

async function sourceLinks(
    root: string, file: string, anchor: RepoContextAnchor, publish: (items: RepoContextLink[]) => Promise<void>,
): Promise<void> {
    await vscode.extensions.getExtension('vscode.markdown-language-features')?.activate();
    const links = await documentLinks(file);
    const seen = new Set<string>();
    const result: RepoContextLink[] = [];
    for (const link of links) {
        const absolute = link.target?.scheme === 'file' ? pathInRepo(root, link.target.fsPath) : undefined;
        const line = link.range.start.line + 1;
        if (!absolute || line < anchor.line || line > anchor.endLine) continue;
        const relative = path.relative(root, absolute);
        if (seen.has(relative)) continue;
        seen.add(relative);
        result.push({ file: relative, name: relative, line: 1, endLine: 1, relation: 'Links to' });
    }
    await publish(result.slice(0, 20));
    // A basename search produces candidates. Resolve their Markdown links
    // before reporting backlinks, since text and similarly named files match too.
    const candidates = parseRepoContextMarkdownFiles(await tsift(root, [
        'search', '--json', '--exact', '--lang', 'markdown', '--no-tagpath',
        '--limit', '8', '--path', root, '--', path.basename(file),
    ]), root).filter(candidate => candidate !== file);
    const backlinks = await Promise.allSettled(candidates.map(async candidate => {
        const referrer = await checkedFile(root, candidate);
        const link = (await documentLinks(referrer)).find(item =>
            item.target?.scheme === 'file' && path.resolve(item.target.fsPath) === file);
        if (!link) return undefined;
        const line = link.range.start.line + 1;
        const relative = path.relative(root, referrer);
        return { file: relative, name: relative, line, endLine: line, relation: 'Links to this file from' };
    }));
    for (const backlink of backlinks) {
        if (backlink.status === 'fulfilled') {
            if (backlink.value) result.push(backlink.value);
        } else {
            console.warn('[agent-doc] Document Explorer could not inspect a backlink candidate', backlink.reason);
        }
    }
    await publish(result.slice(0, 20));
}

async function selectAnchor(root: string, anchor: RepoContextAnchor & { id: string }): Promise<RepoContextSelection> {
    const id = anchor.id;
    const file = await checkedFile(root, anchor.file);
    const before = await fingerprint(file);
    if (anchor.line > before.lines || anchor.endLine > before.lines) {
        throw new Error('The source location changed. Search again before selecting it.');
    }
    let links: RepoContextLink[];
    if (anchor.kind === 'heading') {
        // Rehydrate file-based sections from tsift's current Markdown AST.
        // Search results may have been projected from a different revision.
        const outline = await tsift(root, [
            'markdown-ast', '--json', '--max-items', '100', '--path', root, '--', file,
        ]);
        const current = parseRepoContextAnchors(outline, root, 'docs', file).find(
            item => item.name === anchor.name && item.line === anchor.line,
        );
        if (!current) throw new Error('The heading changed or is outside the retained outline. Search by file path to refresh.');
        anchor = { ...current, id };
        links = [];
    } else {
        const detail = await tsift(root, ['explain', '--json', '--no-tagpath', '--limit', '6', '--path', root, '--', anchor.name]);
        const current = currentRepoContextDefinition(detail, root, anchor);
        if (!current) throw new Error('The symbol location changed. Search again before selecting it.');
        anchor = { ...current, id };
        links = parseRepoContextCalls(detail, root, anchor);
    }
    if (anchor.endLine > before.lines || (await fingerprint(file)).hash !== before.hash) {
        throw new Error('The source changed while loading. Search again before selecting it.');
    }
    return { anchor, revision: before.hash, links };
}

async function openSource(root: string, location: SourceLocation): Promise<void> {
    const uri = vscode.Uri.file(await checkedFile(root, location.file));
    const document = await vscode.workspace.openTextDocument(uri);
    if (location.line > document.lineCount) throw new Error('The source location changed. Refresh the search.');
    const start = new vscode.Position(location.line - 1, 0);
    const end = document.lineAt(Math.min(location.endLine, document.lineCount) - 1).range.end;
    await vscode.window.showTextDocument(document, { viewColumn: vscode.ViewColumn.One, selection: new vscode.Range(start, end) });
}

async function appendQuestion(uri: vscode.Uri, question: string): Promise<void> {
    const document = await vscode.workspace.openTextDocument(uri);
    const editor = await vscode.window.showTextDocument(document, { viewColumn: vscode.ViewColumn.One, preview: false });
    if (document.isDirty) throw new Error('Save the session before adding a question.');
    const newline = document.eol === vscode.EndOfLine.CRLF ? '\r\n' : '\n';
    const insertion = planExchangePromptInsertion(document.getText(), question, newline);
    if (!insertion) throw new Error('Choose an agent-doc session with an exchange section.');
    const position = document.positionAt(insertion.offset);
    if (!await editor.edit(edit => edit.insert(position, insertion.text))) {
        throw new Error('The session changed before the question was added. Try again.');
    }
    if (!await document.save()) throw new Error('The question is in the editor. Save the session, then run Agent Doc.');
    editor.selection = new vscode.Selection(position, position);
    editor.revealRange(new vscode.Range(position, position));
}

async function revealSession(
    document: vscode.TextDocument,
    offset?: number,
): Promise<void> {
    const position = offset === undefined ? undefined : document.positionAt(offset);
    await vscode.window.showTextDocument(document, {
        viewColumn: vscode.ViewColumn.One,
        preview: false,
        selection: position && new vscode.Range(position, position),
    });
}

async function pickSession(root: string, actions: RepoContextActions): Promise<vscode.Uri | undefined> {
    const selected = await vscode.window.showOpenDialog({
        defaultUri: vscode.Uri.file(root),
        filters: { Markdown: ['md', 'mdx', 'markdown'] },
        openLabel: 'Choose Agent Doc session',
    });
    if (!selected?.[0]) return undefined;
    const uri = vscode.Uri.file(await checkedFile(root, selected[0].fsPath));
    if (!actions.isSession(uri)) throw new Error('Choose an initialized agent-doc session.');
    return uri;
}

function renderPanel(panel: vscode.WebviewPanel, media: vscode.Uri): string {
    const nonce = randomBytes(16).toString('hex');
    const css = panel.webview.asWebviewUri(vscode.Uri.joinPath(media, 'repoContext.css'));
    const script = panel.webview.asWebviewUri(vscode.Uri.joinPath(media, 'repoContext.js'));
    return `<!doctype html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src ${panel.webview.cspSource}; script-src 'nonce-${nonce}'">
    <link rel="stylesheet" href="${css}">
    <title>Document Explorer</title>
</head>
<body>
    <header>
        <div><h1>Document Explorer</h1><p id="repository"></p></div>
        <div class="session"><button id="open-session" type="button" hidden>Open session</button><button id="choose-session" class="secondary" type="button">Choose session</button></div>
    </header>
    <nav aria-label="Explorer views">
        <button id="show-explorer" type="button" aria-pressed="true">Repository</button>
        <button id="show-review" type="button" aria-pressed="false">Diff Review</button>
    </nav>
    <main id="explorer-panel">
        <section aria-label="Repository search">
            <form id="search-form">
                <fieldset><legend>Search scope</legend><label><input type="radio" name="mode" value="code" checked>Code</label><label><input type="radio" name="mode" value="docs">Docs</label></fieldset>
                <label for="query" id="query-label">Code symbol</label>
                <div class="field"><input id="query" type="search" required maxlength="200" placeholder="Function, class, or type"><button>Search</button></div>
            </form>
            <ol id="results" aria-label="Search results"></ol>
        </section>
        <section id="detail" aria-label="Selected source">
            <h2 id="source-name">Selected source</h2>
            <p id="source-location">Select a search result to inspect the source or ask the agent.</p>
            <button id="open-source" class="secondary" type="button" hidden>Open source</button>
            <ul id="related" aria-label="Related sources"></ul>
            <form id="ask-form" hidden>
                <label for="question">Ask about selection</label>
                <textarea id="question" rows="3" maxlength="1500" required></textarea>
                <button id="submit-question">Ask agent</button>
            </form>
        </section>
        <section id="answer" aria-live="polite" hidden>
            <div class="answer-header">
                <div><h2>Agent answer</h2><p id="answer-source"></p></div>
                <button id="open-answer" class="secondary" type="button">Open answer</button>
            </div>
            <pre id="answer-body"></pre>
        </section>
    </main>
    <main id="review-panel" hidden>
        <section aria-label="Changed files">
            <button id="refresh-diff" type="button">Refresh changes</button>
            <ul id="diff-files" aria-label="Changed files"></ul>
        </section>
        <section aria-label="Diff preview">
            <pre id="diff-preview"></pre>
        </section>
    </main>
    <p id="feedback" role="status" aria-live="polite"></p>
    <script nonce="${nonce}" src="${script}"></script>
</body>
</html>`;
}

export async function openRepoContextExplorer(
    extensionUri: vscode.Uri,
    actions: RepoContextActions,
): Promise<void> {
    if (!vscode.workspace.isTrusted) throw new Error('Trust this workspace to search it with tsift.');
    const active = vscode.window.activeTextEditor?.document.uri;
    const activeWorkspace = active && vscode.workspace.getWorkspaceFolder(active);
    const workspace = activeWorkspace
        ?? (vscode.workspace.workspaceFolders?.length === 1 ? vscode.workspace.workspaceFolders[0]
            : await vscode.window.showWorkspaceFolderPick({ placeHolder: 'Choose a repository workspace' }));
    if (!workspace) return;
    const root = await gitRoot(active?.scheme === 'file' && activeWorkspace === workspace
        ? path.dirname(active.fsPath) : workspace.uri.fsPath);
    const media = vscode.Uri.joinPath(extensionUri, 'media');
    const panel = vscode.window.createWebviewPanel(
        'agentDoc.repoContextExplorer', 'Document Explorer', vscode.ViewColumn.Beside,
        { enableScripts: true, retainContextWhenHidden: true, localResourceRoots: [media] },
    );
    let session = active?.scheme === 'file' && actions.isSession(active) ? active : undefined;
    let anchors: RepoContextAnchor[] = [];
    let selection: RepoContextSelection | undefined;
    let selectionLoading = false;
    let resultsLoading = false;
    let latestRequest: RepoContextRequest | undefined;
    let latestAnswer: { body?: string; source: RepoContextAnchor } | undefined;
    let busy = false;
    const realtime = new GeneratedView<ExplorerAction>();
    const review = new GeneratedView<ReviewAction>();
    let changes = '';
    let preview: string | undefined;
    let reviewedPath: string | undefined;
    let reviewGeneration = 0;
    let reviewVisible = false;
    let reviewTimer: ReturnType<typeof setTimeout> | undefined;
    const post = (message: object) => panel.webview.postMessage(message);
    const resultRows = () => explorerRows('results', anchors);
    const relatedRows = () => explorerRows('related', selection?.links ?? []);
    const scope = () => session?.toString() ?? '';
    const publishView = async () => {
        const results = resultRows();
        const links = relatedRows();
        const body = deriveView<ExplorerAction>(root, {
            panel: 'explorer',
            results: results.map(row => ({ id: row.id, text: row.name })),
            related: links.map(row => ({ id: row.id, text: row.name })),
            selection: !!selection, session: !!session, answer: !!latestAnswer?.body,
        });
        await post({
            type: 'view', revision: realtime.publish(scope(), body),
            repo: { results, links, selection: selection?.anchor, selectionLoading, resultsLoading },
        });
    };
    const publishReview = async () => {
        const body = deriveView<ReviewAction>(root, { panel: 'diff_review', session: !!session, changes, preview });
        await post({ type: 'view', revision: review.publish(scope(), body) });
    };
    const diffArgs = ['--literal-pathspecs', 'diff', '--no-ext-diff', '--no-textconv', '--no-renames'];
    const refreshReview = async () => {
        if (!session) return;
        const generation = ++reviewGeneration;
        const requested = reviewedPath;
        await checkedFile(root, session.fsPath);
        const nextChanges = await run('git', [...diffArgs, '--name-only', '-z', 'HEAD', '--'], root);
        const selected = requested && nextChanges.split('\0').includes(requested) ? requested : undefined;
        const patch = selected ? await run('git', [...diffArgs, 'HEAD', '--', selected], root) : undefined;
        if (generation !== reviewGeneration) return;
        changes = nextChanges;
        reviewedPath = selected;
        preview = patch !== undefined ? (patch.length > 128_000 ? patch.slice(0, 128_000) + '\n…' : patch)
            : changes ? undefined : 'No tracked changes.';
        await publishReview();
    };
    const watchChanges = vscode.workspace.createFileSystemWatcher(new vscode.RelativePattern(root, '**/*'));
    const scheduleReview = () => {
        if (!reviewVisible || !session) return;
        clearTimeout(reviewTimer);
        reviewTimer = setTimeout(() => {
            if (!reviewVisible) return;
            void refreshReview().catch(error => console.warn('[agent-doc] Diff Review could not refresh changes', error));
        }, 150);
    };
    watchChanges.onDidCreate(scheduleReview);
    watchChanges.onDidChange(scheduleReview);
    watchChanges.onDidDelete(scheduleReview);
    const showSession = async () => {
        await publishView();
        await post({ type: 'session', label: session && path.relative(root, session.fsPath) });
    };
    const showSelection = async (loading = false) => {
        selectionLoading = loading;
        await publishView();
    };
    const showResults = async (loading = false) => {
        resultsLoading = loading;
        await publishView();
    };
    const streamSelectionLinks = async (selected: RepoContextSelection) => {
        if (selected.anchor.kind !== 'heading') return;
        try {
            const file = await checkedFile(root, selected.anchor.file);
            await sourceLinks(root, file, selected.anchor, async links => {
                if (selection !== selected) return;
                selected.links = links;
                await showSelection();
            });
        } catch (error) {
            if (selection === selected) {
                console.warn('[agent-doc] Repo Context Explorer could not load related locations', error);
                await post({ type: 'error', message: 'Some related locations are unavailable.' });
            }
        }
    };
    const sessionSaved = vscode.workspace.onDidSaveTextDocument(document => {
        const request = latestRequest;
        if (!request || document.uri.toString() !== request.session.toString()) return;
        const answer = repoContextAnswer(document.getText(), request.id);
        const body = answer?.body;
        latestAnswer = { source: request.anchor, body: body && (body.length > 8000 ? body.slice(0, 8000) + '\n…' : body) };
        publishView().then(() => {
            if (latestRequest === request) return post({ type: 'answer', ...latestAnswer });
        })
            .catch(error => console.warn('[agent-doc] Repo Context Explorer could not display the response', error));
    });
    panel.onDidDispose(() => {
        reviewGeneration++;
        clearTimeout(reviewTimer);
        watchChanges.dispose();
        sessionSaved.dispose();
    });

    const viewCommand = (action: ExplorerAction, event: ViewEvent): {
        type: ExplorerAction; query?: string; mode?: 'code' | 'docs'; question?: string; id?: string;
    } | undefined => {
        switch (action) {
            case 'search': {
                if (typeof event.payload !== 'string') return;
                let input: unknown;
                try { input = JSON.parse(event.payload); } catch { return; }
                if (!input || typeof input !== 'object') return;
                const { query, mode } = input as { query?: unknown; mode?: unknown };
                if (typeof query !== 'string' || !query.trim() || query.length > 200 || (mode !== 'code' && mode !== 'docs')) return;
                return { type: action, query, mode };
            }
            case 'ask':
                if (!selection || typeof event.payload !== 'string' || !event.payload.trim() || event.payload.length > 1500) return;
                return { type: action, question: event.payload };
            case 'select':
                return resultRows().some(row => row.id === event.node_id) ? { type: action, id: event.node_id } : undefined;
            case 'openLink':
                return relatedRows().some(row => row.id === event.node_id) ? { type: action, id: event.node_id } : undefined;
            case 'openSource':
                return selection ? { type: action } : undefined;
            case 'openSession':
                return session ? { type: action } : undefined;
            case 'openAnswer':
                return latestAnswer?.body && latestRequest?.session.toString() === scope() ? { type: action } : undefined;
            default:
                return { type: action };
        }
    };
    const reportError = async (error: unknown) => {
        await post({ type: 'error', message: error instanceof Error ? error.message : String(error) });
    };
    panel.webview.onDidReceiveMessage(async (received: { type?: unknown; frame?: unknown; panel?: unknown } | null) => {
        if (!received || typeof received.type !== 'string') return;
        if (received.type === 'ready') {
            try {
                await post({ type: 'repository', name: path.basename(root) });
                await showSession();
                await publishReview();
                if (latestAnswer) await post({ type: 'answer', ...latestAnswer });
            } catch (error) {
                await reportError(error);
            }
            return;
        }
        if (received.type === 'panel-visibility') {
            reviewVisible = received.panel === 'agent-doc.diff-review';
            if (reviewVisible) scheduleReview();
            return;
        }
        if (received.type !== 'view-event') return;
        const frame = received.frame as Partial<ViewEvent> | null;
        const eventId = typeof frame?.event_id === 'string' ? frame.event_id : undefined;
        if (received.panel === 'agent-doc.diff-review') {
            const outcome = review.route(frame, (action, event) => {
                if (busy || !session) return;
                if (action === 'refreshDiff') return { action };
                const file = event.node_id.slice('diff-file:'.length);
                if (event.node_id.startsWith('diff-file:') && changes.split('\0').includes(file)) {
                    return { action, file };
                }
            });
            if (outcome.status !== 'accepted') {
                await post({ type: 'settled', event_id: eventId, status: outcome.status });
                return;
            }
            busy = true;
            try {
                if (outcome.command.action === 'openDiff') reviewedPath = outcome.command.file;
                await refreshReview();
            } catch (error) {
                await reportError(error);
            } finally {
                busy = false;
                await post({ type: 'settled', event_id: eventId });
            }
            return;
        }
        if (received.panel !== 'agent-doc.repository-explorer') return;
        const outcome = realtime.route(frame, (action, event) => busy ? undefined : viewCommand(action, event));
        if (outcome.status !== 'accepted') {
            await post({ type: 'settled', event_id: eventId, status: outcome.status });
            return;
        }
        const message = outcome.command;
        busy = true;
        let selectedToStream: RepoContextSelection | undefined;
        try {
            switch (message.type) {
                case 'search': {
                    if ((message.mode !== 'code' && message.mode !== 'docs') || typeof message.query !== 'string') return;
                    const query = message.query.trim();
                    if (!query || query.length > 200) return;
                    await showResults(true);
                    anchors = await search(root, message.mode, query);
                    if (selection && !resultRows().some(row => row.id === selection?.anchor.id)) selection = undefined;
                    await showResults();
                    break;
                }
                case 'select': {
                    const anchor = resultRows().find(row => row.id === message.id);
                    if (!anchor) return;
                    selection = undefined;
                    await showSelection(true);
                    selection = await selectAnchor(root, anchor);
                    await showSelection();
                    selectedToStream = selection;
                    break;
                }
                case 'openSource':
                    if (selection) await openSource(root, selection.anchor);
                    break;
                case 'openLink': {
                    const link = relatedRows().find(row => row.id === message.id);
                    if (link) await openSource(root, link);
                    break;
                }
                case 'chooseSession':
                    const chosen = await pickSession(root, actions);
                    if (chosen && chosen.toString() !== scope()) {
                        session = chosen;
                        reviewGeneration++;
                        latestRequest = undefined;
                        latestAnswer = undefined;
                        changes = '';
                        preview = undefined;
                        reviewedPath = undefined;
                        await publishReview();
                        await post({ type: 'answer' });
                        scheduleReview();
                    }
                    await showSession();
                    break;
                case 'openSession': {
                    if (!session) return;
                    const document = await vscode.workspace.openTextDocument(session);
                    const offset = latestRequest?.session.toString() === session.toString()
                        ? exchangeQuestionOffset(document.getText(), latestRequest.prompt) : undefined;
                    await revealSession(document, offset);
                    break;
                }
                case 'openAnswer': {
                    if (!latestRequest) return;
                    const document = await vscode.workspace.openTextDocument(latestRequest.session);
                    const answer = repoContextAnswer(document.getText(), latestRequest.id);
                    if (!answer) throw new Error('The matching response is no longer in the session exchange.');
                    await revealSession(document, answer.offset);
                    break;
                }
                case 'ask': {
                    if (!selection || typeof message.question !== 'string') return;
                    const question = message.question.trim();
                    if (!question || question.length > 1500) return;
                    if (!session) {
                        session = await pickSession(root, actions);
                        if (!session) return;
                        await showSession();
                        await publishReview();
                    }
                    await checkedFile(root, session.fsPath);
                    if (!actions.isSession(session)) throw new Error('The selected file is no longer an agent-doc session.');
                    const file = await checkedFile(root, selection.anchor.file);
                    if ((await fingerprint(file)).hash !== selection.revision) {
                        throw new Error('The selected source changed. Search again before asking.');
                    }
                    const id = randomBytes(16).toString('hex');
                    const prompt = formatRepoContextQuestion(selection.anchor, selection.revision, question, id);
                    await appendQuestion(session, prompt);
                    latestRequest = { id, prompt, session, anchor: selection.anchor };
                    latestAnswer = undefined;
                    await publishView();
                    await post({ type: 'asked', file: path.relative(root, session.fsPath), event_id: eventId });
                    await actions.runSession(session);
                    break;
                }
            }
        } catch (error) {
            if (selectionLoading || resultsLoading) {
                selectionLoading = false;
                resultsLoading = false;
                await publishView();
            }
            await reportError(error);
        } finally {
            busy = false;
            await post({ type: 'settled', event_id: eventId });
            if (selectedToStream) void streamSelectionLinks(selectedToStream)
                .catch(error => console.warn('[agent-doc] Repo Context Explorer could not publish related locations', error));
        }
    });
    panel.webview.html = renderPanel(panel, media);
}
