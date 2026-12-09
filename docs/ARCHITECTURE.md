# `cdc_verifier` 架构说明文档

本文档描述 `cdc_verifier`（命令行工具 `cdc-verify`）的总体定位、核心架构、开源 EDA 协同架构、规则目录、多时钟形式化与动态验证模型以及双向质检语料库设计。

---

## 1. 定位、设计目标与范围边界

### 1.1 工具定位
`cdc_verifier` 是一个**面向开源 EDA 生态的通用工程级、高性能 CDC（Clock Domain Crossing）与 RDC（Reset Domain Crossing）混合验证工具**，同时内建确定性 `benchmark` 严格模式以支持无人值守的自动化回归与基准测试。

它填补开源 EDA 生态“有综合（Yosys）、有静态时序（OpenSTA）、有形式化（SymbiYosys），但缺少闭环 CDC/RDC 验证工具”的空白，并在架构上超越现有开源纯静态结构 Linter：
- **不止于静态 Linter**：不仅做结构拓扑检查，还自动生成并执行**多时钟形式化协议证明**（含同步器亚稳态 0/1 拍建模）与**网表级亚稳态/跳变窗 `X` 注入仿真**，打通“结构分类 → 形式化证明 → 动态压测 → 工程报告”的完整闭环。
- **工程级速度与可用性**：核心分析引擎采用 **Rust** 编写为单一高性能二进制，支持全展平网表分析（清除 `keep_hierarchy` 后 `flatten -scopename`）、内置与用户注册 CDC 原语识别（`xpm_cdc_*` / `--sync-primitive`）及未识别跨域边界诊断（`CDC-BBX`）、SDC 子集、Waiver 豁免、Baseline 增量回归以及 SARIF 2.1.0 / JSON / Markdown / Graphviz DOT 输出。

### 1.2 双运行 Profile
为同时满足日常芯片工程开发与自动化评测的差异化需求，工具内置两种运行 Profile：

| 维度 | `engineer`（默认工程模式） | `benchmark`（严格评测模式） |
|---|---|---|
| 约束来源 | SDC 子集 + 可选 `cdc_config.json` + RTL 同步意图提示属性与工程声明属性（`(* cdc_static *)` / `(* glitchless_clock_mux *)` 仅在显式启用时生效） | 严格声明式 `cdc_config.json`（或显式 SDC；不凭 RTL 属性放行任何未证明路径，`(* cdc_gray *)` 总线仅作强制 `OBL-GRAY` 证明候选） |
| 人工 Waiver / 豁免 | 支持（`waivers.yaml`、对象级 `set_false_path` 及显式启用的 `(* cdc_static *)` / `(* glitchless_clock_mux *)` 属性豁免；`(* cdc_sync *)` / `(* ASYNC_REG *)` 仅声明同步意图，绝不豁免级数不足） | **禁用**（忽略一切内联豁免属性与外部 Waiver，所有裁决必须确定性自动完成） |
| 未定域 FF / 约束缺口 | 未定域 FF（`SETUP-001`）与未消歧多时钟 FF（`SETUP-004`）报 `Error` 并阻断；端口/SDC/锁存器约束缺口（`SETUP-002`/`003`/`005`）默认记 `Warning`/`Info`（`--strict` 可升级） | `SETUP-001..005`（除信息级提示外）均记 `Error` 阻断并判 `INCONCLUSIVE` / `FAIL` |
| 增量基线回归 | 支持 `--baseline prev.json` 仅拦截新增违例 | 禁用，全量判定 |
| 报告输出 | JSON / SARIF 2.1.0 / Markdown / DOT / Waiver 模板 | 兼容 `schemas/cdc_report.schema.json` 与流水线 `stage_report` |

### 1.3 设计目标
- **零微架构偏见（零误杀）**：同时放行所有物理上安全的 CDC 实现，包括 Cummings 组合读异步 FIFO（含下游算术/移位/译码）、FWFT 寄存预取 FIFO、展平为 FF 阵列的小深度异步 FIFO、4-phase / 2-phase 握手、MCP（多周期使能同步路径）、脉冲同步器以及合法复位同步器。
- **零真缺陷漏网（零漏杀）**：精准捕获未同步控制/数据跨域（如 `wwritten -> rempty`）、同步器级数不足、同步前组合毛刺、同步链第 1 级多扇出、未编码多比特总线、异步 FIFO 满空差拍写覆盖、独立同步重汇聚、非法时钟 Mux/数据驱动时钟、以及异步复位域交叉（RDC）。
- **高性能与可扩展性**：10K~100K FF 规模展平网表的 Setup + 结构/RDC 分析目标耗时 **< 1 秒**；通过等价类归约、逻辑锥剪枝（`cutpoint`）与标准同步原语识别防止复杂多域 SoC/Router 状态空间爆炸。
- **100% 开源 EDA 兼容 & 零商业依赖**：仅依赖标准开源工具（`yosys`、`slang.so`、`sby`、`bitwuzla`/`z3`、`iverilog`/`vvp`、`verilator`），支持完全离线运行。

### 1.4 非目标与范围边界
- **不取代物理时序签核（STA）**：建立/保持时间与路径延迟约束由 OpenROAD/OpenSTA 独立负责。
- **专注多时钟 CDC / RDC / GALS**：纯无时钟异步电路（QDI 双轨、Muller C-element 网络、Bundled-Data 速度无关性与险象验证）属于独立形式化理论域（如 STG / Speed-Independence 检查），不在本工具 CDC 规则内混写，由独立异步结构审计工具承接。

---

## 2. 技术选型与开源 EDA 兼容矩阵

### 2.1 核心语言选型：独立 Rust 单二进制（`cdc-verify`）

经过对本机工具链（`rustc 1.94.0`、`g++ 11.4.0`、`yosys 0.70+221`、`Python 3.10`）的实测与权衡，确定核心引擎采用 **Rust**，作为独立单二进制发行，通过子进程与标准交换格式（Yosys JSON / RTLIL）协同开源 EDA 工具：

- **为什么不用 Python 作为核心引擎？**
  - 在万级至十万级 FF 的网表上，Python 进行逐 bit 反向扇入锥追踪、同步链匹配与重汇聚分析存在 50~100× 性能差距，且 JSON 反序列化内存开销大，难以支撑“快且通用”的工程定位。
- **为什么不做成 Yosys C++ 插件（`.so`）？**
  - 实测 `yosys 0.70+221` 的内部 C++ API 随版本频繁演进（如 `ModuleNameId` 类型变更、宏接口变动、`clang++` 编译参数耦合），插件与特定 Yosys 版本的 ABI 强绑定，在不同机器/容器环境极易编译或加载失败，损害通用工程工具的可移植性。
  - Yosys 同时原生提供 `write_json` 与 `read_json`（以及 `write_rtlil`/`read_rtlil`），Rust 引擎直接消费/改写标准 JSON 网表即可实现分析与动态插桩，**完全解耦 Yosys 内部 C++ ABI**（兼容 Yosys 0.40 ~ 0.70+），并且天然支持 `analyze --netlist design.json` 复用已有综合产物。
- **Rust 的工程优势**：
  - 紧凑数组图表示（`BitId(u32)`、`CellId(u32)`、CSR 邻接表、位图域集合）+ 多线程并行遍历，实现亚秒级结构与 RDC 分析；
  - 单文件可执行体，零 Python 运行时依赖，便于集成进 CI 容器与离线评测环境；
  - 借用检查与强枚举类型使复杂图状态、规则裁决和进程组超时回收逻辑更可靠。

### 2.2 开源 EDA 兼容矩阵（已验证本机基线）

| 角色 | 工具 | 已验证版本 | 用途与调用策略 |
|---|---|---|---|
| RTL 前端与网表归一化 | `yosys` + `slang.so` | `0.70+221` | 优先 `-m slang` 执行 `read_slang`（完整 SV-2017/2023 支持）；无插件时回退 `read_verilog -sv`；亦用于 `read_json; write_verilog` 写回插桩网表 |
| 多时钟形式化驱动 | `sby` (`yosys-smtbmc`) | `v0.70` | `mode bmc` / `mode prove` + `multiclock on` + `clk2fflogic` + `cutpoint`/`abstract` |
| SMT 求解器 | `bitwuzla` / `z3` | `0.9.1` / `5.4.1` | 位向量 SMT 求解（默认 `bitwuzla`，支持回退 `z3`） |
| 4 态事件仿真 | `iverilog` / `vvp` | `11.0` | 跳变窗四态 `X` 注入与复位/亚稳态传播验证 |
| 高速 2 态仿真 | `verilator` | `5.053` | 同步链随机 `0/1` 拍抖动长周期压测 |
| 可选独立 SV 诊断 | `slang` | `12.0.0` | 独立严格 SystemVerilog 前端语法检查 |

---

## 3. 核心子系统全景

对标主流工业 CDC 验证体系，引擎由以下六个协同子系统构成：

```text
Inputs:
  RTL sources / -F filelist.f / pre-elaborated netlist.json
  + SDC constraints (.sdc) and/or cdc_config.json
  + optional waivers.yaml / --baseline prev_report.json

[Frontend — eda/yosys.rs]:
  Yosys (-m slang read_slang | read_verilog -sv)
    -> hierarchy -top <top>; proc; memory -nomap; flatten -scopename; opt_clean
    -> artifacts: 临时 dut_netlist.json（除非指定 --keep-json 导出；保留 hdlname / src / 属性，禁 opt/abc/techmap）+ 库级可选 dut.il (RTLIL, emit_rtlil)

[Setup & Census — setup/]:
  NetlistIR (紧凑 u32 位级 CSR 图) + SDC/Config 解析
    -> 时钟树反向追踪 (buf/inv/mux/ICG/分频/PLL) + case_analysis 定值
    -> 复位树追踪 (ARST/SRST 源、极性、同步释放识别)
    -> Flop Census (已定域 FF / 未定域 FF / 未约束端口 / 黑盒统计)
    -> SETUP 诊断：`SETUP-001`（未定域 FF）与 `SETUP-004`（未消歧多时钟 FF）在双模式下均报 `Error` 阻断；`SETUP-002`/`003`/`005` 在 `benchmark` 模式阻断，在 `engineer` 模式记 `Warning`/`Info` 并标记覆盖缺口

[Structural & RDC Engine — structural/]:
  并行反向扇入锥着色 -> 枚举全量跨域路径 (FF->FF, Port->FF, FF->Port, Mem/Latch)
    -> 8 类同步方案识别 + 结构/RDC 规则引擎 (SETUP/CDC/RDC/BBX)
    -> 输出 CdcPlan（`--emit-plan PATH` 可导出 JSON）:
         - hard_violations[]        (100% 物理无争议硬违例)
         - rdc_findings[]           (异步复位跨域/无复位同步器/数据驱动复位)
         - sync_chains[] & sync_buses[]
         - payload_crossings[]      (FIFO 存储体 / MCP / 握手持值总线)
         - reconvergences[]         (独立同步路径重汇聚)
         - unclassified_crossings[] (静态无法定性的灰区路径)

[Formal Protocol & Metastability Engine — formal/]:
  dut_netlist.json + CdcPlan + DomainMap
    -> ObligationGenerator 生成 6 类证明义务:
         OBL-GRAY / OBL-STABILITY / OBL-PULSE / OBL-HANDSHAKE / OBL-FIFO / OBL-RECONV
    -> EquivalenceGroupReducer (填充切点/全锥同构键、对称通道模板归约与逐子组全锥非空性校验)
    -> HarnessGenerator:
         - 多时钟异步交错 ($global_clock + anyseq clocks)
         - 源端向量探针 0/1 拍偏斜建模 (用于 OBL-RECONV；保持 DUT 同步器结构不变)
         - JSON 位级探针与上近似切点逻辑锥剪枝
    -> SbyRunner (并发受控 + 独立会话树超时回收)
    -> 输出 FormalSummary（并入联合报告，或由 `prove --json PATH` 写出独立 JSON：PROVEN / BOUNDED_PASS / COUNTEREXAMPLE+VCD / TIMEOUT / UNKNOWN）

[Dynamic Metastability & X-Injection Engine — dynamic/]:
  dut_netlist.json + CdcPlan
    -> NetlistInstrumenter (改写 JSON 网表 -> yosys read_json; write_verilog -> dut_cdc_inst.sv):
         - 对 SYNC_CHAIN 插入随机 0/1 拍抖动单元 (OpenTitan prim_cdc_rand_delay 模型)
         - 对受控荷载与灰区跨域路径插入跳变窗四态 X 注入
         - 生成内嵌或独立 Verilog/SV 协议监视器
    -> MetaSimDriver (iverilog 四态 / Verilator 高速长周期压测)

[Verdict, Waivers & Reporting — pipeline/]:
  联合裁决 (engineer / benchmark) + Waiver 匹配 + Baseline Diff
    -> 输出联合报告（`--format json|sarif|md|text [-o PATH]`、`--emit-dot PATH`、`--emit-waiver-template PATH`、`--emit-stage-report PATH`）
```

---

## 4. 核心子系统详细设计

### 4.1 高性能位级网表 IR（`ir/`）
为确保十万级 FF 网表的亚秒级分析速度，内部 IR 放弃面向对象的字符串指针图，采用数据导向（Data-Oriented）布局：
- **索引类型与信号名表**：`BitId(u32)`、`CellId(u32)`、`DomainId(u16)`，配合按 `BitId` 索引的显示名表 `bit_names: Vec<Option<String>>` 与保留全部别名的 `netnames: Vec<(String, Vec<BitId>)>`（供 SDC 对象精确匹配）。
- **CSR 邻接表**：
  - `bit_driver: Vec<Option<BitDriver>>`（记录每个 bit 来自顶层端口 `Port` 或单元输出引脚 `CellOut` 的 O(1) 驱动源）；
  - `bit_sinks_offset: Vec<u32>` + `bit_sinks_data: Vec<BitSink>`（紧凑负载数组，Cache 友好）。
- **Cell 分类编码**：精确识别 Yosys 全部时序单元（`$dff`, `$dffe`, `$adff`, `$adffe`, `$sdff`, `$sdffe`, `$sdffce`, `$aldff`, `$aldffe`, `$dffsr`, `$dffsre`, `$_DFF_*`）、锁存器（`$dlatch`, `$adlatch`, `$dlatchsr`, `$_DLATCH_*`）、存储器（`$mem_v2`, `$memrd_v2`, `$memwr_v2`）以及黑盒/原语实例。
- **源码可追溯性**：保留每个 Cell/Wire 的 `hdlname`、`src`（`file:line`）及 RTL 属性（`(* cdc_sync *)`、`(* cdc_gray *)`、`(* cdc_static *)`、`(* cdc_handshake *)`、`(* reset_sync *)`、`(* ASYNC_REG *)`），供报告与 SARIF 直接定位源码行。
- **有界图遍历护栏**：默认在有界预算（`max_cone_depth = 512`、`max_cone_bits = 100_000`）内完整回溯组合锥防止病态网表爆内存；一旦 CDC 或 RDC 回溯触发截断，显式计入 `CdcPlan.truncated_cones` 并将报告裁决标为 `Inconclusive`，绝不静默遗漏。

### 4.2 Setup 与 SDC 子集支持（`setup/`）

#### 支持的约束输入
- **声明式配置（`cdc_config.json`）**：继续兼容现有 `schemas/cdc_config.schema.json`（时钟端口、位宽/多通道前缀、复位、端口域规则、策略预算），适合多通道阵列与自动化评测。
- **标准 SDC 子集（`.sdc`）**：
  - `create_clock -name <n> -period <p> [-add] [get_ports <p>]`（支持同端口多模式时钟）；
  - `create_generated_clock -name <n> -master_clock <m> -source <pin> -divide_by/-multiply_by [get_pins <pin>]`；
  - `set_clock_groups -asynchronous | -logically_exclusive | -physically_exclusive -group {...} -group {...}`；
  - `set_false_path -from/-to/-through`（时钟对等价异步；对象级精确匹配时仅对准静态违例记录已审查抑制，不静默丢弃）；
  - `set_max_delay <v> -datapath_only -from [get_clocks A] -to [get_clocks B]`（标注为有界异步跨域，仍需同步器）；
  - `set_input_delay` / `set_output_delay`（按 bit 为顶层 I/O 端口绑定时钟域，支持 `[all_inputs]`、`[all_outputs]`、`remove_from_collection`、`add_to_collection`）；
  - `set_case_analysis <0|1> [get_ports <p>]`（用于静态裁剪时钟 Mux/测试模式分支）。
- **时钟关系矩阵**：区分 `Synchronous`（同源派生时钟，或 SDC 中未配置 `set_clock_groups`/时钟级 `set_false_path`/`set_max_delay -datapath_only` 的主时钟对——遵循 STA 默认同步语义并产出 `SETUP-002` `info` 提示；`cdc_config.json` 中声明的不同时钟域默认互为 `Asynchronous`）、`Asynchronous`（异步时钟组）与 `Exclusive`（逻辑/物理互斥，不共存，跨域不可达）。

#### Flop Census（覆盖普查）
借鉴 `vyges-cdc` 的显式覆盖理念，每次运行均在报告头部输出普查表：
- 总时序单元数 / 成功归域 FF 数 / 未定域 FF 数（附列表）；
- 异步复位 FF 数 / 同步复位 FF 数 / 无复位 FF 数；
- 已约束顶层数据端口数 / 未约束顶层输入端口数；
- 黑盒与灰盒实例数及其覆盖状态。

### 4.3 结构规则目录与同步方案识别（`structural/`，含 `structural/rdc.rs`）

#### 统一稳定 Rule ID 目录

| Rule ID | 类别 | 默认严重度 | 检测内容 | 处置路径 |
|---|---|---|---|---|
| `SETUP-001` | Setup | error | 触发器 `CLK` 无法回溯到任何已声明时钟源 | 阻断或标记不完整 |
| `SETUP-002` | Setup | error/warn/info | 未在 SDC/Config 中声明的时钟端口或无效时钟约束（`benchmark`: error；`engineer`: warn）；SDC 中未显式声明异步/互斥组的主时钟对按 STA 默认同步处理并记录 `info` 提示 | 未声明时钟端口阻断或告警；异步时钟对需显式声明 `set_clock_groups` |
| `SETUP-003` | Setup | warn/error | 顶层数据输入端口未绑定时钟域（`<unconstrained>`；仅驱动复位端子或被 `set_case_analysis` 定值的端口自动豁免） | 标记为独立外部域 |
| `SETUP-004` | Setup | error/info | 同一触发器存在未消歧的多时钟驱动（同源互斥模式时钟豁免，双模式下均报 `error`）；`$aldff` 非常量异步加载数据端记录 `info` 提示 | 未消歧多时钟在双模式下均报硬违例 |
| `SETUP-005` | Setup | warn/error | 推断出非预期的电平敏感锁存器（`$dlatch`） | `engineer`: warn；`benchmark`: error |
| `CDC-001` | Structural | error | 单比特/多比特或存储器写端口跨时钟域信号无有效同步器（含无同步意图的单级捕获） | `HARD_VIOLATION` |
| `CDC-002` | Structural | error | 具备同步器意图（属性/命名/原语 `DEST_SYNC_FF`）但同步级数小于 `min_sync_stages`（默认 2，可配 3） | `HARD_VIOLATION` |
| `CDC-003` | Structural | error | 跨域信号在进入第 1 级同步 FF 前经过组合逻辑（毛刺风险） | `HARD_VIOLATION` |
| `CDC-004` | Structural/Formal | error | 多比特总线未做格雷编码/限定符门控而直接 2-FF 裸同步 | `HARD_VIOLATION`（格雷候选交 `OBL-GRAY` 证明） |
| `CDC-005` | Structural | error | 同步链第 1 级输出存在多扇出，或同步级之间夹杂组合逻辑/反向边沿/使能门控 | `HARD_VIOLATION` |
| `CDC-006` | Structural/Formal | warn/error | 重汇聚（Reconvergence）：同一源域经多条非格雷独立同步路径在目标 FF 或输出端汇合（纯 mux 降为 info） | 结构单跑：`engineer` warn / `benchmark` `Inconclusive`；开启形式化 `OBL-RECONV`：反例升 `error`（附 VCD），证明通过免除告警 |
| `CDC-007` | Structural/Formal | info | 受限定符保护的荷载数据跨域（异步 FIFO 存储体、MCP 使能、Req/Ack 持值总线） | 归类为 `QUALIFIED_DATA`，派生 `CDC-012` / `CDC-014` / `CDC-015` 证明义务 |
| `CDC-008` | Clock Net | error | 时钟信号被接入数据通路，或非无毛刺/非 ICG 组合门、混入双时钟的锁存器驱动 `CLK` | `HARD_VIOLATION` |
| `CDC-009` | Structural | error | 跨时钟域路径目的端为电平敏感锁存器而非边沿触发器 | `HARD_VIOLATION` |
| `CDC-010` | Structural | error/warn | 未约束顶层输入进入时序采样锥：跨多异步域直采为 `error`；单域采样在 `engineer` 为 `warning`、`benchmark` 为 `error` | `HARD_VIOLATION` / 方法学告警 |
| `CDC-011` | Structural | error/warn | 顶层输出时序契约检查：违背 `set_output_delay` 异步契约或单输出位组合合并多异步域为 `error`；部分声明契约下的漏签在 `engineer` 为 `warning`、`benchmark` 为 `error` | `HARD_VIOLATION` / 方法学告警 |
| `CDC-012` | Formal/Dynamic | error | 开环受控荷载保持违例（`OBL-STABILITY`）：目的域采样使能有效窗口内源域荷载发生翻转 | 形式化/动态反例（附 VCD） |
| `CDC-013` | Formal/Dynamic | error | 快到慢脉冲/事件丢失（`OBL-PULSE`）：单拍未展宽脉冲或缺少边沿重构的翻转同步器漏采事件 | 形式化/动态反例（附 VCD） |
| `CDC-014` | Formal/Dynamic | error | 闭环握手载荷采样稳定性违例（`OBL-HANDSHAKE`）：目的域有效采样边沿及紧邻保持步内在途荷载发生翻转 | 形式化/动态反例（附 VCD） |
| `CDC-015` | Formal/Dynamic | error | 异步 FIFO 满/空指针保护失效（`OBL-FIFO`）：读写指针差值越过存储深度上界或空读下溢 | 形式化/动态反例（附 VCD） |
| `CDC-SDC` | Structural | info | `engineer` 模式下跨时钟域路径被对象级 `set_false_path` 显式豁免（记录 SDC 行号供工程审计；`benchmark` 模式禁用对象级豁免） | 审计记录（仅 `engineer` 模式） |
| `RDC-001` | RDC | error | 同/同步时钟域内的复位域数据交叉：源 FF 异步复位断言集合不包含于目的 FF 断言集合（源可被异步复位而目的继续采样） | `RDC_VIOLATION` |
| `RDC-002` | RDC | error | 异步复位释放未同步至目的时钟域（含跨异步时钟域释放、旁路同域已有复位同步器、或跨多域仅部分同步主复位） | `RDC_VIOLATION` |
| `RDC-003` | RDC | error | 组合毛刺直接驱动 FF 异步复位/置位脚（`$dffsr` 常量优先级树、静态 `set_case_analysis` 复位 mux 及复位同步器自身级豁免） | `HARD_VIOLATION` |
| `RDC-004` | RDC | error | 复位极性不匹配：配置或端口 `(* reset_polarity *)` 声明与 FF 触发电平不一致，或前置寄存器复位态输出电平与消费端有效电平相反 | `RDC_VIOLATION` |
| `RDC-005` | RDC | error | 复位同步器释放极性反接：首级正常时钟采样移入的常量等于其复位断言值，导致输出永久卡死在复位态 | `RDC_VIOLATION` |
| `CDC-BBX` | Hierarchy | error | 无法安全抽象的黑盒边界（多时钟黑盒、内部出时钟等）显式声明覆盖缺口 | 需展开、注册 `--sync-primitive` 或显式 Waiver |

#### 识别的 8 类同步方案
- **N-FF 同步链**（2-FF / 3-FF）：连续同域、同沿、无中间逻辑、第 1 级单扇出（仅进第 2 级）。
- **格雷码（单比特跳变）多比特同步总线**：同向量归组（结构侧识别 XOR-shift 格雷提示或 `(* cdc_gray *)` 标注；在 `benchmark` 模式默认配置下，仅凭 `(* cdc_gray *)` 标注的多比特总线绝不直接放行或豁免重汇聚，而是强制派生 `OBL-GRAY` 形式化证明义务，未运行或未通过证明则判 `INCONCLUSIVE` / `FAIL`；仅当显式启用 `--defer-reconvergence` 分阶段交接时，结构门禁才将 `OBL-GRAY` 与 `CDC-006` 重汇聚证明延后移交下游独立形式化阶段裁决，结构阶段放行并不代表证明完成；常规 One-Hot 跳变会同时翻转 2 比特，不满足 `OBL-GRAY`，需改用格雷编码或受控使能/握手跨时钟域）。
- **异步 FIFO 存储体**：`$mem_v2` 跨读写时钟域，或展平后的离散 FF 阵列配合格雷码读写指针选择译码，交由 `OBL-FIFO`（配合读写指针同步总线的 `OBL-GRAY`）证明。
- **MCP（Multi-Cycle Path 使能同步）**：数据直跨时钟域但目的寄存器 `EN` 或前端 mux 选择受已同步控制信号门控，交由 `OBL-STABILITY` 证明。
- **Req/Ack 握手（4-phase / 2-phase）**：源↔目双向控制同步环 + 持值数据寄存器，闭环返回 `ack` 门控源端时生成 `OBL-HANDSHAKE` 证明（开环单向使能持值则归为 `OBL-STABILITY`）。
- **脉冲同步器（Toggle + Edge Detect）**：源域翻转触发器 + 2-FF 同步 + 目的域 XOR 边沿检测，可选启用 `OBL-PULSE`。
- **复位同步器**：固定常量输入 `1'b1`/`1'b0`、异步置位、目的时钟同步移位 2+ 级，输出驱动同域 FF 的 `ARST`。
- **已知同步器原语与属性**：内置精确识别 Xilinx `xpm_cdc_single` / `xpm_cdc_array_single` / `xpm_cdc_gray` / `xpm_cdc_handshake` / `xpm_cdc_pulse`、OpenTitan `prim_flop_2sync` / `prim_pulse_sync` / `prim_fifo_async` / `prim_fifo_async_simple`、PULP `cdc_2phase` / `cdc_4phase` / `cdc_fifo_gray`、用户 `--sync-primitive` 注册模块，以及 `engineer` 模式下的 `(* cdc_sync *)` / `(* ASYNC_REG = "TRUE" *)` 同步意图属性（原语模块均须解析源与目的时钟域归属并校验 `DEST_SYNC_FF` / `SRC_SYNC_FF` / `NUM_STAGES` / `SYNC_STAGES` 级数；域归属未解析或级数参数非法时拒绝认证并报 `CDC-BBX`）。

### 4.4 多时钟形式化证明与亚稳态建模（`formal/`）

#### 4.4.1 多时钟异步交错环境（`sby` `multiclock on`）
- 顶层由全局步进时钟 `(* gclk *) reg gclk;` 驱动，Yosys 通过 `clk2fflogic` 将多时钟触发器转为基于 `gclk` 的等效时序逻辑；
- 声明的 $K$ 个异步时钟 `clk_0 .. clk_{K-1}` 均由无约束 `(* anyseq *)` 驱动，完全覆盖任意频率比、任意相位漂移与同时沿；同源/派生时钟按比例关系约束；
- 主输入信号约束为仅在其所属时钟域配置的有效时钟沿（上升沿或下降沿）变化，消除非物理输入毛刺；
- 复位信号遵循配置假设（初始同时有效若干拍，随后允许按本地时钟任意错峰同步释放）。

#### 4.4.2 同步器形式化亚稳态 0/1 拍偏斜探针建模
不同于第 4.5 节动态引擎直接改写网表 `stage1.D` 连线插入 `__cdc_sync_jitter` 单元，形式化引擎在 `OBL-RECONV` 等重汇聚证明中采用**源端向量探针偏斜建模**（`formal/harness.rs`）：保持 DUT 内部同步器结构不变，通过 JSON bit-ID 探针观测重汇聚同步组对应的当前源向量 `cdcprobe_0` 与上一拍源向量 `sp`，并引入逐通道无约束选择向量：
```systemverilog
(* anyseq *) wire [W-1:0] meta_sel;
wire [W-1:0] s1m = cdcprobe_0 ^ ((cdcprobe_0 ^ sp) & meta_sel);
```
该模型在每次源信号多比特同时跳变时，允许求解器**逐比特独立选择旧值或新值（0/1 拍通道偏斜混合向量 `s1m`）**，证明任意通道偏斜组合是否会拼出既不等于 `cdcprobe_0` 也不等于 `sp` 的撕裂中间态。

#### 4.4.3 六类形式化证明义务
- **`OBL-GRAY`（同步总线单比特跳变）**：
  对宽度 $W \ge 2$ 的同步总线 $B$（源域 $D_s$，源复位 $R_s$）：
  $$\text{assert}\big(R_s \land R_{s,\text{prev}} \implies ((B \oplus B_{\text{prev}}) \mathbin{\&} ((B \oplus B_{\text{prev}}) - 1)) = 0\big)$$
- **`OBL-STABILITY`（采样窗载荷稳定性）**：
  对受已同步使能/限定符门控的跨时钟域载荷路径（MCP / 握手数据总线），由门控文字合取重建目的域采样条件 `cap_now = armed && dst_rose && cap_en`（可选附加声明的源/目时钟频率比有界假设），在全局步进时钟下锁存上一拍载荷 `pay_q` 与上一拍采样标志 `cap_now_q`，并证明伴随非空 `cover (cap_now)` 的采样保持性质：
  $$\text{assert}\big(\text{armed} \land (\text{cap\_now} \lor \text{cap\_now\_q}) \implies \text{pay} = \text{pay}_q\big)$$
  - 该断言证明目的域有效捕获边沿及其紧邻保持步内跨时钟域载荷不发生翻转（若源端在目的域采样窗内提前改写数据或缺失应答互锁，求解器立即给出 `.vcd` 反例）；对于采样使能文字之外由下游组合逻辑动态屏蔽可观测性的情形，则由 `dynamic/` 四态跳变窗 `X` 注入引擎覆盖。
- **`OBL-PULSE`（跨时钟域事件有界送达）**：在源端事件最小发射冷却间隔（`can_launch`）与可选声明的源/目时钟频率比有界假设下，跟踪已接收源端事件的挂起标志 `pending` 与目的域采样边沿计数 `wait_dst`，证明每次合法发射的事件均在给定目的时钟边沿上界内于目的域重建输出脉冲（`assert (wait_dst < lat)`，伴随非空 `cover (dst_pulse)`），防止快→慢时钟吞事件（非源端电平脉冲宽度保持证明）。
- **`OBL-HANDSHAKE`（闭环握手载荷采样稳定性）**：对限定符源端控制寄存器受目的域同步回传应答（return ack）门控的闭环握手数据通路，不附加任何源/目时钟频率比假设，在无界异步时钟交错调度下证明目的域有效捕获边沿及其紧邻保持步（`cap_now || cap_now_q`）内跨时钟域载荷保持不变（`pay == pay_q`，伴随非空 `cover (cap_now)`）。
- **`OBL-FIFO`（异步 FIFO 满空边界）**：证明满态禁写保护与空态禁读保护，防止写指针追上并覆写读指针所指槽位。
- **`OBL-RECONV`（重汇聚无撕裂安全）**：在启用逐通道 0/1 拍形式化亚稳态偏斜模型（`s1m = cdcprobe_0 ^ ((cdcprobe_0 ^ sp) & meta_sel)`）下，证明目的域复位释放后的每个有效采样边沿均满足 `s1m == cdcprobe_0 || s1m == sp`（伴随非空 `cover (cdcprobe_0 != sp)`），即任意独立通道偏斜组合不会在重汇聚处拼出既非当前拍也非上一拍的撕裂中间向量。

#### 4.4.4 规模控制与防爆炸策略
- **双键网表 DAG 同构等价类归约（`equiv_groups.rs`）**：每条证明义务同时提取上近似切点锥规范转录键（`equiv_key`）与未裁剪全锥规范转录键（`full_equiv_key`，完整编码线网连接、单元参数、端口环境角色、`case_analysis` 与 Yosys `init` 初态），按类内最大 `depth_hint` 选取代表实例；仅当切点上近似模型经 SBY 证明安全且逐个全锥子组通过批量 `cover` 非空性校验后才跨全锥复用结果（未触发的非 Gray 子组记 `Unknown`，未触发的 Gray 子组进入全锥 `abc pdr` 静默无界证明），否则自动细化至精确 `full_equiv_key` 逐组求解；
- **JSON 级时序/步进 `$anyseq` 上近似锥剪枝（`harness.rs`）**：直接在 Yosys JSON 网表上做反向扇入锥裁剪与结构化切点改写（`CutMode::GrayCounter`、`CutMode::FifoPointers`、`CutMode::SeqHops(3)`，将外部寄存器 `D` 或合取守卫外部请求线替换为 `$anyseq` 并保留完整时钟与复位树，门级或特殊引脚触发器自动保持原样不裁剪），大幅缩减 SMT 状态空间；
- **BMC 与无界归纳联合求解**：通过 `mode bmc`（默认 `bitwuzla`，工具错误回退 `z3`）捕获有界反例，并按策略执行 `mode prove`（k-induction，或仅针对静默 `OBL-GRAY` 的共享位级降阶 `abc pdr` + 字级 SMT BMC 确认）；
- **会话与进程树隔离回收**：通过 `sched_setaffinity` 硬性限制 CPU 亲和度 `<= 3` 核，每个子进程启动独立会话 `setsid`，超时后先 `SIGSTOP` 冻结整个会话树与嵌套 `setpgrp`/`setsid` 后代进程组再统一 `SIGKILL` 清理；结果严格区分 `PROVEN` / `BOUNDED_PASS` / `COUNTEREXAMPLE` / `TIMEOUT` / `UNKNOWN` / `TOOL_ERROR`。

### 4.5 网表级动态亚稳态与跳变窗 `X` 注入（`dynamic/`）
针对深度超出 BMC 步长（例如深 FIFO 绕回、长周期仲裁交互）的缺陷，引擎直接改写 Yosys JSON 网表并通过 `yosys -p "read_json ...; write_verilog ..."` 生成无须改写原始 RTL 的插桩网表 `dut_cdc_instrumented.v`：
- **Sync-Chain 随机 `0/1` 拍抖动**（借鉴 OpenTitan `prim_cdc_rand_delay`）：
  在每条 `SYNC_CHAIN` 的 `src_q -> stage1.D` 插入确定性 LFSR / 可控种子驱动的 0/1 拍延迟选择器（默认开启抖动，支持通过 `+cdc_meta_seed=<N>` 在 `iverilog` 与 `Verilator` 中复现每一次失效，或通过 `+cdc_meta_disable` 关闭抖动）。
- **非同步链跳变窗四态 `X` 注入**：
  对 `QUALIFIED_DATA` 与 `UNCLASSIFIED_CROSSING` 的源比特，在 `iverilog` 四态仿真下，当源端跳变后尚未跨过 1 个目标域安全保持窗时输出 `1'bx`。合法限定符屏蔽时 `0 ? x : 0` 仍保持确定值；一旦存在漏同步或差拍覆盖，`1'bx` 立刻污染下游状态机与输出端口。
- **可选仿真断言导出**：将 `OBL-GRAY` / `OBL-STABILITY` 等协议检查器导出为独立 SystemVerilog Monitor 模块，方便挂入外部回归测试台。

### 4.6 裁决、豁免、增量回归与多格式报告（`pipeline/`）
- **裁决逻辑**：
  - 任一未豁免的 `HARD_VIOLATION` / `RDC_VIOLATION` → `FAIL`；
  - 任一形式化 `COUNTEREXAMPLE` → `FAIL`（附 VCD 路径）；
  - 任一动态亚稳态/X 注入失败 → `FAIL`；
  - 存在形式化 `UNKNOWN` / `TOOL_ERROR`、`benchmark` 模式下的形式化 `TIMEOUT` 或 `SETUP` 覆盖缺口，或 `engineer` 模式下存在形式化 `TIMEOUT` 且未能由同次运行中 `PASS` 的动态仿真把全部超时义务逐项覆盖（要求零 `COUNTEREXAMPLE` / `UNKNOWN` / `TOOL_ERROR`） → `INCONCLUSIVE`（绝不误报 `PASS`）。
- **豁免与对象级路径例外（仅 `engineer` 模式）**：
  - `waivers.yaml`（按 glob 通配符匹配必填 `rule_id` 及可选 `src_domain` / `dst_domain` / `source` / `sink`，强制要求非空 `reason`，支持可选 `owner`）命中的违例移入报告的 `suppressed[]`（`SuppressedFinding`）供审计；
  - 对象级 SDC `set_false_path` 豁免的跨域路径在报告 `findings[]` 中生成 `info` 级 `CDC-SDC` 审计记录（附 SDC 行号）；显式启用的 `(* cdc_static *)` 与 `(* glitchless_clock_mux *)` 仅在 `engineer` 模式下按工程声明放行对应准静态路径或无毛刺时钟切换原语；
  - `benchmark` 模式强制忽略 `waivers.yaml` 与内联豁免属性，并禁用对象级 `set_false_path` 豁免。
- **增量基线（`--baseline`）**：按单射 JSON 五元组指纹 `["code","src_domain","dst_domain","source","sink"]` 比对历史报告，区分 `new` / `carried_over` / `resolved`，支持 CI 仅对新增 CDC 缺陷阻断 PR。
- **输出格式**：
  - `cdc_report.json`（机器可读，兼容 `schemas/cdc_report.schema.json` 并平滑演进至 v0.2）；
  - `cdc_report.sarif`（**SARIF 2.1.0**，原生接入 GitHub Code Scanning / VS Code）；
  - `cdc_report.md`（人类可读摘要 + Flop Census + 域交叉矩阵 + 违例详情）；
  - `cdc_graph.dot`（Graphviz 跨域拓扑图，按时钟域着色并标出违例边）；
  - `waivers.template.yaml`（按当前违例一键生成可编辑豁免模板）；
  - `stage_report.json`（自动化流水线阶段报告格式）。

---

## 5. 双向质检语料库与变异生成方案（`corpus/`）

每次修改规则、同步识别器、形式化模板或插桩逻辑，均须通过双向回归门禁：**正样本零误杀（FP = 0%）**、**负样本零漏杀（FN = 0%）**。

### 5.1 语料分区与来源（完整盘点见 [`corpus/README.md`](../corpus/README.md)）
- **外部开源基准回归集（`corpus/external/`，固定上游 commit 并由 `THIRD_PARTY_NOTICES.md` 记录协议）**：
  - `rtl-buddy/rtl-buddy-cdc`（BSD-3-Clause）：覆盖 30+ CDC/RDC 规则的配对 `good`/`bad` 微基准；
  - `jyrj/crux`（Apache-2.0）：多域 SoC、Gray/Handshake/Glitch-Free Clock Mux 与工程豁免场景。
- **自研正/负样本与确定性变异生成（`corpus/valid/`、`corpus/buggy/`、`corpus/mutator/`）**：
  - `corpus/valid/` 收录自研多域正样本（涵盖 Cummings 经典组合读/FWFT/展平 FF 阵列异步 FIFO、MCP、Req/Ack 握手、脉冲与复位同步器，以及兼容 OpenTitan `prim_*` / Xilinx `xpm_cdc_*` 语义的原语封装场景）；
  - `corpus/mutator/generate_mutants.py` 从 `corpus/valid/` 中带 `//@mut` 锚点的种子确定性生成 `corpus/buggy/generated/` 负样本（`M01..M12` 变异算子与目标规则详见 [`corpus/mutator/README.md`](../corpus/mutator/README.md)），配合 `corpus/buggy/manual/` 手写结构/形式化/动态负样本形成双向门禁。
- **仓内多时钟项目黄金解与变异体（`corpus/projects/`）**：
  - 收录 `axi4l-async-xbar-4x4` 与 `gals-async-vc-router-5p` 黄金参考实现、真实 CDC 缺陷变异体、非 CDC 功能/复位变异体（防误报守卫）及静态语法门禁拦截项。

### 5.2 交叉验证（Cross-Oracle）
在回归 CI 中提供可选交叉比对脚本，将同一批结构类样本同时运行于 `cdc-verify` 与外部开源工具（如 `rtl-buddy-cdc` / `crux`），自动生成差异矩阵，持续审计是否存在误判或漏检盲区。

---

## 6. 仓库目录结构

实际工程目录结构与模块职责概览统一维护于 [`README.md`（`## 目录结构`）](../README.md)（英文版见 [`README.en.md`](../README.en.md)），语料库分区与 `case.json` 字段规范详见 [`corpus/README.md`](../corpus/README.md) 与 [`corpus/SCHEMA.md`](../corpus/SCHEMA.md)。
