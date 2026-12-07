# 许可证扫描与 SBOM

> **骨架目录。** 由任务 **M0-05** 创建。

## 用途

产出并持续维护第三方许可证清单与软件物料清单。

## 产物

| 文件 | 说明 |
|---|---|
| `NOTICE` | 项目声明与第三方组件提示 |
| `THIRD_PARTY_LICENSES.md` | 组件清单与许可证义务 |
| SBOM | 机器可读物料清单（随版本产出） |

## 工具建议

- Rust：`cargo deny check licenses advisories`（需 `deny.toml`）
- 前端：`license-checker` 或 `npx license-checker --production`
- 容器镜像：随镜像产出 SBOM

## 待确认项（当前标为 TO VERIFY）

| 组件 | 问题 |
|---|---|
| FFmpeg | LGPL/GPL 取决于**构建选项**，需确认 `bin/ffmpeg.exe` 的实际配置与再分发义务 |
| DirectML | Microsoft 许可的再分发条款 |
| CUDA / cuDNN / cuBLAS | NVIDIA EULA，多数情况不可再分发 |
| Redis | 许可随版本变化（BSD / RSALv2 / SSPLv1）——Python 已清理，若不再使用可移除 |

## 约束

- 仓库保持 **MIT**，不引入 GPL/AGPL 代码。
- 模型权重**不随平台分发**；每个注册模型自带许可证元数据（SPDX + 权重来源）。
- CI 应阻断高危漏洞与违规许可证。

## 参考

- M0-05：内部开发文档第 6 章（不入库，向团队索取）
- 安全与合规：第 7 章
- `THIRD_PARTY_LICENSES.md`
