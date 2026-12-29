// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Source-level checks for the rules in the architecture spec:
//!
//! 1. every kernel crate except `kestrel-core` is `#![forbid(unsafe_code)]`
//!    and does not contain the `unsafe` keyword at all. The crates are the
//!    members of the workspace; the trusted core is `kernel/core` together
//!    with the `arch/<architecture>/kernel` directories, whose files are
//!    compiled into it;
//! 2. in `kestrel-core`, every `unsafe` block and `unsafe impl` is preceded
//!    by a `SAFETY:` comment, and every `unsafe fn` states its contract;
//! 3. `kestrel-core` stays under its line budget;
//! 4. every source, manifest, linker script, device tree and document
//!    starts the way Linux files do: the SPDX license identifier on the
//!    first line, in the comment style of the file type, and copyright
//!    lines right after it, or after the description of the work the file
//!    is derived from.
//!
//! The checks are textual. They complement the compiler, they do not
//! replace it.

use std::fs;
use std::path::{Path, PathBuf};

/// The spec's size budget for the unsafe core, in lines of code.
const CORE_LINE_BUDGET: usize = 20_000;
/// How far above an `unsafe` the justifying comment may start.
const SAFETY_WINDOW: usize = 12;

/// The trusted core's own directory. The architecture directories'
/// `kernel/` files belong to it as well.
const CORE: &str = "kernel/core";
/// Workspace members that are not part of the kernel image: the UEFI
/// loader talks to firmware, the build tooling runs on the host, and the
/// programs under `usr/` run at user privilege, trusted with nothing.
const NOT_KERNEL: &[&str] = &[
    "arch/x86/boot/uefi",
    "tools/xtask",
    "usr/selftest",
    "usr/bench",
    "usr/linux-test",
];

/// The member directories listed in the workspace manifest.
fn workspace_members(root: &Path) -> Result<Vec<String>, String> {
    let manifest = read(&root.join("Cargo.toml"))?;
    let list = manifest
        .split_once("members = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| list)
        .ok_or("the workspace manifest has no member list")?;
    Ok(list
        .split(',')
        .map(|entry| entry.trim().trim_matches('"').to_string())
        .filter(|entry| !entry.is_empty())
        .collect())
}

/// The subdirectories named `name` of the architecture directories.
fn arch_directories(root: &Path, name: &str) -> Result<Vec<PathBuf>, String> {
    let arch = root.join("arch");
    let mut found = Vec::new();
    for entry in fs::read_dir(&arch).map_err(|e| format!("reading {}: {e}", arch.display()))? {
        let directory = entry.map_err(|e| e.to_string())?.path().join(name);
        if directory.is_dir() {
            found.push(directory);
        }
    }
    found.sort();
    Ok(found)
}

pub fn run(root: &Path) -> Result<(), String> {
    let mut problems = Vec::new();

    // The trusted core: its crate and each architecture's part of it.
    let mut core_files = rust_files(&root.join(CORE).join("src"))?;
    for directory in arch_directories(root, "kernel")? {
        core_files.extend(rust_files(&directory)?);
    }
    let mut core_lines = 0;
    for file in &core_files {
        let text = read(file)?;
        core_lines += code_lines(&text);
        check_safety_comments(root, file, &text, &mut problems);
    }

    // Everything else in the kernel image is safe code.
    for member in workspace_members(root)? {
        if member == CORE || NOT_KERNEL.contains(&member.as_str()) {
            continue;
        }
        let dir = root.join(&member);
        let files = rust_files(&dir.join("src"))?;
        check_safe_crate(root, &dir, &files, &mut problems)?;
    }
    // So are the per-architecture parts of the self-test, which belong to
    // the kernel image crate.
    for directory in arch_directories(root, "selftest")? {
        check_no_unsafe(root, &rust_files(&directory)?, &mut problems)?;
    }

    check_license_headers(root, &mut problems)?;

    println!("audit: kestrel-core has {core_lines} lines of code (budget {CORE_LINE_BUDGET})");
    if core_lines > CORE_LINE_BUDGET {
        problems.push(format!(
            "kestrel-core is over its size budget: {core_lines} > {CORE_LINE_BUDGET} lines"
        ));
    }

    if problems.is_empty() {
        println!("audit: ok");
        Ok(())
    } else {
        for problem in &problems {
            eprintln!("audit: {problem}");
        }
        Err(format!("audit found {} problem(s)", problems.len()))
    }
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))
}

fn rust_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn relative<'a>(root: &Path, path: &'a Path) -> std::path::Display<'a> {
    path.strip_prefix(root).unwrap_or(path).display()
}

/// The part of a line that is code: everything before a `//` comment.
/// String literals containing `//` are rare enough in this code base that
/// treating them as comments is acceptable for an audit that errs on the
/// side of reporting.
fn code_part(line: &str) -> &str {
    line.find("//").map_or(line, |at| &line[..at])
}

fn code_lines(text: &str) -> usize {
    text.lines()
        .filter(|line| !code_part(line).trim().is_empty())
        .count()
}

/// Byte offsets of the keyword `unsafe` in `code`, as a whole word.
fn unsafe_keywords(code: &str) -> impl Iterator<Item = usize> + '_ {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices("unsafe").filter_map(move |(at, word)| {
        let before = code[..at].chars().next_back();
        let after = code[at + word.len()..].chars().next();
        (!before.is_some_and(is_ident) && !after.is_some_and(is_ident)).then_some(at)
    })
}

fn check_safe_crate(
    root: &Path,
    dir: &Path,
    files: &[PathBuf],
    problems: &mut Vec<String>,
) -> Result<(), String> {
    let crate_root = ["src/lib.rs", "src/main.rs"]
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.exists());
    match crate_root {
        Some(path) if read(&path)?.contains("#![forbid(unsafe_code)]") => {}
        Some(path) => problems.push(format!(
            "{}: missing #![forbid(unsafe_code)]",
            relative(root, &path)
        )),
        None => problems.push(format!("{}: no crate root found", relative(root, dir))),
    }
    check_no_unsafe(root, files, problems)
}

fn check_no_unsafe(
    root: &Path,
    files: &[PathBuf],
    problems: &mut Vec<String>,
) -> Result<(), String> {
    for file in files {
        for (number, line) in read(file)?.lines().enumerate() {
            if unsafe_keywords(code_part(line)).next().is_some() {
                problems.push(format!(
                    "{}:{}: `unsafe` outside kestrel-core",
                    relative(root, file),
                    number + 1
                ));
            }
        }
    }
    Ok(())
}

fn check_safety_comments(root: &Path, file: &Path, text: &str, problems: &mut Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    for (number, line) in lines.iter().enumerate() {
        let code = code_part(line);
        for at in unsafe_keywords(code) {
            let rest = code[at + "unsafe".len()..].trim_start();
            // `unsafe extern` blocks and `unsafe trait` declarations state
            // obligations for others; attributes like `#[unsafe(no_mangle)]`
            // are covered by the item they sit on.
            // An `unsafe fn` states its contract in a `# Safety` section, or,
            // when it implements an unsafe trait method, points at the
            // trait's contract in a `SAFETY:` comment.
            let markers: &[&str] = if rest.starts_with("fn") {
                &["# Safety", "SAFETY:"]
            } else if rest.starts_with('{') || rest.starts_with("impl") || rest.is_empty() {
                &["SAFETY:"]
            } else {
                continue;
            };
            let window = &lines[number.saturating_sub(SAFETY_WINDOW)..=number];
            if !window
                .iter()
                .any(|line| markers.iter().any(|marker| line.contains(marker)))
            {
                problems.push(format!(
                    "{}:{}: `unsafe` without a `{}` comment",
                    relative(root, file),
                    number + 1,
                    markers[0]
                ));
            }
        }
    }
}

/// What every file has to say in its first lines.
const LICENSE: &str = "SPDX-License-Identifier: GPL-2.0-only";
const COPYRIGHT_MARK: &str = "Copyright ";
/// The copyright lines must start within this many lines of the top. A
/// file derived from somebody else's work describes that first.
const HEADER_LINES: usize = 25;

/// Whether `line` states a copyright: `Copyright (C) 2026 ...`, or the
/// forms some Linux files use, kept as they wrote them, `Copyright 2005
/// ...` and `Copyright IBM Corp. 2007`, a holder and then the year, or just
/// `(c) 1999-2002 ...`.
fn is_copyright_line(line: &str) -> bool {
    let bare = line.trim_start_matches(|c: char| "/*#; ".contains(c));
    if bare
        .strip_prefix("(c) ")
        .is_some_and(|rest| rest.get(..4).is_some_and(is_year))
    {
        return true;
    }
    // Intel's files have no space there.
    let line = line.replace("Copyright(", "Copyright (");
    line.split_once(COPYRIGHT_MARK).is_some_and(|(_, rest)| {
        rest.starts_with('(')
            || rest.starts_with(|c: char| c.is_ascii_digit())
            || rest
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(is_year)
    })
}

/// Whether `word` is a year a copyright could be from.
fn is_year(word: &str) -> bool {
    word.len() == 4
        && (word.starts_with("19") || word.starts_with("20"))
        && word.chars().all(|c| c.is_ascii_digit())
}

/// The first line a file of this kind must have: the license identifier
/// in the comment style Linux uses for the file type
/// (`Documentation/process/license-rules.rst` there). `None` for files
/// that carry no header: generated files and the license texts.
fn license_line(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let script = path.parent().is_some_and(|dir| dir.ends_with("scripts"));
    match (name, extension) {
        (".gitignore" | "Makefile", _) | (_, "toml" | "overlay-labels") => {
            Some(format!("# {LICENSE}"))
        }
        _ if name.starts_with("Kconfig") || script => Some(format!("# {LICENSE}")),
        (_, "rs" | "dts" | "dtsi") => Some(format!("// {LICENSE}")),
        (_, "lds") => Some(format!("/* {LICENSE} */")),
        (_, "md") => Some(format!("<!-- {LICENSE} -->")),
        _ => None,
    }
}

/// Every hand-written file below `root` that carries a header: the files
/// git tracks, or, outside a git checkout, every file in the tree except
/// build output and hidden directories other than `.cargo`. Files without
/// a header rule are left out.
fn licensed_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    Ok(tracked_or_all_files(root)?
        .into_iter()
        .filter(|path| license_line(path).is_some())
        .collect())
}

/// Every hand-written file below `root`: the files git tracks, or, outside
/// a git checkout, every file except build output and hidden directories
/// other than `.cargo`.
fn tracked_or_all_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let tracked = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .ok()
        .filter(|output| output.status.success());
    if let Some(output) = tracked {
        let mut files: Vec<PathBuf> = output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| root.join(String::from_utf8_lossy(name).as_ref()))
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        return Ok(files);
    }
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if path.is_dir() {
                if name != "target" && (!name.starts_with('.') || name == ".cargo") {
                    pending.push(path);
                }
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Files taken unchanged from Linux: those named in a `FROM-LINUX` file,
/// relative to its directory.
fn imported_files(root: &Path, files: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut imported = Vec::new();
    for manifest in files.iter().filter(|file| file.ends_with("FROM-LINUX")) {
        let directory = manifest.parent().unwrap_or(root);
        for line in read(manifest)?.lines().map(str::trim) {
            if !line.is_empty() && !line.starts_with('#') {
                imported.push(directory.join(line));
            }
        }
    }
    Ok(imported)
}

/// The licenses a file taken from Linux may carry: those whose code may be
/// part of a GPL-2.0 work, alone or as a choice between them.
const COMPATIBLE_LICENSES: &[&str] = &[
    "GPL-2.0-only",
    "GPL-2.0",
    "GPL-2.0-or-later",
    "GPL-2.0+",
    "LGPL-2.1",
    "MIT",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
];

/// Whether `line` is an SPDX license line, in any comment style, whose
/// expression names only licenses GPL-2.0 code may use.
fn compatible_license_line(line: &str) -> bool {
    let Some((_, expression)) = line.split_once("SPDX-License-Identifier:") else {
        return false;
    };
    let expression = expression.trim().trim_end_matches("*/").trim();
    expression
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .filter(|word| !word.is_empty() && *word != "OR" && *word != "AND")
        .all(|license| COMPATIBLE_LICENSES.contains(&license))
}

fn check_license_headers(root: &Path, problems: &mut Vec<String>) -> Result<(), String> {
    let all = tracked_or_all_files(root)?;
    let imported = imported_files(root, &all)?;
    for file in imported.iter().filter(|file| !file.is_file()) {
        problems.push(format!(
            "{}: named in FROM-LINUX but missing",
            relative(root, file)
        ));
    }
    for file in licensed_files(root)? {
        let Some(expected) = license_line(&file) else {
            continue;
        };
        let text = read(&file)?;
        if imported.contains(&file) {
            // Linux's own license line and notices, kept as they are.
            if !text.lines().next().is_some_and(compatible_license_line) {
                problems.push(format!(
                    "{}: taken from Linux, but its license line names a license GPL-2.0 code cannot use",
                    relative(root, &file)
                ));
            }
            continue;
        }
        // A script starts with the interpreter; the identifier goes on the
        // second line then, as in Linux.
        let first = text.lines().find(|line| !line.starts_with("#!"));
        if first != Some(expected.as_str()) {
            problems.push(format!(
                "{}: the first line must be `{expected}`",
                relative(root, &file)
            ));
        }
        if !text.lines().take(HEADER_LINES).any(is_copyright_line) {
            problems.push(format!(
                "{}: no copyright line near the top: name who wrote it, or whose work it is derived from",
                relative(root, &file)
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod license_tests {
    use super::{compatible_license_line, is_copyright_line};

    #[test]
    fn copyright_lines_are_recognized_in_both_forms() {
        assert!(is_copyright_line(
            "// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>"
        ));
        assert!(is_copyright_line(" * Copyright (c) 2009 Nokia Corporation"));
        assert!(is_copyright_line(
            "/* Copyright(c) 1999 - 2018 Intel Corporation. */"
        ));
        assert!(is_copyright_line("// Copyright 2005 Phil Blundell"));
        assert!(is_copyright_line("// Copyright IBM Corp. 2007"));
        assert!(is_copyright_line(" * Copyright Red Hat, Inc. 2014"));
        assert!(is_copyright_line("// (c) 1999-2002 Matthew Dharm"));
        assert!(!is_copyright_line("// (c) of 1999"));
        assert!(!is_copyright_line("// Copyright holders are named below."));
        assert!(!is_copyright_line("// No copyright here"));
        assert!(!is_copyright_line("// Copyright holders of 12345 files"));
    }

    #[test]
    fn files_from_linux_keep_licenses_gpl_code_may_use() {
        assert!(compatible_license_line(
            "// SPDX-License-Identifier: GPL-2.0"
        ));
        assert!(compatible_license_line(
            "// SPDX-License-Identifier: (GPL-2.0+ OR MIT)"
        ));
        assert!(compatible_license_line(
            "/* SPDX-License-Identifier: (GPL-2.0-only OR BSD-2-Clause) */"
        ));
        assert!(!compatible_license_line(
            "// SPDX-License-Identifier: Proprietary"
        ));
        assert!(!compatible_license_line(
            "// SPDX-License-Identifier: (GPL-2.0 OR CDDL-1.0)"
        ));
        assert!(!compatible_license_line("/* no license here */"));
    }
}
