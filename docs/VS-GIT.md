# Leep and git, measured

The long version of the comparison on https://sidian.dev/leep-vs-git: every
table, the method, and what the runs do not show. Sidian Labs ran all of it,
not a third party. The agents are small test programs, not AI models. Each
section names its run, because Leep has changed since the older ones.

| Run | Leep | git | Machines |
|---|---|---|---|
| 28 December 2026, five tests | 4253cbf8 | 2.98.0 | E2B, 8 vCPU Intel Xeon at 2.60 GHz (4 cores), 8 GB, Debian 12, PostgreSQL 15.20; one test a machine, the conflict test on two |
| 28 December 2026, 20,000 agents | 69ab720a | 2.98.0 | Two of the same machines |
| 21 December 2026 | 0.0.1 | 2.39.5 | 26 E2B sandboxes, for a race over public HTTPS |
| 17 December 2026 | 89fb9ad | 2.39.5 | E2B sandboxes, 8 vCPU; server on 2 vCPU, agents on 2 (6 in some git runs) |
| 11 November 2026 | 89fb9ad | 2.43.0 | Cloud machines, one a test, 4 vCPU and 16 GB, Ubuntu 24.04, PostgreSQL 16.15 |

Client and server shared a machine in every run but the race over HTTPS. We
send the scripts and the raw output to anyone who asks at hello@sidian.dev.

## Many writers on one branch

Both systems start from the same 200-file tree. Each agent rewrites its own two
files with no pause, for 60 seconds after a 20-second warm-up. Plain push
retries on rejection. For the queue, agents push to their own branches and one
merger process, a shell loop, lands them on `main` with `git merge-tree`, one
ref update per sweep. It runs no tests. Each cell is the middle of three runs
with the range, or both runs for plain push.

Per second, unless a time:

| | 16 agents | 64 agents | 256 agents |
|---|---|---|---|
| git push, accepted | 10.5, 10.6 | 2.8, 2.8 | 0.66, 0.67 |
| Attempts for each accepted push | 8.8, 8.8 | 34, 34 | 128, 131 |
| git agents with nothing accepted | 4 and 5 | 48 and 48 | 244 and 246 |
| git + queue, landed | 104 (100 to 106) | 84 (72 to 86) | 60 (40 to 64) |
| Queue, median and 99th percentile to landed | 151 / 205 ms | 764 / 913 ms | 4.3 / 4.7 s |
| Leep on PostgreSQL, landed | 309 (304 to 317) | 455 (447 to 489) | 384 (335 to 395) |
| Leep land request, median and 99th percentile | 26 / 51 ms | 57 / 113 ms | 175 / 327 ms |
| Leep on SQLite, landed | 259 (252 to 264) | 375 (344 to 408) | 338 (285 to 368) |

Leep on PostgreSQL landed 3.0, 5.4 and 6.4 times as many changes as this first,
simple queue. The next section has a much better queue, and there the lead is
far smaller. No Leep agent retried or went without a land.

These runs used one thread of each of the four cores. git had all four; Leep's
server had two, and PostgreSQL and the load generator shared the other two.
PostgreSQL had its stock configuration. In git's favour, automatic garbage
collection was off, and git does not wait for loose objects to reach the disk
by default, while PostgreSQL does for every commit. After every run a script
compared the branch with what the agents were told: every change once, with the
right content. None failed.

## 20,000 agents against the best git we could build

20,000 agents each made one change to two files of their own, with 256 working
at a time. The clock ran until the last change was on `main`. We wrote down
what would count as faster before the first run, and ran five rounds on each of
two 8 vCPU cloud machines. After every run, all 20,000 changes were there, each
with the right content.

Seconds until all 20,000 changes were on main: the middle of five runs, with
the range:

| Setup | Machine 1 | Machine 2 |
|---|---|---|
| Leep, each change sent in one request (its default) | 41.3 (39.8 to 43.0) | 37.1 (35.5 to 37.5) |
| Leep, each change sent in several requests | 48.5 (46.5 to 50.5) | 40.5 (38.9 to 43.3) |
| git with a tuned queue, saving to disk first | 53.1 (52.4 to 57.0) | 52.4 (51.8 to 54.4) |
| git with a tuned queue, git's own defaults | 34.8 (34.0 to 34.9) | 39.0 (38.4 to 39.5) |

In this test, on PostgreSQL, Leep saved files and database commits to disk
before it answered. git by default does not wait for that, so a power cut can
lose a push it has already accepted. Set to save as Leep did, git was slower
than Leep in every run on both machines: Leep was 1.29 and 1.41 times as fast
with one request a change, 1.09 and 1.29 times with several. With its defaults,
git won on one machine and lost narrowly on the other, so we call that a tie.

The git side had every help we could give it: commits packed before the clock
started, a fast front door, a separate repository for pushes, one queue that
lands them in batches, and settings picked in trials. Leep had its default
settings and no trials. Without a queue, agents that push to `main` and retry
took 807 and 796 s, on another machine of the same kind, with four pushing at a
time. That is about 20 times as long as Leep with one request a change. Those
pushes had git's own defaults, so they were not saved to disk first; a run that
did save took 898 s.

When all 20,000 start in the same second, git's setup wins: 56 to 61 s saving
to disk. Leep took 65 to 114 s on one machine and 79 to 349 s on the other; the
longest times came with a higher limit on open connections. Leep turns too many
agents away and they have to ask again. Our test program keeps asking until it
gets in. The real `leep` command can give up in such a rush and has to be run
again: 32 of 3,500 did at the default limit on open connections and 449 of
3,500 at a limit of 25,000, in seven runs each of 500 real programs among
19,500 test agents. Nothing was lost. We are working on it.

## When agents collide

The many-writers test again, except that some changes also rewrite line 1 of
one shared file, so they truly conflict. On a conflict the agent redoes its
change at once, in both systems. Leep three runs, git push two, over two
machines. Leep's client here is a second program. With nothing contested it
reads 11 to 19% higher than the first one (compare the first three rows with
the table above), so do not set the two tables beside each other.

| Changes that rewrite the shared line | Agents | git push | Leep | Leep, median contested change | Leep agents with no land |
|---|---|---|---|---|---|
| none | 16 | see above | 344 (320 to 382) | | 0 |
| none | 64 | see above | 542 (506 to 552) | | 0 |
| none | 256 | see above | 435 (429 to 441) | | 0 |
| 10% | 16 | 10.7, 11.2 | 258 (226 to 305) | 0.18 s | 0 |
| 10% | 64 | 2.9, 3.1 | 121 (120 to 122) | 3.1 s | 0 |
| 10% | 256 | 0.63, 0.63 | 13.7 (13.2 to 14.0) | 115 s | 169 to 173 |
| 50% | 16 | 9.9, 10.3 | 68.5 (68.2 to 79.1) | 0.34 s | 0 |
| 50% | 64 | 2.5, 2.6 | 24.1 (23.0 to 24.1) | 4.0 s | 0 |
| 50% | 256 | 0.58, 0.59 | 2.9 (2.8 to 3.1) | 113 s | 181 to 187 |

Many git agents land nothing either: 241 and 243 of 256 with 10%, 245 and 245
with 50%. We did not run the merge queue in this test, so the table has no fair
baseline; plain push is shown for scale. Leep removes the race between
unrelated changes, not real contention.

At 256 agents Leep is slower here than it was on 11 November (see below). We
are working on it.

When agents edit different lines of the same file, the server merges them. At
64 agents that cost 6% with one change in ten in that file (508 a second) and
18% with half of them (446), against 542. With the stricter conflict setting,
which refuses any change to the same file, it was 27.

## The same history, queried both ways

The git project's own history, 82,925 commits. Leep is measured through its
command line over HTTP on loopback; git is a local command, without and with a
commit-graph written with `--reachable --changed-paths`. PostgreSQL had
`shared_buffers` at 2 GB. Milliseconds, warm medians of 5:

| Query | Leep | git | git + commit-graph |
|---|---|---|---|
| `log`, 100 entries | 27 | 5.4 | 5.1 |
| `log`, 10,000 entries | 510 | 139 | 142 |
| `log` of a busy path, 50 entries | 13.3 | 26.5 | 12.7 |
| `log` of a rarely changed path | 33 | 501 | 67 |
| Last change to a busy file | 9.0 | 2.6 | 3.1 |
| Last change to a rarely changed file | 15 | 355 | 47 |
| A path that never existed | 6.9 | 797 | 26 |
| `merge-base`, 20,000 commits back | 14.6 | 735 | 38 |
| `log` by a frequent author, 100 | 39 | 8.1 | 7.2 |
| `log` by an infrequent author, 100 | 133 | 779 | 715 |
| `diff` of two revisions 1,000 apart | 654 | 514 | 498 |

Leep leads where an index saves a walk through history: rare paths, ancestry
and infrequent authors. Git leads on plain listings, on anything recent or
frequent, and on the diff. The busy path is a tie.

Cold, with the server, the database and the page cache restarted, git with a
commit-graph also wins the busy path (70 ms against 255) and the infrequent
author (720 ms against 1,034).

Blame is not in the table. We are comparing Leep's blame with git's line by
line before we time it again. The first blame of a file is far slower in Leep,
which has to work it out and store it.

Some answers differ from git's, which matters to any tool that reads history:

- `leep log` lists the same commits in a different order, so "the last 100"
  share only 83 commits with git's.
- Leep does not apply git's history simplification: 3,804 entries for
  `Makefile` against git's 3,299.
- Leep does not read git's mailmap.

## One agent task, start to finish

Search for a pattern, read five files, change one line, land it. Each run
starts from an empty directory against the git project on loopback. Leep
through its MCP server over stdio or its command line; git through its command
line against the same repository served over HTTP, repacked with bitmaps and
with partial-clone filters allowed. Median of 20 runs, all of which landed.

| How | Seconds | Downloaded | Requests |
|---|---|---|---|
| Leep through its MCP server, no working copy | 0.079 (0.072 to 0.094) | 283 KB | 16 |
| Leep command line, sparse working copy | 0.129 (0.117 to 0.144) | 329 KB | 26 |
| git, clone already on disk | 0.158 (0.145 to 0.259) | 2.7 KB | 4 |
| git, sparse, paths already known (no search) | 0.181 (0.165 to 0.192) | 232 KB | 9 |
| git, shallow clone | 2.08 (1.81 to 2.24) | 13.6 MB | 5 |
| git, sparse, fetching what the search needs | 2.29 (2.13 to 2.52) | 13.3 MB | 7 |
| git, blobless clone, exact paths | 5.47 (5.25 to 5.66) | 113.7 MB | 9 |
| git, blobless clone, cone | 5.86 (5.66 to 6.10) | 116.7 MB | 9 |
| git, full clone | 16.4 (15.5 to 17.8) | 316 MB | 5 |

Downloads come from the first 10 runs, 3 or 4 for the cone, and one trial run
for the full clone: our byte counter stopped at 2 GB in total. Times are not
affected.

Leep's lead comes from searching on the server. Take the search away, or keep a
clone around, and git is under two tenths of a second as well. Loopback also
flatters Leep: it made 16 to 26 requests where git made 4 to 9, so real network
latency would cost it more. We could not measure that.

## Disk

| History | git, `gc --aggressive` | Leep, packed | Leep against git | git, plain `gc` | Leep with its history indexes |
|---|---|---|---|---|---|
| ripgrep, 2,304 commits | 3.96 MB | 16.9 MB | 4.3 times | 6.4 MB | 20.6 MB |
| tokio, 4,879 commits | 11.9 MB | 33.0 MB | 2.8 times | 20.1 MB | 43.5 MB |
| git, 82,925 commits | 119 MB | 367 MB | 3.1 times | 336 MB | 432 MB |

Leep is the larger one in all three. Its figure is the blob store plus the
database after `repack --full`, `compact-changesets` and `VACUUM FULL`. A fresh
import is far larger until then: 8.2 GB for the git project.

## Back to git, and the mirror

Exported again, all commits of ripgrep and tokio had the same ids as before. Of
the git project 2,838 of 82,925 ids survived; authors, dates and messages were
the same in all of them. Leep does not store submodules, so a commit with one
comes out different, and so does everything after it.

We killed the two-way mirror 40 times while Leep and git both wrote. All 1,019
Leep lands and 91 git pushes were present once on both sides, with no forced
push. That was against a local git remote.

## What changed since 11 November

The same tests ran on 11 November with Leep 89fb9ad and git 2.43.0, on other
machines, with one run in most cells. The machines differ, so read this as a
direction, not as a difference:

| | 11 November | 28 December |
|---|---|---|
| Leep on PostgreSQL, 16 / 64 / 256 agents, a second | 347 / 467 / 365 | 309 / 455 / 384 |
| Leep on SQLite, the same | 191 / 203 / 193 | 259 / 375 / 338 |
| Leep, 256 agents, 10% contested | 31, 118 agents with no land | 13.7, 171 |
| Leep, 256 agents, 50% contested | 5.4, 126 agents | 2.9, 183 |
| Leep, agent task without a working copy | 0.12 s | 0.08 s |
| git, quickest task that can search | 2.6 s | 2.1 s |
| Leep, diff of two revisions 1,000 apart | 497 ms, git 636 | 654 ms, git 498 |
| Leep, git project packed | 413 MB | 367 MB |

We ran both versions of Leep on one kind of machine for the two rows that got
worse. The contested line is really about half as fast: the November version
landed 24.6 a second there (middle of three runs), today's 13.7. For the diff
the two versions took turns on one machine, and today's is 28% slower, 688 ms
against 539. In the same runs most of the short history commands were 10 to 27%
slower than in November too, a few milliseconds each. We are working on the
diff.

## A second run on 17 December: a 2 vCPU server, 1,024 and 40,000 agents

We ran it again on 17 December 2026, this time with the server's share of the
machine pinned down. On one 8 vCPU cloud sandbox each system's server side got
two vCPUs and its agents got two more. For Leep that was `leep-server`, with
PostgreSQL on two vCPUs of its own. For git it was `git daemon`, every push and
fetch it served and, in the queue runs, the merger. Agents never touched the
same file. Leep was the same commit, 89fb9ad, and git was 2.39.5.

Changes landed a second, at full speed:

| Agents | 1 | 16 | 64 | 256 | 1,024 |
|---|---|---|---|---|---|
| git push | 15.8 | 10.8 | 2.5 | 0.52 | not run |
| git + queue | not run | 63.9 | 54.2 | 25.6 | 1.0 |
| Leep | 72.7 | 360 | not run | 347 | 227, 260 and 251 |

One git agent alone sets git's ceiling here: a push took 64 ms, so 15.8 a
second. The queue did worse than on 11 November, 64 to 26 a second against 104
to 69, because its pushes and its merger now share two vCPUs instead of four.
Leep landed 5.6 to 14 times this simple queue from 16 to 256 agents. At 1,024
agents, hundreds of pushes waiting for two vCPUs starved the merger, so the
ratio there says more about the queue than about Leep. The best queue we could
build, measured on 28 December, was much closer to Leep.

We also ran 1,024 agents that pause between changes, which the 11 November runs
did not. Each agent waits a random time between changes, T seconds on average,
so together they offer 1,024 / T changes a second.

Changes landed a second, 1,024 pausing agents:

| Offered | 5.1 (every ~200 s) | 10.2 (every ~100 s) | 20.5 (every ~50 s) | 102 (every ~10 s) |
|---|---|---|---|---|
| git push | 1.12 | 0.07 | 0.02 | not run |
| git + queue | not run | not run | 2.6 | 0.29 |
| Leep | not run | not run | not run | 102.3 |

Plain push fell over at a third of its own ceiling: once a few pushes were
rejected, the retries and rebases of a thousand agents crowded out the pushes
that would have gone through. We ran Leep only at the highest of these rates.
It took all of it, 102.3 lands a second with a 99th percentile land of 40 ms,
and refused nothing. Giving git's agents six vCPUs instead of two raised plain
push to 6.2 a second at 256 agents and did not help the queue.

Then 40,000 agents on the same two vCPU Leep server, each landing about once
every five minutes, 133 changes a second in all, with no more than 200 agents'
files in any one directory. It landed 132.6 a second, with a median land of 25
ms and a 99th percentile of 195 ms, and refused nothing. At one change every
two and a half minutes each, 267 a second offered, it was overloaded: 156 a
second landed and 21,535 lands were given up after their retries. With all
40,000 agents' files in one directory, even a build with the three fixes below
landed 64 of the 67 a second offered, and 84 of 133 with 9,785 lands given up,
because every land rewrites each directory on its path in full.

The same runs found three fixes. Two have been in Leep since 27 December: a
PostgreSQL setting that stops queries from falling back to whole-table scans,
and one query split into simpler ones. The third, a different memory allocator,
is not built in. With all three, the allocator included, 1,024 agents went from
227 to 260 lands a second to 369 to 380, and the 40,000 agent load at 267 a
second from 156 landed to 243, with 375 lands given up. In that last run the
server's memory peaked at 2.6 GB, against 1.9 GB without them.

## A race over public HTTPS, 21 December

Server on 2 vCPU and 0.5 GB, 50 agents on 25 machines, 1,000 changes. Leep on
SQLite landed them in 9.8 s and rejected none. git over smart HTTP, each agent
running `git pull --rebase` on a rejection, took 191.8 s with 12,661 rejected
pushes, and 7 of the 50 agents never landed.

## What these runs do not show

Agents here commit in a tight loop, and real agents take minutes per change, a
pace at which plain git may be enough. The git agents of the many-writers test
are shell loops that start several processes per attempt, while Leep's are
tasks in one process, so some of git's collapse at 256 agents is processor
starvation. No queue ran tests. Nothing here crossed a real network except the
race on 21 December, and no test used several Leep servers on separate
machines.

None of them runs for hours. We ran Leep's own endurance test for that on 28
December, three hours on each of two machines, with small caches and frequent
background work instead of the default settings. Both runs failed: the server's
memory grew past the test's limits, to 1.1 and 1.3 GB. Nothing was lost in
about 65,000 lands each, and no content was wrong. We are working on it.

## What each one guarantees

| Property | git host | Leep |
|---|---|---|
| Unit of history | Commit pointing at a full tree, identified by SHA-1 or SHA-256 | Changeset listing changed paths, identified by BLAKE3; trees are derived |
| If the server is down | You keep working locally | You wait |
| Durable before a land is acknowledged | Set by the host | Yes. Changesets and file contents are stored before the ref moves, so a ref never names an object that is not durable |
| Server killed mid-land | The ref update is atomic | The open database transaction rolls back and the next writer sees nothing of it. If the connection drops after the commit was sent, a client can get an error for a land that applied; sending it again with the same land id, which the `leep` command sets, finds that land and does not land twice; without one, read the ref first |
| Several servers on one store | Host-specific | Off by default. When switched on, a 2-second lease per ref picks the leader, and another server takes over one lease period after a crash. Not re-run by us. In the project's earlier measurement, all on one machine, servers without that coordination starved each other (32 of 64 agents landed nothing with two servers); with it nobody stalled and throughput was 75 to 91% of one server's. So far extra servers add availability, not throughput |
