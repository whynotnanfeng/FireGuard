# FireGuard 中心版镜像（control / worker 多 role）
#
# 构建上下文必须是仓库根：
#   docker build -f deploy/Dockerfile -t fireguard:3.0.0 .
#
# 前置：先构建前端（frontend/dist），镜像只复制构建产物，不在容器内跑 npm。
#   cd frontend && npm ci && npm run build
#
# 镜像内**不含模型权重与用户数据**：模型通过控制面上传/注册，数据由 volume 挂载。
# MediaMTX 二进制不打包（Windows 版二进制不可用于 Linux）；Linux 版需放到 PATH
# （例如挂载到 /usr/local/bin/mediamtx），Config 在找不到 .exe 时按 PATH 解析。

# ---------- 构建阶段 ----------
FROM rust:1.92-bookworm AS builder

WORKDIR /src

# 只复制 Rust 工作区与锁文件；前端 dist 在最终镜像阶段单独复制。
COPY rust/Cargo.toml rust/Cargo.lock ./rust/
COPY rust/crates ./rust/crates
COPY rust/fireguardd ./rust/fireguardd
COPY rust/fg-platformd ./rust/fg-platformd

# --locked 保证镜像构建不会偷偷升级依赖；Cargo.lock 变更必须走代码评审。
RUN cargo build --release --locked -p fg-platformd --manifest-path rust/Cargo.toml

# ---------- 运行阶段 ----------
FROM debian:bookworm-slim

# ffmpeg/ffprobe 由系统包提供；ca-certificates 供 HTTPS 拉取；curl 供 healthcheck。
# libgomp1 是 onnxruntime 的 OpenMP 运行时依赖。
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ffmpeg \
        ca-certificates \
        curl \
        libgomp1 \
        libssl3 \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --gid 10001 fireguard \
    && useradd --uid 10001 --gid fireguard --create-home --shell /usr/sbin/nologin fireguard

COPY --from=builder /src/rust/target/release/fg-platformd /usr/local/bin/fg-platformd
# 构建上下文为仓库根；前端必须已构建（frontend/dist/index.html 存在）。
COPY frontend/dist /app/frontend/dist

ENV FIREGUARD_PROFILE=platform-control \
    FIREGUARD_DATA_DIR=/data \
    FIREGUARD_RESOURCE_DIR=/app \
    FIREGUARD_HOST=0.0.0.0 \
    FIREGUARD_PORT=8000 \
    FIREGUARD_LOG=info,fg_platformd=info

RUN mkdir -p /data && chown -R fireguard:fireguard /data /app

USER fireguard
WORKDIR /app
VOLUME ["/data"]

EXPOSE 8000 8554 8888 8889 9997

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8000/api/health/ready || exit 1

ENTRYPOINT ["fg-platformd"]
CMD ["--role", "control", "--bind", "0.0.0.0:8000"]
