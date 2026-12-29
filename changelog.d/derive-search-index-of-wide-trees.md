### Indexing a commit in a wide tree no longer holds a worker
- **Fixed.** After a commit the server indexes the new head for code search,
  and reads the filter of every subdirectory of each changed directory again.
  In a tree with many directories that kept one worker of the async runtime
  busy for a second and more without a break, and the log warned that a
  worker was held. It now gives the worker back after every
  256 KiB of filters.
- **Changed.** Those filters are merged as they are stored. Until now each
  one stored as a patch was first written out whole again, which was about
  half of the work. What is stored and what a search answers are unchanged.
