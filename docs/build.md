# 低内存构建与故障处理

## macOS Bridge 交叉构建

在具备下述工具的 Linux 构建机运行 `make macos-bridge`。沿用现有 cgroup、单任务和离线锁文件限制，只构建 sidekick-bridge。需要 1.100.1 工具链的 aarch64-apple-darwin 标准库、可用的 macOS SDK 和 Apple 交叉工具链。SDKROOT 指向 SDK 根目录，CC_aarch64_apple_darwin 和 CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER 指向已配置 SDK 和目标架构的 C 编译器及链接器，另按工具链设置 AR_aarch64_apple_darwin。目标系统 14.0。未准备 SDK 时明确失败。不会运行 macOS 二进制或部署服务。

## 唯一日常入口

在 Linux 仓库根目录使用 GNU Make、systemd 用户管理器和 cgroup v2。Rust 1.100.1、rustfmt、Clippy 需预先就绪。先运行 `rustup component list --toolchain 1.100.1 --installed` 查看组件。禁用编辑器后台全工作区检查和保存时自动构建。CI 也要设置同等限制，缺少隔离能力时停止。

| 任务 | 命令 | 用途 |
|---|---|---|
| 日常 | `make check` | 静态检查全部目标，优先使用 |
| 发布 | `make release-build` | 离线生成 target/release 下的 sidekick-bridge 和 sidekick-relay。使用 32 个代码生成单元分批优化，沿用统一的单任务及内存限制，不启动服务 |
| 格式 | `make fmt` | 只检查，按差异编辑源码 |
| 依赖审查 | `make tree` | 显示本机构建的依赖与功能开关，不联网 |
| 质量 | `make lint` | Clippy，警告即失败 |
| 测试 | `make test` | 串行测试与 doctest |
| Rig 定向回归 | `make rig-test` | 运行服务商回环、工具批次、工作记忆和协调器单元测试。需要 /usr/bin/curl，常规 make test 也会执行。 |
| Rig 实测程序 | `make lab-build` | 随其他实验程序构建 [rig_provider 示例](verification.md#rig-工具循环)。构建和常规测试均不调用真实模型。 |
| 记忆评测 | `make rig-eval` | 单独运行 [docklet-hindsight](../crates/hindsight/README.md) 库测试与内置小型语料检查。主仓 `./scripts/rig-eval` 准备临时数据、执行三档召回并汇总分数 |
| BGE 资源 | 主仓运行 `./scripts/rig-model` | 首次测试、隔离测试或运行 Bridge 前准备[固定资源](../crates/hindsight/assets/README.md)，约 128 MiB。已缓存时可加 `--offline`。受限 Make 任务不下载模型 |
| 文档 | `make docs` | 构建项目文档，跳过依赖文档。与其他阶段共用 2 GiB 软阈值和 3 GiB 硬上限 |
| 交接 | `make verify` | 依次检查格式、编译、Clippy、测试和文档，首个失败即停止 |
| 依赖 | `make lock`、`make fetch` | 仅在有意改依赖时离线生成锁并审查差异，再按锁下载 |
| 定向锁更新 | `make lock-update` | 仅当本地索引缺新包时，在同一 scope 内定向更新 `sidekick-core` 并刷新索引，禁止无差别升级已有依赖 |

日常验证使用 --frozen，禁止隐式改锁和联网解析。缺少新包的索引时，先审查依赖，再为本次变更新增受同一 guard 约束的定向锁更新任务（当前为 `lock-update = cargo update -p sidekick-core`，须先离线 `make lock` 失败并记录，再定向更新、`make fetch`、`make tree` 审查）。不得删除锁文件或无差别升级。测试本身仍需隔离网络并使用本地模拟。

## 工具链必须显式命中 1.100.1

`rust-toolchain.toml` 固定 1.100.1，但只有 `~/.cargo/bin` 在 `PATH` 前面时才会通过 rustup 命中；否则会落到系统包（本机为 `/usr/bin/rustc` 1.100.0），构建直接以 `sidekick-core@0.0.0 requires rustc 1.100.1` 失败。命令行里先确认再跑：

```sh
export PATH="$HOME/.cargo/bin:$PATH"
rustc --version   # 必须是 1.100.1
```

另外 `make verify 2>&1 | tail` 这类管道会把失败藏起来（退出码取的是 `tail`）。需要结论时用 `set -o pipefail`，或直接看 `$?`，不要只看最后几行输出。

## 资源预算

- 启动前 MemAvailable 至少 3 GiB。不足就暂停。每次只启动一个 make，固定 scope 名防止第二次并发。
- CPUQuota 为单核总量，nice 15，最多 96 个任务。Cargo 作业、测试线程、Rayon、CMake 并行为 1。开发构建关闭调试信息与增量编译，依赖默认使用单代码生成单元。sidekick-core 开发和测试按 16 个代码生成单元拆分，降低 LLVM 单次处理量，仍限制单 Cargo 作业和单核总量。关闭发布 LTO。sidekick-core 的 release 配置只在发布时裁剪符号表，保留未裁剪的开发构建用于调试。Linux x86_64 使用工具链默认 LLD 的单线程链接选项。
- rig-core 固定使用 64 个代码生成单元，发布优化级别为 1。开发与测试保留默认调试断言和溢出检查。
- 包括文档在内的所有阶段使用 MemoryHigh 2 GiB、MemoryMax 3 GiB，MemorySwapMax 为 0。限制覆盖本次命令和其子进程。超限可能结束构建。任务在编译前读取实际 cgroup 限值，不满足就退出。
- 这些限制只作用于 Make 入口。裸 Cargo、IDE、另开终端运行的服务不会自动继承。测试时不同时运行 Android 构建、Go 基准或其他大型任务。

## 观察和处理

耗时任务在后台运行，使用唯一日志名并保留退出状态。

```sh
log=$(mktemp /tmp/sidekick-rust-verify.XXXXXX)
make verify >"$log" 2>&1 &
job=$!
echo "$job $log"
# 运行中查看，结束后 scope 会消失
systemctl --user show sidekick-rust-build.scope -p MemoryCurrent -p MemoryPeak -p TasksCurrent -p ControlGroup
# 在同一 shell 中收取结果
wait "$job"
```

需要中止时只停止自己创建的 `sidekick-rust-build.scope`。禁止清系统缓存、关闭系统 swap、调整全局 OOM 参数或停掉用户的 Agent。

1. 记录最后一个目标、错误、可用内存、峰值与退出码。137 只说明进程被杀，结合 cgroup 的 memory.events 和日志判断是否 OOM。
2. 若已存在 scope，等待原任务完成。若 systemd、控制器、链接器或权限不可用，先修环境，不回退为无上限编译。
3. 内存超限先减少默认 features、按包拆测试、移除重复代码生成，必要时拆分过大的模块。为定向检查增加沿用 guard 的 Make 目标。只在做出调整后重试。
4. 同样限制下仍失败就记录阻塞。禁止自动提高上限、反复 clean 或切到 release 碰运气。

## 文档阶段的内存限制

旧的 1 GiB 软阈值曾导致 rustdoc 持续回收内存，文档构建一度单独豁免。现在 `make docs` 和编译使用相同的 `sidekick-rust-build.scope` 配置，并在运行前核对软硬上限。

如果文档生成超限，停止验证并保留证据。不要调高硬上限、绕过 scope 或跳过文档阶段。优先拆分生成代码或缩小单次文档编译的范围。

## Linux 桌面预览（可选）

在 Fedora 上编译时需要 glib2-devel、gstreamer1-devel、gstreamer1-plugins-base-devel、gstreamer1-plugins-bad-free-devel。运行时需要用户图形会话中的 XDG Desktop Portal 与 ScreenCast 后端、PipeWire、pipewire-gstreamer、gstreamer1-plugins-base、gstreamer1-plugins-good、gstreamer1-plugins-bad-free 和 libnice-gstreamer1。使用包含 gstreamer1-plugins-bad-free-libs 的新版 deploy/Dockerfile.tests 镜像做隔离验证。

在 server 目录执行 `DESKTOP_PREVIEW=1 make verify`，根目录执行 `DESKTOP_PREVIEW=1 ./scripts/update bridge --build-only`。未设变量时保留无图形库的原构建。启用后只有 sidekick-bridge 使用媒体库，不需要第二个守护进程。编译功能不会自动共享。键鼠控制另需桌面环境提供 RemoteDesktop 的 KEYBOARD、POINTER 权限、嵌入指针的 ScreenCast 模式和 GStreamer sctpenc、sctpdec。首次在电脑上选择 1 到 4 个共享来源。桌面环境决定可选数量及是否允许记住授权。仅测试时可以手动运行 `target/debug/sidekick-bridge desktop-preview-worker --test-pattern`，保持标准输入打开，读取一行 JSON 字符串 offer，再写入一行 JSON 字符串 answer。关闭输入终止。

手机支持 H.264 且 GStreamer 能用 nvh264enc 完成实际编码时优先使用 NVENC。若系统提供 cudaupload、cudaconvertscale 和可用的 CUDA 运行库，将先实测合成帧的显存缩放、转色和编码。失败时改用 CPU 缩放搭配 NVENC。可用 `gst-inspect-1.0 nvh264enc` 查看本机插件，缺少插件时自动走 VP8，不要求安装 NVIDIA 驱动。调试命令在 --test-pattern 后加 --h264 可探测并验证硬编。
