.PHONY: fmt fmt-rust fmt-prettier fmt-check check test lint ci

fmt: fmt-rust fmt-prettier

fmt-rust:
	cargo fmt --all

fmt-prettier:
	pnpm fmt

fmt-check:
	cargo fmt --all -- --check
	pnpm fmt:check

check:
	cargo check --workspace

test:
	cargo test --workspace

lint:
	cargo clippy --workspace --all-targets -- -D warnings

ci: fmt-check check test lint
