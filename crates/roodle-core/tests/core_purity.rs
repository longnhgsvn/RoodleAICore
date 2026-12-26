//! Kiểm chứng tự động quy tắc ADR 0001 cho `roodle-core`:
//!
//! - R1: kernel không phụ thuộc crate nội bộ nào (không `roodle-*`, không `path=`).
//! - R3: kernel không kéo `axum`, `sqlx`, `askama`, `tokio`, `tower-http`,
//!   `libloading` — kể cả trong source (bỏ qua comment).
//!
//! Test đọc trực tiếp `Cargo.toml` và `src/` của crate nên FAIL ngay khi có
//! người thêm dependency hạ tầng "ngoài ý muốn" vào kernel.

use std::fs;
use std::path::{Path, PathBuf};

const BANNED_DEPS: &[&str] = &[
    "axum",
    "axum-extra",
    "askama",
    "sqlx",
    "tokio",
    "tower",
    "tower-http",
    "hyper",
    "libloading",
    "abi_stable",
    "dlopen",
    "roodle-http-common",
    "roodle-domain-common",
];

const BANNED_IDENTS: &[&str] = &[
    "axum",
    "sqlx",
    "askama",
    "tokio",
    "tower_http",
    "libloading",
    "abi_stable",
    "dlopen",
];

const ALLOWED_DEPS: &[&str] = &["chrono", "serde", "serde_json", "thiserror", "uuid"];

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Lấy tên dependency trong một section `[...dependencies...]` của Cargo.toml.
fn dependency_names(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_dep_section = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let section = trimmed.trim_matches(['[', ']']);
            in_dep_section = section == "dependencies"
                || section == "build-dependencies"
                || section == "dev-dependencies"
                || section.starts_with("dependencies.")
                || section.starts_with("target.");
            continue;
        }
        if !in_dep_section || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, _)) = trimmed.split_once('=') {
            // `foo.workspace = true` / `foo = { ... }`: chỉ lấy tên dependency.
            let name = key.trim().split('.').next().unwrap_or_default().trim();
            names.push(name.to_string());
        }
    }
    names
}

#[test]
fn manifest_has_no_internal_or_path_dependency() {
    let manifest = fs::read_to_string(manifest_dir().join("Cargo.toml")).unwrap();
    assert!(
        !manifest.contains("path ="),
        "roodle-core must not use path dependencies (internal)"
    );
    for name in dependency_names(&manifest) {
        assert!(
            !name.starts_with("roodle-"),
            "roodle-core must not depend on internal crates: {name}"
        );
        assert!(
            !BANNED_DEPS.contains(&name.as_str()),
            "roodle-core pulls a banned infrastructure dependency: {name}"
        );
        assert!(
            ALLOWED_DEPS.contains(&name.as_str()),
            "dependency outside kernel allowlist: {name} (only {ALLOWED_DEPS:?} allowed)"
        );
    }
    let names = dependency_names(&manifest);
    assert!(
        !names.is_empty(),
        "must be able to read roodle-core dependencies"
    );
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Bỏ comment dòng (`//`, `///`, `//!`) để không bắt nhầm tài liệu nhắc tên.
fn strip_line_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| match line.find("//") {
            Some(index) => &line[..index],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn source_has_no_web_db_view_stack() {
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("src"), &mut files);
    assert!(!files.is_empty());
    for file in files {
        let source = fs::read_to_string(&file).unwrap();
        let code = strip_line_comments(&source);
        for ident in BANNED_IDENTS {
            assert!(
                !code.contains(ident),
                "{} uses `{ident}` unexpectedly in code",
                file.display()
            );
        }
        for forbidden in [
            "roodle_http_common",
            "roodle_domain_common",
            "roodle_route_",
        ] {
            assert!(
                !code.contains(forbidden),
                "{} references internal crate `{forbidden}`",
                file.display()
            );
        }
    }
}
