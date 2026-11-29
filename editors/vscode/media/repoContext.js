(() => {
    const vscode = acquireVsCodeApi();
    const get = id => document.getElementById(id);
    const query = get('query');
    const results = get('results');
    const related = get('related');
    const detail = get('detail');
    const question = get('question');
    const feedback = get('feedback');
    const askForm = get('ask-form');
    const askButton = get('submit-question');
    const resultRows = new Map();
    const relatedRows = new Map();
    const diffRows = new Map();
    const composing = new Set();
    let resultItems = [];
    let relatedItems = [];
    let selectedId;
    let selectedSource;
    const REPOSITORY = 'agent-doc.repository-explorer';
    const DIFF_REVIEW = 'agent-doc.diff-review';
    const views = new Map();
    const saved = vscode.getState();
    let pending = false;
    let pendingEvent = saved?.pendingEvent;
    let submittedDraft = saved?.submittedDraft;
    let activePanel = REPOSITORY;
    let resultsLoading = false;
    question.value = saved?.draft ?? '';

    function setPending(value) {
        pending = value;
        if (value) document.body.setAttribute('aria-busy', 'true');
        else document.body.removeAttribute('aria-busy');
    }

    function persist() {
        vscode.setState({ pendingEvent, submittedDraft, draft: question.value });
    }

    function send(nodeId, event = 'activate', payload = null, panel = REPOSITORY) {
        const view = views.get(panel);
        const node = view?.definition.nodes[nodeId];
        if (pending || !node || node.disabled || node.hidden || !view.actions[nodeId]?.[event]) return;
        setPending(true);
        showFeedback('');
        const frame = {
            version: 1,
            view_instance: view.view_instance,
            displayed_revision: view.revision,
            node_id: nodeId,
            event_id: crypto.getRandomValues(new Uint32Array(4)).join('-'),
            event,
            payload,
        };
        pendingEvent = { type: 'view-event', panel, frame };
        persist();
        vscode.postMessage(pendingEvent);
    }

    function applyView(revision, repo) {
        if (revision?.version !== 1 || !revision.definition?.nodes || !revision.actions) return;
        const id = revision.definition.id;
        const previous = views.get(id);
        if (previous && (revision.revision < previous.revision ||
            revision.revision === previous.revision && revision.view_instance !== previous.view_instance)) return;
        views.set(id, revision);
        if (id === REPOSITORY) {
            if (repo) {
                const old = resultItems;
                resultItems = repo.results;
                renderSelection(repo.selection, repo.links, repo.selectionLoading);
                if (repo.resultsLoading || resultsLoading || JSON.stringify(old) !== JSON.stringify(resultItems)) {
                    showFeedback(repo.resultsLoading ? 'Searching…' : resultItems.length ? '' : 'No matching sources.');
                }
                resultsLoading = repo.resultsLoading;
            }
            renderResults();
            const nodes = revision.definition.nodes;
            for (const control of ['submit-question', 'open-source', 'open-session', 'choose-session', 'open-answer']) {
                if (nodes[control]) get(control).disabled = !!nodes[control].disabled;
            }
        } else if (id === DIFF_REVIEW) {
            const nodes = revision.definition.nodes;
            const children = nodes['diff-files'].children;
            get('refresh-diff').textContent = nodes['refresh-diff'].text;
            get('refresh-diff').disabled = !!nodes['refresh-diff'].disabled;
            get('diff-preview').textContent = nodes['diff-preview'].text ?? '';
            renderRows(get('diff-files'), diffRows, children.map(id => ({ id, name: nodes[id].text })), children,
                id => send(id, 'activate', null, DIFF_REVIEW));
        }
        if (previous || !pendingEvent || pendingEvent.panel !== id) return;
        if (pendingEvent.frame.view_instance !== revision.view_instance) {
            pendingEvent = undefined;
            submittedDraft = undefined;
            persist();
            return;
        }
        setPending(true);
        vscode.postMessage(pendingEvent);
    }

    function showFeedback(message, isError = false) {
        feedback.textContent = message;
        feedback.classList.toggle('error', isError);
    }

    function location(item) {
        const range = item.endLine === item.line ? item.line : `${item.line}–${item.endLine}`;
        return `${item.file}:${range}`;
    }

    function rowId(item) {
        return item.id ?? JSON.stringify([item.file, item.line, item.endLine, item.name, item.relation]);
    }

    function sourceRow(open) {
        const li = document.createElement('li');
        const button = document.createElement('button');
        button.className = 'item';
        button.type = 'button';
        const title = document.createElement('span');
        const subtitle = document.createElement('span');
        subtitle.className = 'location';
        button.append(title, subtitle);
        button.addEventListener('click', open);
        li.appendChild(button);
        return { li, button, title, subtitle };
    }

    function renderRows(list, rows, items, ids, open) {
        const itemsById = new Map(items.map(item => [rowId(item), item]));
        const visible = new Set();
        let next = list.firstElementChild;
        for (const id of ids) {
            const item = itemsById.get(id);
            if (!item || visible.has(id)) continue;
            visible.add(id);
            let row = rows.get(id);
            if (!row) {
                row = sourceRow(() => open(id));
                rows.set(id, row);
            }
            const title = item.relation ? `${item.relation} · ${item.name}` : item.name;
            const subtitle = item.file ? location(item) : '';
            if (row.title.textContent !== title) row.title.textContent = title;
            if (row.subtitle.textContent !== subtitle) row.subtitle.textContent = subtitle;
            if (row.li !== next) {
                if (row.li.parentElement === list && typeof list.moveBefore === 'function') {
                    list.moveBefore(row.li, next);
                } else {
                    const focus = document.activeElement === row.button;
                    list.insertBefore(row.li, next);
                    if (focus) row.button.focus({ preventScroll: true });
                }
            }
            next = row.li.nextElementSibling;
        }
        for (const [id, row] of rows) {
            if (visible.has(id)) continue;
            row.li.remove();
            rows.delete(id);
        }
    }

    function highlightSelection() {
        for (const [id, row] of resultRows) {
            row.button.setAttribute('aria-current', String(id === selectedId));
        }
    }

    function select(id) {
        if (pending) return;
        selectedId = id;
        highlightSelection();
        send(id);
    }

    function renderResults() {
        const order = views.get(REPOSITORY)?.definition.nodes.results.children ?? [];
        renderRows(results, resultRows, resultItems, order, select);
        highlightSelection();
    }

    function renderRelated() {
        const order = views.get(REPOSITORY)?.definition.nodes.related.children ?? [];
        renderRows(related, relatedRows, relatedItems, order, id => send(id));
        related.setAttribute('aria-label', `Related sources (${order.length})`);
    }

    function renderSelection(item, links = [], loading = false) {
        const refreshing = item && selectedSource && rowId(item) === rowId(selectedSource) && loading;
        selectedSource = item;
        if (item) selectedId = rowId(item);
        else if (!loading) selectedId = undefined;
        detail.setAttribute('aria-busy', String(loading));
        get('source-name').textContent = item ? item.name : 'Selected source';
        get('source-location').textContent = item ? location(item)
            : loading ? 'Loading source…' : 'Select a search result to inspect the source or ask the agent.';
        get('open-source').hidden = !item;
        askForm.hidden = !item && question.value === '' && document.activeElement !== question;
        askButton.disabled = !item || views.get(REPOSITORY)?.definition.nodes['submit-question']?.disabled !== false;
        if (!refreshing || links.length) relatedItems = links;
        highlightSelection();
        renderRelated();
    }

    for (const input of [query, question]) {
        input.addEventListener('compositionstart', () => composing.add(input));
        input.addEventListener('compositionend', () => composing.delete(input));
    }
    get('search-form').addEventListener('submit', event => {
        event.preventDefault();
        if (composing.has(query) || !query.value.trim()) return;
        const mode = document.querySelector('input[name="mode"]:checked').value;
        const parameters = { mode, query: query.value };
        send('search', 'submit', JSON.stringify(parameters));
    });
    for (const input of document.querySelectorAll('input[name="mode"]')) {
        input.addEventListener('change', () => {
            const docs = input.value === 'docs';
            get('query-label').textContent = docs ? 'Markdown section or path' : 'Code symbol';
            query.placeholder = docs ? 'Heading words or docs/guide.md' : 'Function, class, or type';
        });
    }
    for (const id of ['open-session', 'open-answer', 'choose-session', 'open-source']) {
        get(id).addEventListener('click', () => send(id));
    }
    question.addEventListener('input', persist);
    function showPanel(panel) {
        activePanel = panel;
        get('explorer-panel').hidden = panel !== REPOSITORY;
        get('review-panel').hidden = panel !== DIFF_REVIEW;
        get('show-explorer').setAttribute('aria-pressed', String(panel === REPOSITORY));
        get('show-review').setAttribute('aria-pressed', String(panel === DIFF_REVIEW));
        vscode.postMessage({ type: 'panel-visibility', panel });
    }
    get('show-explorer').addEventListener('click', () => showPanel(REPOSITORY));
    get('show-review').addEventListener('click', () => showPanel(DIFF_REVIEW));
    get('refresh-diff').addEventListener('click', () => send('refresh-diff', 'activate', null, DIFF_REVIEW));
    askForm.addEventListener('submit', event => {
        event.preventDefault();
        if (pending || !selectedSource || composing.has(question) || !question.value.trim()) return;
        submittedDraft = question.value;
        send('submit-question', 'submit', submittedDraft);
    });

    window.addEventListener('message', event => {
        const message = event.data;
        switch (message.type) {
            case 'view':
                applyView(message.revision, message.repo);
                break;
            case 'repository':
                get('repository').textContent = message.name;
                break;
            case 'session': {
                const showSessionButton = !!message.label;
                const open = get('open-session');
                open.hidden = !showSessionButton;
                open.textContent = showSessionButton ? `Open session · ${message.label}` : '';
                get('choose-session').textContent = showSessionButton ? 'Change session' : 'Choose session';
                if (!showSessionButton && activePanel === DIFF_REVIEW) showFeedback('Choose an Agent Doc session.');
                break;
            }
            case 'asked':
                if (message.event_id !== undefined && pendingEvent?.frame.event_id !== message.event_id) break;
                if (question.value === submittedDraft && !composing.has(question)) question.value = '';
                persist();
                get('answer').hidden = true;
                showFeedback(`Question saved in ${message.file}. Follow the agent’s response in the session.`);
                break;
            case 'answer':
                get('answer').hidden = !message.body;
                if (message.body) {
                    get('answer-source').textContent = location(message.source);
                    get('answer-body').textContent = message.body;
                    showFeedback('');
                }
                break;
            case 'error':
                if (detail.getAttribute('aria-busy') === 'true') renderSelection();
                showFeedback(message.message, true);
                break;
            case 'settled':
                if (pendingEvent?.frame.event_id !== message.event_id) break;
                if (message.status === 'stale') showFeedback('The panel changed. Try the action again.');
                pendingEvent = undefined;
                submittedDraft = undefined;
                persist();
                setPending(false);
                break;
        }
    });

    vscode.postMessage({ type: 'ready' });
})();
