### Directory filter expiry reads fewer wide directories at once
- **Fixed.** Expiry of dead directory filters (ADR 0109), in a derived
  segment pass or a retention pass, read 1,024 tree nodes at once however
  large. It now reads at most 64, fewer after wide ones. The list it keeps
  of which dead directory holds which is unchanged.
- **Docs.** OPERATIONS, "Memory per process", has a row for it.
