# FireGuard 中心版镜像（control / worker 多 role）
#
# 构建上下文必须是仓库根：
#   docker build -f deploy/Dockerfile -t fireguard:3.0.0 .
#
# 前置：先构建前端（frontend/dist），镜像只复制构建产物，不在容器内跑 npm。
#   cd frontend && npm ci && npm run build
#
# 运行依赖随镜像内置（见 rtdeps 阶段）：MediaMTX Linux 二进制与 ONNX Runtime
# （`libonnxruntime.so`，版本必须满足 ort 的 `api-24`）。模型权重与用户数据不入镜像：
# 模型通过控制面上传/注册，数据由 volume 挂载。

# ---------- 运行依赖（MediaMTX + ONNX Runtime） ----------
# 只用 debian slim 作为下载器，产物在最终阶段按需复制，运行镜像不保留构建工具。
FROM debian:bookworm-slim AS rtdeps

ARG MEDIAMTX_VERSION=1.18.1
# 与 ort 2.0 的官方映射对齐（2.0 ships with ONNX Runtime 1.31）；改版本必须重跑推理验证。
ARG ONNXRUNTIME_VERSION=1.31.0
# 气隙/国内网络可传入镜像 URL（完整下载地址）；留空使用 GitHub Releases。
ARG MEDIAMTX_URL=""
ARG ONNXRUNTIME_URL=""
ARG TARGETARCH

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && case "$TARGETARCH" in \
         amd64) MTX_ARCH=amd64; ORT_ARCH=x64 ;; \
         arm64) MTX_ARCH=arm64; ORT_ARCH=aarch64 ;; \
         *) echo "不支持的架构: $TARGETARCH"; exit 1 ;; \
       esac \
    && MTX_URL="${MEDIAMTX_URL:-https://github.com/bluenviron/mediamtx/releases/download/v${MEDIAMTX_VERSION}/mediamtx_v${MEDIAMTX_VERSION}_linux_${MTX_ARCH}.tar.gz}" \
    && ORT_URL="${ONNXRUNTIME_URL:-https://github.com/microsoft/onnxruntime/releases/download/v${ONNXRUNTIME_VERSION}/onnxruntime-linux-${ORT_ARCH}-${ONNXRUNTIME_VERSION}.tgz}" \
    && mkdir -p /out/lib \
    && curl -fsSL "$MTX_URL" | tar -xz -C /out mediamtx \
    && curl -fsSL "$ORT_URL" | tar -xz -C /tmp \
    && cp -a /tmp/onnxruntime-linux-${ORT_ARCH}-${ONNXRUNTIME_VERSION}/lib/libonnxruntime.so* /out/lib/

# ---------- 构建阶段 ----------
FROM rust:1.92-bookworm AS builder

# 国内/气隙网络可传入 crates.io 镜像（如 sparse+https://rsproxy.cn/index/）；
# 留空使用官方 crates.io。仅影响构建阶段，不进入运行镜像。
ARG CARGO_REGISTRY_MIRROR=""
RUN if [ -n "$CARGO_REGISTRY_MIRROR" ]; then \
        printf '[source.crates-io]\nreplace-with = "mirror"\n\n[source.mirror]\nregistry = "%s"\n' \
            "$CARGO_REGISTRY_MIRROR" > "${CARGO_HOME:-/usr/local/cargo}/config.toml"; \
    fi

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
# 内置运行依赖：MediaMTX 走 PATH；ONNX Runtime 放资源目录 lib/（启动时自动探测）。
COPY --from=rtdeps /out/mediamtx /usr/local/bin/mediamtx
COPY --from=rtdeps /out/lib /app/lib
# 构建上下文为仓库根；前端必须已构建（frontend/dist/index.html 存在）。
COPY frontend/dist /app/frontend/dist

ENV FIREGUARD_PROFILE=platform-control \
    FIREGUARD_DATA_DIR=/data \
    FIREGUARD_RESOURCE_DIR=/app \
    FIREGUARD_HOST=0.0.0.0 \
    FIREGUARD_PORT=8000 \
    FIREGUARD_LOG=info,fg_platformd=info \
    ONNXRUNTIME_LIB=/app/lib/libonnxruntime.so

RUN mkdir -p /data && chown -R fireguard:fireguard /data /app

USER fireguard
WORKDIR /app
VOLUME ["/data"]

EXPOSE 8000 8554 8888 8889 9997

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8000/api/health/ready || exit 1

ENTRYPOINT ["fg-platformd"]
CMD ["--role", "control", "--bind", "0.0.0.0:8000"]
