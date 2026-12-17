### A land can insist on the head it was checked against
- **Added.** `POST /v1/land` takes an optional `expected_head`. If the ref is
  at any other changeset when the land is applied, the answer is 409
  `head_moved` and nothing lands; without the field the land is rebased as
  before. Servers that honour it list `land-expected-head` in their features;
  older ones ignore the field, so check first (ADR 0125).
