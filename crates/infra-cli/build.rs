use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn translate_windows_drive_path(raw: &str) -> PathBuf {
    let bytes = raw.as_bytes();
    if cfg!(unix) && bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = raw[2..].trim_start_matches(['/', '\\']).replace('\\', "/");
        let wsl_path = PathBuf::from(format!("/mnt/{drive}/{rest}"));
        if wsl_path.exists() {
            return wsl_path;
        }
    }
    PathBuf::from(raw.replace('\\', "/"))
}

fn resolve_git_path(base: &Path, raw: &str) -> PathBuf {
    let translated = translate_windows_drive_path(raw.trim());
    if translated.is_absolute() {
        translated
    } else {
        base.join(translated)
    }
}

fn find_git_entry(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let candidate = dir.join(".git");
        if candidate.exists() {
            return Some(candidate);
        }
        cur = dir.parent();
    }
    None
}

fn is_hex_sha(value: &str) -> bool {
    value.len() >= 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_git_commit_from_files(manifest_dir: &Path) -> Option<String> {
    let dot_git = find_git_entry(manifest_dir)?;
    println!("cargo:rerun-if-changed={}", dot_git.display());
    let git_dir = if dot_git.is_dir() {
        dot_git.clone()
    } else {
        let content = fs::read_to_string(&dot_git).ok()?;
        let raw = content
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:"))?;
        resolve_git_path(dot_git.parent()?, raw)
    };
    let common_dir = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|raw| resolve_git_path(&git_dir, &raw))
        .unwrap_or_else(|| git_dir.clone());

    let head_path = git_dir.join("HEAD");
    if head_path.exists() {
        println!("cargo:rerun-if-changed={}", head_path.display());
    }
    let head = fs::read_to_string(&head_path).ok()?;
    let head = head.trim();
    if let Some(ref_name) = head.strip_prefix("ref:") {
        let ref_name = ref_name.trim();
        for base in [&git_dir, &common_dir] {
            let ref_path = base.join(ref_name);
            if ref_path.is_file() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
                let oid = fs::read_to_string(&ref_path).ok()?.trim().to_string();
                if is_hex_sha(&oid) {
                    return Some(oid);
                }
            }
        }
        let packed_refs = common_dir.join("packed-refs");
        if packed_refs.is_file() {
            println!("cargo:rerun-if-changed={}", packed_refs.display());
            if let Ok(contents) = fs::read_to_string(&packed_refs) {
                for line in contents.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    if let Some((oid, name)) = line.split_once(' ') {
                        if name.trim() == ref_name && is_hex_sha(oid.trim()) {
                            return Some(oid.trim().to_string());
                        }
                    }
                }
            }
        }
        None
    } else if is_hex_sha(head) {
        Some(head.to_string())
    } else {
        None
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=SOLVER_GIT_COMMIT");
    println!("cargo:rerun-if-env-changed=SOLVER_BUILT_AT");

    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by Cargo"),
    );

    let git_commit = env::var("SOLVER_GIT_COMMIT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            if let Some(head_path) = command_output(
                "git",
                &["-c", "safe.directory=*", "rev-parse", "--git-path", "HEAD"],
            ) {
                println!("cargo:rerun-if-changed={head_path}");
            }
            command_output("git", &["-c", "safe.directory=*", "rev-parse", "HEAD"])
        })
        .or_else(|| resolve_git_commit_from_files(&manifest_dir));
    let built_at = env::var("SOLVER_BUILT_AT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| command_output("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"]));

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let generated = format!(
        "pub const GIT_COMMIT: Option<&str> = {};\npub const BUILT_AT: Option<&str> = {};\n",
        option_literal(git_commit.as_deref()),
        option_literal(built_at.as_deref()),
    );
    fs::write(out_dir.join("solver_build_info.rs"), generated)
        .expect("write solver build metadata");
}

fn option_literal(value: Option<&str>) -> String {
    value
        .map(|value| format!("Some({value:?})"))
        .unwrap_or_else(|| "None".to_string())
}
