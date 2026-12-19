# Docs

What each directory is for, so you know how far to trust what you're reading.

| Directory | Holds | Read it as |
|---|---|---|
| [`v3/`](v3/api-decisions.md) (`api-decisions.md`, `seam.md`, `trash-in-key.md`, `clustering-and-covering.md`, `v1-vs-v2-remeasurement.md`) | **elmdb v3 on `hardwood` contracts, storage seam, key layout & covering design** | **current**: authoritative v3 storage cutover, durability, cursors, watches, and `@elmdb/ears` v3 API |
| [`architecture/v2-design.md`](architecture/v2-design.md) | **Core elmdb crate, algorithm, query IR, projection, and wire design** | **current (base design)**: superseded on storage/durability/LMDB specifics by [`v3/seam.md`](v3/seam.md) and [`v3/api-decisions.md`](v3/api-decisions.md) |
| [`architecture/testing.md`](architecture/testing.md), [`architecture/filesystems.md`](architecture/filesystems.md) | Verification tiers, CI gates, mutation testing, and filesystem support envelope | **current**: active verification & operational contract |
| [`architecture/`](architecture/design.md) (`design.md`, `schema.md`, `engine.md`, `search.md`, `format.md`, `ears.md`) | Historical v1 deep-dive notes (retained at original paths for archive/roadmap cross-links) | **superseded (v1)**: consult [`v2-design.md`](architecture/v2-design.md) for all current contracts |
| [`roadmap.md`](roadmap.md), [`roadmap/`](roadmap/README.md) | historical design plans | archive/intent |
| [`evidence/`](evidence/) | measurements behind decisions | dated: true of the commit and machine it names |
| [`archive/`](archive/) | closed goals and historical designs | history |
| [`reviews/`](reviews/) | point-in-time assessments | dated |
| [`assets/`](assets/) | banner and logo images | images |

[background.md](background.md) explains why elmdb exists.
