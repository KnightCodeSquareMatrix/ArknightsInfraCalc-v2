"""Single repository layout contract for documentation tooling."""

from __future__ import annotations

from pathlib import Path


DOCS_ROOT = "docs"
INDEX = "docs/INDEX.md"
PROJECT_MAP = "docs/PROJECT_MAP.md"
LIFECYCLE = "docs/文档生命周期.md"

CORE_DOCS = (
    "docs/INDEX.md",
    "docs/PROJECT_MAP.md",
    "docs/文档生命周期.md",
    "docs/产品裁决总纲.md",
    "docs/机制防错与知识库引用.md",
    "docs/架构与核心调用链.md",
    "docs/排班与轮换实现.md",
    "docs/接口与导出契约.md",
    "docs/质量与验证规范.md",
    "docs/练卡与体系清单.md",
)

CORE_HUB_DOCS = (INDEX, PROJECT_MAP, LIFECYCLE)

ARCHIVE_ROOT = "docs/ARCHIVE"
ARCHIVE_INDEX = "docs/ARCHIVE/README.md"
LEGACY_ARCHIVE_ROOT = "docs/ARCHIVE/legacy-v2-docs"

AGENT_INDEX_ROOT = "docs/agent-index"
ROUTES = "docs/agent-index/routes.json"
KNOWLEDGE = "docs/agent-index/knowledge.json"
AGENT_INDEX_README = "docs/agent-index/README.md"

GENERATED_ROOT = "docs/生成索引"
ROUTES_PAGE = "docs/生成索引/Agent路由.md"
CODE_MAP_PAGE = "docs/生成索引/代码与文档地图.md"
DOCUMENT_CATALOG = "docs/生成索引/文档目录.md"


def under(path: str, root: str) -> bool:
    """Return whether a repository-relative path is the root or below it."""
    return path == root or path.startswith(root.rstrip("/") + "/")


def generated_agent_outputs(repo: Path) -> tuple[Path, Path]:
    return repo / ROUTES_PAGE, repo / CODE_MAP_PAGE
