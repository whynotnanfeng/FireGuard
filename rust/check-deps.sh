#!/usr/bin/env bash
# 分层依赖门禁（G1）Linux / bash 版本，与 rust/check-deps.ps1 逻辑等价。
# 用法：bash rust/check-deps.sh
#
# 规则依据：分层依赖方向（fg-domain → fg-contracts → … → fg-server）。
# 只看直接依赖（cargo tree --depth 1）：传递依赖不参与分层判定。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="${ROOT}/Cargo.toml"
CRATES_ROOT="${ROOT}/crates"

if ! command -v cargo >/dev/null 2>&1; then
    echo "ERROR: 未找到 cargo，请先安装 Rust 工具链（MSRV 1.92）。" >&2
    exit 127
fi

if [ -t 1 ]; then
    GREEN=$'\033[32m'; YELLOW=$'\033[33m'; GREY=$'\033[90m'; RESET=$'\033[0m'
else
    GREEN=""; YELLOW=""; GREY=""; RESET=""
fi

WARNINGS=0

# 直接依赖名列表（不含自身）。
dep_names() {
    local pkg="$1"
    cargo tree --manifest-path "${MANIFEST}" -p "${pkg}" --edges normal --depth 1 --prefix none --color never \
        | awk 'NF {print $1}' \
        | grep -v -x "${pkg}" \
        | sort -u || true
}

# 断言：被禁 crate 不出现在直接依赖中。
assert_no_forbidden() {
    local pkg="$1"; shift
    local deps
    deps="$(dep_names "${pkg}")"
    local bad=""
    local f
    for f in "$@"; do
        if printf '%s\n' "${deps}" | grep -qx "${f}"; then
            bad="${bad:+${bad}, }${f}"
        fi
    done
    if [ -n "${bad}" ]; then
        echo "ERROR: ${pkg} 依赖了禁止的 crate: ${bad}" >&2
        exit 1
    fi
    echo "${GREEN}G1 OK: ${pkg} 依赖 = $(printf '%s' "${deps}" | paste -sd ', ')${RESET}"
}

# fg-domain：禁止框架、数据库、推理运行时与网络库。
assert_no_forbidden fg-domain axum tokio sqlx ort reqwest tower tower-http hyper sqlx-core

# fg-contracts：允许序列化/哈希，仍禁止 HTTP/DB/推理框架。
assert_no_forbidden fg-contracts axum sqlx ort reqwest tower-http hyper

# fg-infer：算法内核不得联网；远程服务走独立的 fg-remote-infer。
assert_no_forbidden fg-infer axum sqlx reqwest tower-http hyper

# fg-media：允许 HTTP 客户端（MediaMTX/ONVIF），不得依赖服务框架或数据库。
assert_no_forbidden fg-media axum sqlx tower-http tower

# fg-store：只做持久化。
assert_no_forbidden fg-store axum tower-http tower reqwest ort fg-infer fg-media

# fg-platform：最底层平台适配，禁止业务/框架依赖。
assert_no_forbidden fg-platform axum sqlx ort reqwest tower tower-http hyper tokio fg-domain fg-contracts fg-store fg-app fg-infer fg-media fg-server

# fg-app：应用编排层不得依赖 HTTP/服务框架。
assert_no_forbidden fg-app axum tower-http tower reqwest hyper

# fg-infra：中心版基础设施适配器；允许 sqlx/redis/s3，禁止反向依赖业务编排/服务层。
assert_no_forbidden fg-infra axum fg-app fg-server fg-infer fg-media

# fg-server：接口层不得直接持有推理运行时，也不得引入 Redis。
# "禁止依赖 fg-media 内部实现细节" 无法自动判定，作为 PR 评审项保留。
assert_no_forbidden fg-server ort redis

# fg-remote-infer：唯一允许网络客户端的推理模块。crate 出现即生效。
if [ -f "${CRATES_ROOT}/fg-remote-infer/Cargo.toml" ]; then
    assert_no_forbidden fg-remote-infer axum sqlx tower-http tower fg-store fg-media fg-app fg-server
else
    echo "${GREY}G1 SKIP: fg-remote-infer 尚未创建（规则已就绪：唯一允许 reqwest/hyper 的推理模块）${RESET}"
fi

# 所有非持久化 crate（含 fireguardd）的源码不得出现 sqlx:: 或 SQL 字面量。
# SQL 只允许出现在两个持久化适配层：fg-store（SQLite/通用仓储）与 fg-infra
# （PostgreSQL 适配器）；其余层直写 SQL 会绕过分层与可见性过滤。
SQL_SCAN_PATTERN='sqlx::|"[[:space:]]*(SELECT|INSERT INTO|UPDATE[[:space:]]+[A-Za-z_]+[[:space:]]+SET|DELETE FROM)'
for crate in fg-app fg-server fg-infer fg-media fg-contracts fg-domain fg-platform fg-remote-infer; do
    crate_dir="${CRATES_ROOT}/${crate}"
    [ -d "${crate_dir}" ] || continue
    if hits="$(grep -rnE --include='*.rs' --exclude-dir=tests "${SQL_SCAN_PATTERN}" "${crate_dir}" 2>/dev/null)"; then
        while IFS= read -r line; do
            echo "    ${line#${ROOT}/}"
        done <<< "${hits}"
        echo "ERROR: ${crate} 源码出现 SQL/sqlx::（SQL 只允许在 fg-store / fg-infra）" >&2
        exit 1
    fi
    echo "${GREEN}G1 OK: ${crate} 源码无 SQL/sqlx:: 直接引用${RESET}"
done

# fireguardd / fg-platformd 是 bin crate，不在 crates/ 下，单独扫描。
for bin_dir in fireguardd fg-platformd; do
    if hits="$(grep -rnE --include='*.rs' --exclude-dir=tests "${SQL_SCAN_PATTERN}" "${ROOT}/${bin_dir}" 2>/dev/null)"; then
        while IFS= read -r line; do
            echo "    ${line#${ROOT}/}"
        done <<< "${hits}"
        echo "ERROR: ${bin_dir} 源码出现 SQL/sqlx::（SQL 只允许在 fg-store / fg-infra）" >&2
        exit 1
    fi
    echo "${GREEN}G1 OK: ${bin_dir} 源码无 SQL/sqlx:: 直接引用${RESET}"
done

if [ "${WARNINGS}" -gt 0 ]; then
    echo "${YELLOW}G1 完成：硬规则全部通过，${WARNINGS} 条警告（见上）。${RESET}"
else
    echo "${GREEN}G1 完成：全部规则通过，无警告。${RESET}"
fi
