# Helm 部署（M 档，50–500 路）

对应开发计划 2.4：控制面多副本 + 数据面 worker 独立扩缩容 + GPU 感知调度。
Chart：[`fireguard/`](./fireguard)。

## 当前状态（务必先读）

> **角色进程 + 共享后端装配已完成，调度器状态仍是单副本。**
>
> - control 与 worker 通过 `FIREGUARD_*` 变量共享 PostgreSQL / Redis Streams /
>   S3（MinIO）；控制面本身仍会在 `/data` 落本地 HLS，`control.persistence` 保持开启；
> - 调度器分配状态在进程内，`control.replicas` 默认 **1**；调度状态共享落地前
>   不要扩多副本，否则各副本会各自分配任务；
> - worker 的 `/health/ready` 会按角色检查数据库/对象存储依赖，依赖缺失时
>   NotReady 并给出原因；不会再固定返回 503；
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
  --from-literal=FIREGUARD_DATABASE_URL='postgresql://user:pass@pg:5432/fireguard' \
  --from-literal=FIREGUARD_REDIS_URL='redis://redis:6379/0' \
  --from-literal=FIREGUARD_S3_ACCESS_KEY='...' \
  --from-literal=FIREGUARD_S3_SECRET_KEY='...'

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

1. **调度器单副本**：分配状态在 control 进程内；调度状态共享前保持 `replicas=1`。
2. **control 仍有本地状态**：本地 HLS/结果目录在 PVC 上，滚动升级会短暂中断；
   PostgreSQL 承担业务库，但媒体文件仍依赖卷。
3. **无 Ingress/TLS**：默认 ClusterIP，生产需自行接入 Ingress 与证书。
4. **HPA 默认关闭**：容量结论必须来自 M0 基准，不能用外推值直接开自动扩缩。
5. **Secret 不落明文**：Chart 只引用既有 Secret；`secrets.create` 仅用于本地演示。
6. 镜像不含模型权重与用户数据；模型需通过控制面上传或挂载共享存储。
7. 镜像已内置 MediaMTX 与 ONNX Runtime（见 `deploy/Dockerfile` 的 `rtdeps` 阶段）；
   worker 的 `/health/ready` 还要求 `FIREGUARD_DISPATCH_MODE=worker` 且分发 secret
   与 control 一致，否则会保持 NotReady。
8. 镜像构建需要访问 GitHub Releases 下载运行依赖；气隙环境需先在内部镜像仓库缓存，
   或用 `--build-arg MEDIAMTX_VERSION/ONNXRUNTIME_VERSION` 固定版本后离线分发。

## 参考

- 规模分档：`docs/development/development-plan.md` 2.4
- 容器镜像：9.3
- 调度（M3）与动态批处理（M4）：第 6 章
