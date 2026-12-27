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
SERVICE_NAME ?= zdirstat
RUN_AS ?=
SERVICE_CONFIG ?=
START_SERVICE ?= 1
BINARY ?=

CARGO_PROFILE := $(if $(filter 1,$(RELEASE)),release,debug)
INSTALL_BINARY = $(if $(strip $(BINARY)),$(BINARY),target/$(CARGO_PROFILE)/zdirstat$(EXE))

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
	@echo 'Options: DEBUG=$(DEBUG) RELEASE=$(RELEASE) PREFIX=$(PREFIX) DESTDIR=$(DESTDIR) SERVICE=$(SERVICE) RUN_AS=$(RUN_AS)'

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
	prefix='$(PREFIX)'; \
	destdir='$(DESTDIR)'; \
	service_scope='$(SERVICE)'; \
	service_name='$(SERVICE_NAME)'; \
	run_as='$(RUN_AS)'; \
	service_config='$(SERVICE_CONFIG)'; \
	start_service='$(START_SERVICE)'; \
	binary='$(INSTALL_BINARY)'; \
	if [ -z "$$(printf '%s' "$$prefix" | tr -d '[:space:]')" ]; then \
		printf 'Error: PREFIX is required.\n' >&2; \
		exit 1; \
	fi; \
	case "$$prefix" in /*) ;; *) printf 'Error: PREFIX must be an absolute path: %s\n' "$$prefix" >&2; exit 1 ;; esac; \
	case "$$prefix" in *[[:cntrl:]]*) printf 'Error: PREFIX cannot contain control characters.\n' >&2; exit 1 ;; esac; \
	if [ -n "$$destdir" ]; then \
		case "$$destdir" in *[[:cntrl:]]*) printf 'Error: DESTDIR cannot contain control characters.\n' >&2; exit 1 ;; esac; \
	fi; \
	if [ -n "$$service_scope" ]; then \
		case "$$service_scope" in system|user) ;; *) printf 'Error: invalid SERVICE scope: %s (expected system or user)\n' "$$service_scope" >&2; exit 1 ;; esac; \
		if [ -n "$$destdir" ]; then \
			printf 'Error: SERVICE cannot be combined with DESTDIR.\n' >&2; \
			exit 1; \
		fi; \
	fi; \
	elevated=0; \
	if [ -n "$${SUDO_USER:-}" ] || [ -n "$${DOAS_USER:-}" ]; then \
		elevated=1; \
	elif [ "$$(id -u 2>/dev/null || echo 1)" = "0" ] && [ -x "$$binary" ]; then \
		elevated=1; \
	fi; \
	if [ -z '$(strip $(BINARY))' ]; then \
		if [ "$$elevated" = "1" ] && [ "$(_EXPLICIT_MODE)" = "0" ]; then \
			if [ -x target/release/zdirstat$(EXE) ] && [ -x target/debug/zdirstat$(EXE) ]; then \
				if [ target/release/zdirstat$(EXE) -nt target/debug/zdirstat$(EXE) ]; then \
					binary="target/release/zdirstat$(EXE)"; \
				else \
					binary="target/debug/zdirstat$(EXE)"; \
				fi; \
			elif [ -x target/release/zdirstat$(EXE) ]; then \
				binary="target/release/zdirstat$(EXE)"; \
			elif [ -x target/debug/zdirstat$(EXE) ]; then \
				binary="target/debug/zdirstat$(EXE)"; \
			fi; \
		fi; \
		if [ "$$elevated" = "1" ]; then \
			if [ ! -x "$$binary" ]; then \
				printf 'Error: %s is not built. Run "make" (or "make build") first, then run "sudo make install".\n' "$$binary" >&2; \
				exit 1; \
			fi; \
		else \
			$(MAKE) build; \
		fi; \
	fi; \
	case "$$binary" in /*) ;; *) binary="$$(pwd -P)/$$binary" ;; esac; \
	if [ ! -f "$$binary" ] || [ ! -x "$$binary" ]; then \
		printf 'Error: built executable not found: %s. Run "make build" first.\n' "$$binary" >&2; \
		exit 1; \
	fi; \
	prefix_clean=$${prefix%/}; \
	destdir_clean=$${destdir%/}; \
	install_root="$${destdir_clean}$${prefix_clean}"; \
	bindir="$${install_root}/bin"; \
	systemd_system_dir="$${install_root}/lib/systemd/system"; \
	systemd_user_dir="$${install_root}/lib/systemd/user"; \
	target_binary="$${bindir}/zdirstat"; \
	target_system_unit="$${systemd_system_dir}/zdirstat.service"; \
	target_user_unit="$${systemd_user_dir}/zdirstat.service"; \
	umask 022; \
	mkdir -p "$$bindir"; \
	tmp=$$(mktemp "$$bindir/.zdirstat.XXXXXXXX"); \
	trap 'rm -f -- "$$tmp"' EXIT; \
	cp -- "$$binary" "$$tmp"; \
	chmod 755 "$$tmp"; \
	mv -f -- "$$tmp" "$$target_binary"; \
	trap - EXIT; \
	printf 'Installed %s\n' "$$target_binary"; \
	if [ "$$(uname -s)" = Linux ]; then \
		if [ -f service/systemd/zdirstat.service ]; then \
			mkdir -p "$$systemd_system_dir"; \
			tmp=$$(mktemp "$$systemd_system_dir/.zdirstat.XXXXXXXX"); \
			trap 'rm -f -- "$$tmp"' EXIT; \
			sed "s|/usr/local/lib/zdirstat|$${prefix_clean}/lib/zdirstat|g" service/systemd/zdirstat.service > "$$tmp"; \
			chmod 644 "$$tmp"; \
			mv -f -- "$$tmp" "$$target_system_unit"; \
			trap - EXIT; \
			printf 'Installed %s\n' "$$target_system_unit"; \
		fi; \
		if [ -f service/systemd/zdirstat-user.service ]; then \
			mkdir -p "$$systemd_user_dir"; \
			tmp=$$(mktemp "$$systemd_user_dir/.zdirstat.XXXXXXXX"); \
			trap 'rm -f -- "$$tmp"' EXIT; \
			cp -- service/systemd/zdirstat-user.service "$$tmp"; \
			chmod 644 "$$tmp"; \
			mv -f -- "$$tmp" "$$target_user_unit"; \
			trap - EXIT; \
			printf 'Installed %s\n' "$$target_user_unit"; \
		fi; \
	fi; \
	if [ -n "$$service_scope" ]; then \
		if [ -z "$$run_as" ] && [ "$$service_scope" = "system" ] && [ -f "/etc/systemd/system/$${service_name}.service" ]; then \
			existing_user=$$(sed -n 's/^User=//p' "/etc/systemd/system/$${service_name}.service" | head -n 1); \
			if [ -n "$$existing_user" ]; then run_as="$$existing_user"; fi; \
		fi; \
		set -- scripts/service.sh --install="$$service_scope" --name="$$service_name" --prefix="$$prefix" --binary="$$target_binary"; \
		if [ -n "$$run_as" ]; then set -- "$$@" --run-as="$$run_as"; fi; \
		if [ -n "$$service_config" ]; then set -- "$$@" --config="$$service_config"; fi; \
		sh "$$@"; \
		if [ "$$start_service" = "1" ]; then \
			sh scripts/service.sh --start --scope="$$service_scope" --name="$$service_name" --prefix="$$prefix"; \
		fi; \
	fi; \
	printf '\nInstall prefix: %s\n' "$$prefix"; \
	if [ -n "$$destdir" ]; then printf 'Staging DESTDIR: %s\n' "$$destdir"; fi; \
	printf 'Primary targets:\n  %s\n' "$$target_binary"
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
	@set -eu; \
	prefix='$(PREFIX)'; \
	destdir='$(DESTDIR)'; \
	service_scope='$(SERVICE)'; \
	service_name='$(SERVICE_NAME)'; \
	case "$$prefix" in /*) ;; *) printf 'Error: PREFIX must be an absolute path: %s\n' "$$prefix" >&2; exit 1 ;; esac; \
	case "$$prefix" in *[[:cntrl:]]*) printf 'Error: PREFIX cannot contain control characters.\n' >&2; exit 1 ;; esac; \
	if [ -n "$$destdir" ]; then \
		case "$$destdir" in *[[:cntrl:]]*) printf 'Error: DESTDIR cannot contain control characters.\n' >&2; exit 1 ;; esac; \
	fi; \
	prefix_clean=$${prefix%/}; \
	destdir_clean=$${destdir%/}; \
	install_root="$${destdir_clean}$${prefix_clean}"; \
	target_binary="$${install_root}/bin/zdirstat"; \
	systemd_system_dir="$${install_root}/lib/systemd/system"; \
	systemd_user_dir="$${install_root}/lib/systemd/user"; \
	target_system_unit="$${systemd_system_dir}/zdirstat.service"; \
	target_user_unit="$${systemd_user_dir}/zdirstat.service"; \
	if [ -n "$$service_scope" ]; then \
		case "$$service_scope" in system|user) ;; *) printf 'Error: invalid SERVICE scope: %s (expected system or user)\n' "$$service_scope" >&2; exit 1 ;; esac; \
		if [ -n "$$destdir" ]; then \
			printf 'Error: SERVICE cannot be combined with DESTDIR.\n' >&2; \
			exit 1; \
		fi; \
		set -- scripts/service.sh --remove --scope="$$service_scope" --name="$$service_name" --prefix="$$prefix"; \
		if [ -x "$$target_binary" ]; then set -- "$$@" --control-binary="$$target_binary"; fi; \
		sh "$$@"; \
	fi; \
	removed=0; \
	for path in "$$target_binary" "$$target_system_unit" "$$target_user_unit"; do \
		if [ -e "$$path" ] || [ -L "$$path" ]; then \
			rm -f -- "$$path"; \
			printf 'Removed %s\n' "$$path"; \
			removed=1; \
		fi; \
	done; \
	for dir in "$$systemd_system_dir" "$$systemd_user_dir" "$${install_root}/lib/systemd"; do \
		if [ -d "$$dir" ]; then rmdir "$$dir" 2>/dev/null || true; fi; \
	done; \
	if [ "$$removed" -eq 0 ]; then \
		printf 'Nothing to remove under %s\n' "$${install_root:-/}"; \
	else \
		printf 'Uninstall complete. Service configuration and index data were preserved.\n'; \
	fi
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
