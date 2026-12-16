"""Persistence for the Sentry integration: its UI-entered settings and the
per-issue deduplication claims of ``sentry_trigger`` steps.

Settings document (``integrations`` collection, ``_id: "sentry"``)::

    {url, org,
     auth_token:    {secret_enc: "kms1:..."} | {secret_ref: "<Secret Manager ref>"},
     client_secret: {secret_enc: "kms1:..."} | {secret_ref: "<Secret Manager ref>"},
     updated_by, updated_at}

No plaintext secret is ever written: :mod:`app.infrastructure.sentry.integration`
encrypts (or swaps for a reference) before calling :meth:`save`.

Dedup claims: one per (workflow, trigger step, Sentry issue) and window, in
``sentry_trigger_dedup`` (see :mod:`app.infrastructure.persistence.claims`).
"""
from __future__ import annotations

from app.infrastructure.integration_settings import (  # noqa: E402 — re-exported
    InMemoryIntegrationSettingsStore as InMemorySentrySettingsStore,
    IntegrationSettingsStore as SentrySettingsStore,
    MongoIntegrationSettingsStore,
)
from app.infrastructure.persistence.claims import (  # noqa: F401 — re-exported
    ClaimStore as SentryDedupStore,
    InMemoryClaimStore as InMemorySentryDedupStore,
    MongoClaimStore,
)

SETTINGS_ID = "sentry"
DEDUP_COLLECTION = "sentry_trigger_dedup"

__all__ = [
    "InMemorySentryDedupStore", "InMemorySentrySettingsStore", "MongoSentryDedupStore",
    "MongoSentrySettingsStore", "SentryDedupStore", "SentrySettingsStore",
]


def MongoSentrySettingsStore(uri: str, database: str) -> MongoIntegrationSettingsStore:  # noqa: N802
    return MongoIntegrationSettingsStore(uri, database, SETTINGS_ID)


class MongoSentryDedupStore(MongoClaimStore):
    def __init__(self, uri: str, database: str) -> None:
        super().__init__(uri, database, DEDUP_COLLECTION)
