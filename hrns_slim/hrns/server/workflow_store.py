"""Persistent catalog for saved Code Mode scripts."""

from __future__ import annotations

import ast
import re
import sqlite3
from collections import deque
from collections.abc import Generator
from contextlib import closing, contextmanager
from hashlib import sha256
from pathlib import Path

from pydantic import BaseModel, JsonValue, TypeAdapter, ValidationError
from pydantic_ai import StructuredDict
from pydantic_ai.exceptions import ToolFailed, UserError
from referencing import Registry
from referencing.exceptions import Unresolvable
from referencing.jsonschema import DRAFT202012, UnknownDialect, specification_with


def _check_schema_references(schema: dict[str, JsonValue]) -> None:
    """Resolve references within the schema without retrieving external resources."""
    dialect = schema.get("$schema")
    specification = specification_with(dialect) if isinstance(dialect, str) else DRAFT202012
    root = specification.create_resource(schema)
    root_uri = root.id() or ""
    registry = Registry().with_resource(root_uri, root).crawl()
    pending = deque([(root, registry.resolver(root_uri))])
    visited: set[int] = set()
    while pending:
        resource, resolver = pending.pop()
        if id(resource.contents) in visited:
            continue
        visited.add(id(resource.contents))
        if isinstance(resource.contents, dict):
            for keyword in ("$ref", "$dynamicRef", "$recursiveRef"):
                if isinstance(reference := resource.contents.get(keyword), str):
                    try:
                        resolved = resolver.lookup(reference)
                    except Unresolvable as exc:
                        raise ValueError(f"unresolved reference {reference!r}") from exc
                    if not isinstance(resolved.contents, (dict, bool)):
                        raise ValueError(f"reference {reference!r} must point to a schema")
                    # JSON pointers can reach schemas outside a dialect's usual subschema keywords.
                    pending.appendleft(
                        (specification.create_resource(resolved.contents), resolved.resolver)
                    )
        pending.extend((child, resolver.in_subresource(child)) for child in resource.subresources())


class Workflow(BaseModel, frozen=True, allow_inf_nan=False):
    """A named script, with its input contract and tool dependencies."""

    name: str
    description: str
    code: str
    input_schema: dict[str, JsonValue]
    required_tools: tuple[str, ...]

    @property
    def revision(self) -> str:
        """Identify the exact definition shown to an agent before invocation."""
        return sha256(self.model_dump_json().encode()).hexdigest()

    def input_validator(self) -> TypeAdapter[dict[str, object]]:
        try:
            if self.input_schema.get("type") != "object":
                raise ValueError("the root type must be object")
            validator = TypeAdapter(StructuredDict(self.input_schema, validate=True))
            _check_schema_references(self.input_schema)
            return validator
        except (UnknownDialect, UserError, ValueError, TypeError, RecursionError) as exc:
            raise ToolFailed(f"Invalid workflow input schema: {exc}") from exc

    def validate_definition(self) -> None:
        if not re.fullmatch(r"[a-z][a-z0-9_]{0,63}", self.name):
            raise ToolFailed(
                "Use 1–64 lowercase letters, digits or underscores, starting with a letter."
            )
        self.input_validator()
        if not self.code.strip():
            raise ToolFailed("The workflow script is empty.")
        try:
            compile(self.code, "<workflow>", "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
        except (SyntaxError, ValueError, RecursionError) as exc:
            raise ToolFailed(f"Invalid workflow script: {exc}") from exc


class WorkflowStore:
    """Persist workflow definitions in SQLite, keyed by catalog scope and name."""

    def __init__(self, path: Path) -> None:
        self.path = path.expanduser().absolute()

    @contextmanager
    def _connect(self) -> Generator[sqlite3.Connection]:
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.path.touch(mode=0o600, exist_ok=True)
            with closing(sqlite3.connect(self.path)) as db, db:
                db.execute("""
                    CREATE TABLE IF NOT EXISTS workflows (
                        scope TEXT NOT NULL,
                        name TEXT NOT NULL,
                        definition TEXT NOT NULL,
                        PRIMARY KEY (scope, name)
                    )
                """)
                yield db
        except (OSError, sqlite3.Error, ValidationError) as exc:
            raise ToolFailed(f"Could not access the workflow catalog: {exc}") from exc

    def list_workflows(self, scope: str) -> list[Workflow]:
        with self._connect() as db:
            rows = db.execute(
                "SELECT definition FROM workflows WHERE scope = ? ORDER BY name", (scope,)
            )
            return [Workflow.model_validate_json(definition) for (definition,) in rows]

    def get(self, scope: str, name: str) -> Workflow:
        with self._connect() as db:
            row = db.execute(
                "SELECT definition FROM workflows WHERE scope = ? AND name = ?", (scope, name)
            ).fetchone()
            if row is None:
                raise ToolFailed(f"Unknown workflow {name!r}.")
            return Workflow.model_validate_json(row[0])

    def save(self, scope: str, workflow: Workflow, *, replace: bool = False) -> None:
        workflow.validate_definition()
        definition = workflow.model_dump_json()
        with self._connect() as db:
            if replace:
                result = db.execute(
                    "UPDATE workflows SET definition = ? WHERE scope = ? AND name = ?",
                    (definition, scope, workflow.name),
                )
                if not result.rowcount:
                    raise ToolFailed(f"Unknown workflow {workflow.name!r}.")
            else:
                result = db.execute(
                    "INSERT INTO workflows VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
                    (scope, workflow.name, definition),
                )
                if not result.rowcount:
                    raise ToolFailed(
                        f"Workflow {workflow.name!r} already exists. Use replace_workflow."
                    )

    def delete(self, scope: str, name: str) -> None:
        with self._connect() as db:
            result = db.execute("DELETE FROM workflows WHERE scope = ? AND name = ?", (scope, name))
            if not result.rowcount:
                raise ToolFailed(f"Unknown workflow {name!r}.")
