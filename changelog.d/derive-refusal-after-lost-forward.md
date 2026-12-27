### A busy server no longer says "nothing was done" about a land it may have
- **Fixed.** With several servers, a land whose forward lost its answer could
  be sent again, meet a full queue and be refused with `Leep-Refused`, though
  the first copy then landed. An agent without a `request_id` made its change
  again and landed it twice. That refusal is now a plain `503` with
  `Retry-After` that says the land may have landed (ADR 0060, amendment).
