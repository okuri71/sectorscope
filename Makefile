# SectorScope — common tasks.
# Usage: make <target>

CARGO ?= cargo

.PHONY: all build release test selftest check fmt clippy run run-cli gui devices health clean docs

all: build

build:
	$(CARGO) build

release:
	$(CARGO) build --release

test:
	$(CARGO) test -p sectorscope-core

selftest:
	$(CARGO) run -q -p sectorscope-cli -- selftest

check:
	$(CARGO) check --workspace

fmt:
	$(CARGO) fmt --all

clippy:
	$(CARGO) clippy --workspace -- -D warnings

# GUI (raw devices need sudo)
run: gui

gui: build
	WINIT_UNIX_BACKEND=x11 ./target/debug/sectorscope

# CLI
run-cli:
	$(CARGO) run -q -p sectorscope-cli --

devices:
	$(CARGO) run -q -p sectorscope-cli -- devices

health:
	$(CARGO) run -q -p sectorscope-cli -- health

docs:
	@echo "Documentation: docs/README.md"
	@ls docs

clean:
	$(CARGO) clean
