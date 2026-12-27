### An index derivation waits for the end of one that was cut short
- **Fixed.** A derivation that started right after another of the same index
  was cancelled could rely on what the cancelled one was still giving up:
  an author name could stay missing, which makes `log` filtered by author
  slower, and freshly derived history nodes could be dropped from memory
  before they were stored. It now starts when every task of the
  other that derives is gone.
