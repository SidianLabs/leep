### A refused request costs none of the rate limit
- **Changed.** A request refused because too many are in progress no longer
  uses up one of its token's requests per second, nor a GitHub login one of
  the logins a minute.
