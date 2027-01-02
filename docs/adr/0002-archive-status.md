# ADR 0002: Legacy Code Archive Status

- **Date**: 2026-12-27
- **Repository**: `https://github.com/sprains-totem/PFS`

## Finding

When inspecting the workspace, attached Google Drive folder (`Cloud-Album/`), and the target GitHub repository (`sprains-totem/PFS`):

1. `sprains-totem/PFS` contained a single initial commit (`5a0379f25abbd83caa97e0254e5a1951611571c267a87f4cf295a70052d139af`) with only `LICENSE` (MIT). No legacy source code was present to move or archive inside the repository.
2. Google Drive `Cloud-Album/` held prior design drafts (`Cloud-Album-TDD.md`, `Cloud-Album-TDD-修改建议.md`, `Cloud-Album-TDD-复审意见.md`), not source code.
3. The authoritative specification for this rewrite is `docs/tdd/个人数据空间-TDD-v2.5.md`.

## Action Taken

- Left `main` untouched at `5a0379f` as the clean repository baseline.
- Created branch `feat/tdd-v2.5-rewrite` for the clean-slate TDD v2.5 implementation.
- If prior local code is later provided, place it under `archive/legacy-v1` (or a dedicated `archive/legacy-v1` branch/tag) without mixing it into the new workspace crates.
