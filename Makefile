DEBUG ?= 1
PREFIX ?= /usr/local
DESTDIR ?=
SERVICE ?=

ifeq ($(origin DEBUG),file)
INSTALL_DEBUG = 0
else
INSTALL_DEBUG = $(DEBUG)
endif

ifeq ($(INSTALL_DEBUG),1)
INSTALL_BINARY = target/debug/zdirstat
else
INSTALL_BINARY = target/release/zdirstat
endif

ifeq ($(OS),Windows_NT)
TEST_THREADS ?= $(shell powershell.exe -NoProfile -Command "[Math]::Max(4, [Environment]::ProcessorCount - 1)")
else
TEST_THREADS ?= $(shell \
	cores=$$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.logicalcpu 2>/dev/null || echo 1); \
	threads=$$((cores - 1)); \
	if [ "$$threads" -lt 4 ]; then threads=4; fi; \
	echo "$$threads")
endif

TEST_FLAGS = -Z unstable-options --test-threads $(TEST_THREADS) --shuffle --format pretty

.PHONY: build install uninstall format format-check setup lint typecheck test test-python test-extensive benchmark

build:
ifeq ($(DEBUG),1)
	cargo build --locked --workspace
else ifeq ($(DEBUG),0)
	cargo build --locked --workspace --release
else
	$(error DEBUG must be 0 or 1)
endif

install:
	$(MAKE) build DEBUG=$(INSTALL_DEBUG)
	sh scripts/install.sh --prefix="$(PREFIX)" $(if $(DESTDIR),--destdir="$(DESTDIR)") --binary="$(INSTALL_BINARY)" $(if $(SERVICE),--service="$(SERVICE)")

uninstall:
	sh scripts/uninstall.sh --prefix="$(PREFIX)" $(if $(DESTDIR),--destdir="$(DESTDIR)") $(if $(SERVICE),--service="$(SERVICE)")

format:
	dprint fmt
	uv run --directory tests ruff format

format-check:
	dprint check
	uv run --directory tests ruff format --check

setup:
	rustup toolchain install nightly --profile minimal --component rustfmt --component clippy --no-self-update
	git submodule update --init --recursive --depth 1
ifeq ($(OS),Windows_NT)
	powershell.exe -NoProfile -File deps/dprint-pre-commit/scripts/install.ps1 --variant dprint
else
	sh deps/dprint-pre-commit/scripts/install.sh --variant=dprint
endif

lint:
	cargo clippy --locked --workspace --all-targets -- -D warnings
	uv run --directory tests ruff check

typecheck:
	uv run --directory tests ty check

test:
	cargo test --locked --workspace -- $(TEST_FLAGS)

test-python:
	uv run --directory tests pytest

test-extensive:
	cargo test --locked --workspace --lib --bins --tests -- $(TEST_FLAGS) --ignored extensive::

benchmark:
	cargo bench --locked --workspace --features benchmarks --bench "*" -- $(TEST_FLAGS)
