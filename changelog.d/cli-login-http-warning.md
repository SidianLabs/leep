### Logging in over plain http warns
- **Added.** `leep auth login` warns when the server's address is `http://`
  and not this machine, because the token it sends can then be read on the
  way.
- **Changed.** The GitHub login no longer follows a redirect: it names the
  address the server pointed to and stops.
