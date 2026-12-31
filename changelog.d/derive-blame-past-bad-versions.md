### Blame goes on past an older version that is not UTF-8
- **Fixed.** A file whose history holds a version that is not UTF-8 (binary,
  Latin-1) on its first-parent line no longer fails to blame with 400 "not
  valid UTF-8": as with a rename source or merge side that is not UTF-8,
  that version is not followed, and the version made from it is credited as
  if it had no such parent (a merge's lines that a good side keeps go to
  that side). `log -L` already ends the same lines there. A top version that
  is not UTF-8 still answers 400, and a version past the blame limits or a
  walk limit below one that is not UTF-8 no longer makes the blame
  incomplete by itself; walks below it still count towards the walk limit,
  so they can leave others unfollowed.
- **Changed.** Credits change in two cases besides blames that used to
  fail: a merge whose side's last version is good but an older one on that
  side is not UTF-8 now credits that side's lines to the side's good
  version, not to the merge; and a file renamed from one whose last version
  is good but an older one is not UTF-8 now credits them to that version,
  not to the rename. A server that ran a build of `main` from 29 December
  2026 until this change has cached such blames in `blame-v3`: run
  `leep-server repair drop --kind blame-v3` once, after no older server
  runs.
