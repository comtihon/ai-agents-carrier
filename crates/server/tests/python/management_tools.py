"""List the management MCP tools as `tools/list` answers them, for
`src/plugins/management/tools.json`.

This is how the file began; tools that came later are only in it. Run in a
checkout of `v1.2.300`, the last state of the Python app, with its dependencies
and no `.env`:

    python <this file> <tools.json>

`permission` is the class `tests/unit/test_tool_permission_gates.py` expects.
"""
from __future__ import annotations

import asyncio
import json
import os
import sys

sys.path.insert(0, os.getcwd())
os.environ.setdefault("MONGODB_URI", "mongodb://127.0.0.1:1")

from app.api.mcp.management_server import build_management_mcp, register_management_tools  # noqa: E402
from tests.unit.test_tool_permission_gates import EXPECTED_TOOL_PERMISSIONS  # noqa: E402

server = build_management_mcp()
register_management_tools(server, lambda: None)
tools = [
    {
        "name": tool.name,
        "permission": EXPECTED_TOOL_PERMISSIONS[tool.name].value,
        "description": tool.description,
        "inputSchema": tool.inputSchema,
        "outputSchema": tool.outputSchema,
    }
    for tool in asyncio.run(server.list_tools())
]
listing = {"instructions": server.instructions, "tools": tools}
with open(sys.argv[1], "w", encoding="utf-8", newline="\n") as out:
    out.write(json.dumps(listing, indent=1, ensure_ascii=False) + "\n")
print(len(tools))
