_RAW_DEBUG := $(strip $(DEBUG))
_RAW_RELEASE := $(strip $(RELEASE))

ifneq ($(_RAW_DEBUG),)
ifeq ($(filter 0 1,$(_RAW_DEBUG)),)
$(error DEBUG must be 0 or 1 (got '$(DEBUG)'))
endif
endif
ifneq ($(_RAW_RELEASE),)
ifeq ($(filter 0 1,$(_RAW_RELEASE)),)
$(error RELEASE must be 0 or 1 (got '$(RELEASE)'))
endif
endif
ifneq ($(_RAW_DEBUG),)
ifneq ($(_RAW_RELEASE),)
ifeq ($(_RAW_DEBUG),$(_RAW_RELEASE))
$(error Conflicting build flags: DEBUG=$(_RAW_DEBUG) and RELEASE=$(_RAW_RELEASE) cannot both be $(_RAW_DEBUG))
endif
endif
endif

ifneq ($(_RAW_DEBUG),)
_EXPLICIT_MODE := 1
IS_DEBUG := $(_RAW_DEBUG)
else ifneq ($(_RAW_RELEASE),)
_EXPLICIT_MODE := 1
IS_DEBUG := $(if $(filter 1,$(_RAW_RELEASE)),0,1)
else
_EXPLICIT_MODE := 0
IS_DEBUG := 1
endif
IS_RELEASE := $(if $(filter 1,$(IS_DEBUG)),0,1)
DEBUG := $(IS_DEBUG)
RELEASE := $(IS_RELEASE)

ifeq ($(OS),Windows_NT)
UNAME_S ?= Windows_NT
UNAME_M ?= $(PROCESSOR_ARCHITECTURE)
EXE := .exe
else
UNAME_S ?= $(shell uname -s)
UNAME_M ?= $(shell uname -m)
EXE :=
endif

HOMEBREW_PREFIX_CANDIDATE ?= /opt/homebrew
ifneq ($(strip $(SUDO_USER)$(DOAS_USER)),)
IS_ELEVATED := 1
else ifneq ($(UNAME_S),Windows_NT)
ifeq ($(shell id -u 2>/dev/null),0)
IS_ELEVATED := 1
else
IS_ELEVATED := 0
endif
else
IS_ELEVATED := 0
endif

ifeq ($(UNAME_S),Windows_NT)
DEFAULT_PREFIX :=
else ifeq ($(IS_ELEVATED),1)
ifeq ($(UNAME_S),Darwin)
ifneq ($(wildcard $(HOMEBREW_PREFIX_CANDIDATE)),)
DEFAULT_PREFIX := $(HOMEBREW_PREFIX_CANDIDATE)
else ifeq ($(UNAME_M),arm64)
DEFAULT_PREFIX := $(HOMEBREW_PREFIX_CANDIDATE)
else
DEFAULT_PREFIX := /usr/local
endif
else
DEFAULT_PREFIX := /usr
endif
else
DEFAULT_PREFIX := $(HOME)/.local
endif

ifeq ($(origin prefix),command line)
ifneq ($(origin PREFIX),command line)
PREFIX := $(prefix)
endif
endif
ifneq ($(strip $(PREFIX)),)
else ifneq ($(strip $(prefix)),)
PREFIX := $(prefix)
else
PREFIX := $(DEFAULT_PREFIX)
endif
DESTDIR ?=
SERVICE ?=

CARGO_PROFILE := $(if $(filter 1,$(RELEASE)),release,debug)
INSTALL_BINARY = target/$(CARGO_PROFILE)/zdirstat$(EXE)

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

.DEFAULT_GOAL := all

.PHONY: all build install uninstall help format format-check setup lint typecheck test test-python test-extensive benchmark

all: build

help:
	@echo 'Targets: all build install uninstall format format-check setup lint typecheck test test-python test-extensive benchmark help'
	@echo 'Options: DEBUG=$(DEBUG) RELEASE=$(RELEASE) PREFIX=$(PREFIX) DESTDIR=$(DESTDIR) SERVICE=$(SERVICE)'

build:
ifeq ($(RELEASE),1)
	cargo build --locked --workspace --release
else
	cargo build --locked --workspace
endif

ifeq ($(UNAME_S),Windows_NT)
install:
ifeq ($(strip $(PREFIX)),)
	$(error PREFIX is required on Windows (for example: make install PREFIX=C:/path/to/install))
endif
	$(MAKE) build
	@set -eu; \
	prefix_clean='$(PREFIX)'; prefix_clean=$${prefix_clean%/}; \
	destdir_clean='$(DESTDIR)'; destdir_clean=$${destdir_clean%/}; \
	if [ -n "$$destdir_clean" ]; then \
		case "$$prefix_clean" in /*) install_root="$$destdir_clean$$prefix_clean" ;; *) install_root="$$destdir_clean/$$prefix_clean" ;; esac; \
	else \
		install_root="$$prefix_clean"; \
	fi; \
	mkdir -p "$$install_root/bin"; \
	cp "$(INSTALL_BINARY)" "$$install_root/bin/zdirstat$(EXE)"; \
	printf '\nInstall prefix: %s\n' "$(PREFIX)"; \
	if [ -n "$(DESTDIR)" ]; then printf 'Staging DESTDIR: %s\n' "$(DESTDIR)"; fi; \
	printf 'Primary targets:\n  %s\n' "$$install_root/bin/zdirstat$(EXE)"
else
install:
	@set -eu; \
	if [ -z "$(strip $(PREFIX))" ]; then \
		printf 'Error: PREFIX is required.\n' >&2; \
		exit 1; \
	fi; \
	binary="$(INSTALL_BINARY)"; \
	elevated=0; \
	if [ -n "$${SUDO_USER:-}" ] || [ -n "$${DOAS_USER:-}" ]; then \
		elevated=1; \
	elif [ "$$(id -u 2>/dev/null || echo 1)" = "0" ] && [ -x "$$binary" ]; then \
		elevated=1; \
	fi; \
	if [ "$$elevated" = "1" ] && [ ! -x "$$binary" ] && [ "$(_EXPLICIT_MODE)" = "0" ]; then \
		for candidate in target/release/zdirstat$(EXE) target/debug/zdirstat$(EXE); do \
			if [ -x "$$candidate" ]; then \
				binary="$$candidate"; \
				break; \
			fi; \
		done; \
	fi; \
	if [ "$$elevated" = "1" ]; then \
		if [ ! -x "$$binary" ]; then \
			printf 'Error: %s is not built. Run "make" first, then run "sudo make install".\n' "$$binary" >&2; \
			exit 1; \
		fi; \
	else \
		$(MAKE) build; \
	fi; \
	sh scripts/install.sh --prefix="$(PREFIX)" $(if $(DESTDIR),--destdir="$(DESTDIR)") --binary="$$binary" $(if $(SERVICE),--service="$(SERVICE)"); \
	prefix_clean='$(PREFIX)'; prefix_clean=$${prefix_clean%/}; \
	destdir_clean='$(DESTDIR)'; destdir_clean=$${destdir_clean%/}; \
	if [ -n "$$destdir_clean" ]; then \
		case "$$prefix_clean" in /*) install_root="$$destdir_clean$$prefix_clean" ;; *) install_root="$$destdir_clean/$$prefix_clean" ;; esac; \
	else \
		install_root="$$prefix_clean"; \
	fi; \
	printf '\nInstall prefix: %s\n' "$(PREFIX)"; \
	if [ -n "$(DESTDIR)" ]; then printf 'Staging DESTDIR: %s\n' "$(DESTDIR)"; fi; \
	printf 'Primary targets:\n  %s\n' "$$install_root/bin/zdirstat$(EXE)"
endif

uninstall:
ifeq ($(strip $(PREFIX)),)
	$(error PREFIX is required (for example: make uninstall PREFIX=C:/path/to/install))
endif
ifeq ($(UNAME_S),Windows_NT)
	@set -eu; \
	prefix_clean='$(PREFIX)'; prefix_clean=$${prefix_clean%/}; \
	destdir_clean='$(DESTDIR)'; destdir_clean=$${destdir_clean%/}; \
	if [ -n "$$destdir_clean" ]; then \
		case "$$prefix_clean" in /*) install_root="$$destdir_clean$$prefix_clean" ;; *) install_root="$$destdir_clean/$$prefix_clean" ;; esac; \
	else \
		install_root="$$prefix_clean"; \
	fi; \
	rm -f "$$install_root/bin/zdirstat$(EXE)"
else
	sh scripts/uninstall.sh --prefix="$(PREFIX)" $(if $(DESTDIR),--destdir="$(DESTDIR)") $(if $(SERVICE),--service="$(SERVICE)")
endif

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
