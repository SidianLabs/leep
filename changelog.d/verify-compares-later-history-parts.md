### `verify --full` compares the later parts of history packs too
- **Fixed.** `verify --full` compared the first part of a changeset's history
  pack (`history-tree-v4`) with its recomputation, but not the later ones
  (`history-node-v4`), which it only checked for their checksum and form. A
  later part whose checksum held and whose content was wrong could go
  unreported, or was reported at each changeset that met it. It is now
  reported once, as `derived_mismatch` at the changeset whose pack it is;
  `repair rederive --kind history-tree-v4` writes it again. A part that is
  missing or whose checksum fails is reported as before. A pack whose
  `history-tree-v4` row is not stored is still not compared.
