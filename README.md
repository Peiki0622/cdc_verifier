![cdc-verify](docs/assets/logo-banner.drawio.png)

**简体中文** · [English](README.en.md)

`cdc-verify` 是一个基于 Yosys 和 SymbiYosys 的 Verilog / SystemVerilog 跨时钟域（CDC）与跨复位域（RDC）检查工具，支持网表结构检查、多时钟形式化验证和亚稳态仿真。

## 安装与依赖

仅支持 **Linux**（`x86_64` / `aarch64`），编译需安装 Rust 工具链。

运行时会从 `PATH` 或环境变量 `OSS_CAD_SUITE=/path/to/oss-cad-suite` 查找以下开源 EDA 工具（可直接安装 [OSS CAD Suite](https://github.com/YosysHQ/oss-cad-suite-build)）：

- **必需**：`yosys`、`sby`、`bitwuzla`（或 `z3`）、`iverilog`、`vvp`
- **可选**：`yosys-slang`（`slang.so` 插件，支持完整 SystemVerilog 语法；未安装时自动回退到 Yosys 内置前端）、`verilator`（`--timing` 二态仿真后端）

编译并检查环境：

```bash
cargo build --release -j 3
./target/release/cdc-verify doctor
```

## 快速开始

[`examples/`](examples/) 下提供了三个可直接运行的完整示例（双时钟异步 FIFO、握手协议反例、JSON 配置与 `waiver`）。以 [`examples/async_fifo/`](examples/async_fifo/) 为例，其约束文件 `design.sdc` 如下：

```tcl
create_clock -name wclk -period 10.0 [get_ports wclk]
create_clock -name rclk -period 13.0 [get_ports rclk]
set_clock_groups -asynchronous -group {wclk} -group {rclk}
set_input_delay -clock wclk 1.0 [get_ports {wrst_n winc wdata}]
set_input_delay -clock rclk 1.0 [get_ports {rrst_n rinc}]
```

运行完整检查（结构 + 形式化 + 仿真）：

```bash
./target/release/cdc-verify verify \
  --sdc examples/async_fifo/design.sdc \
  --top async_fifo \
  examples/async_fifo/async_fifo.sv
```

```text
=== CDC/RDC Structural Report: async_fifo ===
Profile : Engineer | Verdict: Pass (CDC/RDC checks passed (0 warning(s), 0 suppressed))
Census  : 11 FFs (11 assigned, 0 unassigned) | 0 latches | 1 memories | 0 reset-sync
Schemes : 8 sync chains | 2 sync buses (2 Gray) | 1 qualified payloads | 0 reconvergences | 0 unclassified

Domain Crossings:
      rclk -> wclk     | chains=4    buses=1   payloads=0    reconv=0   violations=0
      wclk -> rclk     | chains=4    buses=1   payloads=1    reconv=0   violations=0

Formal  : 3 obligations (2 classes, 1 reduced) | proven=0 bounded=3 cex=0 timeout=0 unknown=0 err=0
  [BoundedPass] OBL-GRAY:1 (rclk -> wclk) rptr_sync2 [smtbmc/bitwuzla(cut)(cut+cov)]
  [BoundedPass] OBL-GRAY:2 (wclk -> rclk) wptr_sync2 [smtbmc/bitwuzla(cut)]
  [BoundedPass] OBL-FIFO:1 (wclk -> rclk) \mem [smtbmc/bitwuzla]

Dynamic : Pass [iverilog] | cycles=2000 seeds=2 | jitter=8 x_win=0 mons=3 hits=14972 viols=0

Findings: 0 error(s), 0 warning(s), 0 info(s), 0 suppressed
```

按需要单独运行某一阶段：

```bash
# 只做静态结构检查
cdc-verify lint --sdc design.sdc -F filelist.f --top chip_top

# 指定项目里的自定义同步器模块，并用 waiver 过滤已确认的告警
cdc-verify lint --sdc design.sdc -F filelist.f --top chip_top \
  --sync-primitive my_sync_2ff --waivers waivers.yaml

# 单独跑多时钟形式化验证
cdc-verify prove --sdc design.sdc -F filelist.f --top chip_top

# 生成带亚稳态抖动和 X 注入的网表，丢进自己的 testbench 仿真
cdc-verify inject --sdc design.sdc --top chip_top chip_top.sv -o chip_top_cdc.sv
```

## 功能说明

- **结构检查（`setup` / `lint`）**：读取 `.sdc`（`create_clock`、`create_generated_clock`、`set_clock_groups`、`set_case_analysis`、`set_false_path`）或 `*.cdc.json`，沿时钟树和复位树推导各触发器所属域。识别常见多级同步器、复位同步器、MCP 使能受控总线、`xpm_cdc_*` 及 `--sync-primitive` 指定的同步模块，检查漏同步、同步器前组合逻辑、首级扇出、锁存器跨域采样和异步复位跨域问题。
- **形式化验证（`prove` / `lint --formal`）**：调用 `SymbiYosys`（`smtbmc` / `abc pdr`）检查仅凭网表连接无法判断的协议约束，包括同步总线相邻单比特翻转（格雷码）、多路同步信号在 0/1 拍延迟差下的重汇聚、采样期间源数据保持不变、快到慢脉冲丢失、Req/Ack 或 Valid/Ready 握手，以及异步 FIFO 空满越界。报错时保留 `.vcd` 反例波形。
- **亚稳态与 `X` 注入仿真（`lint --dynamic` / `inject`）**：在同步器首级插入 0/1 拍随机延迟抖动和跳变窗口 `1'bx`，并在模块内部嵌入协议检查逻辑（不改顶层端口）。可直接用内置激励跑 `iverilog` / `verilator --timing`，或用 `--tb-cmd`、`inject` 接入外部 testbench。
- **报告与过滤**：支持 `text`、`json`、`md`、`sarif` 输出及 Graphviz `.dot` 跨域图（`--emit-dot`）。支持生成和加载 YAML `waivers`（`--emit-waiver-template`、`--waivers`），或传入上次的 JSON 报告只看新增问题（`--baseline`）。另提供忽略 RTL 属性提示与 waiver 的严格模式（`--profile benchmark`）。

## 子命令

| 子命令 | 说明 | 示例 |
|---|---|---|
| `doctor` | 检查本机 EDA 工具路径与版本 | `cdc-verify doctor` |
| `setup` | 检查时钟/复位树覆盖情况与 `SETUP-001..005` | `cdc-verify setup --sdc design.sdc -F filelist.f --top top` |
| `lint` | 运行结构级 CDC/RDC 检查（可加 `--formal` / `--dynamic`） | `cdc-verify lint --sdc design.sdc -F filelist.f --top top` |
| `prove` | 单独运行多时钟形式化验证 | `cdc-verify prove --sdc design.sdc -F filelist.f --top top` |
| `verify` | 依次运行结构检查、形式化验证与动态仿真 | `cdc-verify verify --sdc design.sdc -F filelist.f --top top` |
| `inject` | 导出带亚稳态抖动、`X` 注入与检查器的仿真网表 | `cdc-verify inject --top top --sdc design.sdc dut.sv -o dut_cdc.sv` |
| `analyze` | 直接分析已由 Yosys 展开的 JSON 网表（`--netlist`） | `cdc-verify analyze --netlist netlist.json --config cfg.cdc.json` |
| `validate-config` | 校验 `*.cdc.json` 配置文件 | `cdc-verify validate-config examples/multi_clock_bus/cdc_config.json` |
| `qualify` | 运行 `corpus/` 下的 RTL 测试集 | `cdc-verify qualify --corpus corpus --jobs 3` |

## 检查规则

| 规则编号 | 类别 | 检查内容 |
|---|---|---|
| `SETUP-001..005` | 时钟/复位建模 | 触发器未找到所属时钟（`001`）、无效时钟或 SDC 约束（`002`）、未约束顶层输入（`003`）、多时钟驱动或异步置数触发器（`004`）、综合出锁存器（`005`） |
| `CDC-001` / `CDC-002` | 结构 | 跨时钟域信号未同步（`001`）/ 同步器级数不足（`002`） |
| `CDC-003` / `CDC-005` | 结构 | 同步器首级前有组合逻辑（`003`）/ 首级输出多路扇出、级间混入逻辑或采样沿不一致（`005`） |
| `CDC-004` (`OBL-GRAY`) | 结构 / 形式化 / 仿真 | 多比特总线直接跨域同步，且不满足相邻单比特翻转（格雷码） |
| `CDC-006` (`OBL-RECONV`) | 结构 / 形式化 / 仿真 | 多条独立同步路径在 0/1 拍亚稳态延迟差下重汇聚出错 |
| `CDC-007..011` / `CDC-BBX` | 结构 | 多比特受控数据通路跨域错误（`007`）、时钟网络毛刺或把时钟当数据用（`008`）、跨域信号直接进锁存器（`009`）、未约束输入被多个时钟域采样（`010`）、顶层输出端口时钟域不符或混合多个异步域（`011`）、未识别黑盒或未展平子模块（`BBX`） |
| `CDC-012` (`OBL-STABILITY`) | 形式化 / 仿真 | 目的域采样窗口有效期间，源域数据发生变化 |
| `CDC-013` (`OBL-PULSE`) | 形式化 / 仿真 | 快时钟域窄脉冲传向慢时钟域时漏采 |
| `CDC-014` (`OBL-HANDSHAKE`) | 形式化 / 仿真 | 跨时钟域 Req/Ack 或 Valid/Ready 握手协议错误 |
| `CDC-015` (`OBL-FIFO`) | 形式化 / 仿真 | 异步 FIFO 空满判断错误（满写溢出或空读下溢） |
| `RDC-001..005` | 跨复位域 | 跨异步复位域路径（`001`）、异步复位跨时钟域缺少复位同步器（`002`）、组合逻辑或数据寄存器驱动异步复位端（`003`）、复位有效极性不匹配（`004`）、复位同步器释放常量接成了复位有效电平（`005`） |

## 目录结构

```text
cdc_verifier/
├── Cargo.toml                  # Rust 工程配置（`cdc_verifier` 库与 `cdc-verify` 命令行）
├── LICENSE-MIT / LICENSE-APACHE# MIT 与 Apache-2.0 许可证
├── README.md / README.en.md    # 中文（默认）与英文说明文档
├── rust/src/                   # 核心代码（前端调用、网表图、时钟推导、结构规则、形式化与仿真插桩）
├── examples/                   # 可直接运行的示例（异步 FIFO、握手反例、JSON 配置与 waiver）
├── schemas/                    # `*.cdc.json` 与 JSON 报告的 Schema
├── docs/                       # 内部设计文档（`ARCHITECTURE.md`）与图标文件
├── corpus/                     # 370 个正反例 RTL 测试集与外部对比脚本
└── tests/                      # 单元测试与集成测试
```

## 开发与测试

运行全套测试需额外安装 `python3`（>= 3.10）、`git`、`verilator` 和 `yosys-slang`（测试与外部 EDA 子进程最多使用 3 个 CPU 核）：

```bash
cargo clippy --all-targets -j 3 -- -D warnings
cargo build --release -j 3
cargo test -j 3 -- --test-threads=3
./target/release/cdc-verify qualify --corpus corpus --jobs 3
```

内部实现说明见 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)，测试用例组织方式见 [`corpus/README.md`](corpus/README.md)。

## 许可证

本项目采用 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 双许可证发布（`MIT OR Apache-2.0`，可任选其一）。`corpus/external/` 下的第三方开源 RTL 测试用例保留原仓库的 BSD-3-Clause 与 Apache-2.0 许可证，详见 [`corpus/THIRD_PARTY_NOTICES.md`](corpus/THIRD_PARTY_NOTICES.md)。
