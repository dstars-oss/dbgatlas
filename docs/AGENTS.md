# AGENTS.md

Architecture documents must follow the current confirmed DbgAtlas direction.

- The source repository produces the tool, not real investigation data.
- Real analysis data belongs in an explicit analysis workspace.
- Do not reintroduce hidden `.dbgatlas` workspace state.
- Keep architecture documentation focused on environment/target/session semantics, process ownership, backend and transport boundaries, workspace, runtime, native ABI, remote nodes, and service entry points.
- Avoid specifying full GUI, full DbgEng wrapper, or complex serialization frameworks before the corresponding capability exists.

- `architecture.md` and its linked topic documents own the design specification and contracts; `roadmap.md` owns the current capability baseline and future directions. Update them together when a decision or capability changes, without duplicating an independent roadmap.
- Verify current-code claims against owning sources. DbgEng, ETW and TTD recording use dedicated per-session workers; recorder and cleanup helpers are auxiliary processes. Verify behavior claims against their owning paths.
- Describe current implemented behavior accurately and keep planned directions clearly separated from shipped capabilities. Do not store dated local validation logs or machine-specific test transcripts in `docs/`. IDA static analysis is external; do not add IDA migration or retirement guides.
- For documentation-only changes, check whitespace, relative links, file path references, and semantic consistency. Do not redeploy the service solely because documentation was updated.
