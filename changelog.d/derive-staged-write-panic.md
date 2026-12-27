### A panic while storing an index leaves nothing taken for stored
- **Fixed.** When the write of derived index rows panicked, the server went
  on answering from those rows as if they were stored, for as long as it ran,
  and kept them in memory; an author name among them was not stored later
  either. They are now forgotten, and derived again when asked for. No such
  panic is known.
