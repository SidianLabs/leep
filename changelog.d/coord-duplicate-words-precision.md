### Duplicates by words keep areas apart
- **Fixed.** Two tasks that share how but each name their own part of the
  tree ("Retry failed jobs with backoff" in `src/jobs`, "Retry failed
  notification sends with backoff" in `src/notify`) are no longer flagged
  `possible_duplicate` `by: words`. An intent's subjects are the parts of
  its session's own paths its words name; when each has subjects the other
  never mentions, wording alone does not pair them (ADR 0096). Trigram
  pairs (`by: similar`) are unchanged.
