### The working copy's records are synced before they replace the old ones
- **Fixed.** `.leep/state.json`, `config.json` and the other records the
  CLI writes through a temp file and a rename were renamed without their
  bytes synced. A crash or power loss soon after a command could then
  leave the new name on an empty or partly written file, and the working
  copy unreadable until repaired. Their bytes are now synced before the
  rename. The folder is not synced, so such a crash may still bring back
  the previous version, which is whole. Files that only save work (the
  record of notices shown, the cached rules, the last session warned
  about) are not synced, and a config saved again unchanged is not
  written again.
