# 许可证扫描与 SBOM

产出可重复的第三方许可证清单与软件物料清单（SBOM），纳入 CI 的 `security` job。

## 产物位置

| 文件 | 位置 | 说明 |
|---|---|---|
| SBOM | 仓库根 `SBOM.json` | **基线**，SPDX 2.3 简化结构（`packages` + `relationships`），提交入库 |
| 生成式清单 | `tools/license-scan/out/THIRD_PARTY_LICENSES.generated.md` | 自动产出、按许可证分组的完整依赖表（不手改） |
| 手工组件清单 | 仓库根 `THIRD_PARTY_LICENSES.md` | FFmpeg / MediaMTX / ONNX Runtime / CUDA 等非包管理器组件 |
| 声明 | 仓库根 `NOTICE` | 分发声明与义务摘要 |

`-OutFile` / `-MarkdownFile` 可覆盖默认路径；CI 使用默认值。

## 用法

```powershell
# 生成 / 刷新 SBOM 与 Markdown 清单
powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1

# 与已提交基线做差异检查（有新增/删除依赖则退出码 2，需重新生成并提交 SBOM.json）
powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -Check

# 离线（registry 缓存已就绪时）
powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -Offline

# 无 cargo 的环境：读取预生成的 cargo metadata JSON
powershell -ExecutionPolicy Bypass -File tools\license-scan\scan.ps1 -MetadataFile path/to/metadata.json
```

退出码：`0` 成功；`1` 缺工具/文件（会打印明确错误，不静默成功）；`2` 差异检查不通过。

## 覆盖口径

- **Rust**：`cargo metadata`（整个 workspace，含传递依赖），取每个包的 `license` 字段；缺失时记为 `NOASSERTION`。共约 400 个包（以 `SBOM.json` 的 `packages` 数组为准）。
- **前端**：解析 `frontend/package-lock.json`（lockfileVersion 3 自带 `license` 字段），覆盖约 153 个包。
  - 仅当 lockfile 缺失时才退回读 `node_modules/*/package.json`；两者都缺失会在报告里显式 WARN 并排除。
- **未覆盖**（由手工清单负责）：`bin/` 下的 FFmpeg / MediaMTX 二进制、ONNX Runtime / DirectML / CUDA 运行库、Compose 使用的 MinIO 社区镜像、模型权重。见 `THIRD_PARTY_LICENSES.md`。

### 包数统计口径

- “包数”指 `SBOM.json` 的 `packages` 数组中按 `(ecosystem, name, version)` 去重后的条目数，**包含直接依赖与传递依赖**；Rust 与 npm 分别统计。
- 不要用 `grep SPDXRef-Package-` 计数：每个包的 `SPDXID` 还会在 `relationships` 等字段被引用多次，字符串出现次数显著大于包数。
- `THIRD_PARTY_LICENSES.md` 中的手工组件（FFmpeg / MediaMTX / ONNX Runtime / MinIO 等）不计入上述包数。

## 约束

- 仓库保持 **MIT**，不引入 GPL/AGPL 代码（`r-efi` 等为 `MIT OR Apache-2.0 OR LGPL` 三选一，取宽松项即可）。
- 模型权重不随平台分发；每个注册模型自带许可证元数据。
- 依赖变化后必须重跑本脚本并提交更新后的 `SBOM.json`，否则 CI 的 `-Check` 会失败。

## 参考

- 产物：SBOM.json 与 THIRD_PARTY_LICENSES.generated.md
- 合规产物：9.5
