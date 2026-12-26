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
  usable-first-load-v3:
    kind: revision
    requirement: phone-first-load
    rationale: Both round-two attempts found, independently, that visible text is not yet editable text. On the original Dart replica the first keystroke cost about 300 ms after a load that was already on screen, so a decoder could win the round-two ranking by deferring its work.
    behavior: A phone reaches text that has accepted its first keystroke in the least total time, counting controller encode, transfer at 10 Mbit/s, Dart decode and that keystroke. The replica is identical, including keystroke-level history, text whose origin is still in flight and a leading byte order mark. A load that is cut short, damaged or of an unknown version is refused.
    check: Run scripts/first-load-check.py from acca6b643e51969eda41faf3b4cbaa2e409a44dd and the first_load_refuses_damage test. Rank candidates by load_ms_10mbit, which now includes first_key_ms, on the four input cases.
  fresh-replica-id-v1:
    kind: revision
    requirement: phone-replica-id
    rationale: A round-one attempt showed that no encoding can protect a phone that loads twice under one replica id. Edits from before and after the reload share an id, and the two sides never converge.
    behavior: Every first load is owned by a replica id that has never been used on that document.
    check: Load, edit, load the older state again, edit again, and exchange everything. With a reused id the sides differ, and with a new id they converge.
  in-flight-catch-up-v1:
    kind: revision
    requirement: phone-catch-up
    rationale: A round-two attempt showed that a replica loaded while an earlier update is still in flight reports a version vector that already covers it. The author then offers zero operations and the phone never shows that text. No first-load encoding can repair this.
    behavior: After a first load, the phone receives every operation the loaded state was still missing.
    check: Deliver an author's second update before the first, load a phone from that state, then catch up by version vector and compare the text with the author's.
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
  column-store:
    kind: candidate
    policy: Send runs and explicit origins as separately compressed zstd columns, with the text in document order. Decode with a plain-Dart zstd decoder into a TextCrdt that keeps one array entry per character.
  run-store:
    kind: candidate
    policy: Send runs of inserts and deletes and leave origins out, because document order and ids determine them. Compress the text with zstd and add a checksum. Decode with a plain-Dart zstd decoder into a TextCrdt that stores runs.
  round-one-lean-model:
    kind: observation
    result: "Passed. The input session took 56,675 bytes and 694 ms to decode, and its four-peer history 78,410 bytes and 1,126 ms. Under the revised check the load times at 10 Mbit/s are 941 and 1,481 ms."
  round-one-rich-model:
    kind: observation
    result: "Passed. The input session took 56,069 bytes and 869 ms to decode, and its four-peer history 78,787 bytes and 1,463 ms. Under the revised check the load times at 10 Mbit/s are 1,624 and 2,614 ms."
  round-two-column-store:
    kind: observation
    result: "Passed. The input session took 76,087 bytes, 73 ms at 10 Mbit/s and 4.5 ms to decode, and its four-peer history 107,650 bytes, 111 ms and 9.6 ms. The first keystroke took 4.8 and 7.8 ms, which makes the loads 82 and 128 ms. Damaged bytes are not detected."
  round-two-run-store:
    kind: observation
    result: "Passed. The input session took 76,509 bytes, 71 ms at 10 Mbit/s and 2.3 ms to decode, and its four-peer history 110,680 bytes, 114 ms and 9.1 ms. The first keystroke took 0.2 and 0.4 ms, which makes the loads 73 and 118 ms. Every flipped or missing byte is refused."
  round-two-lean-model:
    kind: observation
    result: "The input session took 941 ms at 10 Mbit/s and its four-peer history 1,481 ms. The final check, which starts the generated text with a byte order mark, crashes this decoder."
  round-two-rich-model:
    kind: observation
    result: "The input session took 1,624 ms at 10 Mbit/s and its four-peer history 2,614 ms. The first keystroke took a further 411 and 606 ms, measured while other builds were running."
  damage-refusal:
    kind: regression
    path: agent-doc-merge/src/first_load.rs
    test: first_load_refuses_damage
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
  - {from: usable-first-load-v3, relation: revises, to: faster-first-load-v2}
  - {from: round-two-column-store, relation: observed_in, to: round-two}
  - {from: round-two-run-store, relation: observed_in, to: round-two}
  - {from: round-two-lean-model, relation: observed_in, to: round-two}
  - {from: round-two-rich-model, relation: observed_in, to: round-two}
  - {from: round-two-column-store, relation: produced_by, to: column-store}
  - {from: round-two-run-store, relation: produced_by, to: run-store}
  - {from: round-two-lean-model, relation: produced_by, to: lean-model}
  - {from: round-two-rich-model, relation: produced_by, to: rich-model}
  - {from: round-two-column-store, relation: supports, to: faster-first-load-v2}
  - {from: round-two-run-store, relation: supports, to: faster-first-load-v2}
  - {from: round-two-lean-model, relation: contradicts, to: faster-first-load-v2}
  - {from: round-two-rich-model, relation: contradicts, to: faster-first-load-v2}
  - {from: round-two-run-store, relation: supports, to: usable-first-load-v3}
  - {from: round-two-column-store, relation: contradicts, to: usable-first-load-v3}
  - {from: round-one-lean-model, relation: supports, to: fresh-replica-id-v1}
  - {from: round-two-run-store, relation: supports, to: in-flight-catch-up-v1}
  - {from: usable-first-load-v3, relation: tested_by, to: damage-refusal}
---
# Phone first load

No revision here is accepted. `usable-first-load-v3` is proposed, with
`run-store` as the recommended candidate. `phone-replica-id` and
`phone-catch-up` are separate proposed requirements that no encoding can meet.
Nothing sends this encoding yet.

The four observations of round two re-ran every candidate on the same inputs.
Input numbers come from a private 335,679-element session on one desktop, and
other work on that machine moved timings by several milliseconds. No phone was
measured. Reproduce the synthetic cases with:

```sh
scripts/first-load-check.py --lazily-dart <checkout of the pinned lazily-dart commit>
```
