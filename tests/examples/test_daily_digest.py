"""examples/workflows/daily-digest.yaml: cron -> merged PRs -> LLM digest -> Slack."""
from __future__ import annotations

from unittest.mock import MagicMock

import pytest

from tests.examples.harness import (
    fake_llm,
    load_examples,
    posted_texts,
    ran,
    run_repository,
    start,
)

SEARCH_URL = "https://api.github.com/search/issues"
DIGEST = "*Features*\n- <https://github.com/acme/backend/pull/1|#1> CSV export (ana)\n*Fixes*\n- #2 Rounding (bo)"

SEARCH_RESULT = {"total_count": 2, "items": [
    {"number": 1, "title": "CSV export", "html_url": "https://github.com/acme/backend/pull/1",
     "user": {"login": "ana"}, "labels": [{"name": "feature"}]},
    {"number": 2, "title": "Rounding in totals", "html_url": "https://github.com/acme/backend/pull/2",
     "user": {"login": "bo"}, "labels": []},
]}


def _cron_state(triggered_at: str) -> dict:
    return {"request": "Digest for today", "trigger_info": {"type": "cron", "triggered_at": triggered_at}}


@pytest.mark.parametrize(("triggered_at", "since"), [
    ("2026-12-16T08:00:00+00:00", "2026-12-15"),   # Wednesday -> Tuesday
    ("2026-12-14T08:00:00+00:00", "2026-12-11"),   # Monday -> Friday
])
async def test_digest_of_merged_prs_is_posted(triggered_at, since, http, datasources, slack) -> None:
    http.on("GET", SEARCH_URL, SEARCH_RESULT)
    llm = fake_llm(DIGEST)
    repo = run_repository()
    runner = load_examples(llm, MagicMock(), repo).get("daily-digest")
    datasources.attach(runner)

    run = await start(runner, repo, _cron_state(triggered_at))

    assert run.status == "completed"
    assert ran(run) == {"schedule", "window", "merged_prs", "digest", "post"}
    # The search covers the right window.
    call, = http.sent("GET", SEARCH_URL)
    assert call.url.params["q"] == f"repo:acme/backend is:pr is:merged merged:>={since}"
    # The LLM saw every merged PR as a record (not a file reference).
    prompt, = llm.prompts
    user = prompt[-1].content
    assert f"Pull requests merged since {since}:" in user
    assert "CSV export" in user and "Rounding in totals" in user and '"author": "bo"' in user
    (channel, text), = posted_texts(slack)
    assert channel == "C0ENGDIGEST"
    assert text == f"*Merged since {since}*\n{DIGEST}"
    assert not http.unmatched


async def test_github_outage_still_posts_a_digest_saying_so(http, datasources, slack) -> None:
    """A data_source error is stored, not raised; the LLM is told what happened."""
    http.on("GET", SEARCH_URL, {"message": "Server Error"}, status=503)
    llm = fake_llm("Could not read GitHub today.")
    repo = run_repository()
    runner = load_examples(llm, MagicMock(), repo).get("daily-digest")
    datasources.attach(runner)

    run = await start(runner, repo, _cron_state("2026-12-16T08:00:00+00:00"))

    assert run.status == "completed"
    assert "503" in run.state["merged_prs"]["error"]
    # The LLM is told the fetch failed rather than shown an empty list.
    prompt, = llm.prompts
    assert "503" in prompt[-1].content
    (_, text), = posted_texts(slack)
    assert "Could not read GitHub today." in text
