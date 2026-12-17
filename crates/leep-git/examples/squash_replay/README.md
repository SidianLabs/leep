# Replay of merges after a squash (prototype for ADR 0129, not for landing)

Makes Leep's own recorded merges again, with today's merge bases and with the
rule of ADR 0129, and compares each with the tree that was committed by hand.

```sh
git clone --bare https://github.com/SidianLabs/leep mirror.git
python3 crates/leep-git/examples/squash_replay/pairs.py mirror.git > pairs.json
cargo run -p leep-git --example squash_replay -- mirror.git pairs.json
```

On 2026-12-17, with main at 64d2563d14c9, the rule changed the base of 15
merges. Without it 10 conflicted, in 26 files. With it none did, and 13 gave
the tree that was committed. Of the other two, one leaves out the second copy
of a test that the recorded merge kept, the other two stray `.orig` files.
Later refs change these numbers, and a deleted ref takes its merges away.

What it does not show:
1. Squashes are matched to review tips by their diff, not by a recorded tip.
2. The harness writes the rows; nothing checks a claim at create.
3. None of the merges has two merge bases.
4. Nothing measures the cost on a long trunk.
