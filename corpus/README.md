# CDC/RDC 双向质检语料库（Qualification Corpus）

本目录是 `cdc_verifier` 的自动化双向质量门禁语料库（Schema `cdc-corpus/1`，详见 `corpus/SCHEMA.md`）。每次修改 `setup/`、`structural/`（含 `structural/rdc.rs`）、`formal/` 或裁决逻辑后，必须执行 `cdc-verify qualify` 与 `cargo test --release`，确保：

- **正样本零误杀（FP = 0%）**
- **结构类、形式化与动态负样本零漏杀（FN = 0%）**
- **自研 / 变异 / 项目负样本规则精度 = 100%**，**外部负样本聚合精度 ≥ 90%**
- **确定性变异生成器 `--check` 逐字节幂等**

---

## 目录与分区统计

| 分区路径 | 来源 | 数量 | 说明 |
|---|---|---:|---|
| `corpus/valid/` | 自研正样本（`v_*`） | **42** | 全部 `active`，双 profile（`engineer` + `benchmark`），含 16 个形式化 `proven`（另加 `corpus/projects/p_router_golden` 共 17 个形式化 `proven`）与深周期 64 深 FIFO 动态压测正样本，12 个含 `//@mut` 锚点兼作变异种子 |
| `corpus/buggy/manual/` | 自研手写负样本（`b_*`） | **19** | 全部 `active`（12 个结构类 + 5 个多时钟形式化 `cex` + 2 个深周期/跳变窗 `X` 动态负样本，双 profile） |
| `corpus/buggy/generated/` | 确定性变异体（`m_*`） | **72** | 由 `corpus/mutator/` 从 12 颗种子 × `M01..M12` 生成（全部 72 个 `active`，含 4 个 `M12` 形式化 `cex`，双 profile） |
| `corpus/external/rbcdc/` | `rtl-buddy-cdc`（BSD-3-Clause） | **204** | 88 valid + 114 buggy `active`（含 12 个形式化 `cex`） + 2 `skip`；未导入原因见 `EXCLUDED.md` |
| `corpus/external/crux/` | `crux`（Apache-2.0） | **14** | 5 valid + 9 buggy `active`（含 `reconvergence_unsafe` 形式化 `cex` 与转换后的 `waivers.yaml` 工程场景） |
| `corpus/projects/` | 仓内真实设计（`p_*`） | **19** | `gals-async-vc-router-5p`（含 `OBL-GRAY` 形式化验证）/ `axi4l-async-xbar-4x4` 黄金解、4 个真实 CDC 变异体、6 个非 CDC 功能/复位变异体（FP 守卫）及 7 个非综合 cheat 变异体（`skip_reason: rejected-by-static-syntax-check`） |
| **合计** | — | **370** | `143` valid active / `218` buggy active / `9` skip |

---

## 常用命令

```bash
# 运行全量双向质检（含全部结构 + 形式化 + 动态双向用例，3 并发，release 约 35 s）
./target/release/cdc-verify qualify --corpus corpus --jobs 3 --report qualify.md

# 仅运行多时钟形式化子集或动态亚稳态/X 子集
./target/release/cdc-verify qualify --corpus corpus --jobs 3 --formal --report qualify_formal.md
./target/release/cdc-verify qualify --corpus corpus --jobs 3 --dynamic

# 只运行指定子集（支持 case ID 通配）
./target/release/cdc-verify qualify --corpus corpus --filter 'v_*'
./target/release/cdc-verify qualify --corpus corpus --filter 'm_*'
./target/release/cdc-verify qualify --corpus corpus --filter 'rbcdc.*' --verbose

# 校验变异生成器与已提交产物逐字节一致
python3 corpus/mutator/generate_mutants.py --check

# 重新生成全部变异体（全部变异体执行展开自检，M01..M11 执行结构差异校验）
python3 corpus/mutator/generate_mutants.py --verify

# 运行 Rust 回归测试（debug 跑分层抽样，release 或 CDC_CORPUS=1 跑全量语料）
cargo test --release --test corpus_regression -- --nocapture
```

---

## 相关文件

- `corpus/SCHEMA.md`：`case.json` 字段契约与匹配语义。
- `corpus/rule_map.json`：外部工具规则 ID 到本工具规则目录的映射表。
- `corpus/mutator/README.md`：`M01..M12` 变异算子与种子矩阵说明。
- `corpus/tools/import_external.py`：外部语料固定 commit 导入脚本（支持 `--check` 字节比对）。
- `corpus/THIRD_PARTY_NOTICES.md`：外部语料来源仓库、精确 commit、许可证文本与修改说明。
