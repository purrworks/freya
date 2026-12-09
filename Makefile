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
	cargo check --workspace --locked

test:
	cargo test --workspace --locked

lint:
	cargo clippy --workspace --all-targets --locked -- -D warnings

ci: fmt-check check test lint
