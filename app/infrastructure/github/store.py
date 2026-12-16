"""Persistence for the GitHub integration.

* Settings (``integrations`` collection, ``_id: "github"``): the UI override
  of the App credentials, secrets only as KMS ciphertext or Secret Manager
  references (see :mod:`app.infrastructure.integration_settings`)::

      {app_id, app_slug, client_id, api_url, web_url, kms_key_version,
       private_key:    {secret_enc} | {secret_ref},
       webhook_secret: {secret_enc} | {secret_ref},
       client_secret:  {secret_enc} | {secret_ref},
       updated_by, updated_at}

* Policy (``integrations``, ``_id: "github_policy"``): routing rules and the
  auto-merge guards (:mod:`.policy`). No secrets.
* Installations (``github_installations``, see
  :mod:`app.infrastructure.persistence.github_installation_backend`).
* Claims (``github_claims``, TTL): processed deliveries (``delivery:<guid>``),
  install states (``state:<nonce>``) and per-rule run claims.
"""
from __future__ import annotations

from app.infrastructure.integration_settings import MongoIntegrationSettingsStore
from app.infrastructure.persistence.claims import MongoClaimStore

SETTINGS_ID = "github"
POLICY_ID = "github_policy"
CLAIMS_COLLECTION = "github_claims"


def mongo_settings_store(uri: str, database: str) -> MongoIntegrationSettingsStore:
    return MongoIntegrationSettingsStore(uri, database, SETTINGS_ID)


def mongo_policy_store(uri: str, database: str) -> MongoIntegrationSettingsStore:
    return MongoIntegrationSettingsStore(uri, database, POLICY_ID)


def mongo_claim_store(uri: str, database: str) -> MongoClaimStore:
    return MongoClaimStore(uri, database, CLAIMS_COLLECTION)
