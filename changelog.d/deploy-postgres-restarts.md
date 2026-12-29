### The compose file's Postgres comes back after a reboot
- **Fixed.** The `postgres` service in `deploy/docker-compose.yml` had no
  restart policy, so after a reboot of the host or a restart of Docker it
  stayed down while `leep-server` started again and again without it. It is
  now `restart: unless-stopped`, as `leep-server` is. The next `docker
  compose up -d` makes the Postgres container again once; the data is in
  the `pgdata` volume and stays.
