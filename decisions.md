# Decisions

This file is the authoritative current decision registry.

<!-- agent:decision id="DEC-steering-handoff-reference-delivery" -->
## DEC-steering-handoff-reference-delivery
- State: accepted
- Updated: 2026-12-26T04:42:50Z
- Evidence: (none)
- Supersedes: (none)
### Decision
Deliver stored compact steering references once, preserve ordering within each reference, and require a current-document recheck when the reference crosses a cycle supersession.
### Rationale
Both pilot candidates preserved reference-local order, refused duplicate retrieval, and gave current-document recheck guidance for a superseded reference. The delayed replay falsified global delivery order. The published pilot records the acceptance and the issue owner confirmed the observed guarantees in https://github.com/btakita/agent-doc/issues/619#issuecomment-8084399618.
<!-- /agent:decision -->
