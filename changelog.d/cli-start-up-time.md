### Every `leep` command starts a little faster
- **Fixed.** Each command prepares the help text of all commands before it
  runs, and the time that took grew with the square of their number.
