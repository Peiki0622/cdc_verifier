# Examples

这三个示例目录均包含完整的 SystemVerilog 代码与约束文件，在项目根目录下编译完 `cargo build --release -j 3` 后即可直接运行。

## 1. `async_fifo/` — 双时钟异步 FIFO（SDC 流程）

使用标准 `.sdc` 约束的双时钟格雷码异步 FIFO，依次运行结构检查、多时钟形式化验证和亚稳态仿真：

```bash
./target/release/cdc-verify verify \
  --sdc examples/async_fifo/design.sdc \
  --top async_fifo \
  examples/async_fifo/async_fifo.sv
```

## 2. `handshake_bug/` — 握手协议数据保持缺陷（形式化反例）

`req` 与 `ack` 均配有两级触发器同步器，纯静态结构检查（`lint`）可以通过；但发送端未等 `ack` 返回就每拍改写 `data_src`。加上 `--formal` 后可抓出协议违例并导出 `.vcd` 反例波形：

```bash
# 纯静态结构检查：0 error
./target/release/cdc-verify lint \
  --sdc examples/handshake_bug/design.sdc \
  --top handshake_bug \
  examples/handshake_bug/handshake_bug.sv

# 开启多时钟形式化验证：检出违例并输出反例 VCD 路径
./target/release/cdc-verify lint --formal \
  --sdc examples/handshake_bug/design.sdc \
  --top handshake_bug \
  examples/handshake_bug/handshake_bug.sv
```

## 3. `multi_clock_bus/` — JSON 配置与 `waiver` 过滤

演示不写 `.sdc`、改用 `cdc_config.json` 声明时钟/复位域，并用 `waivers.yaml` 过滤已确认的准静态配置寄存器 `cfg_mode_q`：

```bash
# 校验 JSON 配置文件
./target/release/cdc-verify validate-config examples/multi_clock_bus/cdc_config.json

# 未加载 waiver 时报告 cfg_mode_q 跨域问题
./target/release/cdc-verify lint \
  --config examples/multi_clock_bus/cdc_config.json \
  examples/multi_clock_bus/multi_clock_bus.sv

# 加载 waivers.yaml 后通过检查（1 suppressed）
./target/release/cdc-verify lint \
  --config examples/multi_clock_bus/cdc_config.json \
  --waivers examples/multi_clock_bus/waivers.yaml \
  examples/multi_clock_bus/multi_clock_bus.sv
```
