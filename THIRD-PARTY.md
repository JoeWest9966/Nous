# 第三方组件与许可证

本仓库包含以下第三方代码/资源，各自保留其原始许可证。完整的逐文件提货台账
（哪个本库文件来自上游哪条路径、改了什么）见 [`SOURCES.md`](SOURCES.md)；
决定不搬的上游内容见 [`docs/not-ported.md`](docs/not-ported.md)。

## 代码（ vendored / 移植进本仓）

| 组件 | 来源 | 许可证 | 声明位置 | 本仓位置 |
|---|---|---|---|---|
| pi（pi-durable / chord / env 等语义） | [earendil-works/pi](https://github.com/earendil-works/pi) @ v1.5.2 | MIT © 2025 Mario Zechner | `third-party/pi/LICENSE` | `crates/Pi/Chord`、`crates/Pi/Durable`、`crates/Nous/Env`、`crates/Library/ExtendSDK`（形状）等，逐文件见 SOURCES.md |
| pi-rust（rpi-ai / rpi-tools / rpi-telemetry / rpi-runtime） | [bigfish1913/pi-rust](https://github.com/bigfish1913/pi-rust) @ v0.24.2 | MIT © 2025 Mario Zechner、© 2026 pi-rust contributors | `third-party/pi-rust/LICENSE` | `crates/Pi/Ai`、`crates/Nous/Telemetry`、`crates/Nous/Tools`、`crates/Nous/Runtime`、`crates/Nous/AiTypes` 等，逐文件见 SOURCES.md |
| pi-env daemon | [earendil-works/pi](https://github.com/earendil-works/pi) `packages/env` @ v1.5.2 | MIT © 2025 Mario Zechner | 同上（pi） | `vendor/pi-env-daemon/**`（20 个文件逐字节原样，只 build 不改） |

以上上游均为 MIT，与本仓 MIT 主许可证一致，合并不产生额外义务；
各自的版权/许可声明随本目录的 LICENSE 副本一并分发。

## 代码（依赖，crates.io）

| 组件 | 许可证 |
|---|---|
| gpui-kit / gpui-component / gpui-base（[longbridge/gpui-kit](https://github.com/longbridge/gpui-kit)） | Apache-2.0 |
| gpui-pre 系（[zed-industries/zed](https://github.com/zed-industries/zed)） | Apache-2.0 |
| tokio / serde / serde_json / axum / reqwest / rusqlite 等主流 crate | MIT OR Apache-2.0（双授权） |

依赖树整体见 `Cargo.lock`。存在少量 MPL-2.0（文件级 copyleft，不传染本仓代码）
与 BSD / ISC / Zlib 许可的传递依赖，均为常见宽松条款，与本仓分发方式兼容。

> 声明快照由 `cargo metadata` 生成，后续可用 `cargo deny check licenses`
> 将本表变成机器判据。
