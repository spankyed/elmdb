# Docs

What each directory is for, so you know how far to trust what you're reading.

| Directory | Holds | Read it as |
|---|---|---|
| [`architecture/v2-design.md`](architecture/v2-design.md) | **elmdb v2 authoritative architecture & algorithm design** | **current**: single source of truth for v2 crates, format, projections, query IR, invalidation, and `@elmdb/ears` |
| [`architecture/testing.md`](architecture/testing.md), [`architecture/filesystems.md`](architecture/filesystems.md) | Verification tiers, CI gates, mutation testing, and filesystem support envelope | **current**: active v2 verification & operational contract |
| [`architecture/`](architecture/design.md) (`design.md`, `schema.md`, `engine.md`, `search.md`, `format.md`, `ears.md`) | Historical v1 deep-dive notes (retained at original paths for archive/roadmap cross-links) | **superseded (v1)**: consult [`v2-design.md`](architecture/v2-design.md) for all current contracts |
| [`roadmap.md`](roadmap.md), [`roadmap/`](roadmap/README.md) | historical design plans | archive/intent |
| [`evidence/`](evidence/) | measurements behind decisions | dated: true of the commit and machine it names |
| [`archive/`](archive/) | closed goals and historical designs | history |
| [`reviews/`](reviews/) | point-in-time assessments | dated |
| [`assets/`](assets/) | banner and logo images | images |

[background.md](background.md) explains why elmdb exists.
