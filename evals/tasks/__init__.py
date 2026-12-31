"""Self-contained behavioral evaluation tasks for gap-harness Layer 2."""
from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable


@dataclass(frozen=True)
class EvalTask:
    name: str
    category: str
    prompt: str
    setup: Callable[[Path], None]
    verify: Callable[[Path], tuple[bool, str]]
    tier: str = "standard"
    extra_env: dict[str, str] = field(default_factory=dict)
    timeout_sec: int | None = None
    max_requests: int | None = None
    max_tool_calls: int | None = None
    turns: tuple[str, ...] = ()
    verify_milestones: Callable[[Path], list[tuple[str, bool, str]]] | None = None
    min_workers: int = 0
    required_tools: tuple[str, ...] = ()
    interrupt_after_tools: int = 0


from .epistemic import TASKS as EPISTEMIC_TASKS
from .context_recall import TASKS as CONTEXT_TASKS
from .undo_recovery import TASKS as UNDO_TASKS
from .edit_planning import TASKS as EDIT_TASKS
from .hard import TASKS as HARD_TASKS

STANDARD_TASKS: list[EvalTask] = [
    *EPISTEMIC_TASKS,
    *CONTEXT_TASKS,
    *UNDO_TASKS,
    *EDIT_TASKS,
]

ALL_TASKS: list[EvalTask] = [
    *STANDARD_TASKS,
    *HARD_TASKS,
]
