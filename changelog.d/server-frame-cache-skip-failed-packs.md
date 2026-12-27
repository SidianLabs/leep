### A failed compression is not remembered
- **Fixed.** A blob whose compression failed (no zstd context, a failed
  call) is sent raw and compressed again on a later clone. Before, the
  frame cache kept it as a blob that stays raw, as it does for blobs the
  size and saving rules leave raw, and clones that kept coming kept that
  mark alive (ADR 0148).
