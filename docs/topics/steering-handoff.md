---
schema: 1
topic: steering-handoff
records:
  authored-order-v1:
    kind: revision
    requirement: reference-delivery
    rationale: Test the initial proposal that authors see one ordered stream across a handoff.
    behavior: Surface all six steering messages once in authored order across ownership handoff.
    check: Deliver the outgoing reference before handoff and compare the observed sequence to message IDs 1 through 6.
  reference-delivery-v2:
    kind: revision
    requirement: reference-delivery
    rationale: Both candidates preserved reference-local ordering and refused replay. A delayed outgoing reference broke cross-reference delivery order.
    behavior: Deliver each reference once, preserve message order within it, and require a current-document recheck when its cycle has been superseded.
    check: Deliver the incoming references first, then the delayed outgoing references, and retry every consumed token.
  global-application-order-v1:
    kind: revision
    requirement: global-application-order
    rationale: The observed retrieval order cannot determine the order in which owners apply updates.
    behavior: Apply steering across ownership handoff in authoring order.
    check: Observe work application under delayed delivery to both owners and compare that order to authoring order.
  round-one:
    kind: iteration
    question: Do both candidates preserve authored order when the outgoing reference is read before handoff?
    baseline: d2aea13365c0b0fa8beeb7637fe295684360dd85
    check: Stage six messages with the same owner switch for both candidates and consume every reference before switching owners.
  round-two:
    kind: iteration
    question: What is guaranteed when outgoing reference consumption is delayed past the owner switch?
    baseline: d2aea13365c0b0fa8beeb7637fe295684360dd85
    check: Consume later messages before finishing the delayed outgoing references, then retry consumed tokens.
  immediate:
    kind: candidate
    policy: Consume a compact reference immediately when each message stages, except for the reference held back by the replay schedule.
  buffered:
    kind: candidate
    policy: Coalesce staged messages into one compact reference per cycle and consume at the scheduled boundary.
  round-one-immediate:
    kind: observation
    result: "Delivered 1, 2, 3, 4, 5, 6 in authored order."
  round-one-buffered:
    kind: observation
    result: "Delivered 1, 2, 3, 4, 5, 6 in authored order."
  round-two-immediate:
    kind: observation
    result: "Delivered 1, 2, 4, 5, 6, 3. The outgoing reference delivered once and instructed the recipient to recheck the current document. All duplicate retrievals were refused."
  round-two-buffered:
    kind: observation
    result: "Delivered 4, 5, 6, 1, 2, 3. The outgoing reference preserved 1, 2, 3, delivered once and instructed the recipient to recheck the current document. All duplicate retrievals were refused."
  reference-delivery-decision:
    kind: decision
    decision: DEC-steering-handoff-reference-delivery
  handoff-replay:
    kind: regression
    path: agent-doc-session-check-io/src/midturn_steering.rs
    test: compact_steering_handoff_pilot_replays_both_delivery_policies
  compact-reference-handoff:
    kind: contract
    path: docs/reference/active-turn-lifecycle-and-replay.md
    contract: steering.compact-reference-handoff
links:
  - {from: reference-delivery-v2, relation: revises, to: authored-order-v1}
  - {from: round-one, relation: evaluates, to: authored-order-v1}
  - {from: round-two, relation: evaluates, to: authored-order-v1}
  - {from: round-two, relation: evaluates, to: reference-delivery-v2}
  - {from: round-one-immediate, relation: observed_in, to: round-one}
  - {from: round-one-buffered, relation: observed_in, to: round-one}
  - {from: round-two-immediate, relation: observed_in, to: round-two}
  - {from: round-two-buffered, relation: observed_in, to: round-two}
  - {from: round-one-immediate, relation: produced_by, to: immediate}
  - {from: round-one-buffered, relation: produced_by, to: buffered}
  - {from: round-two-immediate, relation: produced_by, to: immediate}
  - {from: round-two-buffered, relation: produced_by, to: buffered}
  - {from: round-one-immediate, relation: supports, to: authored-order-v1}
  - {from: round-one-buffered, relation: supports, to: authored-order-v1}
  - {from: round-two-immediate, relation: contradicts, to: authored-order-v1}
  - {from: round-two-buffered, relation: contradicts, to: authored-order-v1}
  - {from: round-two-immediate, relation: supports, to: reference-delivery-v2}
  - {from: round-two-buffered, relation: supports, to: reference-delivery-v2}
  - {from: round-two-immediate, relation: crosses, to: compact-reference-handoff}
  - {from: round-two-buffered, relation: crosses, to: compact-reference-handoff}
  - {from: reference-delivery-decision, relation: accepts, to: reference-delivery-v2}
  - {from: reference-delivery-v2, relation: tested_by, to: handoff-replay}
  - {from: reference-delivery-v2, relation: realized_by, to: compact-reference-handoff}
patterns:
  result-crosses-ownership:
    description: A delayed observation crosses an ownership change and supports a revision realized by that same boundary.
    roles:
      result: observation
      requirement: revision
      boundary: contract
    requires:
      - {from: result, relation: crosses, to: boundary}
      - {from: result, relation: supports, to: requirement}
      - {from: requirement, relation: realized_by, to: boundary}
---
# Steering ownership handoff

The [published pilot](../reference/active-turn-lifecycle-and-replay.md#steering-ownership-handoff-pilot)
compared immediate and buffered references against two delivery schedules.
Round 2 falsified global **delivery** order. Global **application** order
remains a separate open requirement because the replay observed retrieval
and delivery only.

The accepted behavior is recorded in
[DEC-steering-handoff-reference-delivery](../../decisions.md).
Pattern matches are offered for review with their supporting links.
