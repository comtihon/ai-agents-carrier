"""Step executors of the gbrain integration's workflow nodes.

Shown and accepted only while the workflow's team has an active gbrain brain
(see app.application.integration_workflows). All of them reach gbrain with
carrier's own executor credential (OAuth client_credentials, or the static
key) and send ``X-Carrier-Run-Id``; none ever hands that credential to an
agent.

``gbrain_maintenance``
    ``{brain?, phase, source_id?, max_items?, max_usd_per_batch?, max_usd?,
    max_batches?, until_done: true, dry_run?}`` — loops ``run_maintenance``
    until gbrain reports the phase done, waiting out ``maintenance_busy``.
    Output: ``{ok, phase, done, batches, cursor, stats, spent_usd, brain}``.

``gbrain_call``
    ``{brain?, operation, arguments}`` — one gbrain operation from the
    allowlist (``GBRAIN_CALL_OPERATIONS``). String arguments are ``{key}``
    templates; an argument that is exactly one placeholder passes the object
    itself (``result: "{item_result}"``). ``run_maintenance`` and
    ``submit_maintenance_result`` get an idempotency key when none is given.
    Output: ``{ok, operation, result, brain}``.

``gbrain_next_item``
    ``{items: "{plan.items}", max_usd?}`` — walks a list one item per visit:
    puts the next item under ``output_key`` (``None`` when the list is
    exhausted or the next item's ``max_usd`` would exceed the step's budget).
    It is the loop head of an agentic maintenance workflow
    (plan → next item → agent → submit → next item).

Every step stores ``{ok: false, error}`` and carries on with
``ignore_errors``; otherwise a failure fails the step.
"""
from __future__ import annotations

import functools
import logging
from typing import TYPE_CHECKING, Any, Callable

from app.infrastructure.brain.executor import (
    DEFAULT_MAX_BATCHES,
    GbrainStepError,
    allowed_operations,
    idempotency_key,
    resolve_brain,
    run_maintenance_until_done,
)
from app.infrastructure.brain.gbrain_client import GbrainError, carrier_run

if TYPE_CHECKING:  # pragma: no cover
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

logger = logging.getLogger(__name__)

_AUTO_IDEMPOTENT = ("run_maintenance", "submit_maintenance_result")


def _integration(runner: "YamlGraphRunner") -> Any:
    brain = getattr(runner, "_brain", None)
    if brain is not None:
        return brain
    from app.infrastructure.brain.integration import get_current

    return get_current()


def _run_id(runner: "YamlGraphRunner") -> str:
    run = getattr(runner, "_current_run", None)
    return str(getattr(run, "id", "") or "")


def _number(runner: "YamlGraphRunner", step: dict[str, Any], key: str, state: dict, kind: type) -> Any:
    """A numeric step field: a number, or a ``{template}`` rendering to one."""
    raw = step.get(key)
    if raw is None or raw == "":
        return None
    if isinstance(raw, str):
        raw = runner._render(raw, state).strip()
        if raw == "":
            return None
    try:
        return kind(raw)
    except (TypeError, ValueError):
        raise GbrainStepError(f"[step '{step['id']}'] {key} must be a number, got {raw!r}") from None


def _step_timeout() -> float:
    """gbrain steps wait out a whole maintenance slice (GBRAIN_MAINTENANCE_TIMEOUT_SECONDS)."""
    from app.core.config import get_settings

    return float(get_settings().gbrain_maintenance_timeout_seconds)


def _text(runner: "YamlGraphRunner", step: dict[str, Any], key: str, state: dict) -> str | None:
    raw = step.get(key)
    if raw is None:
        return None
    value = runner._render(str(raw), state).strip()
    return value or None


def _failure(runner: "YamlGraphRunner", step: dict[str, Any], output_key: str, exc: Exception, extra: dict[str, Any]) -> dict[str, Any]:
    from app.infrastructure.orchestration.yaml_graph import soft_failure

    step_id = step["id"]
    message = str(exc) or type(exc).__name__
    if step.get("ignore_errors"):
        logger.warning("[%s] step '%s' failed, continuing (ignore_errors): %s", runner.id, step_id, message)
        return {output_key: {"ok": False, "error": message, **extra}, **soft_failure(step_id, message)}
    raise ValueError(f"[step '{step_id}'] {step['type']} failed: {message}") from exc


def make_gbrain_node(runner: "YamlGraphRunner", step: dict[str, Any]) -> Callable:
    t = step["type"]
    if t == "gbrain_maintenance":
        return _maintenance_node(runner, step)
    if t == "gbrain_call":
        return _call_node(runner, step)
    if t == "gbrain_next_item":
        return _next_item_node(runner, step)
    raise ValueError(f"Unknown gbrain step type '{t}' in graph '{runner.id}'")


def validate_gbrain_step(step: dict[str, Any], settings: Any) -> str | None:
    """What is wrong with a gbrain step's configuration, or ``None``."""
    t = step.get("type")
    sid = step.get("id") or "?"
    if t == "gbrain_maintenance" and not str(step.get("phase") or "").strip():
        return f"step '{sid}': gbrain_maintenance needs a phase"
    if t == "gbrain_call":
        op = str(step.get("operation") or "").strip()
        if not op:
            return f"step '{sid}': gbrain_call needs an operation"
        allowed = allowed_operations(settings)
        if op not in allowed:
            return (
                f"step '{sid}': gbrain operation '{op}' is not allowed on this carrier "
                f"(allowed: {', '.join(sorted(allowed))}; see GBRAIN_CALL_OPERATIONS)"
            )
        if step.get("arguments") is not None and not isinstance(step.get("arguments"), dict):
            return f"step '{sid}': gbrain_call arguments must be an object"
    if t == "gbrain_next_item" and not str(step.get("items") or "").strip():
        return f"step '{sid}': gbrain_next_item needs items (e.g. \"{{plan.result.items}}\")"
    if t == "gbrain_events":
        types = step.get("types")
        if types is not None and not (isinstance(types, list) and all(isinstance(x, str) for x in types)):
            return f"step '{sid}': gbrain_events types must be a list of event types"
        interval = step.get("poll_interval_s", 60)
        try:
            if float(interval) < 5:
                return f"step '{sid}': gbrain_events poll_interval_s must be at least 5"
        except (TypeError, ValueError):
            return f"step '{sid}': gbrain_events poll_interval_s must be a number"
    return None


def _maintenance_node(runner: "YamlGraphRunner", step: dict[str, Any]) -> Callable:
    from app.core.config import get_settings

    error = validate_gbrain_step(step, get_settings())
    if error:
        raise ValueError(f"graph '{runner.id}': {error}")

    async def node(state: dict) -> dict:
        step_id = step["id"]
        output_key = step.get("output_key") or step_id
        phase = runner._render(str(step["phase"]), state).strip()
        brain_id = None
        try:
            brain = await resolve_brain(_integration(runner), runner.team_id, _text(runner, step, "brain", state))
            brain_id = brain.brain_id
            client = await brain.client()
            run_id = _run_id(runner)
            logger.info("[%s] step '%s' running (gbrain_maintenance %s, brain %s)", runner.id, step_id, phase, brain_id)
            with carrier_run(run_id):
                outcome = await run_maintenance_until_done(
                    functools.partial(client.call_tool, timeout=_step_timeout()),
                    phase=phase,
                    key_prefix=f"{run_id}:{step_id}",
                    source_id=_text(runner, step, "source_id", state),
                    max_items=_number(runner, step, "max_items", state, int),
                    max_usd_per_batch=_number(runner, step, "max_usd_per_batch", state, float),
                    max_usd=_number(runner, step, "max_usd", state, float),
                    max_batches=_number(runner, step, "max_batches", state, int) or DEFAULT_MAX_BATCHES,
                    until_done=bool(step.get("until_done", True)),
                    dry_run=bool(step.get("dry_run", False)),
                )
        except (GbrainError, GbrainStepError) as exc:
            return _failure(runner, step, output_key, exc, {"phase": phase, "brain": brain_id})
        return {output_key: {"ok": True, **outcome.as_dict(), "brain": brain_id}}

    return node


def _call_node(runner: "YamlGraphRunner", step: dict[str, Any]) -> Callable:
    from app.core.config import get_settings

    error = validate_gbrain_step(step, get_settings())
    if error:
        raise ValueError(f"graph '{runner.id}': {error}")
    operation = str(step["operation"]).strip()

    async def node(state: dict) -> dict:
        step_id = step["id"]
        output_key = step.get("output_key") or step_id
        brain_id = None
        try:
            # Re-checked at run time: the allowlist may have shrunk since the
            # workflow was saved.
            if operation not in allowed_operations(get_settings()):
                raise GbrainStepError(f"gbrain operation '{operation}' is no longer allowed on this carrier")
            brain = await resolve_brain(_integration(runner), runner.team_id, _text(runner, step, "brain", state))
            brain_id = brain.brain_id
            arguments = runner._render_deep(dict(step.get("arguments") or {}), state)
            run_id = _run_id(runner)
            if operation in _AUTO_IDEMPOTENT and not arguments.get("idempotency_key"):
                arguments["idempotency_key"] = idempotency_key(
                    run_id, step_id, operation, arguments.get("phase"), arguments.get("item_id"),
                    arguments.get("cursor"),
                )
            logger.info("[%s] step '%s' running (gbrain_call %s, brain %s)", runner.id, step_id, operation, brain_id)
            client = await brain.client()
            with carrier_run(run_id):
                result = await client.call_tool(operation, arguments, timeout=_step_timeout())
        except (GbrainError, GbrainStepError) as exc:
            return _failure(runner, step, output_key, exc, {"operation": operation, "brain": brain_id})
        return {output_key: {"ok": True, "operation": operation, "result": result, "brain": brain_id}}

    return node


def _next_item_node(runner: "YamlGraphRunner", step: dict[str, Any]) -> Callable:
    from app.core.config import get_settings

    error = validate_gbrain_step(step, get_settings())
    if error:
        raise ValueError(f"graph '{runner.id}': {error}")
    progress_key = f"_gbrain_items_{step['id']}"

    async def node(state: dict) -> dict:
        step_id = step["id"]
        output_key = step.get("output_key") or step_id
        items = runner._render_whole(str(step["items"]).strip(), state)
        if not isinstance(items, list):
            items = []
        progress = state.get(progress_key) if isinstance(state.get(progress_key), dict) else {}
        index = int(progress.get("index") or 0)
        spent = float(progress.get("budget_used_usd") or 0.0)
        budget = _number(runner, step, "max_usd", state, float)
        item: Any = None
        stopped: str | None = None
        if index < len(items):
            candidate = items[index]
            try:
                cost = float((candidate or {}).get("max_usd") or 0.0) if isinstance(candidate, dict) else 0.0
            except (TypeError, ValueError):
                cost = 0.0
            if budget is not None and spent + cost > budget:
                stopped = "max_usd"
            else:
                item = candidate
                index += 1
                spent += cost
        logger.info(
            "[%s] step '%s' (gbrain_next_item): %s of %d%s", runner.id, step_id,
            f"item {index}" if item is not None else "no more items", len(items),
            f" (budget reached: {spent:.2f} of {budget:.2f} USD)" if stopped else "",
        )
        return {
            output_key: item,
            progress_key: {"index": index, "total": len(items), "budget_used_usd": round(spent, 6), "stopped": stopped},
        }

    return node
