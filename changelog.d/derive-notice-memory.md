### A server forgets notices of finished sessions as they expire
- **Fixed.** The memory of which notices each agent session was told kept
  every session until it held 100,000 of them, although a notice expires
  after 30 minutes. Expired ones are now dropped every 5 minutes.
