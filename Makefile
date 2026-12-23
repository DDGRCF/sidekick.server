# One cgroup per run. A second invocation fails instead of doubling the budget.
.NOTPARALLEL:
.PHONY: check verify fetch lock lock-update test docs fmt fmt-fix lint tree gen-frames release-build macos-bridge lab-build docker-prepare docker-test
.DEFAULT_GOAL := check

guard = systemd-run --user --scope --quiet --unit=sidekick-rust-build \
	-p MemoryHigh=1G -p MemoryMax=1536M -p MemorySwapMax=0 \
	-p CPUQuota=100% -p TasksMax=96 \
	nice -n 15 env CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 \
	RUST_TEST_THREADS=1 RAYON_NUM_THREADS=1 CMAKE_BUILD_PARALLEL_LEVEL=1
preview_flags = $(if $(filter 1,$(DESKTOP_PREVIEW)),--features desktop-preview)
check = cargo check --workspace --all-targets $(preview_flags) --frozen
fmt = cargo fmt --all -- --check
fmt-fix = cargo fmt --all
# 实验程序和容器测试二进制仍使用同一受限构建队列。
release-build = CARGO_PROFILE_RELEASE_CODEGEN_UNITS=32 CARGO_PROFILE_RELEASE_OPT_LEVEL=2 cargo build --release --bin sidekick-bridge --bin sidekick-relay $(preview_flags) --frozen
# 仅在受限 Linux 构建机使用预配置的 Apple 交叉工具链，不构建 Relay。
macos-bridge = { test -d "$$SDKROOT/System/Library/Frameworks" && test -n "$$CC_aarch64_apple_darwin" && test -n "$$CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"; } || { echo "需要 macOS SDK、Apple arm64 交叉编译器和链接器" >&2; exit 2; }; MACOSX_DEPLOYMENT_TARGET=14.0 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=32 CARGO_PROFILE_RELEASE_OPT_LEVEL=2 cargo build --release --target aarch64-apple-darwin --bin sidekick-bridge --frozen
lab-build = cargo build --bins --example oms_lab --example oms_pi $(preview_flags) --frozen
docker-prepare = cargo test --workspace --tests --lib --bins --no-run $(preview_flags) --frozen --message-format=json >target/docker-tests.jsonl
gen-frames = cargo run --frozen --example gen_frames && cargo fmt --all
lint = cargo clippy --workspace --all-targets $(preview_flags) --frozen -- -D warnings
test = cargo test --workspace $(preview_flags) --frozen
docs = cargo doc --workspace --no-deps --document-private-items $(preview_flags) --frozen
lock = cargo generate-lockfile --offline
# 仅当本地索引缺 sha2 0.11.3 时定向更新工作区包的缺失依赖并刷新索引，禁止无差别升级。
lock-update = cargo update -p sidekick-core
fetch = cargo fetch --locked
tree = cargo tree --workspace --frozen -e features
verify = $(fmt) && $(check) && $(lint) && $(test)

check fetch lock lock-update test fmt fmt-fix lint tree gen-frames release-build macos-bridge lab-build docker-prepare:
	@awk '/^MemAvailable:/ {ok=($$2 >= 3145728)} END {exit !ok}' /proc/meminfo || \
		{ echo "可用内存不足 3 GiB 或无法读取，已停止"; exit 1; }
	@$(guard) sh -ec '\
		cg=/sys/fs/cgroup$$(cut -d: -f3 /proc/self/cgroup); \
		test "$$(cat "$$cg/memory.max")" = 1610612736; \
		test "$$(cat "$$cg/memory.high")" = 1073741824; \
		test "$$(cat "$$cg/memory.swap.max")" = 0; \
		test "$$(cat "$$cg/cpu.max")" = "100000 100000"; \
		test "$$(cat "$$cg/pids.max")" = 96; \
		$(strip $($@)) || exit $$?; \
		echo "构建峰值（字节）"; cat "$$cg/memory.peak"'

# 文档阶段单独运行：rustdoc 峰值 RSS 约 1.47 GiB（实测，见 docs/build.md），
# 超过 MemoryHigh=1 GiB 后会被内核持续节流，在受限 scope 内 90 分钟也无法完成。
# 文档构建不执行项目代码，因此只保留 MemAvailable 检查，不使用构建 guard。
docs:
	@awk '/^MemAvailable:/ {ok=($$2 >= 3145728)} END {exit !ok}' /proc/meminfo || \
		{ echo "可用内存不足 3 GiB 或无法读取，已停止"; exit 1; }
	$(docs)

# 串行跑各受限阶段；docs 由上面不带 guard 的目标承担。
verify:
	@$(MAKE) --no-print-directory fmt
	@$(MAKE) --no-print-directory check
	@$(MAKE) --no-print-directory lint
	@$(MAKE) --no-print-directory test
	@$(MAKE) --no-print-directory docs

docker-test: docker-prepare
	@deploy/docker-test.sh
