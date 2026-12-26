# Decision revision archive

Append-only provenance for `decisions.md`.

<!-- agent:decision-revision id="DEC-steering-handoff-reference-delivery" updated="2026-12-26T04:42:50Z" -->
## Revision DEC-steering-handoff-reference-delivery — 2026-12-26T04:42:50Z
- Operation: created
- State: (none) -> accepted
- Supersedes: (none) -> (none)
- Evidence added: (none)
- Evidence removed: (none)
### Decision at revision
Deliver stored compact steering references once, preserve ordering within each reference, and require a current-document recheck when the reference crosses a cycle supersession.
### Rationale at revision
Both pilot candidates preserved reference-local order, refused duplicate retrieval, and gave current-document recheck guidance for a superseded reference. The delayed replay falsified global delivery order. The published pilot records the acceptance and the issue owner confirmed the observed guarantees in https://github.com/btakita/agent-doc/issues/619#issuecomment-8084399618.
<!-- /agent:decision-revision -->
