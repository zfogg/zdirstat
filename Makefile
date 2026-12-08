DEBUG ?= 1

.PHONY: build format format-check setup lint test test-extensive test-benchmarks

build:
ifeq ($(DEBUG),1)
	cargo build --locked --workspace
else ifeq ($(DEBUG),0)
	cargo build --locked --workspace --release
else
	$(error DEBUG must be 0 or 1)
endif

format:
	dprint fmt

format-check:
	dprint check

setup:
	rustup toolchain install stable --profile minimal --component rustfmt --component clippy --no-self-update
	git submodule update --init --recursive --depth 1
ifeq ($(OS),Windows_NT)
	powershell.exe -NoProfile -File deps/dprint-pre-commit/scripts/install.ps1 --variant dprint
else
	sh deps/dprint-pre-commit/scripts/install.sh --variant=dprint
endif

lint:
	cargo clippy --locked --workspace --all-targets -- -D warnings

test:
	cargo test --locked --workspace

test-extensive:
	cargo test --locked --workspace --lib --bins --tests -- --ignored extensive::

test-benchmarks:
	cargo test --locked --workspace --release --lib --bins --tests -- --ignored benchmark::
