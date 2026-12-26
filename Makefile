.DEFAULT_GOAL := build

export CARGO_HOME := $(CURDIR)/.cargo-home
BIN := target/release/adapack

.PHONY: all build test check benchmark help
all: build

build:
	cargo build --release --locked --bin adapack

test:
	cargo test --locked --workspace

check:
	cargo check --locked --workspace

benchmark: build
	python3 benchmarks/bench.py

help:
	@echo "make build      Build the multi-file compressor"
	@echo "make test       Run the multi-file and shared codec tests"
	@echo "make check      Check the Rust workspace"
	@echo "make benchmark  Run the synthetic multi-file benchmark"
	@echo "Binary: $(BIN)"
