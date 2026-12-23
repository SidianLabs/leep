### `leep clone URL [DIR]` makes a working copy in a new folder
- **Added.** `leep clone URL [DIR]` runs `leep init`'s code into a new or
  empty folder (default: the last part of the URL's path, unless that is
  no plain name, such as `con` or one ending in a dot). It downloads every
  file at the ref, or under each `--prefix`, and says so; history stays on
  the server. `--ref` (or `-b`) picks the ref, else `main`, since a server
  reports no default branch. A server without `main` but with other refs
  is named back with exit 4 rather than guessed. A folder with anything in
  it is refused untouched (exit 1). A new folder is built in a staging
  folder beside it, created by the clone itself, and renamed into place
  when complete, so a failed clone leaves nothing. A clone killed while
  filling an existing empty folder is recognised by the next one. Only a
  finished clone is added to `leep cache status`. A clone inside another
  working copy warns that the parent sees its files. The token is used and
  never written to disk, and a URL with a user name, password, query or
  fragment is refused without being repeated. `git clone` options such as
  `--depth` and `--bare` exit 2 with what to do instead. `--json` prints
  `dir`, `server`, `target_ref`, `base`, `written`, `prefixes` and
  `inside_working_copy`. Without the server, `status`, `diff` of
  uncommitted changes and `restore` work; the rest exit 3.
- **Changed.** `leep clone` no longer answers with a pointer to
  `leep init`. `leep init` with a bad `--prefix` no longer leaves the
  folder it made behind: the prefixes are checked first.
- **Docs.** docs/CLI.md "Cloning a repository", a README quick start, and
  QUICKSTART.md and CLOUD-AGENTS.md now use `leep clone`.
- **Tests.** The CLI tests run `leep clone` against the mock: folder
  naming, refusals, a failed clone, a taken staging name, the cache's
  known working copies, an interrupted clone, a clone inside a working
  copy, the token, the exit codes and the git options. An end-to-end test against `leep-server` lands from a clone
  and checks which commands work once the server is gone. The quickstart
  end-to-end test now clones.
