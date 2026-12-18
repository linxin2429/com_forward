.PHONY: build test check probe-local probe-windows package marketplace test-live test-mux

build:
	cargo build --workspace --locked

test:
	cargo test --workspace --locked

check:
	bash packaging/check-version.sh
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
	# 分开构建服务和 Worker，避免依赖特性合并后改变 Worker 内容。
	cargo build --release --locked -p com-forward --target x86_64-unknown-linux-musl
	cargo build --release --locked -p com-forward-worker --target x86_64-unknown-linux-musl --target x86_64-pc-windows-gnu
	bash packaging/package.sh

# 生成 dist 分支内容，即带服务发布包的插件市场。
marketplace: package
	rm -rf "$${CARGO_TARGET_DIR:-target}/marketplace"
	bash packaging/marketplace.sh "$${CARGO_TARGET_DIR:-target}/dist/com-forward-$$(bash packaging/check-version.sh)-linux-x64.tar.gz" "$${CARGO_TARGET_DIR:-target}/marketplace"

test-mux:
	cargo test --locked -p com-forward --lib mux_over_pipes -- --ignored

test-live:
ifneq ($(origin HOST),command line)
	$(error 请显式指定已授权的 HOST 别名)
endif
	python3 -B tests/live.py
