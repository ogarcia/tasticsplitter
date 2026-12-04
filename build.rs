//! Generates the Meshtastic protobufs vendored under `protobufs/` (which
//! upstream revision is in `protobufs/UPSTREAM_REV`; tools/update-protobufs.sh
//! replaces them), and their descriptors, which the panel reads the radio's
//! settings by.

use std::path::{Path, PathBuf};

const PROTO_ROOT: &str = "protobufs";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(PROTO_ROOT);

    // Every file in the directory: updating them is copying the new ones in.
    let mut files: Vec<_> = std::fs::read_dir(root.join("meshtastic"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "proto"))
        .collect();
    files.sort();

    let mut compiler = protox::Compiler::new([root])?;
    compiler.include_imports(true).open_files(&files)?;

    // Encoded by protox, not through prost's types, which would drop the
    // field options' extensions: the labels and secrets wanted from them.
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(
        out.join("descriptors.bin"),
        compiler.encode_file_descriptor_set(),
    )?;

    // Enums stay i32 on the wire types: a value a newer firmware sends, that
    // these files do not know yet, arrives intact.
    prost_build::Config::new().compile_fds(compiler.file_descriptor_set())?;

    println!("cargo:rerun-if-changed={PROTO_ROOT}");
    commit();
    Ok(())
}

/// The commit built, short, `+` after it if there were changes not
/// committed yet: TASTICSPLITTER_COMMIT if given (a build without the
/// repository, as in a container), else what git says; nothing without
/// either.
fn commit() {
    println!("cargo:rerun-if-env-changed=TASTICSPLITTER_COMMIT");
    let given = std::env::var("TASTICSPLITTER_COMMIT")
        .ok()
        .filter(|c| !c.is_empty());
    let commit = given.or_else(|| {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let head = git(&["rev-parse", "--short=7", "HEAD"])?;
        let dirty =
            git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
        // A new commit, or a file changed, builds again.
        if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
            println!("cargo:rerun-if-changed={dir}/HEAD");
            println!("cargo:rerun-if-changed={dir}/index");
            if let Some(head_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
                println!("cargo:rerun-if-changed={dir}/{head_ref}");
            }
        }
        Some(if dirty { format!("{head}+") } else { head })
    });
    if let Some(commit) = commit {
        println!("cargo:rustc-env=TASTICSPLITTER_COMMIT={commit}");
    }
}
