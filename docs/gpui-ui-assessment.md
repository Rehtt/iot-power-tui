# 给 iot-power-tui 添加 GPUI 界面的可行性评估

> 落地状态（2026-11-18）：已按本评估的方案 A 实施第一版——共享视图模型下沉到 `viewmodel`，
> 长任务抽到 `operation`，新增 `gui` feature 与 `iot-power-gui`（GPUI 0.2.2），
> 并用 `Makefile` / `make.bat`（`GUI=1`）在编译期选择前端。图形版本覆盖本地采集主界面；
> `--history` 与 `--client` 仍只提供终端界面。发布工作流已按 §4.5 的平台边界，为四个 64 位桌面目标
> 同时产出 `iot-power-tui` 与 `iot-power-gui` 附件（32 位与 ARMv7 目标只发布终端版本）。

调研日期：2026-11-18。评估基于本机实测（Windows 11 build 26300 / x86_64-pc-windows-msvc / Rust 1.99.1）与仓库源码阅读。
所有"实测"数据都可以在 `work/gpui-probe/`（已被 `.gitignore` 忽略）中复现。

## 1. 结论

| 问题 | 结论 |
| --- | --- |
| 难度 | **中等偏上（3.5 / 5）**：框架能用，本项目结构也适合；难点不在渲染，而在交互范式重写、文本输入/中文 IME、平台边界与生态成熟度 |
| 只读监视面板（仪表盘 POC） | 3–5 人日 |
| 本地采集功能对齐 TUI | **2–3 周**（单人，熟悉 Rust、初学 GPUI） |
| 加上远程客户端、历史浏览、打包与测试 | **4–6 周** |
| 推荐方案 | **方案 A：保留 TUI 为默认，新增可选 `--gui` 前端**，先只读、后交互，核心逻辑下沉为库 |
| 不建议 | 用 GPUI 直接替换 TUI（会丢掉 ARMv6/ARMv7/i686/无 GPU/SSH 这些现有部署场景） |

能做成的主要原因是本项目已经把"采集/存储/聚合"和"渲染"分得比较开：`Shared` 快照 + 纯函数聚合
（`history::series`、`history::axis`）+ 与 UI 无关的 `Action` 枚举，换前端不需要重写数据通路。

## 2. 本机实测（可复现）

| 项目 | 结果 |
| --- | --- |
| `gpui = "0.2.2"` 在 Windows/MSVC 上 `cargo check` | 通过，**5 分 42 秒**（冷启动，约 250 个 crate） |
| 同上 `cargo build`（debug，含链接） | 通过，**7 分 41 秒**，产物 26 MB |
| 依赖规模 | 探针 `Cargo.lock` **710** 个包；本项目 237 个（约 +470） |
| 垂直切片 | **364 行**：状态栏、4 张指标卡、canvas 折线图（网格 + 曲线）、10 Hz 数据线程 + `cx.spawn` 定时刷新、`1/2/3`、`[`、`]`、`s`、`y/n/Esc`、`q` 键盘处理、退出确认模态框、按钮点击 |
| 编译迭代成本 | 改完切片后增量 `cargo check` **2.4 秒** |
| 运行 | 正常启动并稳定运行；debug 构建 **RSS 83–86 MB**（对比：TUI 在树莓派 Zero W 上约 12 MB） |
| `gpui-kit = "0.9.0"`（组件库） | 本机**离线**解析失败：缺 `portable-atomic >= 1.10` 缓存（wgpu/web 目标依赖）。这是本机缓存限制，不代表真实缺陷，但说明该栈会额外拉入 wgpu/web 依赖 |

结论：**Windows 上 GPUI 0.2.2 是能编译、能跑的**（D3D11 + DirectComposition + DirectWrite），
这一点比仓库 README 里"Windows 尚未验证"的现状要好。

## 3. 迁移边界：哪些代码能留下

统计口径为 `#[cfg(test)]` 之前的行数。

### 可直接复用（约 2,900 行，≈60%）

| 模块 | 行数 | 说明 |
| --- | --- | --- |
| `runtime.rs` | 447 | 线程、双缓冲、10 Hz 发布 `Arc<Shared>` 快照——GUI 直接消费 |
| `storage.rs` | 532 | SQLite 迁移/批量写入/会话收尾 |
| `network.rs` | 452 | axum 服务与 API |
| `protocol.rs` / `recording.rs` / `source/*` | 188 / 256 / 391 | 协议、配置校验、四类数据源 |
| `history.rs` | 166 | `series()`、`axis()` 是纯函数，只换绘制 |
| `archive.rs` 查询部分 | ≈160 | `read()` 返回 `Response`，与 TUI 无关 |
| `domain.rs` / `workspace.rs` | 45 / 63 | 指标与会话暂存/保存/丢弃 |

### 需要重写（约 1,850 行，≈40%）

| 模块 | 行数 | 说明 |
| --- | --- | --- |
| `ui.rs` | 614 | 布局、图表、模态、配置编辑器、键位 |
| `main.rs` 的 `run_tui` | ≈225 | 事件循环 + 状态机 + 后台 Operation |
| `client.rs` | 626 | 远程 TUI 客户端 |
| `archive.rs` 的 `render`/`browse`/`navigate` | ≈370 | 历史浏览 TUI |

### 结构性改动（小但必须做）

- 目前只有 `src/main.rs`（bin-only）。要加第二个前端，需要新增 `src/lib.rs`，把 `mod` 声明移过去，
  再让 `[[bin]]` 分别指向 TUI 与 GUI 入口。机械改动，预计 0.5–1 天，但会碰所有模块路径。
- `ui::View` 已经是事实上的 view-model，可抽成 `DashboardModel` 供两个前端共用；
  `ui::Action`（`None/RequestExit/Finish/StopRestart/Reset/Configure`）本身就是 UI 无关的，原样复用。
- `Operation`（线程 + `Arc<Mutex<Progress>>`）这套"长任务 + 进度模态"在 GPUI 里可以 1:1 照搬，
  只需把轮询改成 `cx.spawn` + `background_executor().timer`。

## 4. 具体难点（按风险排序）

### 4.1 交互范式重写（最大工作量，不是渲染）

TUI 是"单键状态机"：`dialog`、`SessionPrompt`、`ConfigEditor` 各自吞按键（`ui.rs:48-208`、`544-608`）。
GUI 要变成按钮、输入框、焦点、鼠标、可调整窗口大小；`ui.rs` 里"终端小于 48×16 显示提示、`compact` 布局"
的逻辑要换成响应式布局。**这部分占整体工作量的一半以上**，且是设计工作，不是翻译工作。

### 4.2 文本输入与中文 IME

- GPUI **0.2.2 没有内置文本框**：官方 `examples/input.rs` 用 746 行实现光标、选区、剪贴板、IME。
- 会话名允许任意字符（`ui.rs:128`），中文输入必然走 IME 组合事件，必须实测。
- 省事路线是组件库（`gpui-component` 有 `Input`/`Textarea`），但要接受 4.6 的生态代价。
- 自定义配置编辑器（`10M/10MiB`、1–10000 Hz 校验）建议保留纯函数校验逻辑，只换控件。

### 4.3 图表

- TUI 用 ratatui `Chart` + Braille 点阵画平均/最小/最大三条线，30/60 秒窗口，每 100 ms 刷新。
- GPUI 有两条路：
  1. **canvas 自绘**（推荐）：`canvas(prepaint, paint)` + `PathBuilder::stroke` + `window.paint_path`，
     探针里"网格 5 条 + 折线"约 40 行；min/max 三条线、断点分段、坐标轴文字都是线性增加。
  2. 组件库 `LineChart`：自带 hover/tooltip/动画，但 X 轴是**分类轴**，10 Hz 流式数据每帧要重排 600 个点，
     且没有现成的"最小/最大包络"——反而不如自绘贴合。
- 结论：图表不难，**1–2 天**；真正要花时间的是坐标轴文字排版（需要 `text_system` 的 ShapedLine 或叠加 div）。

### 4.4 线程与长任务

- 现有 `begin_operation`（`main.rs:134`）已经是"后台线程 + 进度 + 完成后回传 Runtime/Workspace"，
  和 GPUI 的 `cx.spawn` + `Entity::update` + `cx.notify()` 能直接对应。
- 注意点：`Runtime::stop()` 会 `join` 采集/写库线程（`runtime.rs:244`），**绝对不能**在 UI 线程调用；
  必须放进 `background_executor` 或 std 线程（现有代码已经是这么做的）。
- `Shared` 每 100 ms 换一次 `Arc<Metrics>/Arc<History>`（`runtime.rs:434`），GUI 每帧 clone `Shared`
  只是 Arc 计数 + 几个标量，开销可忽略；渲染 30–60 fps 完全够用。

### 4.5 平台与部署（决定"能不能替换 TUI"）

| 场景 | 现状 | 加 GPUI 后 |
| --- | --- | --- |
| Linux x86_64 / ARM64 | 支持 | 支持（需 Vulkan + wayland/x11 开发库） |
| i686 / ARMv7 | 发布矩阵内（`.github/workflows/release.yml`） | 风险高：blade/Vulkan 与 32 位支持无保证 |
| 树莓派 Zero W（ARMv6，512 MB） | 已实机验证，RSS ≈12 MB | **不可用**（无 Vulkan/GPU） |
| macOS（Intel/ARM） | 支持 | 支持（Metal） |
| Windows | 未验证 | **实测可编译可运行**（但需补实机采集验证） |
| 无显示器/SSH/CI | TUI 可用 | 窗口无法创建 |

因此 GPUI 只能作为**附加前端**，默认仍是 TUI。

### 4.6 生态与版本风险

- crates.io 上 `gpui` 最新仍是 **0.2.2（2025-10-22 发布）**，之后上游没有新版本；
  Zed 主线的示例已经改成 `gpui_platform::application()`，与 0.2.2 的 `Application::new().run()` 不同。
- 组件库走了另一条线：`gpui-kit 0.10` 依赖 `gpui-pre =0.3.12`，`gpui-pre` 是 zed 某个 commit 的快照
  （`zed-rev = f816e1f...`）**换名发布**。也就是说"有组件的 GPUI"和"crates.io 的 GPUI"是两套不兼容的 crate。
- 上游 README 仍写"macOS or Linux"（实际 Windows 已支持），文档滞后本身就是维护成本的信号。
- 缓解：`gpui = "=0.2.2"` 锁死 + 提交 `Cargo.lock` + 单独 crate/feature 隔离，不跟 git main。

### 4.7 测试与 CI

- 现有 UI 测试用 `TestBackend` 断言终端文本（`ui.rs:615-878`，6 个测试），换 GPUI 后全部失效，
  需要改用 `gpui::test` + `TestAppContext`（`test-support` feature）。
- `tests/tui_smoke.py` 用 `pty/fcntl`，本来就只能在 Unix 跑，覆盖不到 GUI；GUI 端到端需要另写。
- Linux CI 要装 `libwayland-dev`/`libxkbcommon-dev`/`libx11-xcb-dev`/`pkg-config`/`libvulkan1`；
  交叉编译 i686/armv7 基本要放弃或单独处理。
- 依赖从 237 涨到 710，冷构建 5–8 分钟，会影响 PR 反馈速度（可用缓存缓解）。

## 5. 三种方案

| | 方案 A：可选 `--gui` 前端（推荐） | 方案 B：GPUI 替换 TUI | 方案 C：GUI 作为 service 远程客户端 |
| --- | --- | --- | --- |
| 做法 | 核心下沉为 lib，新增 `iot-power-gui`，`gui` feature 门控 | 重写 main，删掉 ratatui/crossterm | GUI 只依赖 `--service` 的 HTTP API |
| 工期 | 4–6 周（可分阶段交付） | 5–8 周 + 重新验证发布矩阵 | 3–4 周 |
| 风险 | 双前端维护 | 丢 Pi/ARMv7/SSH/无 GPU 场景 | 本地独占采集要额外起服务 |
| 发布矩阵 | 不变（GUI 只在桌面目标构建） | 全部重做 | 不变 |

建议：**A 起步，C 作为 A 的第一阶段**（先让 GUI 连 service 跑起来，验证渲染/交互/图表/中文），
本地采集 GUI 放到第二阶段。

## 6. 分阶段路线与验收

| 阶段 | 内容 | 验收 | 估时 |
| --- | --- | --- | --- |
| 0 | `src/lib.rs` 拆分；`DashboardModel` 抽取；`gui` feature + 新 bin 骨架 | `cargo check` 两个 bin 都过；TUI 行为不变（`cargo test` 全绿） | 1–2 天 |
| 1 | 只读仪表盘：状态、指标卡、canvas 图表、10 Hz 刷新、中文文案 | 与 TUI 同源数据；30 分钟采集无泄漏；RSS 记录基线 | 3–5 天 |
| 2 | 交互：指标/窗口切换、配置编辑、退出保存/丢弃、进度与错误 | 与 `tests/tui_smoke.py` 等价的 GUI 冒烟；中文会话名 IME 实测 | 5–8 天 |
| 3 | 历史浏览 + 远程客户端 | 复用 `archive::read` 与 `network` API；离线/重连提示 | 5–8 天 |
| 4 | 打包、CI、文档、性能记录 | Windows/macOS/Linux 产物；GUI 有独立 quickstart；记录帧率/内存 | 3–5 天 |

## 7. 风险清单

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| GPUI API 漂移（0.2.2 冻结、主线已变） | 升级即破损 | 锁 `=0.2.2` + 内部分层（视图层薄、复用 lib） |
| 组件库与上游不同源（`gpui-pre`） | 锁死生态 | 要么全用 gpui-kit，要么全自绘；不混用 |
| 中文 IME/字体回退 | 输入不可用 | 阶段 2 必测；保留组件库退路 |
| Linux 无 GPU/远程桌面 | 启动失败 | 检测失败时回退提示"请用 TUI"；文档写清 |
| 测试覆盖下降 | 回归风险 | `DashboardModel` 纯逻辑单测 + `gpui::test` 交互测试 + PTY 继续覆盖 TUI |
| 依赖膨胀 237→710、冷构建 5–8 分钟 | CI 变慢 | 独立 crate 只对桌面目标编译；sccache/增量缓存 |

## 8. 结论

- **难度不在 GPUI 本身**：0.2.2 在 Windows 上编译、运行、画图、定时刷新、键盘与模态都能用，
  364 行就能做出一个像样的仪表盘切片。
- **难度在于"第二套前端的完整度"**：交互重设计、文本输入/中文、历史与远程两个附加界面、
  发布矩阵与测试体系。工作量约为现有 UI 代码的 1.0–1.5 倍重写量（1,850 行 TUI 专用代码 → 2,500–3,500 行 GUI 代码）。
- 建议按 `--gui` 可选前端推进，先只读后交互；TUI 保持默认，Pi/ARMv7/无 GPU 场景不受影响。
