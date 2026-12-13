# Agent Instructions

- **Ask before assuming**: Whenever requirements, architecture, trade-offs, or environment changes are ambiguous or in doubt, ask the user first instead of making unilateral decisions (no need to interrupt for trivial boilerplate).
- **Right-size subagents to save high-tier tokens**: Offload multi-step, verbose, mechanical, or research-heavy tasks that don't need deep reasoning to `flash`/`flash_lite` subagents so the main context stays clean. Handle tiny 1–2 step tasks directly to avoid subagent startup overhead, and keep complex design or debugging on the main/`pro` model.
- **Test bug fixes**: Whenever a bug is found and fixed, try to add or update an automated test that reproduces the failure and verifies the fix (skipping only when the bug is purely in an external OS/GUI service that cannot be meaningfully tested in-process).
