# Helm 部署（M 档，50–500 路）

对应开发计划 2.4：控制面多副本 + 数据面 worker 独立扩缩容 + GPU 感知调度。
Chart：[`fireguard/`](./fireguard)。

## 当前状态（务必先读）

> **角色骨架 + 目标态编排。** M1-03 只完成 role 进程骨架，M1-05 的
> PG / Redis / MinIO 适配器尚未接入：
>
> - control 使用 SQLite（`/data`）与本地 HLS，因此 `control.persistence` 默认开启；
>   多副本 control 共享同一个 RWO PVC，仅适用于单节点或支持 RWX 的存储类，
>   跨节点多副本要等 M1-05 切换到 PG 后才成立；
> - worker 的 `/health/ready` 在调度协议（M1-01）接入前**恒为 503**，
>   Pod 会一直 NotReady。这是刻意的"不伪造可接任务"，不是 Chart 缺陷；
> - `secret.yaml` 默认不创建凭据，只引用既有 Secret `fireguard-secrets`。

## 文件

| 文件 | 内容 |
|---|---|
| `Chart.yaml` | Chart 元数据（version 0.1.0 / appVersion 3.0.0） |
| `values.yaml` | 镜像、副本、资源、GPU、持久化、HPA、配置与 Secret 引用 |
| `templates/deployment-control.yaml` | control 无状态 Web 控制面 |
| `templates/deployment-worker.yaml` | media / inference / fusion 三个 worker 共用模板 |
| `templates/service.yaml` | control Service（ClusterIP，8000） |
| `templates/configmap.yaml` | 非敏感环境变量 |
| `templates/secret.yaml` | 仅引用既有 Secret；`secrets.create=true` 时用于本地演示 |
| `templates/pvc.yaml` | control 数据卷 |
| `templates/hpa.yaml` | control / inference 的 HPA（默认关闭） |
| `templates/_helpers.tpl` | 名称与标签 |

## 安装

```bash
# 1. 创建凭据 Secret（不要把明文写进 values）
kubectl create namespace fireguard
kubectl -n fireguard create secret generic fireguard-secrets \
  --from-literal=DATABASE_URL='postgresql://user:pass@pg:5432/fireguard' \
  --from-literal=REDIS_URL='redis://redis:6379/0' \
  --from-literal=S3_ACCESS_KEY='...' \
  --from-literal=S3_SECRET_KEY='...'

# 2. 校验与安装
helm lint deploy/helm/fireguard
helm template fireguard deploy/helm/fireguard -n fireguard >/tmp/fireguard.yaml
kubectl apply -f /tmp/fireguard.yaml
# 或：helm upgrade --install fireguard deploy/helm/fireguard -n fireguard

# 3. 观察（worker 预期 NotReady）
kubectl -n fireguard get pods
kubectl -n fireguard logs deploy/fireguard-fireguard-control --tail=100
```

`helm lint` / `helm template` 依赖本地安装 Helm 3；未安装时至少用
`python -c "import yaml,sys; yaml.safe_load(open(...))"` 校验 values 与静态 YAML。

## GPU

`workers.inference.resources.limits` 已声明 `nvidia.com/gpu: 1`，节点需要
NVIDIA device plugin。只调度到 GPU 节点时取消 `workers.inference.nodeSelector`
中的示例注释。多卡/共享策略（MPS、MIG、显存预算）属于 M3，不在本 Chart 范围。

## 已知限制

1. **worker 不接任务**：调度协议未实现，worker 仅提供健康端点。
2. **control 仍有状态**：SQLite + 本地 HLS，滚动升级会短暂中断；M1-05 后改为无状态。
3. **无 Ingress/TLS**：默认 ClusterIP，生产需自行接入 Ingress 与证书。
4. **HPA 默认关闭**：容量结论必须来自 M0 基准，不能用外推值直接开自动扩缩。
5. **Secret 不落明文**：Chart 只引用既有 Secret；`secrets.create` 仅用于本地演示。
6. 镜像不含模型权重与用户数据；模型需通过控制面上传或挂载共享存储。
7. 镜像不含 MediaMTX 的 Linux 二进制；需要内置流媒体网关时，应由运维构建
   带 `mediamtx`（PATH 上可执行）的派生镜像，或复用外部实例。
8. 镜像不含 onnxruntime 动态库；inference worker 需通过挂载/派生镜像提供
   `libonnxruntime.so`，否则 readiness 会报告依赖缺失。

## 参考

- 规模分档：`docs/development/development-plan.md` 2.4
- 容器镜像：9.3
- 调度（M3）与动态批处理（M4）：第 6 章
