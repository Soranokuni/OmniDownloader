//! P17.51: one browser user agent. `omni_browser::browser::current_user_agent`
//! reads the installed browser's version; no production file spells a fixed
//! Chrome version, which ages a month at a time.

use std::path::{Path, PathBuf};

/// `Chrome/1NN.0.0.0` anywhere in `text`.
fn fixed_chrome_version(text: &str) -> Option<&str> {
    let mut rest = text;
    while let Some(i) = rest.find("Chrome/1") {
        let tail = &rest[i..];
        let b = tail.as_bytes();
        if b.len() >= 16 && b[8].is_ascii_digit() && b[9].is_ascii_digit() && &b[10..16] == b".0.0.0" {
            return Some(&tail[..16]);
        }
        rest = &rest[i + 1..];
    }
    None
}

/// The production part of a source file: up to its test module.
fn production_part(src: &str) -> &str {
    let mut at = 0;
    let mut lines = src.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if line.trim() == "#[cfg(test)]" && lines.peek().is_some_and(|n| n.trim_start().starts_with("mod ")) {
            return &src[..at];
        }
        at += line.len();
    }
    src
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{dir:?}: {e}")).flatten() {
        let p = entry.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn no_production_file_holds_a_fixed_chrome_version() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    for entry in std::fs::read_dir(root.join("crates")).unwrap().flatten() {
        let src = entry.path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    assert!(files.len() > 50, "the scan found too few files: {}", files.len());
    let mut found = Vec::new();
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        // Test modules kept in their own file.
        if name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let src = std::fs::read_to_string(&f).unwrap();
        if let Some(hit) = fixed_chrome_version(production_part(&src)) {
            found.push(format!("{}: {hit}", f.display()));
        }
    }
    assert!(found.is_empty(), "a fixed browser version in production code: {found:#?}");
}

#[test]
fn the_scan_sees_a_fixed_version_and_skips_test_modules() {
    assert_eq!(fixed_chrome_version("x Chrome/124.0.0.0 Safari"), Some("Chrome/124.0.0.0"));
    assert_eq!(fixed_chrome_version("Chrome/{major}.0.0.0 Chrome/1"), None);
    let src = "const A: u8 = 1;\n#[cfg(test)]\nmod tests {\n    const UA: &str = \"Chrome/141.0.0.0\";\n}\n";
    assert_eq!(fixed_chrome_version(production_part(src)), None);
    assert!(production_part(src).starts_with("const A"));
}
