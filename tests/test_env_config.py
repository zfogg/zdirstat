"""Unit tests for central python-dotenv loading (.env + .env.local) and test port."""

from __future__ import annotations

from pathlib import Path

import pytest

from env_config import (
    DEFAULT_TEST_PORT,
    TEST_PORT_ENV,
    load_dotenv_files,
    load_env,
    resolve_test_port,
)


def test_load_env_covers_all_vars_across_dotenv_and_dotenv_local(
    tmp_path: Path,
) -> None:
    (tmp_path / ".env").write_text(
        "SHARED=from-env\nONLY_ENV=alpha\nZDIRSTAT_TEST_PORT=19001\n",
        encoding="utf-8",
    )
    (tmp_path / ".env.local").write_text(
        "SHARED=from-local\nONLY_LOCAL=beta\nZDIRSTAT_TEST_PORT=19002\n",
        encoding="utf-8",
    )

    values, origins = load_dotenv_files(tmp_path)
    assert values["SHARED"] == "from-local"
    assert origins["SHARED"].name == ".env.local"
    assert values["ONLY_ENV"] == "alpha"
    assert origins["ONLY_ENV"].name == ".env"
    assert values["ONLY_LOCAL"] == "beta"
    assert origins["ONLY_LOCAL"].name == ".env.local"

    merged = load_env(base={"SHARED": "from-process"}, directory=tmp_path)
    assert merged["SHARED"] == "from-process"
    assert merged["ONLY_ENV"] == "alpha"
    assert merged["ONLY_LOCAL"] == "beta"
    assert merged[TEST_PORT_ENV] == "19002"


def test_defaults_when_unset(tmp_path: Path) -> None:
    assert resolve_test_port(env={}, directory=tmp_path) == DEFAULT_TEST_PORT


def test_precedence_process_over_env_local_over_env(tmp_path: Path) -> None:
    (tmp_path / ".env").write_text(f"{TEST_PORT_ENV}=19001\n", encoding="utf-8")
    assert resolve_test_port(env={}, directory=tmp_path) == 19001

    (tmp_path / ".env.local").write_text(
        f"export {TEST_PORT_ENV}='19002'\n", encoding="utf-8"
    )
    assert resolve_test_port(env={}, directory=tmp_path) == 19002

    assert resolve_test_port(env={TEST_PORT_ENV: "19003"}, directory=tmp_path) == 19003


@pytest.mark.parametrize("bad_value", ["", "0", "65536", "not-a-port"])
def test_invalid_values_report_origin(tmp_path: Path, bad_value: str) -> None:
    with pytest.raises(ValueError, match="process environment"):
        resolve_test_port(env={TEST_PORT_ENV: bad_value}, directory=tmp_path)

    env_local = tmp_path / ".env.local"
    env_local.write_text(f"{TEST_PORT_ENV}={bad_value}\n", encoding="utf-8")
    with pytest.raises(ValueError, match=r"\.env\.local"):
        resolve_test_port(env={}, directory=tmp_path)
