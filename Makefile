.PHONY: setup fmt fmt-rust fmt-prettier fmt-check check test test-package lint feature-check doc supply-chain ci

setup:
	pnpm install
	cargo install cargo-deny --version 0.21.0 --locked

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

test-package:
	python3 scripts/test_package_desktop.py

lint:
	cargo clippy --workspace --all-targets --locked -- -D warnings

feature-check:
	cargo metadata --locked --format-version 1 > /dev/null
	python3 scripts/check_features.py
	git diff --check
	git diff --exit-code

doc:
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

supply-chain:
	cargo deny check advisories licenses bans sources
	git diff --check
	git diff --exit-code

ci: fmt-check check test test-package lint feature-check doc supply-chain
