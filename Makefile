.PHONY: fmt fmt-rust fmt-prettier fmt-check

fmt: fmt-rust fmt-prettier

fmt-rust:
	@if [ -f Cargo.toml ]; then cargo fmt --all; fi

fmt-prettier:
	pnpm fmt

fmt-check:
	@if [ -f Cargo.toml ]; then cargo fmt --all -- --check; fi
	pnpm fmt:check
