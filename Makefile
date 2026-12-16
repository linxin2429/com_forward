.PHONY: build test check probe-local probe-windows package test-live test-mux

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

package:
	cargo build --release --locked -p com-forward
	cargo build --release --locked -p com-forward-worker --target x86_64-unknown-linux-musl --target x86_64-pc-windows-gnu
	bash packaging/package.sh

test-mux:
	cargo test --locked -p com-forward --lib mux_over_pipes -- --ignored

test-live:
ifneq ($(origin HOST),command line)
	$(error 请显式指定已授权的 HOST 别名)
endif
	python3 -B tests/live.py
