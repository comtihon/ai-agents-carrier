"""List every route of the Python app as JSON, for `tests/fixtures/routes.json`.

Run from the repository root with an environment that has the app's
dependencies and no `.env`:

    python crates/server/tests/python/routes.py crates/server/tests/fixtures/routes.json

`auth` is `self` when the middleware lets the request through and the handler
authenticates it, else the permission the middleware asks for. `admin` marks
handlers that look at the admin permission themselves.
"""
from __future__ import annotations

import asyncio
import inspect
import json
import os
import re
import sys

sys.path.insert(0, os.getcwd())
os.environ.update(
    MONGODB_URI=os.environ.get("MONGODB_URI", "mongodb://127.0.0.1:1"),
    MANAGEMENT_MCP_ENABLED="true",
    MCP_BROKER_ENABLED="true",
    AGENT_GRANT_SIGNING_KEY="unit-test-signing-key",
)

from starlette.routing import Mount, Route, WebSocketRoute  # noqa: E402

from app.api.app import create_app  # noqa: E402
from app.api.middleware import auth  # noqa: E402
from app.infrastructure.auth.authorization import permission_for_method  # noqa: E402


def public(method: str, path: str) -> bool:
    concrete = re.sub(r"\{[^}]*\}", "x", path)
    return auth._is_unprotected(method, concrete)


def entry(method: str, path: str, handler) -> dict:
    asks_admin = False
    try:
        asks_admin = bool(re.search(r"require_admin|Permission\.ADMIN|require_generated", inspect.getsource(handler)))
    except (OSError, TypeError):
        pass
    return {
        "method": method,
        "path": path.replace(":path}", "}"),
        "auth": "self" if public(method, path) else permission_for_method(method).value,
        **({"admin": True} if asks_admin else {}),
        "handler": f"{handler.__module__}.{handler.__qualname__}",
    }


def walk(routes, prefix: str = "") -> list[dict]:
    found = []
    for route in routes:
        if hasattr(route, "original_router"):  # a lazily included router
            found += walk(route.original_router.routes, prefix + route.include_context.prefix)
        elif isinstance(route, Route):
            for method in sorted(set(route.methods or {"GET"}) - {"HEAD"}):
                found.append(entry(method, prefix + route.path, route.endpoint))
        elif isinstance(route, WebSocketRoute):
            # The middleware sees HTTP requests only.
            found.append(entry("WEBSOCKET", prefix + route.path, route.endpoint) | {"auth": "self"})
        elif isinstance(route, Mount):
            for sub in getattr(route.app, "_routes", {}):
                found.append({"method": "MCP", "path": prefix + route.path + sub, "auth": "self",
                              "handler": type(route.app._routes[sub]).__name__})
        else:
            raise SystemExit(f"unknown kind of route: {route!r}")
    return found


app = create_app()
routes = walk(app.routes)
# The application adds these when it starts.
routes += [entry(m, p, lambda: None) | {"handler": "copilotkit"}
           for p in ("/copilotkit", "/copilotkit/{path}") for m in ("DELETE", "GET", "OPTIONS", "POST", "PUT")]
routes.sort(key=lambda r: (r["path"], r["method"]))
with open(sys.argv[1], "w", encoding="utf-8", newline="\n") as out:
    out.write("[\n" + ",\n".join("  " + json.dumps(r) for r in routes) + "\n]\n")
print(len(routes))
