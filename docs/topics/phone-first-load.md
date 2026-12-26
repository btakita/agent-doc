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
  round-one:
    kind: iteration
    question: How small can the first load get while the phone still rebuilds an identical replica?
    baseline: af85b02b41bab415bdfa778aec97013854db7e52
    check: Run the shared check on both candidates with the same inputs, a single-author session and one with four peers and tombstones.
links:
  - {from: round-one, relation: evaluates, to: smaller-first-load-v1}
---
# Phone first load
