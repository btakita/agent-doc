---
schema: 1
topic: phone-first-load
records:
  smaller-first-load-v1:
    kind: revision
    requirement: phone-first-load
    rationale: The naive JSON op list is 32,008,473 bytes for a 335,679-element session, and the state the controller already encodes for editors is about 1.83 million bytes.
    behavior: A phone's first load takes fewer bytes than the controller's current encoded state, and rebuilds the same replica in Dart no slower than reading the JSON op list.
    check: Run scripts/first-load-check.py. Compare bytes sent, text, every element's id, origin and tombstone, convergence of concurrent phone and desktop edits both ways, and median Dart decode time.
  faster-first-load-v2:
    kind: revision
    requirement: phone-first-load
    rationale: Both round-one candidates beat the byte target more than 30 times over and landed within 5 percent of each other, by pairing run-length identity with a custom text compressor. At 10 Mbit/s, transfer is then only 45 of 941 and 45 of 1,624 ms, so fewer bytes no longer means a sooner load. Both attempts also found histories and damaged input that the first check never tried.
    behavior: A phone reaches visible, editable text in the least total time, counting controller encode, transfer at 10 Mbit/s and Dart decode. The replica is identical, including keystroke-level history and text whose origin is still in flight. A load that is cut short or has an unknown version is refused.
    check: Run scripts/first-load-check.py from eb1ef01aca85f31cf8353925ffd1dcdae5ad1cee. Rank candidates by load_ms_10mbit on the four input cases, with load_ms_1mbit as the slow-link comparison, and require every case to pass. A candidate must beat the fastest round-one load.
  fresh-replica-id-v1:
    kind: revision
    requirement: phone-replica-id
    rationale: A round-one attempt showed that no encoding can protect a phone that loads twice under one replica id. Edits from before and after the reload share an id, and the two sides never converge.
    behavior: Every first load is owned by a replica id that has never been used on that document.
    check: Load, edit, load the older state again, edit again, and exchange everything. With a reused id the sides differ, and with a new id they converge.
  round-one:
    kind: iteration
    question: How small can the first load get while the phone still rebuilds an identical replica?
    baseline: af85b02b41bab415bdfa778aec97013854db7e52
    check: Run the shared check on both candidates with the same inputs, a single-author session and one with four peers and tombstones.
  round-two:
    kind: iteration
    question: What gets the phone to editable text soonest once size is no longer the bottleneck?
    baseline: af85b02b41bab415bdfa778aec97013854db7e52
    check: Run the revised shared check on both new candidates and on both round-one candidates with the same inputs.
  lean-model:
    kind: candidate
    policy: Store each author's history as runs of inserts and deletes, and code the text with a small context-mixing model. Rebuild with the existing applyDelta.
  rich-model:
    kind: candidate
    policy: Store insert runs and derive deletes from counter gaps in document order, and code the text with a larger context-mixing model. Rebuild through a new document-order constructor in lazily-dart.
  round-one-lean-model:
    kind: observation
    result: "Passed. The input session took 56,675 bytes and 694 ms to decode, and its four-peer history 78,410 bytes and 1,126 ms. Under the revised check the load times at 10 Mbit/s are 941 and 1,481 ms."
  round-one-rich-model:
    kind: observation
    result: "Passed. The input session took 56,069 bytes and 869 ms to decode, and its four-peer history 78,787 bytes and 1,463 ms. Under the revised check the load times at 10 Mbit/s are 1,624 and 2,614 ms."
links:
  - {from: faster-first-load-v2, relation: revises, to: smaller-first-load-v1}
  - {from: round-one, relation: evaluates, to: smaller-first-load-v1}
  - {from: round-two, relation: evaluates, to: faster-first-load-v2}
  - {from: round-one-lean-model, relation: observed_in, to: round-one}
  - {from: round-one-rich-model, relation: observed_in, to: round-one}
  - {from: round-one-lean-model, relation: produced_by, to: lean-model}
  - {from: round-one-rich-model, relation: produced_by, to: rich-model}
  - {from: round-one-lean-model, relation: supports, to: smaller-first-load-v1}
  - {from: round-one-rich-model, relation: supports, to: smaller-first-load-v1}
---
# Phone first load
