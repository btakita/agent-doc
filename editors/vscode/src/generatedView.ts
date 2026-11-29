import { randomUUID } from 'node:crypto';

export interface ViewNode {
    role: string;
    text?: string;
    hidden?: boolean;
    disabled?: boolean;
    children?: string[];
}

export interface ViewBody<Action extends string> {
    definition: { id: string; root: string; nodes: Record<string, ViewNode> };
    bindings: Record<string, number>;
    actions: Record<string, Partial<Record<ViewEventKind, Action>>>;
}

export interface ViewRevision<Action extends string> extends ViewBody<Action> {
    version: 1;
    view_instance: string;
    revision: number;
}

type Scalar = boolean | number | string | null;
type ViewEventKind = 'activate' | 'change' | 'submit';

export interface ViewEvent {
    version: 1;
    view_instance: string;
    displayed_revision: number;
    node_id: string;
    event_id: string;
    event: ViewEventKind;
    payload: Scalar;
}

type EventOutcome<T> = { status: 'accepted'; command: T } |
    { status: 'invalid' | 'wrong-instance' | 'duplicate' | 'conflict' | 'stale' | 'unavailable' | 'denied' };

/** The extension host owns the active revision, capability check and receipt ledger. */
export class GeneratedView<Action extends string> {
    private instance = randomUUID();
    private sequence = 0;
    private scope?: string;
    private serializedBody?: string;
    private current?: ViewRevision<Action>;
    private readonly ledger = new Map<string, string>();

    publish(scope: string, body: ViewBody<Action>): ViewRevision<Action> {
        if (this.scope !== scope) {
            this.instance = randomUUID();
            this.scope = scope;
            this.serializedBody = undefined;
            this.ledger.clear();
        } else if (this.current && body.definition.id !== this.current.definition.id) {
            throw new Error('A generated View instance cannot change its definition ID.');
        }
        const serialized = JSON.stringify(body);
        if (!this.current || serialized !== this.serializedBody) {
            this.serializedBody = serialized;
            this.current = { ...body, version: 1, view_instance: this.instance, revision: ++this.sequence };
        }
        return this.current;
    }

    route<T>(input: unknown, authorize: (action: Action, event: ViewEvent) => T | undefined): EventOutcome<T> {
        const event = viewEvent(input);
        if (!event) return { status: 'invalid' };
        const current = this.current;
        if (!current || event.view_instance !== current.view_instance) return { status: 'wrong-instance' };
        const signature = JSON.stringify([event.displayed_revision, event.node_id, event.event, event.payload]);
        const recorded = this.ledger.get(event.event_id);
        if (recorded !== undefined) return { status: recorded === signature ? 'duplicate' : 'conflict' };
        if (event.displayed_revision !== current.revision) return { status: 'stale' };
        const node = current.definition.nodes[event.node_id];
        const action = current.actions[event.node_id]?.[event.event];
        if (!action || !node || node.hidden || node.disabled) return { status: 'unavailable' };
        const command = authorize(action, event);
        if (command === undefined) return { status: 'denied' };
        this.ledger.set(event.event_id, signature);
        return { status: 'accepted', command };
    }
}

function viewEvent(input: unknown): ViewEvent | undefined {
    if (!input || typeof input !== 'object') return;
    const event = input as ViewEvent;
    if (event.version !== 1 || typeof event.view_instance !== 'string' ||
        typeof event.node_id !== 'string' || typeof event.event_id !== 'string' ||
        !event.event_id || event.event_id.length > 100 ||
        !Number.isSafeInteger(event.displayed_revision) || event.displayed_revision < 1) return;
    const payload = event.payload === undefined ? null : event.payload;
    if (event.event === 'activate' ? payload !== null
        : event.event !== 'change' && event.event !== 'submit') return;
    if (payload !== null && typeof payload !== 'boolean' &&
        typeof payload !== 'string' && !Number.isSafeInteger(payload)) return;
    return { ...event, payload };
}
