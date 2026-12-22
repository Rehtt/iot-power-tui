# Repository Guidelines

## Project Structure & Module Organization

This Rust application collects IoT Power CC measurements. The terminal frontend is the default;
an optional GPUI graphical frontend shares the same library.

- `src/lib.rs`: shared library (module tree, CLI arguments, terminal guard).
- `src/bin/tui.rs` and `src/ui.rs`: terminal application loop, layouts, and interaction.
- `src/bin/gui.rs` and `src/gui/`: GPUI frontend behind the `gui` feature (`chart.rs` canvas chart, `dashboard.rs` state machine).
- `src/viewmodel.rs`: frontend-independent view model (actions, totals, progress, session-name validation).
- `src/operation.rs`: long-running save/discard/rotate operations shared by both frontends.
- `src/domain.rs`: measurements and display metrics.
- `src/recording.rs`: recording configuration, timestamp aggregation, and memory accounting.
- `src/history.rs` and `src/ui.rs`: bounded chart aggregation, layouts, and exit dialog.
- `src/workspace.rs`: per-run staging, save/import, and explicit discard.
- `src/protocol.rs`: CC framing, calibration, timestamps, and decoding.
- `src/source/`: native USB, mock, replay, and serial JSONL adapters.
- `src/network.rs` and `src/client.rs`: service API and versioned configuration, consistent session exports, and remote TUI.
- `src/runtime.rs`: cancellation, bounded queues, capture state, and database worker.
- `src/storage.rs`: SQLite migration, batch transactions, and session finalization.
- `docs/cc-protocol.md`: protocol evidence and formulas.
- Keep tests beside modules; place integration fixtures under `tests/fixtures/`. Use synthetic frames only.

## Build, Test, and Development Commands

Run from the repository root:

```bash
make build                          # Terminal build (= cargo build)
make gui                            # GPUI build (= cargo build --features gui --bin iot-power-gui)
make check / make test / make lint  # Both feature sets (Windows: make.bat)
cargo check                         # Type-check
cargo test                          # Run tests
cargo fmt -- --check                 # Check formatting
cargo clippy --all-targets -- -D warnings
cargo run -- --list-devices          # List CC devices
cargo run -- --usb                   # Native CC capture
cargo run -- --mock                  # Generated measurements
cargo run -- --service               # Headless USB capture + LAN API
cargo run -- --client --addr 127.0.0.1:8080 # Remote TUI
cargo run -- --replay samples.jsonl  # Replay measurements
cargo run -- --port /dev/ttyACM0      # Serial JSONL, not CC USB
cargo run --features gui --bin iot-power-gui -- --mock  # GPUI window, generated data
```

On network failure, retry with `http://192.168.31.100:7890` as the HTTP(S) proxy.

## Coding Style & Naming Conventions

Use stable Rust and rustfmt defaults: four-space indentation and trailing commas. Use `snake_case` for functions/modules, `PascalCase` for types, and explicit units such as `voltage_v` and `energy_wh`. Separate transport, decoding, persistence, and UI. Return contextual `anyhow::Result` errors for recoverable failures.

## Testing Guidelines

Prefer deterministic tests without hardware. Cover framing, calibration ranges, unit conversion, packet gaps/wrap, SQLite migrations, transaction rollback, cancellation, backpressure, and session lifecycle. Name tests after behavior, such as `source_failure_drains_accepted_packets_and_marks_incomplete`. Run all four checks above before submitting. For interaction changes, also run `python3 tests/tui_smoke.py` and the `tests/service_*.py` scripts. Record actual hardware results separately; synthetic arithmetic tests do not establish device accuracy.

## Commit & Pull Request Guidelines

Use focused, imperative conventional-style subjects, such as `feat: add CC USB source`. PRs should explain user-visible behavior, validation commands, hardware assumptions, and protocol/database migrations. Link applicable issues; include sample TUI output for layout changes.

## Tag 发版注意事项

- 标签使用 `v<版本号>`，例如 `v0.2.0-beta.1`，去掉 `v` 后必须与 `Cargo.toml`、`Cargo.lock` 的应用版本一致。先完成版本修改、上述检查和本地提交，再给最终提交创建标签。修改工作流时还应运行 actionlint。
- 必须创建附注标签（annotated tag）。附注使用中文 Markdown，包含版本定位、相对上一版本的改动、破坏性变更及升级步骤、验证范围和已知限制。CI 将完整附注用作 GitHub Release 正文，轻量标签或空附注会使发版失败。
- 可以先在文件中起草附注，再用 `git tag -a --cleanup=verbatim -F` 创建标签，保留 Markdown 标题和换行。仓库中的 `.github/releases/v0.2.0-beta.1.md` 可作本次输入草稿，CI 的发布正文以标签附注为准。

```bash
# 在已检查并提交的发版提交上创建标签
git tag -a v0.2.0-beta.1 --cleanup=verbatim -F .github/releases/v0.2.0-beta.1.md
# 确认对象类型为 tag，检查附注全文及目标提交
git cat-file -t refs/tags/v0.2.0-beta.1
git show --no-patch v0.2.0-beta.1
git rev-parse 'v0.2.0-beta.1^{commit}' HEAD
```

- 推送标签会触发构建并公开发布。确认用户授权包含公开发版后，推送对应分支和单个标签。用户只要求准备或本地提交时，保留在本地。已经获得的授权无需重复确认。
- 带 `-beta.1`、`-rc.1` 等预发布后缀的标签会标记为 Pre-release，并保留稳定版的 Latest 标记。推送前核对后缀，避免误发正式版。
- 已公开版本的标签和附件不得覆盖，修订时使用新版本号。上传失败时可重跑工作流补齐草稿附件，公开发布后工作流会拒绝覆盖。

## Security & Configuration Tips

Never commit captured device data, credentials, or runtime databases. `data/`, `work/`, `target/`, and `.iot-power-pending/` are ignored. CC USB access uses the targeted udev rule in README; `dialout` applies to serial input. Validate incoming lengths, calibration values, and sample ranges. Do not add device-output or firmware commands to acquisition code.
