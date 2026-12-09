"""Replace the backend's own secret values with ``****`` wherever they surface.

``redact`` (next door) recognises credentials by their *shape*. This module
knows the actual *values*: every secret-like environment variable and setting
of this process (API keys, tokens, signing secrets, the Mongo URI and its
password) plus the credentials stored on data sources. Anything a workflow
author can read back -- step outputs, run state, API responses, logs, Slack
and webhook messages -- is passed through :func:`mask_secrets` so that a value
the backend holds never comes back out verbatim, however it got there.

Matching is by exact substring, plus the cheap encodings a script would
plausibly print (URL-encoded, base64, JSON-escaped). Values shorter than
:data:`MIN_SECRET_LEN` are ignored: masking ``"true"`` or a port number would
mangle ordinary data and protects nothing.

The set of values is built once and refreshed only when data source
credentials change, so the per-call cost is one ``in`` scan per known value.
"""
from __future__ import annotations

import base64
import json
import logging
import os
import re
import threading
from typing import Any, Iterable, Mapping
from urllib.parse import quote, quote_plus, unquote, urlsplit

MASK = "****"
MIN_SECRET_LEN = 8
# Strings up to this length are probed with one regex search first.
_PROBE_MAX = 4096

# Env var / settings key names whose value is a secret. Suffix match, so
# ``SERVICE_AUTH_TOKEN_URL`` or ``AGENT_FORWARDED_CONFIG_KEYS`` (config, not
# secrets) do not qualify while ``MCP_JIRA_API_TOKEN`` does.
_SECRET_NAME = re.compile(
    r"(?:^|_)(?:KEY|APIKEY|TOKEN|SECRET|PASSWORD|PASSWD|PASS|PRIVATE_KEY|CREDENTIAL|"
    r"CREDENTIALS|AUTH_HEADER|DSN|MONGODB_URI|DATABASE_URL)$",
    re.IGNORECASE,
)
# Values that are config even under a secret-looking name.
_NOT_SECRET_VALUE = re.compile(
    r"^(?:true|false|none|null|\d+(?:\.\d+)?"   # flags and numbers
    r"|[A-Z][A-Z0-9_]*"                          # an env var *name*
    r"|\$\{?[A-Za-z_][A-Za-z0-9_]*\}?"           # a ${VAR} reference
    r"|(?:[a-z0-9\-]+\.)+[a-z]{2,}(?::\d+)?"      # a bare host name
    r"|https?://[^\s@]+"                         # a URL with no userinfo
    r")$",
)
# ``scheme://user:password@host`` anywhere in a value.
_URL_WITH_PASSWORD = re.compile(r"[a-z][a-z0-9+.\-]*://[^/\s:@]+:[^/\s@]+@[^\s\"']+", re.IGNORECASE)

# Header / query names on a data source whose value is a credential.
_CREDENTIAL_HEADER = re.compile(
    r"authorization|api[-_]?key|token|secret|password|passwd|private|signature|cookie|session",
    re.IGNORECASE,
)

logger = logging.getLogger(__name__)


def is_secret_name(name: str) -> bool:
    """True when an env var / config key *name* designates a secret value."""
    return bool(name) and bool(_SECRET_NAME.search(name.strip()))


def _variants(value: str) -> set[str]:
    """The forms of *value* a script would plausibly print."""
    out: set[str] = set()
    if not isinstance(value, str):
        return out
    raw = value.strip()
    if len(raw) < MIN_SECRET_LEN or _NOT_SECRET_VALUE.match(raw):
        return out
    candidates = {raw}
    # PEM keys travel through env with literal "\n" and are used with real
    # newlines; mask both, and every long body line on its own so a partial
    # print is caught too.
    if "\\n" in raw:
        candidates.add(raw.replace("\\n", "\n"))
    for cand in list(candidates):
        for line in cand.splitlines():
            line = line.strip()
            if len(line) >= 16 and not line.startswith("-----"):
                candidates.add(line)
    for cand in candidates:
        out.add(cand)
        for enc in (quote(cand, safe=""), quote_plus(cand), json.dumps(cand)[1:-1]):
            if enc != cand:
                out.add(enc)
        b = cand.encode("utf-8", "surrogatepass")
        for b64 in (base64.b64encode(b).decode(), base64.urlsafe_b64encode(b).decode()):
            out.add(b64)
            out.add(b64.rstrip("="))
    return {v for v in out if len(v) >= MIN_SECRET_LEN}


def _uri_parts(uri: str) -> set[str]:
    """Credential components of a connection URI (and the URI itself)."""
    parts: set[str] = set()
    if not uri:
        return parts
    try:
        split = urlsplit(uri)
    except ValueError:
        return {uri}
    if not split.password:
        return parts
    parts.add(uri)
    parts.add(split.password)
    parts.add(unquote(split.password))
    if split.username:
        parts.add(f"{split.username}:{split.password}")
        parts.add(f"{unquote(split.username)}:{unquote(split.password)}")
    # userinfo@host and scheme://userinfo@host: how drivers tend to echo a
    # URI in errors, without its path and query string.
    if split.netloc:
        parts.add(split.netloc)
        parts.add(f"{split.scheme}://{split.netloc}")
    return parts


def mongo_host_values(uri: str) -> set[str]:
    """Host names of a *credentialed* database URI, to keep them out of errors.

    Driver errors quote the hosts they tried. For an SRV address the resolved
    member hosts differ from the SRV name (``cluster0.ab12c.mongodb.net`` →
    ``cluster0-shard-00-00.ab12c.mongodb.net``), so the cluster's own domain
    (the name minus its first label) is masked as well.
    """
    out: set[str] = set()
    try:
        split = urlsplit(uri)
    except ValueError:
        return out
    if not split.password:
        return out
    for host in split.netloc.rsplit("@", 1)[-1].split(","):
        name = host.rsplit(":", 1)[0].strip().lower()
        if not name or name in ("localhost", "127.0.0.1"):
            continue
        out.add(name)
        labels = name.split(".")
        if len(labels) >= 4:
            out.add(".".join(labels[1:]))
    return out


def secret_values_from_env(environ: Mapping[str, str]) -> set[str]:
    """Secret values among *environ*: by name, plus any URL carrying a password."""
    found: set[str] = set()
    extra = {n.strip() for n in (environ.get("SECRET_ENV_NAMES") or "").split(",") if n.strip()}
    for name, value in environ.items():
        if not isinstance(value, str) or not value:
            continue
        if name == "MONGODB_URI":
            found |= _uri_parts(value)
        elif is_secret_name(name) or name in extra:
            found.add(value)
            for m in _URL_WITH_PASSWORD.finditer(value):
                found |= _uri_parts(m.group(0))
        else:
            for m in _URL_WITH_PASSWORD.finditer(value):
                found |= _uri_parts(m.group(0))
    return found


def _walk_settings(value: Any, key: str = "") -> Iterable[str]:
    if isinstance(value, Mapping):
        for k, v in value.items():
            yield from _walk_settings(v, str(k))
    elif isinstance(value, (list, tuple, set)):
        for v in value:
            yield from _walk_settings(v, key)
    elif isinstance(value, str):
        if key and is_secret_name(key):
            yield value
        for m in _URL_WITH_PASSWORD.finditer(value):
            yield from _uri_parts(m.group(0))


def secret_values_from_settings(settings: Any) -> set[str]:
    """Secret values held by a ``Settings`` object (incl. nested integrations)."""
    found: set[str] = set()
    if settings is None:
        return found
    try:
        dumped = settings.model_dump(mode="python")
    except Exception:  # noqa: BLE001 — a settings object we cannot dump adds nothing
        return found
    found |= set(_walk_settings(dumped))
    uri = getattr(settings, "mongodb_uri", None)
    if isinstance(uri, str) and uri:
        found |= _uri_parts(uri)
    for resolver in ("resolved_service_auth_private_key",):
        fn = getattr(settings, resolver, None)
        if callable(fn):
            try:
                v = fn()
            except Exception:  # noqa: BLE001
                v = None
            if isinstance(v, str):
                found.add(v)
    return found


def datasource_secret_values(definition: Any) -> set[str]:
    """Credential values stored on a data source definition."""
    found: set[str] = set()
    if definition is None:
        return found
    data = definition.model_dump(mode="python") if hasattr(definition, "model_dump") else definition
    if not isinstance(data, Mapping):
        return found
    auth = data.get("auth") or {}
    if isinstance(auth, Mapping):
        for field in ("token", "password", "value", "private_key", "client_secret"):
            v = auth.get(field)
            if isinstance(v, str):
                found.add(v)
    for name, v in (data.get("default_headers") or {}).items():
        if isinstance(v, str) and _CREDENTIAL_HEADER.search(str(name)):
            found.add(v)
            # "Bearer <token>" -- the token alone shows up too.
            if " " in v.strip():
                found.add(v.strip().split(" ", 1)[1])
    for op in data.get("operations") or []:
        if isinstance(op, Mapping):
            for name, v in (op.get("query_params") or {}).items():
                if isinstance(v, str) and _CREDENTIAL_HEADER.search(str(name)) and "{" not in v:
                    found.add(v)
    base_url = data.get("base_url")
    if isinstance(base_url, str):
        for m in _URL_WITH_PASSWORD.finditer(base_url):
            found |= _uri_parts(m.group(0))
    return found


class SecretMasker:
    """Holds every known secret value and masks it out of arbitrary data."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._static: set[str] = set()
        # Database host names: not secrets by shape, masked verbatim anyway.
        self._hosts: set[str] = set()
        self._sources: dict[str, frozenset[str]] = {}
        self._extra: set[str] = set()
        # Longest first, so a value containing another is masked whole.
        self._needles: tuple[str, ...] = ()
        self._probe: re.Pattern[str] | None = None
        self._min_len = 0
        self._bneedles: tuple[bytes, ...] = ()
        self._loaded = False
        self._loading = False

    # -- building ---------------------------------------------------------

    def load(self, environ: Mapping[str, str] | None = None, settings: Any = None) -> None:
        """(Re)collect the process's own secrets from env and settings."""
        if environ is None:
            environ = os.environ
        if settings is None:
            try:
                from app.core.config import get_settings

                settings = get_settings()
            except Exception:  # noqa: BLE001 — masking must never break startup
                settings = None
        values = secret_values_from_env(environ) | secret_values_from_settings(settings)
        hosts = mongo_host_values(environ.get("MONGODB_URI") or "")
        if settings is not None:
            hosts |= mongo_host_values(getattr(settings, "mongodb_uri", "") or "")
        with self._lock:
            self._static = values
            self._hosts = hosts
            self._loaded = True
            self._rebuild()

    def set_source(self, source_id: str, values: Iterable[str]) -> None:
        """Record the credentials of one data source (replacing earlier ones)."""
        new = frozenset(v for v in values if isinstance(v, str))
        with self._lock:
            if self._sources.get(source_id) == new:
                return
            self._sources[source_id] = new
            self._rebuild()

    def drop_source(self, source_id: str) -> None:
        with self._lock:
            if self._sources.pop(source_id, None) is not None:
                self._rebuild()

    def add(self, *values: str) -> None:
        """Register ad-hoc secret values (e.g. a credential resolved at runtime)."""
        new = {v for v in values if isinstance(v, str)} - self._extra
        if not new:
            return
        with self._lock:
            self._extra |= new
            self._rebuild()

    def _rebuild(self) -> None:
        raw: set[str] = set(self._static) | set(self._extra)
        for vals in self._sources.values():
            raw |= vals
        needles: set[str] = {h for h in self._hosts if len(h) >= MIN_SECRET_LEN}
        for v in raw:
            needles |= _variants(v)
        ordered = tuple(sorted(needles, key=len, reverse=True))
        # One C-level search answers "anything here at all?" for a short
        # string far faster than one `in` per needle; long strings keep the
        # per-needle scans, which beat a big alternation on large inputs.
        self._probe = re.compile("|".join(re.escape(n) for n in ordered)) if ordered else None
        self._min_len = min((len(n) for n in ordered), default=0)
        self._needles = ordered
        self._bneedles = tuple(n.encode("utf-8", "surrogatepass") for n in ordered)

    def _ensure_loaded(self) -> None:
        # Guarded: loading reads settings, which may log, which masks.
        if not self._loaded and not self._loading:
            self._loading = True
            try:
                self.load()
            finally:
                self._loading = False

    # -- masking ----------------------------------------------------------

    def mask_text(self, text: str) -> str:
        self._ensure_loaded()
        if not text or len(text) < MIN_SECRET_LEN or len(text) < self._min_len:
            return text
        probe = self._probe
        if probe is None:
            return text
        if len(text) <= _PROBE_MAX and probe.search(text) is None:
            return text
        for needle in self._needles:
            if needle in text:
                text = text.replace(needle, MASK)
        return text

    def mask_bytes(self, data: bytes, *, preserve_length: bool = False) -> bytes:
        """Mask *data*; with *preserve_length* each value becomes as many ``*``.

        Length-preserving masking is for a body whose ``content-length`` has
        already been promised (a streamed download).
        """
        self._ensure_loaded()
        if not data or len(data) < MIN_SECRET_LEN:
            return data
        for needle in self._bneedles:
            if needle in data:
                data = data.replace(needle, b"*" * len(needle) if preserve_length else MASK.encode())
        return data

    def mask(self, value: Any) -> Any:
        """*value* with every known secret replaced by ``****``, recursively.

        Returns the very same object when nothing matched, so callers can mask
        unconditionally without paying for copies of clean data.
        """
        self._ensure_loaded()
        if not self._needles:
            return value
        return self._mask(value)

    def _mask(self, value: Any) -> Any:
        if isinstance(value, str):
            return self.mask_text(value) if len(value) >= self._min_len else value
        if isinstance(value, dict):
            out: dict[Any, Any] | None = None
            for i, (k, v) in enumerate(value.items()):
                nk = self.mask_text(k) if isinstance(k, str) else k
                nv = self._mask(v)
                if out is None and (nk is not k or nv is not v):
                    # First change: copy what came before, then carry on.
                    out = dict(list(value.items())[:i])
                if out is not None:
                    out[nk] = nv
            if out is None:
                return value
            if type(value) is not dict:
                try:
                    return type(value)(out)
                except Exception:  # noqa: BLE001
                    return out
            return out
        if isinstance(value, (list, tuple)):
            items: list[Any] | None = None
            for i, v in enumerate(value):
                nv = self._mask(v)
                if items is None and nv is not v:
                    items = list(value[:i])
                if items is not None:
                    items.append(nv)
            if items is None:
                return value
            if isinstance(value, tuple):
                try:
                    return type(value)(*items) if hasattr(value, "_fields") else tuple(items)
                except Exception:  # noqa: BLE001
                    return tuple(items)
            return items
        if isinstance(value, (bytes, bytearray)):
            return self.mask_bytes(bytes(value))
        return value

    def contains_secret(self, text: str) -> bool:
        self._ensure_loaded()
        return any(n in text for n in self._needles)


_MASKER = SecretMasker()


def get_secret_masker() -> SecretMasker:
    return _MASKER


def mask_secrets(value: Any) -> Any:
    """Module-level shortcut for :meth:`SecretMasker.mask`."""
    try:
        return _MASKER.mask(value)
    except Exception:  # noqa: BLE001 — never fail the caller over masking
        logger.exception("secret masking failed")
        return value


def register_datasource(definition: Any) -> None:
    """Make a data source's stored credentials known to the masker."""
    try:
        source_id = getattr(definition, "id", None) or (
            definition.get("id") if isinstance(definition, Mapping) else None
        )
        if source_id:
            _MASKER.set_source(str(source_id), datasource_secret_values(definition))
    except Exception:  # noqa: BLE001
        logger.exception("failed to register data source credentials for masking")


def forget_datasource(source_id: str) -> None:
    _MASKER.drop_source(str(source_id))


# -- child process environments -------------------------------------------------

# What a child process (user/agent code) may inherit from the backend's env.
# Everything else -- in particular MONGODB_URI, API keys, tokens and signing
# secrets -- is left behind; a child that needs a credential gets it passed
# explicitly by the caller.
_CHILD_ENV_ALLOW = frozenset({
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "TZ",
    "TMPDIR", "TEMP", "TMP", "TERM", "PYTHONUNBUFFERED", "PYTHONIOENCODING",
    "SSL_CERT_FILE", "SSL_CERT_DIR", "REQUESTS_CA_BUNDLE", "NODE_EXTRA_CA_CERTS",
    "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
    "NODE_PATH", "NODE_ENV", "NODE_OPTIONS",
})


def child_env(extra: Mapping[str, str] | None = None,
              environ: Mapping[str, str] | None = None) -> dict[str, str]:
    """A minimal environment for a child process: allow-listed basics + *extra*."""
    base = os.environ if environ is None else environ
    env = {
        k: v for k, v in base.items()
        if (k in _CHILD_ENV_ALLOW or k.startswith("LC_")) and not is_secret_name(k)
    }
    if extra:
        env.update({k: str(v) for k, v in extra.items()})
    return env


# -- logging ------------------------------------------------------------------

_LOGGING_INSTALLED = False


def install_log_masking() -> None:
    """Mask known secrets in every log record (message, args and traceback).

    Done in the record factory rather than a handler filter so that it covers
    every handler -- uvicorn's included -- and records that are only created
    for enabled levels pay for it.
    """
    global _LOGGING_INSTALLED
    if _LOGGING_INSTALLED:
        return
    previous = logging.getLogRecordFactory()
    formatter = logging.Formatter()

    def factory(*args: Any, **kwargs: Any) -> logging.LogRecord:
        record = previous(*args, **kwargs)
        try:
            message = record.getMessage()
            masked = _MASKER.mask_text(message)
            if masked is not message and masked != message:
                record.msg, record.args = masked, ()
            if record.exc_info and not record.exc_text:
                text = formatter.formatException(record.exc_info)
                record.exc_text = _MASKER.mask_text(text)
            if record.stack_info:
                record.stack_info = _MASKER.mask_text(record.stack_info)
        except Exception:  # noqa: BLE001 — a log line must never raise
            pass
        return record

    logging.setLogRecordFactory(factory)
    _LOGGING_INSTALLED = True
