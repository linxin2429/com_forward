.PHONY: build test check probe-local probe-windows

build:
	cargo build --workspace --locked

test:
	cargo test --workspace --locked

check:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --locked -- -D warnings
	$(MAKE) test

probe-local:
	cargo build -p com-forward-worker --example b1-probe --locked
	python3 -B tests/test_b1.py
	python3 tests/b1.py "$${CARGO_TARGET_DIR:-target}/debug/examples/b1-probe"

probe-windows:
	cargo build -p com-forward-worker --example b1-probe --target x86_64-pc-windows-gnu --locked
