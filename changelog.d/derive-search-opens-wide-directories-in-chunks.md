### A search in a wide directory holds a bounded amount of memory
- **Fixed.** Opening a directory during a search read the filter of every
  subdirectory at once, and then started a task for each subdirectory it
  kept. In a directory of thousands of subdirectories that held every filter
  in memory together (64 KiB each when dense) and thousands of tasks
  (issue 168). The filters are now read in chunks, each dropped once
  judged, sized from the largest filter the directory has shown so that
  the chunks held at once come to about 8 MiB. Small filters followed by
  dense ones can take more, at most about 35 MiB. The walk starts opening
  at most four of a directory's subdirectories ahead of it, more as it
  visits them. Answers, their order and what is stored are unchanged.
