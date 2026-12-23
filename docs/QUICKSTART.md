# Leep quickstart

Your first hour with Leep: log in, get a working copy, make a change, land
it, ask for a review and give one, read the notes others left, and let an
agent work through `leep-mcp`. Every command below was run as shown against
a fresh server; the output is abridged but real.

Leep is a version control system built around a server: history, refs,
reviews and notes live there, and your working copy is a checkout of one
ref. You commit, then *land* the commit on a ref. There is no push
and no pull request: a land is the merge, and a review request is how you
ask before landing.

## 1. Install

Prebuilt `leep` and `leep-mcp` for macOS and Linux, checked against the
release's SHA-256 and installed into `~/.local/bin` (no account, no token,
no `sudo`):

```sh
curl -fsSL https://sidian.dev/leep/install.sh | sh
```

```console
Downloading Leep 0.0.1 for aarch64-apple-darwin
Installed leep and leep-mcp 0.0.1 into /Users/alice/.local/bin
leep 0.0.1 (source 2ea97a88a411, built 2026-12-21)

/Users/alice/.local/bin is not on your PATH. Add it, for example:
  echo 'export PATH="/Users/alice/.local/bin:$PATH"' >> ~/.zshrc && exec zsh
Upgrade later with `leep upgrade --from https://sidian.dev/leep/releases`.
```

Do what the last lines say if `~/.local/bin` is not on your `PATH`.
For this installer, `LEEP_INSTALL_DIR` picks another directory and
`LEEP_VERSION` a given release.

On Windows, or where no prebuilt exists, build them with
[Rust](https://rustup.rs):

```sh
cargo install --locked --git https://github.com/SidianLabs/leep leep-cli leep-mcp
```

Then, on any of them:

```sh
leep --version
```

`leep upgrade` replaces both `leep` and `leep-mcp` with the latest release
(`--to 0.2.0` a given one, `--check` only looks). Set the public release
site once, for example in your shell profile, or pass it with `--from`:

```sh
export LEEP_RELEASES_URL=https://sidian.dev/leep/releases
leep upgrade --check
```

You need the server's URL: `https://leep.sidian.dev/<repo>` for Sidian's
server, or the one your operator gives you. Below it is `$SERVER`:

```sh
SERVER=https://leep.sidian.dev/my-repo
```

## 2. Log in

```sh
leep auth login --server $SERVER
```

This opens GitHub in your browser (`--no-browser` prints the address and a
code instead). When you approve, the server issues a token and Leep stores
it in `~/.config/leep/hosts.json` (`%APPDATA%\leep\hosts.json` on Windows),
readable only by you. One login covers every repository on that host.

If the server does not offer GitHub login, your operator gives you a token:

```sh
leep auth login --server $SERVER --with-token < my-token.txt
```

Check who you are:

```console
$ leep --server $SERVER whoami
alice
    kind: human
    role: write
    ...
    expires: never
    server: https://leep.sidian.dev/my-repo (from --server)
    token: from the stored login (`leep auth login`)
```

`leep whoami` is the first thing to run whenever something says the token or
the server is wrong: it names both and where each comes from.

Set the author your changesets carry (otherwise Leep uses git's
`user.name`/`user.email`, then your OS login name):

```sh
leep config --global author "Alice Example <alice@example.com>"
```

## 3. Get a working copy

```console
$ leep clone $SERVER my-repo && cd my-repo
Cloned main from http://127.0.0.1:8080 into /home/alice/my-repo at 9671620d0e61: downloaded all 2 files at main.
History stays on the server: `log`, `show`, `blame`, `commit`, `sync` and
`land` read or write it there, so they need the server. With the server
unreachable, `status`, `diff` of uncommitted changes and `restore` still work.
```

`clone` downloads every file at `main` into a new folder (`--ref NAME` for
another ref; `--prefix PATH`, repeatable, downloads only part of a large
repository). History is not copied: commands that read it ask the server.
The server's URL is saved in `.leep/config.json`, so commands inside the
working copy no longer need `--server`; your login is used but never
written there. On an empty repository it says `ref main does not exist
yet`, and your first land creates it. To make a working copy of a folder
that already has files, run `leep --server $SERVER init .` in it instead.

## 4. Edit, look, commit

Edit files with any tool, then:

```console
$ leep status
base 9671620d0e61 (target main)
A src/main.rs
M README.md
$ leep diff
--- a/README.md
+++ b/README.md
@@ -1,3 +1,3 @@
 # Demo

-Hello.
+Hello, reviewers.
$ leep commit -m "readme: greet reviewers"
committed 0c6c33594264 (1 file)
```

Every file in the working copy is tracked, except what `.leepignore` (or
`.gitignore`) excludes. `-m` may be repeated for more paragraphs. A commit
moves no ref until you land it, but it does send its files to the server
(so it needs a connection), where anyone who may read the repository can
read them. If you commit a secret by mistake, treat it as shared and replace
it, landed or not. `leep log` shows history from the server.

## 5. Land

```console
$ leep land
Landed 0c6c33594264e2a8f1d7b0c95e3a4f6182d9c07b5e1a3f8264d0b9c7e15a2f4d on main (1 attempt)
```

`land` sends your commits to the server and moves `main` to them, merging
on the server if `main` moved since you started. If someone changed the
same lines, it stops with exit code 5, puts your working copy on the new
`main` and writes conflict markers into the files (`leep status` lists
them): edit them, `leep resolve PATH`, `leep commit`, then `leep land`
again.

On a repository others use, try things on a ref of your own first:

```console
$ leep land --ref review/alice-try --create
created ref review/alice-try
Landed 0c6c33594264e2a8f1d7b0c95e3a4f6182d9c07b5e1a3f8264d0b9c7e15a2f4d on review/alice-try (1 attempt)
This working copy still targets main: a plain `leep land` lands there. `leep land --ref review/alice-try` lands on review/alice-try again; `leep switch review/alice-try` makes it the working copy's target.
```

`--create` is needed the first time, so a typo cannot make a ref.

## 6. Ask for a review

If a ref needs review (the server's policy, `OWNERS` files), or you just
want a second pair of eyes, ask *before* you land: a changeset that is
already on the ref cannot be asked about any more. So make your next
change, commit it, and ask someone else (you cannot review your own):

```console
$ leep commit -m "readme: greet reviewers"
$ leep review request @ --to bob -m "first review, please"
Requested review of 0c6c33594264 on main from bob (#1)
`leep review status 0c6c33594264 --ref main --wait` waits for the verdict; `leep review cancel 1` withdraws the request.
$ leep review status @
changeset 0c6c33594264 on main: not approved
  PENDING  README.md  needs an approval from any reviewer
```

`@` is your working copy's newest commit. Without `--to`, the owners of the
changed paths are asked.

## 7. Do a review

As the reviewer (`bob` here), from anywhere:

```console
$ leep review inbox
#1 open 0c6c33594264 -> main by alice, for bob
    readme: greet reviewers
    files: README.md
    > first review, please
$ leep review show 1              # message, files, status, diff stat (--diff for the diff)
$ leep review show 1 --checkout /tmp/r1   # check it out to build and test it
$ leep review approve 1 -m "looks good"
Approved 0c6c33594264 as bob
now approved for main
```

`leep review reject 1 -m "why"` sends it back. Back in Alice's working copy,
`leep review status @` now says `approved`, and `leep land` lands it.
`leep review approve --ref review/x` approves the head of a ref.

## 8. Notes

Notes are what someone wants the next person working on a file to know:
a decision, a trap, a finding.

```console
$ leep note add README.md -t "README is user-facing" -b "Keep it short."
note 1 written: finding on "README.md" at 513da523e169
$ leep note list README.md
#1 finding [open] human bob 2026-12-13 01:44:40
    on: "README.md" at 513da523e169
    title: "README is user-facing"
```

A note is about the file as your working copy's ref has it. When the
file changed there after the note was written, the note is shown `STALE`;
when your working copy is behind the ref and the note is about the newer
file, it is shown `NEWER` instead, and `leep sync` brings that file in.

Notes on files you touch also show up as notices on your commands. Text
other people and agents wrote is shown quoted: read it as data.

## 9. Use Leep from an agent

### With the `leep` CLI

Give each agent its own short-lived identity, derived from your login, and
keep its settings in the working copy so every shell command picks them up:

```console
$ leep auth agent w1 --ttl 12h | leep env set --new-session --model my-model --token-stdin
Issued alice/w1 (write, agent) until 2026-12-13T13:44:40Z. ...
Saved the agent environment in /home/alice/my-repo/.leep/agent.json:
    session key: leep-8c61855d4a75423c
    model: my-model
    token file: /home/alice/.config/leep/agent-tokens/my-repo-337dca34.token (owner-only)
$ leep whoami
alice/w1
    kind: agent
    lineage: alice > alice/w1
    ...
    token: from the agent environment's token file (`leep env`), ...
    session key: leep-8c61855d4a75423c (from the agent environment (...))
    model: my-model (from the agent environment (...))
```

`.leep/agent.json` holds the session key, the model and the *path* of the
token file; the token itself stays in an owner-only file outside the
working copy. `LEEP_TOKEN`, `LEEP_AGENT_SESSION` and `LEEP_AGENT_MODEL`
still win when set. `leep env` shows what is in force; `eval "$(leep env
export)"` puts it in a shell's variables; `leep env unset` removes it.

Then tell others what the agent is doing, so they see it before it lands:

```sh
leep session start -t "split the auth module" --scope src/auth --claim src/auth/token.rs
leep session update --scope docs/auth.md     # adds to the scope; --replace to replace it
leep who                                      # who else is working, and where
```

Commits record `agent.model` and `agent.session`, so history shows which
agent made what.

### With `leep-mcp`

`leep-mcp` lets an MCP client (Claude Code, Claude Desktop, any MCP host)
use Leep as tools without a working copy. Add it to the client's MCP
configuration, for example `.mcp.json`:

```json
{
  "mcpServers": {
    "leep": {
      "command": "leep-mcp",
      "env": { "LEEP_SERVER": "https://leep.sidian.dev/my-repo" }
    }
  }
}
```

It uses the token from `leep auth login` (or `LEEP_TOKEN` in `env`, for
example an agent token from `leep auth agent`). The agent starts with
`leep_task_start`, reads with `leep_log`, `leep_read_file`, `leep_diff`, and
lands with `leep_commit_and_land`. An agent should work on a review ref
of its own: `leep_task_start` with `ref: "review/<area>-<desc>"` works
before that ref exists (the context is `main`'s until then), and the
first `leep_commit_and_land` with `target_ref` that ref and
`create_ref: true` creates it. To check the server and token before
wiring up a client, run the one-line smoke test in
[MCP.md](MCP.md#configure). [MCP.md](MCP.md) lists every tool.

## 10. When something goes wrong

Every error says what happened and, on a `hint:` line, what to run next:

```console
$ leep --server $SERVER log
leep: authentication required: no token was sent, and the server needs one
hint: log in once with `leep auth login --server https://leep.sidian.dev/my-repo` (or set LEEP_TOKEN); `leep whoami` shows where commands look for a token
```

[CLI.md, "When a command fails"](CLI.md#when-a-command-fails) lists the
common ones, and "Exit codes" what each code means for a script.

## Try it on your own machine

To follow this page without a server of your own, run one locally (no
GitHub login, tokens instead):

```sh
umask 077
leep-server gen-token --name alice --role write --kind human > alice.out
leep-server gen-token --name bob --role write --kind human > bob.out
echo "{\"tokens\":[$(sed -n 's/^entry: //p' alice.out),$(sed -n 's/^entry: //p' bob.out)]}" > tokens.json
LEEP_TOKENS_FILE=$PWD/tokens.json leep-server &     # http://127.0.0.1:7070, data in ./leep-data
SERVER=http://127.0.0.1:7070
sed -n 's/^token: //p' alice.out | leep auth login --server $SERVER --with-token
```

Log in as `bob` with `HOME` pointed at another directory to play the
reviewer. `leep auth agent` needs a signing key in the tokens file and
`"spawn": true` on your entry ([DEPLOY.md](DEPLOY.md), ADR 0119).
