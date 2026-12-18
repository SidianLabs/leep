### Write guards lock per store on Postgres
- **Fixed.** Setting or removing a write guard on Postgres takes a lock of
  its store's own schema. Stores in different schemas of one database no
  longer wait for each other, so one waiting behind a long write cannot make
  another's guard change time out. When it does time out, the message says
  which lock it waited for.
