"""``{key}`` template rendering that can only read data.

Workflow authors write templates (``{state_key}``, ``{event.field}``,
``{rows[0][name]}``) that are rendered against run state. ``str.format`` on
its own resolves ``{x.attr}`` with ``getattr`` on *any* object, which walks
from an ordinary value to its class, its functions' globals and from there to
``os.environ`` -- a template is code, not data, unless traversal is limited.

Here a field may only:

* look up a key of a ``dict`` (``{a.b}`` and ``{a[b]}`` both mean ``a["b"]``),
* index a ``list`` / ``tuple`` / ``str`` with an integer.

Anything else -- attribute access on a non-dict, a name starting with ``_``
(so every dunder), a missing key -- renders as an empty string, which is what
a missing key has always rendered as. There is no ``{env...}`` namespace:
process environment variables are not reachable from a template at all,
except the names an operator explicitly allow-lists (see
:func:`template_env_namespace`).
"""
from __future__ import annotations

import os
import string
from _string import formatter_field_name_split  # type: ignore[import-not-found]
from typing import Any, Iterable, Mapping


class Missing:
    """Returned for a missing or refused field; absorbs further access."""

    __slots__ = ()

    def __getattr__(self, name: str) -> "Missing":
        return MISSING

    def __getitem__(self, key: object) -> "Missing":
        return MISSING

    def __format__(self, fmt: str) -> str:
        return ""

    def __str__(self) -> str:
        return ""

    def __repr__(self) -> str:
        return ""


MISSING = Missing()


def _step(obj: Any, key: Any) -> Any:
    """One traversal step, data only."""
    if isinstance(key, str) and key.startswith("_"):
        return MISSING
    if isinstance(obj, Mapping):
        if key in obj:
            return obj[key]
        # "{a[0]}" on a dict with the string key "0".
        if isinstance(key, int) and str(key) in obj:
            return obj[str(key)]
        return MISSING
    # An object may opt in to template lookups with a class-level
    # ``template_get(key)`` that returns plain data (or raises KeyError).
    getter = getattr(type(obj), "template_get", None)
    if callable(getter):
        try:
            value = getter(obj, key)
        except (KeyError, IndexError, TypeError, AttributeError):
            return MISSING
        return MISSING if value is None else value
    if isinstance(obj, (list, tuple, str)):
        if isinstance(key, str) and key.lstrip("-").isdigit():
            key = int(key)
        if isinstance(key, int):
            try:
                return obj[key]
            except IndexError:
                return MISSING
    return MISSING


class SafeFormatter(string.Formatter):
    """A ``string.Formatter`` whose field lookup is :func:`_step` only.

    ``strict_spec``: a missing field with a format spec is formatted as ``""``
    with that spec, so an invalid spec raises (and :func:`render_safe` hands
    the template back unchanged). That is how a whole JSON document used as a
    template -- ``{"channel": "{c}"}`` -- survives a first rendering pass.
    """

    def __init__(self, *, strict_spec: bool = False) -> None:
        super().__init__()
        self._strict_spec = strict_spec

    def get_value(self, key: Any, args: Any, kwargs: Any) -> Any:
        if isinstance(key, int):
            return MISSING
        if not isinstance(kwargs, Mapping) or key not in kwargs:
            return MISSING
        return kwargs[key]

    def get_field(self, field_name: str, args: Any, kwargs: Any):  # type: ignore[override]
        first, rest = formatter_field_name_split(field_name)
        if isinstance(first, str) and first.startswith("__"):
            return MISSING, first
        obj = self.get_value(first, args, kwargs)
        for _is_attr, key in rest:
            if obj is MISSING:
                break
            obj = _step(obj, key)
        return obj, first

    def convert_field(self, value: Any, conversion: str | None) -> Any:
        # !r / !a on a refused field would print "" anyway; on data they are
        # harmless reprs of plain values.
        if value is MISSING:
            return MISSING
        return super().convert_field(value, conversion)

    def format_field(self, value: Any, format_spec: str) -> Any:
        if value is MISSING:
            if self._strict_spec and format_spec:
                return format("", format_spec)
            return ""
        try:
            return format(value, format_spec)
        except (TypeError, ValueError):
            return format(value, "") if format_spec else str(value)


_FORMATTER = SafeFormatter()
_STRICT_FORMATTER = SafeFormatter(strict_spec=True)


def render_safe(template: str, context: Mapping[str, Any], *, strict_spec: bool = False) -> str:
    """Render *template* against *context*; unknown / refused fields → ``""``.

    A malformed template (unbalanced braces) is returned unchanged, as the
    renderers this replaces did.
    """
    formatter = _STRICT_FORMATTER if strict_spec else _FORMATTER
    try:
        return formatter.vformat(template, (), context)
    except (ValueError, IndexError, KeyError, AttributeError, TypeError):
        return template


def template_env_namespace(allowed: Iterable[str] | None) -> dict[str, str]:
    """The ``{env.NAME}`` values an operator has explicitly allow-listed.

    Empty by default: templates get no process environment. A name that looks
    like a secret (``*_KEY``, ``*_TOKEN``, ``*_SECRET``, ``MONGODB_URI``, ...)
    is refused even when listed, so a mis-configured allow-list cannot
    re-open the hole.
    """
    from app.infrastructure.net.secret_mask import is_secret_name

    out: dict[str, str] = {}
    for name in allowed or ():
        name = str(name).strip()
        if not name or is_secret_name(name) or name.startswith("_"):
            continue
        value = os.environ.get(name)
        if value is not None:
            out[name] = value
    return out
