### Resolving a conflict again tells of the try before
- **Fixed.** `leep_resolve_and_land` with resolutions that change nothing said
  that nothing was landed and forgot the conflict, though an earlier call with
  another resolution might have landed. It now says what became of that one,
  and keeps the conflict until that is known. Its other errors, and those of
  `leep_merge` called again, leave room for an earlier try too.
