"""Run the golden request script against the Python app and store its answers.

    git worktree add <directory> v1.2.300    # the last state of the Python app
    cd <directory> && python <this file> <script.json> <answers.json>

Needs the app's dependencies and MONGODB_URI. Uses a database of its own and drops it. Nothing in the
script reaches another service.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import uuid
from pathlib import Path

DATABASE = f"carrier_golden_{uuid.uuid4().hex[:8]}"
os.environ.update(
    MONGODB_DATABASE=DATABASE,
    WORKFLOW_BACKEND="mongodb",
    OAUTH_ENABLED="false",
    INSTANCE_TAKEOVER_ENABLED="false",
    OPENAI_API_KEY="sk-unit-test-openai",
    LANGCHAIN_TRACING_V2="false",
)
sys.path.insert(0, os.getcwd())

TIME = re.compile(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)?")
UUID = re.compile(r"[0-9a-f]{8}-?[0-9a-f]{4}-?[0-9a-f]{4}-?[0-9a-f]{4}-?[0-9a-f]{12}")


def normalise(value, saved: dict[str, str]):
    """Replace what differs from run to run: times, ids, durations."""
    if isinstance(value, dict):
        return {
            key: "<ms>" if key == "latency_ms" else normalise(value[key], saved)
            for key in sorted(value)
        }
    if isinstance(value, list):
        return [normalise(item, saved) for item in value]
    if isinstance(value, str):
        for name, text in saved.items():
            value = value.replace(text, f"<{name}>")
        return UUID.sub("<uuid>", TIME.sub("<time>", value))
    return value


def pointer(value, path: str):
    for part in path.strip("/").split("/"):
        value = value.get(part) if isinstance(value, dict) else None
    return value


def filled(body, saved: dict[str, str]):
    """`body` with the saved values in place of their `{name}`."""
    if isinstance(body, dict):
        return {key: filled(value, saved) for key, value in body.items()}
    if isinstance(body, str):
        for name, value in saved.items():
            body = body.replace("{" + name + "}", value)
    return body


def read(response):
    try:
        return response.json() if response.content else None
    except ValueError:
        return response.text


async def ask(client, step: dict, saved: dict[str, str]):
    method = next(m for m in ("get", "post", "put", "delete") if m in step)
    path = step[method]
    for name, value in saved.items():
        path = path.replace("{" + name + "}", value)
    if not step.get("root"):
        path = "/api/v1" + path
    for _ in range(200):
        response = await client.request(method.upper(), path, json=filled(step.get("body"), saved))
        body = read(response)
        if all(pointer(body, path_) == wanted for path_, wanted in step.get("until", {}).items()):
            break
        await asyncio.sleep(0.05)
    else:
        raise SystemExit(f"{step['name']}: never reached {step['until']}: {body}")
    for name, path_ in step.get("save", {}).items():
        saved[name] = pointer(body, path_)
    return response.status_code, body


async def main(script: Path, target: Path) -> None:
    from asgi_lifespan import LifespanManager
    from httpx import ASGITransport, AsyncClient
    from motor.motor_asyncio import AsyncIOMotorClient

    from app.main import create_app

    answers = {}
    try:
        app = create_app()
        async with LifespanManager(app, startup_timeout=60, shutdown_timeout=60):
            async with AsyncClient(transport=ASGITransport(app=app, raise_app_exceptions=False), base_url="http://test") as client:
                saved: dict[str, str] = {}
                for step in json.loads(script.read_text(encoding="utf-8")):
                    status, body = await ask(client, step, saved)
                    answer = {"status": status}
                    if not step.get("status_only"):
                        answer["body"] = normalise(body, saved)
                    answers[step["name"]] = answer
    finally:
        await AsyncIOMotorClient(os.environ["MONGODB_URI"]).drop_database(DATABASE)
    target.write_text(json.dumps(answers, indent=1, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    print(f"{len(answers)} answers")


asyncio.run(main(Path(sys.argv[1]), Path(sys.argv[2])))
