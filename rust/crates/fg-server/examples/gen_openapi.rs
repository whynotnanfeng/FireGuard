//! 生成 `docs/api/openapi.json`（OpenAPI 3.0.3）。
//!
//! 生成命令（在仓库根或 `rust/` 下执行均可）：
//!
//! ```text
//! cargo run -p fg-server --example gen_openapi
//! ```
//!
//! 生成结果幂等：同样的 DTO/路由定义连续执行两次，SHA256 相同。
//! 修改 `fg-server/src/openapi.rs` 的字段或路径后必须重新生成并提交。

use std::path::PathBuf;

/// 仓库根目录：`rust/crates/fg-server` 向上三级。
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let document = fg_server::openapi::build_openapi();
    let out = repo_root().join("docs").join("api").join("openapi.json");
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(&document)?;
    text.push('\n');
    std::fs::write(&out, text)?;
    println!("OpenAPI 已写入 {}", out.display());
    Ok(())
}
