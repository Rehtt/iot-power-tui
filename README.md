# IoT Power TUI

**用终端观察 IoT Power CC 的电压、电流与功率，支持本地采集与局域网远程查看。**

基于 Rust 和 ratatui 的 CC 上位机，支持原生 USB 数据采集、实时趋势图及 SQLite 存储。无需厂商 SDK DLL，也可以使用模拟数据体验界面。

![实时电流趋势与测量信息](docs/images/tui-overview.png)

*界面图片由合成数据通过 ratatui 测试后端渲染，不包含真实设备采集数据。终端字体和配色可能影响实际显示效果。*

## 功能

- **原生 CC USB 接入**：自动读取设备校准，支持按序列号选择设备。
- **实时趋势图**：切换电压、电流、功率，查看最近 10、30 或 60 秒的数据。
- **保留尖峰**：同时展示平均趋势与最小/最大值包络，自动缩放纵轴和单位。
- **明确的数据去留**：采集时暂存，退出选择保存、不保存或取消；支持一次启动中的多个采集会话。
- **可追溯的采集记录**：保存校准信息、原始帧、样本与包序号，记录丢包及会话完整性。
- **Service / Client**：服务端持续入库，多客户端 TUI 实时查看，可下载当前或历史会话 SQLite。
- **无需设备也能开发**：提供 mock、JSONL 回放和串口 JSONL 输入。

> CC 使用原生 USB bulk（VID `1209` / PID `7301`），不会作为普通串口连接。`--port` 仅适用于自行提供的串口 JSONL 数据源。

## 快速开始

### 环境要求

- Rust stable 工具链，建议使用当前稳定版本。
- C 编译器、make、pkg-config；SQLite 和 libusb 使用 bundled/vendored 源码构建。
- UTF-8 终端及支持中文、Braille 字符的字体。建议至少 **100 列 × 30 行**；最小布局为 48 列 × 16 行。

获取源码后，在仓库根目录运行：

```bash
# 无需硬件，先体验界面
cargo run -- --mock

# 编译优化版本
cargo build --release --locked

# 列出 CC 设备及其序列号
./target/release/iot-power-tui --list-devices

# 连接 CC；Linux 用户请先完成下方 USB 权限配置
./target/release/iot-power-tui --usb
```

多个 CC 同时连接时，必须通过序列号选择：

```bash
./target/release/iot-power-tui --usb --device '<SERIAL>' --db ./data/capture.db
```

本地 TUI 要求显式选择且只选择一个数据源。`--db` 的默认值为 `./data/iot-power.db`，它是**最终保存目标**，只有确认保存后才写入。

## Service / Client 模式

在连接 CC 的主机上运行服务，无终端界面，默认监听 `0.0.0.0:8080`：

```bash
./target/release/iot-power-tui --service
./target/release/iot-power-tui --service --addr 0.0.0.0:8080 --db ./data/service.db
./target/release/iot-power-tui --service --device '<SERIAL>'
# 无设备开发
./target/release/iot-power-tui --service --mock
```

在同一局域网内启动客户端；省略地址时连接 `127.0.0.1:8080`：

```bash
./target/release/iot-power-tui --client --addr 192.168.1.10:8080
./target/release/iot-power-tui --client --addr 192.168.1.10:8080 --download-dir ./downloads
```

服务端**直接写入 `--db`**（默认 `./data/iot-power.db`），不使用退出暂存确认。详细样本留在服务端；新版客户端每约 200 ms 拉取统计与最多 60 秒图表桶（优先使用紧凑传输，兼容旧 JSON 服务），不拉取整个数据库。支持多个查看与配置客户端，网络断开时保留最后图表并显示离线，恢复后自动刷新。

| 客户端按键 | 操作 |
| --- | --- |
| `1` / `2` / `3`、`[` / `]` | 与本地模式一致，切换指标和窗口 |
| `c` | 编辑服务端缓存容量和软件记录速率 |
| `h` | 打开/关闭服务端当前及历史会话列表 |
| `↑` / `↓`、`PgDn`、`r` | 选择会话、下一页、返回最新页 |
| `d` | 下载选中会话；实时界面下载当前会话 |
| `r`（实时界面） | 立即刷新；不重置服务端统计 |
| `Esc` | 关闭会话列表 |
| `q` / `Ctrl+C` | 退出客户端，不停止服务、不询问保存 |

下载包含选定会话、校准、原始帧及记录数据；下载活动会话前会建立输入屏障，截断当前聚合区间并排空缓存。屏障之后的数据继续采集，但不进入本次下载。进行中的会话下载为一致性部分快照，`export_metadata.partial=1`，不会停止采集或将会话标为完成。文件先写 `.part`，校验后生成唯一 `.db`，不覆盖旧文件；客户端退出会取消下载并清理未完成文件。服务端同时只允许一个导出/下载，忙时可稍后重试。

USB 故障后服务端结束旧会话，按 2、4、8、16、30 秒退避重连，重新读取校准并创建新会话。写入故障停止采集并保留内存缓冲，修复后可在设置窗口重新应用配置以重试排空；回放结束后 HTTP 仍可查询。Ctrl+C / SIGTERM 会排空已接受数据并关闭服务。历史会话不会自动删除。

本期用于**可信局域网**，不带认证、TLS 或设备输出控制。`--addr` 接受 IP:端口（IPv6 使用 `[::1]:8080`）；仅用于 service/client。客户端不接受 `--db` 或本地数据源。API 字段和下载语义见 [Service API](docs/service-api.md)。

### Linux USB 权限

桌面登录用户可安装仅匹配 CC 的 udev 规则：

```bash
sudo tee /etc/udev/rules.d/70-iot-power-cc.rules >/dev/null <<'RULE'
SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="1209", ATTR{idProduct}=="7301", TAG+="uaccess"
RULE
sudo udevadm control --reload-rules
```

重新插拔 CC，再执行 `--list-devices`。如果仍提示 `Access denied`，检查设备节点的读写权限；无桌面登录的服务器应由管理员配置专用设备组。临时 ACL 会在重新插拔后失效。

无需以 root 运行采集程序。`dialout` 组用于串口输入，不解决 CC 原生 USB 的访问权限问题。

## 图形界面（GPUI 前端，可选）

终端界面仍是默认前端；GPUI 图形版本作为可选 feature 编译，只在桌面平台（Windows / macOS / Linux x86_64、ARM64）可用，需要可用的 GPU（Linux 需要 Vulkan 以及 wayland/x11 运行库）。32 位与 ARMv6 目标不提供图形版本。

```bash
# 编译并运行图形版本（等价于 make build GUI=1）
make gui
make run-gui            # 用 --mock 数据打开窗口

# Windows 上没有 GNU make 时，用 make.bat 的同一套目标
make.bat gui
make.bat run-gui

# 也可以直接调用 cargo
cargo build --features gui --bin iot-power-gui
cargo run --features gui --bin iot-power-gui -- --mock
```

双击 iot-power-gui.exe（不带参数）会默认连接 CC 设备；没有设备时窗口内显示故障与原因，退出摘要写入目标数据库同目录的 `iot-power-gui.log`。

图形版本的主界面全部可通过按钮或按键操作（括号内为等价按键）：

| 按钮 | 作用 |
| --- | --- |
| 指标：电压 / 电流 / 功率 | 切换趋势图与统计口径（`1` / `2` / `3`） |
| 窗口：10 s / 30 s / 60 s | 切换趋势时间窗（`[` / `]`） |
| 配置 (c) | 修改缓存容量与软件记录速率（Tab 切换字段，Enter 应用，Esc 取消） |
| 停止 / 新会话 (s) | 停止采集并进入会话保存 / 丢弃流程 |
| 重置显示 (r) | 清空图表与统计，不重置会话计数 |
| 帮助 (F1) | 显示全部按键与按钮说明（也可用 `?`，Esc 关闭） |
| 全屏 (F11) | 切换窗口全屏 |
| 退出 (q) | 打开保存 / 丢弃 / 取消对话框（`y` 保存、`n` 丢弃、Esc 取消，↑↓ 选择） |

图形版本覆盖本地采集主界面：实时指标、趋势图、`1/2/3` 与 `[`/`]` 切换、`c` 配置、`s` 停止/新会话、`q` 退出（保存 / 丢弃 / 取消）、进度与错误提示，会话名支持中文输入。`--history` 与 `--client` 仍只提供终端界面；图形版本退出时和 TUI 一样打印一行汇总。

`make build` 默认只编译终端版本（iot-power-tui），`make build GUI=1` 编译图形版本（iot-power-gui）；加 `RELEASE=1` 生成优化版本，例如 `make gui RELEASE=1` 或 `make.bat gui RELEASE=1`，产物在 `target/release/iot-power-gui`。发布工作流会同时构建两种前端：终端版本覆盖全部目标，图形版本覆盖 64 位桌面目标，详见[Tag 自动构建与发布](#tag-自动构建与发布)。

## 使用界面

| 按键 | 操作 |
| --- | --- |
| `1` / `2` / `3` | 切换电压 / 电流 / 功率；默认电流 |
| `[` / `]` | 切换 10、30、60 秒窗口；默认 30 秒 |
| `c` | 编辑缓存容量和软件记录速率；Tab 切换字段，Enter 应用，Esc 取消 |
| `s` | 停止采集并暂存剩余数据；再次按下创建新会话 |
| `r` | 重置显示统计和图表历史，不重置会话能量或采集计数 |
| `q` / `Ctrl+C` | 打开退出保存弹窗 |

图表以黄色显示平均值、蓝色显示极值。每 100 ms 逐样本汇总，再根据图表宽度合并显示，保留最多 60 秒 / 600 个分段时间桶。纵轴统一使用 V/mV、A/mA/µA 或 W/mW/µW。

显示分组固定在测量时间轴上：指标、时间窗和终端宽度不变时，已完成区段的均值和极值保持不变，只随时间向左平移；最右侧尚在采集的区段继续更新。移出窗口的分组整体移除。调整终端宽度或时间窗会重新聚合，纵轴仍根据可见数值自动缩放。

缺包与缺失时间桶会断开曲线；时间倒退或新会话会重新建立可见历史。图表用于观察趋势和尖峰范围，并非逐点显示全部原始波形。

### 保存、不保存与取消

退出弹窗的选择作用于**本次程序启动创建的全部会话**，包括使用 `s` 停止后重新开始的会话。

| 选择 | 行为 |
| --- | --- |
| 保存并退出 | 停止采集、排空队列，通过单一事务合并到目标数据库，保留已有历史数据 |
| 不保存退出 | 停止采集，只清理本次运行的临时目录 |
| 取消 | 关闭弹窗，继续采集 |

使用上下/左右方向键或 Tab 选择、Enter 确认；也可直接按 `y` 保存、`n` 不保存、Esc 取消。默认选中保存。弹窗内再次按 `q` 或 Ctrl+C 只取消弹窗；等待选择时采集仍会继续。没有产生样本时直接退出。

<details>
<summary>查看退出弹窗与保存失败提示</summary>

![退出选择与保存失败后的缓存提示](docs/images/tui-exit-dialog.png)

</details>

保存与清理在后台执行，界面显示阶段和样本进度。保存失败会回滚目标事务、保留缓存，允许重试；提交成功后的缓存清理失败只报告残留位置，不重复导入。

## 数据存储与完整性

本地 TUI 采集期间，达到容量阈值的数据写入目标数据库父目录下的 `.iot-power-pending/capture-随机标识/capture.db`。“已暂存记录”表示已提交临时 SQLite，不表示已写入最终数据库。异常退出遗留的缓存不会自动删除；当前尚无缓存恢复浏览器，请保留提示中的路径。

| SQLite 表 | 内容 |
| --- | --- |
| `sessions` | 设备序列号、校准原帧、会话时间、采集计数及完整性状态 |
| `frames` | 原始测量帧、包序号、主机接收时间和异常计数 |
| `measurements` | 测量值、时间、能量、关联帧及包内样本索引 |

查询完整行推荐 `SELECT * FROM measurement_details`，它会补全从会话继承的设备标识与时间戳状态。原始 USB 帧只存储一次，样本通过 `frame_id` 和 `sample_index` 关联。保存时自动迁移旧 MVP 数据结构，不删除旧测量数据。

CC 每包包含 800 个样本，设备输入固定为 10 kHz。采集解码、实时处理、写库和界面分别运行；完整输入更新数值、能量和图表，不等待 SQLite 提交。图表历史仍最多 60 秒。

### 缓存容量与软件记录速率

```bash
./iot-power-tui --usb --buffer-size 10M --sample-rate 10000
./iot-power-tui --service --buffer-size 10M --sample-rate 333
```

默认每份缓存 **10,000,000 字节**，两份约 20 MB，此外还有有界接收队列、图表历史和数据库开销；并非整个进程的内存上限。支持 `K` / `M`（十进制）、`KiB` / `MiB`（二进制），每份范围 64K–256M。占用按待写结构体及动态容量计数，完整数据块可产生有界超出。接收队列最多 8 个消息。

**没有定时提交**：缓存满后移交写库线程，另一份继续接收；每次事务最多 32 个数据块，SQL 最多 64 行。停止、退出、应用设置和下载活动会话会排空不足阈值的数据。界面分别显示缓存容量、待写记录、已提交记录和正在写盘字节。两份缓存都满时停止采集并报积压；失败缓冲保留，重试仅写未提交部分。SQLite 保持 WAL 和原有同步持久性设置；检查点移到会话结束阶段，运行时须保留 `.db-wal`，下载独立快照请用 API。

`--sample-rate` 是 **1–10000 Hz 软件记录速率**，不是设备采样指令。默认逐样本存储；降速时按测量时间区间记录电压、电流、功率均值和极值、原始样本数及首尾帧引用。功率直接对原始功率求均值，能量始终来自完整输入积分。保留全部 USB 原始帧，因此降速后仍有原始帧存储成本。JSONL 输入不会上采样。

Client 与本地 TUI 均按 `c` 打开设置，窗口打开期间继续采集。应用在后台停止并排空旧会话，再开启新会话；有短暂停采。相同配置不重启正常采集，多个客户端用版本号防止覆盖。配置仅影响本次进程，重启时恢复启动参数。详见 [记录与存储](docs/recording-storage.md)。

USB 样本时间为**估算时间**：以首包接收 UTC 为基准，根据包序号和 100 µs 间隔推算。缺包保留时间空隙，不补样，也不跨缺口积分；能量仅累加有效样本的 `power_w × 0.0001 / 3600`，单位为 Wh。

USB 断开、超时、无效样本、队列溢出或写入失败会显式报错。故障后已有数据仍可选择保存，受影响会话标记为 `incomplete`，程序退出返回非零状态。强制结束进程或断电可能丢失尚未提交的数据。

完整字段定义、校准公式、合成示例和证据来源见 [CC 数据帧协议](docs/cc-protocol.md)。

## 其他数据源

```bash
cargo run -- --replay samples.jsonl
cargo run -- --port /dev/ttyACM0 --baud 115200
```

JSONL 每行一个测量对象，以下是合成示例：

```json
{"timestamp":"2026-01-01T00:00:00Z","device_id":"synthetic","voltage_v":5.0,"current_a":0.1,"power_w":0.5,"energy_wh":0.0,"status":"example","raw":[]}
```

单行上限 1 MiB。回放按照存储能力读取，不模拟原始时间间隔。字段定义见 [Measurement](src/domain.rs)。

## Tag 自动构建与发布

推送新 tag 后，GitHub Actions 的 `Release binaries` 工作流会编译并测试两种前端，全部成功后创建 GitHub Release：终端版本 `iot-power-tui` 覆盖下表全部目标；图形版本 `iot-power-gui` 覆盖四个 64 位桌面目标（Linux x86_64/ARM64、macOS Intel/Apple Silicon），32 位与 ARMv7 目标只提供终端版本。

| 平台 | 架构 / Rust target | 构建 runner | Release 产物 |
| --- | --- | --- | --- |
| Linux | x86_64 / `x86_64-unknown-linux-gnu` | Ubuntu 22.04 x86_64 | TUI + GUI |
| Linux | ARM64 / `aarch64-unknown-linux-gnu` | Ubuntu 22.04 ARM64 | TUI + GUI |
| Linux | 32 位 x86 / `i686-unknown-linux-gnu` | Ubuntu 22.04 x86_64 + multilib | TUI |
| Linux | 32 位 ARMv7 / `armv7-unknown-linux-gnueabihf` | Ubuntu 22.04 x86_64 + ARM 交叉编译器 / QEMU | TUI |
| macOS | Intel / `x86_64-apple-darwin` | macOS 15 Intel | TUI + GUI |
| macOS | Apple Silicon / `aarch64-apple-darwin` | macOS 15 ARM64 | TUI + GUI |

```bash
# 先将包含工作流的代码提交并推送到 GitHub；然后创建并推送版本 tag
# 将 v0.2.0 替换为本次版本号
git tag -a v0.2.0 -m "Release v0.2.0"
git push origin v0.2.0
```

任何 tag 名都能触发，推荐 `v版本号`。工作流固定使用 Rust 1.93.1 和 `Cargo.lock`；每个目标执行 fmt、check、test、Clippy、release 编译及 `--help` 验证。64 位目标原生构建，i686 使用 multilib 编译并在 x86_64 runner 上运行，ARMv7 使用交叉编译器并通过 QEMU 运行测试与 `--help`。图形版本的四个目标都在各自 runner 上原生编译，检查命令追加 `--features gui`；Linux runner 会安装 freetype、fontconfig、libxcb 等编译依赖。ARM64 runner 适用于本项目的 GitHub 公共仓库。

Release 附件包含六个 `iot-power-tui-<tag>-<target>.tar.gz`、四个 `iot-power-gui-<tag>-<target>.tar.gz` 和一个 `SHA256SUMS`。压缩包内含可执行文件、MIT 许可证、README 与协议/API 文档。Linux 版本要求 glibc 2.35 或更新版本（例如 Ubuntu 22.04+）；64 位版本还需要 `libudev.so.1`，32 位版本使用内置 libusb 的 netlink 后端；macOS 部署目标为 11.0，产物未做 Apple 签名或公证。图形版本另外需要可用的 GPU 驱动与 `libvulkan.so.1`（Linux），并在 wayland 或 x11 桌面会话中运行；没有图形环境时请使用终端版本。

可用 `uname -m` 选择 Linux 架构：`x86_64` 对应 x86_64，`aarch64` 对应 ARM64，`i386` / `i686` 对应 i686（CPU 需支持 SSE2），`armv7l` 对应 ARMv7 **hard-float**。ARMv7 包不适用于 ARMv6、ARM soft-float 或 MIPS 设备；QEMU 测试不替代 32 位 USB 实机验证。

下载对应架构与前端（`tui` / `gui`）的压缩包后，可用 `sha256sum --ignore-missing -c SHA256SUMS`（Linux）校验，再解压执行包内的 `./iot-power-tui --help` 或 `./iot-power-gui --help`；图形版本用 `--mock` 可在没有设备时打开窗口。macOS 可用 `shasum -a 256 <压缩包>` 与校验文件比对。

工作流只在发布 job 中授予 `contents: write`，使用内置 `GITHUB_TOKEN`，无需额外 secret。失败时可在 Actions 中重新运行该 tag 的工作流；上传完成前保留 draft，重跑会补齐并覆盖同名附件。tag 构建定义见 [release.yml](.github/workflows/release.yml)。

## 开发与贡献

欢迎提交问题报告、协议证据、测试和改进。问题报告请附上操作系统、Rust 版本、设备/固件信息、复现步骤及错误提示；避免公开敏感采集记录。

```bash
cargo check --locked
cargo test --locked
cargo fmt -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
cargo check --features gui && cargo test --features gui  # 图形前端
make check / make test      # 同时检查两种 feature（Windows 用 make.bat）
python3 tests/tui_smoke.py  # Unix PTY 交互测试，需要 Python 3
python3 tests/service_smoke.py  # HTTP、多客户端与远程 TUI
python3 tests/service_transfer.py  # 大文件、下载互斥、取消与异常
python3 tests/service_config.py  # 设置、排空失败重试、配置冲突与聚合下载
```

格式与 lint 工具可通过 `rustup component add rustfmt clippy` 安装；使用系统发行版 Rust 时，请安装匹配版本的软件包。网络受限时按自己的环境设置 `HTTP_PROXY` / `HTTPS_PROXY`。

| 模块 | 职责 |
| --- | --- |
| `src/lib.rs`、`src/viewmodel.rs` | 共享库入口、前端无关视图模型 |
| `src/bin/tui.rs`、`src/ui.rs` | 终端应用循环、布局与交互 |
| `src/bin/gui.rs`、`src/gui/` | GPUI 图形前端（feature `gui`） |
| `src/operation.rs` | 长任务：保存、丢弃、会话轮转 |
| `src/history.rs`、`src/domain.rs` | 图表聚合、测量值与统计 |
| `src/source/`、`src/protocol.rs` | 数据源、USB 帧解析与校准 |
| `src/network.rs`、`src/client.rs` | HTTP API、会话快照、客户端网络工作线程 |
| `src/runtime.rs`、`src/recording.rs` | 工作线程、双缓冲、软件降采样与配置校验 |
| `src/storage.rs`、`src/workspace.rs` | SQLite、临时缓存和保存合并 |
| `Makefile`、`make.bat` | 编译入口（`GUI=1` 选择 GPUI 版本） |
| `tests/` | 终端交互测试 |

测试使用合成数据。提交应说明用户可见行为、验证结果和硬件假设；涉及界面变更时附预览，涉及协议或数据库变化时说明兼容性。贡献约定见 [AGENTS.md](AGENTS.md)。

请勿提交设备采集数据、凭据、运行数据库或构建产物。`data/`、`work/`、`outputs/`、`target/`、`downloads/` 和临时采集目录均已忽略。

## 当前状态与边界

项目处于 MVP 阶段。Linux x86_64/ARM64 与 macOS Intel/Apple Silicon 已通过 v0.0.1 云端构建。USB 实机验证覆盖 Linux x86_64，以及单独构建的树莓派 Zero W ARMv6 静态版本（见[性能验证记录](docs/zero-w-validation.md)）；ARMv6 版本尚未加入 Release 工作流。新增的 i686/ARMv7 目标尚待云端构建及实机验证；Windows 尚未验证。图形版本已随发布工作流为 64 位桌面目标提供产物，但尚未经过云端构建与各平台实机验证。

- Rust 测试覆盖协议、图表、持久化和会话快照；Unix PTY 测试覆盖本地保存流程与远程客户端。
- 新版 TUI 在 Linux 上完成约 66 秒 CC 实机采集：660,800 个样本，零丢包，暂存与最终入库计数一致，采集进程内存约 11.7–11.8 MB。
- Service/client 在双 TUI 客户端下完成约 66 秒 CC 实机观察：680,000 个样本、850 帧，零丢包/无效/丢样；活动会话下载与 SQLite 完整性校验通过，服务端 RSS 约 16–31 MiB。
- 上述实机测试为近零输入条件，不能替代真实负载下各量程的精度校验。
- 当前不提供输出电压/开关控制、固件刷写、CSV 导出或完整示波器功能。

本项目只发送已验证的校准/状态查询，不修改 DUT 输出。

## 许可证

本项目采用 [MIT License](LICENSE)。
