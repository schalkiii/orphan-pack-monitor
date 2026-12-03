//! 把 assets/icon.ico 嵌入 exe 资源（Explorer / 任务栏 / 窗口标题栏图标）。
//! 图标由 assets/generate_icon.py 程序化生成（重生成方法见该脚本头注释）。
//! 同时把 ETW 采集端二进制嵌入 GUI（单文件分发，运行时释放到数据目录）。

use std::path::PathBuf;

fn main() {
    // 仅 Windows 需要；非 Windows 构建跳过（winresource 自身也是 no-op 安全的，
    // 但显式判断避免无关平台引入依赖行为）
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.compile().expect("embedding icon resource");
    }
    embed_capture();
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
}

/// 采集端先于 GUI 构建（`cargo build --release` in etw-capture），这里复制到
/// OUT_DIR 并注入 `OA_CAPTURE_EXE`，供 `include_bytes!` 编译进 GUI exe。
fn embed_capture() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let capture = std::env::var_os("OA_CAPTURE_SOURCE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            manifest.join("../etw-capture/target/release/orphan-audit-etw-capture.exe")
        });
    if !capture.exists() {
        panic!(
            "ETW capture binary not found at {}; build etw-capture --release first \
             (or set OA_CAPTURE_SOURCE)",
            capture.display()
        );
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("etw-capture.exe");
    std::fs::copy(&capture, &out).expect("copy capture binary into OUT_DIR");
    println!("cargo:rustc-env=OA_CAPTURE_EXE={}", out.display());
    println!("cargo:rerun-if-changed={}", capture.display());
    println!("cargo:rerun-if-env-changed=OA_CAPTURE_SOURCE");
}
