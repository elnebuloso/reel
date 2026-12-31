.DEFAULT_GOAL := help
.PHONY: help build dist test lint fmt bench

help:  ## Show this list of targets
	@grep -E '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-14s\033[0m %s\n", $$1, $$2}'

build:  ## Build the release binary target/release/reel
	cargo build --release --locked

dist:  ## Build the static amd64 binary a release ships into dist/, VERSION=v1.2.3 sets its version
	scripts/dist.sh

test:  ## Run the test suite
	cargo test --locked
	scripts/test-install.sh

lint:  ## Check formatting and lint rules
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings

fmt:  ## Format the code
	cargo fmt

bench:  ## Time reel against ffmpeg on a free film and compare what both find in damaged ones
	scripts/bench.sh
