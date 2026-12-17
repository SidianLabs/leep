### Find a commit that a switch left behind
- **Added.** `leep branch --left` lists the local commits that `leep switch`
  or `leep checkout` left on no branch, each with the command that returns to
  it.
- **Changed.** `leep checkout` notes a commit it leaves on no branch, as
  `leep switch` does.
