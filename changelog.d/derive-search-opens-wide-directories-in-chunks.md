### A search in a wide directory holds a bounded amount of memory
- **Fixed.** Opening a directory during a search read the filter of every
  subdirectory at once, and then started a task for each subdirectory it
  kept. In a directory of thousands of subdirectories that held every filter
  in memory together (64 KiB each when dense) and thousands of tasks
  (issue 168). The filters are now read in chunks of about 8 MiB, sized
  from the largest filter the directory has shown, and each is dropped once
  judged. The walk starts opening at most four of a directory's
  subdirectories ahead of it, more as it visits them. Answers, their order
  and what is stored are unchanged.
