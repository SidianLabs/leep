### The mirror's map keeps its entries after a full disk
- **Fixed.** When a write to the git mirror's map failed part-way, for example
  on a full disk, the mirror ran on and joined the next entry to the half
  line, and that entry was lost at the next start. The half line is now cut
  off first.
