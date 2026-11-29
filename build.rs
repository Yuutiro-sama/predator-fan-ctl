use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=assets/predator.ico");
    embed_resource::compile("app.rc", embed_resource::NONE);

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let manifest_path = Path::new(&manifest_dir).join("app.manifest");
    println!("cargo:rerun-if-changed={}", manifest_path.display());

    if target_env == "msvc" {
        println!("cargo:rustc-link-arg-bin=predator-fan-ctl=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=predator-fan-ctl=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    } else if target_env == "gnu" {
        embed_gnu_bin_manifest("predator-fan-ctl", &manifest_path);
    }
}

/// Compiles and embeds `app.manifest` solely into `bin_name` on MinGW-GNU targets.
///
/// GCC's default specs link `default-manifest.o`, which collides with any custom
/// `RT_MANIFEST` (`.rsrc merge failure: multiple non-default manifests`). Overriding
/// `*endfile:` via `-specs=` drops `default-manifest.o` only for `bin_name` while
/// leaving test harnesses untouched as `asInvoker`.
fn embed_gnu_bin_manifest(bin_name: &str, manifest_path: &Path) {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let rc_path = out_dir.join("predator_manifest.rc");
    let rc_manifest_path = manifest_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!(
        "#define RT_MANIFEST 24\n1 RT_MANIFEST \"{}\"\n",
        rc_manifest_path
    );
    fs::write(&rc_path, rc_content).expect("failed to write predator_manifest.rc");

    embed_resource::compile_for(&rc_path, &[bin_name], embed_resource::NONE);

    if let Some(specs_path) = generate_no_default_manifest_specs(&out_dir) {
        println!(
            "cargo:rustc-link-arg-bin={}=-specs={}",
            bin_name,
            specs_path.display()
        );
    }
}

/// Extracts GCC's `*endfile:` spec and removes `default-manifest.o` so custom
/// manifests link cleanly without duplicate `.rsrc` sections.
fn generate_no_default_manifest_specs(out_dir: &Path) -> Option<PathBuf> {
    let target = env::var("TARGET").unwrap_or_default();
    let target_env_key = format!("CC_{}", target.replace('-', "_"));
    let candidates = [
        env::var(&target_env_key).ok(),
        env::var("CC").ok(),
        Some("gcc".to_string()),
        Some("x86_64-w64-mingw32-gcc".to_string()),
    ];

    for cc in candidates.into_iter().flatten() {
        let Ok(output) = Command::new(&cc).arg("-dumpspecs").output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let specs = String::from_utf8_lossy(&output.stdout);
        let Some(endfile) = extract_spec_section(&specs, "*endfile:") else {
            continue;
        };
        let filtered = strip_default_manifest_spec(&endfile);
        if filtered == endfile {
            return None;
        }
        let specs_path = out_dir.join("no_default_manifest.specs");
        let content = format!("*endfile:\n{}\n\n", filtered);
        fs::write(&specs_path, content).expect("failed to write no_default_manifest.specs");
        return Some(specs_path);
    }
    None
}

fn extract_spec_section(specs: &str, header: &str) -> Option<String> {
    let mut lines = specs.lines();
    while let Some(line) = lines.next() {
        if line.trim() == header {
            let mut body = Vec::new();
            for next_line in lines.by_ref() {
                if next_line.trim().is_empty() {
                    break;
                }
                body.push(next_line);
            }
            if !body.is_empty() {
                return Some(body.join("\n"));
            }
        }
    }
    None
}

fn strip_default_manifest_spec(endfile: &str) -> String {
    let mut out = endfile.to_string();
    for pattern in [
        "%{!shared:%:if-exists(default-manifest.o%s)}",
        "%{!shared:default-manifest.o%s}",
        "%:if-exists(default-manifest.o%s)",
        "default-manifest.o%s",
    ] {
        if out.contains(pattern) {
            out = out.replace(pattern, "");
        }
    }
    out
}
