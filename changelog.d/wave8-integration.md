### Delegated identities and the review lineage rule work together
- **Fixed.** The review service applies both the lineage-sibling rule
  (ADR 0113) and delegated reviewers (ADR 0112), and both new error codes,
  `review_lineage` and `out_of_scope`, are listed.
- **Tests.** The lineage tests spawn real delegated identities instead of
  tokens-file names containing `/`, which ADR 0112 refuses.
