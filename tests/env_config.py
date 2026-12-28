"""Central dotenv loader for zdirstat Python tests and fixtures.

Loads all variables from ``.env`` and ``.env.local`` in the repository root via
``python-dotenv`` with precedence (highest to lowest):
1. Process environment (``os.environ``)
2. ``.env.local`` in the repository root
3. ``.env`` in the repository root
"""

from __future__ import annotations

import os
from collections.abc import Mapping
from pathlib import Path

from dotenv import dotenv_values

DOTENV_FILES: tuple[str, str] = (".env", ".env.local")
TEST_PORT_ENV = "ZDIRSTAT_TEST_PORT"
DEFAULT_TEST_PORT = 18118
REPO_ROOT = Path(__file__).resolve().parent.parent


def load_dotenv_files(
    directory: Path = REPO_ROOT,
) -> tuple[dict[str, str], dict[str, Path]]:
    """Load all variables from ``.env`` and ``.env.local`` with per-key origin paths."""
    values: dict[str, str] = {}
    origins: dict[str, Path] = {}
    for filename in DOTENV_FILES:
        path = directory / filename
        if not path.is_file():
            continue
        for key, value in dotenv_values(path).items():
            if value is not None:
                values[key] = value
                origins[key] = path
    return values, origins


def load_env(
    base: Mapping[str, str] | None = None,
    directory: Path = REPO_ROOT,
) -> dict[str, str]:
    """Return all env vars merged as: process env > ``.env.local`` > ``.env``."""
    dotenv_vars, _ = load_dotenv_files(directory)
    process = os.environ if base is None else base
    return {**dotenv_vars, **process}


def _parse_port(raw: str, origin: str) -> int:
    text = raw.strip()
    try:
        value = int(text)
    except ValueError as exc:
        raise ValueError(
            f"invalid {TEST_PORT_ENV} from {origin}: expected an integer in 1..=65535"
        ) from exc
    if not (1 <= value <= 65535):
        raise ValueError(
            f"invalid {TEST_PORT_ENV} from {origin}: expected an integer in 1..=65535"
        )
    return value


def resolve_test_port(
    env: Mapping[str, str] | None = None,
    directory: Path = REPO_ROOT,
) -> int:
    """Resolve ``ZDIRSTAT_TEST_PORT`` from process env, ``.env.local``, or ``.env``."""
    process = os.environ if env is None else env
    if TEST_PORT_ENV in process:
        return _parse_port(process[TEST_PORT_ENV], "process environment")
    dotenv_vars, origins = load_dotenv_files(directory)
    if TEST_PORT_ENV in dotenv_vars:
        return _parse_port(dotenv_vars[TEST_PORT_ENV], str(origins[TEST_PORT_ENV]))
    return DEFAULT_TEST_PORT


def test_port() -> int:
    return resolve_test_port()


def test_endpoint() -> str:
    return f"http://127.0.0.1:{test_port()}"
