### Search keyframes stay when a segment holds a row that does not parse
- **Changed.** While a code search segment holds a value that may be a patch
  and that this version cannot parse, no search keyframe is left out of a
  merge, as the value may stand on any. No version has sealed such a value
  so far; a segment of a later one could hold it.
